//! Building ffmpeg command lines from a plan.

use crate::encoders::{Codec, EncoderSpec, Family};
use crate::plan::{Plan, Trim, trim_bounds};
use crate::probe::MediaInfo;
use crate::pyfmt::{fmt_fixed, trunc_i64};
use crate::rate;
use crate::settings::{
    AudioCodec, AudioMode, Container, Decoder, Multipass, RateControl, Scaler, Settings,
};
use crate::tools;

const NVENC_PRESETS: [&str; 7] = ["p1", "p2", "p3", "p4", "p5", "p6", "p7"];
const QSV_PRESETS: [&str; 7] = [
    "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
];
const AMF_QUALITY: [&str; 7] = [
    "speed", "speed", "balanced", "balanced", "quality", "quality", "quality",
];
const X26X_PRESETS: [&str; 7] = [
    "ultrafast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
];
const SVTAV1_PRESETS: [&str; 7] = ["12", "10", "8", "7", "6", "5", "4"];

/// The `transpose_cuda` direction that stands a rotated source upright on the GPU, the
/// same turn ffmpeg's automatic rotation makes on the CPU; `None` when the source isn't
/// rotated or its rotation is one only the CPU path handles (see
/// [`MediaInfo::gpu_rotatable`]).
///
/// ffmpeg doesn't rotate GPU frames by itself: without this the output came out sideways
/// (and squashed into the planned portrait size), which is why 2.0.0 decoded every rotated
/// file on the CPU. On a phone's 4K HEVC that CPU decode was the whole bottleneck: about
/// 150 s of encoding for an 80 s S24 Ultra clip against about 10 s with NVDEC (same file).
pub(crate) fn gpu_transpose(info: &MediaInfo) -> Option<&'static str> {
    if !info.gpu_rotatable {
        return None;
    }
    // ffprobe states the counter-clockwise rotation; the picture is turned back by it.
    match (-i64::from(info.rotation)).rem_euclid(360) {
        90 => Some("clock"),
        180 => Some("reversal"),
        270 => Some("cclock"),
        _ => None,
    }
}

/// Whether a rotated source may be decoded by NVDEC and turned on the GPU: only 4:2:0
/// sources (what phones record), whose output was checked to be identical to the 2.0.0 CPU
/// path's. Other layouts keep that path: a rotated 4:4:4 HEVC clip came out different
/// (0.15 dB lower luma PSNR on one test clip, better chroma on another), and 4:2:2, which
/// NVDEC can't decode, would cost a failed GPU start first. Not either when 10-bit frames
/// would be cut to 8 bits there: measured on a rotated 10-bit clip, `scale_cuda`'s
/// conversion came out 0.35 luma levels (of 255) darker on average than the CPU path's and
/// 0.18 dB lower in PSNR at the same size (it looks like truncation where the CPU rounds).
fn rotated_gpu_decode_ok(info: &MediaInfo, s: &Settings, enc: &EncoderSpec) -> bool {
    let ten_bit_kept = s.ten_bit && enc.ten_bit;
    gpu_transpose(info).is_some()
        && match info.pix_fmt.as_str() {
            "yuv420p" => true,
            "yuv420p10le" => ten_bit_kept,
            _ => false,
        }
}

/// Whether to decode on the GPU (NVDEC) for this source.
pub(crate) fn use_gpu_decode(info: &MediaInfo, s: &Settings, enc: &EncoderSpec) -> bool {
    if enc.family != Family::Nvenc
        || (info.rotation % 360 != 0 && !rotated_gpu_decode_ok(info, s, enc))
    {
        return false;
    }
    if info.hdr && s.tonemap_hdr {
        return false;
    }
    if ![
        "h264",
        "hevc",
        "av1",
        "vp9",
        "vp8",
        "mpeg2video",
        "mpeg4",
        "vc1",
    ]
    .contains(&info.vcodec.as_str())
    {
        return false;
    }
    match s.decoder {
        Decoder::Gpu => true,
        Decoder::Cpu => false,
        // auto: NVDEC for HEVC/AV1/VP9 (heavy to decode on CPU, e.g. OBS HEVC recordings -
        // measured ~5% faster end-to-end and frees the CPU); CPU for H.264 etc. where all
        // cores are just as fast.
        Decoder::Auto => ["hevc", "av1", "vp9"].contains(&info.vcodec.as_str()),
    }
}

/// `scale_cuda`'s `interp_algo` numbers (1 is nearest neighbour). Until 2.1.0 Bicubic was sent
/// as 2 and Bilinear as 1, as in the Python version, so each got the next worse filter.
fn cuda_interp_algo(scaler: Scaler) -> u32 {
    match scaler {
        Scaler::Lanczos => 4,
        Scaler::Bicubic => 3,
        Scaler::Bilinear => 2,
    }
}

pub(crate) fn video_filters(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    enc: &EncoderSpec,
    gpu_decode: bool,
) -> String {
    let mut chain: Vec<String> = Vec::new();
    let scaling = (plan.width, plan.height) != (info.width, info.height);
    let ten = s.ten_bit && enc.ten_bit;
    if let Some(f) = plan.fps_filter.as_deref().filter(|f| !f.is_empty()) {
        chain.push(format!("fps={f}"));
    } else if info.variable_fps {
        // A variable frame rate becomes a constant one at the stream's nominal rate (a
        // frame is repeated where the source has none). ffmpeg tells the encoder that rate
        // either way, and the encoder budgets its bits per frame of it: with fewer frames
        // coming, the file landed at 52-55% of the target (measured, mp4 and mkv).
        chain.push(format!("fps={}", info.fps_frac));
    }

    if gpu_decode {
        // Turned upright first, so the plan's (display) size applies as it is.
        if let Some(dir) = gpu_transpose(info) {
            chain.push(format!("transpose_cuda=dir={dir}"));
        }
        let algo = cuda_interp_algo(s.scaler);
        let size = if scaling {
            format!("{}:{}:", plan.width, plan.height)
        } else {
            String::new()
        };
        // 10-bit output from NVENC uses -highbitdepth, so frames stay 8-bit nv12 here
        // unless the source itself is 10-bit and we're keeping it.
        let fmt = if ten && info.bit_depth > 8 {
            "p010le"
        } else {
            "nv12"
        };
        chain.push(format!("scale_cuda={size}interp_algo={algo}:format={fmt}"));
        return chain.join(",");
    }

    let tonemap = info.hdr && s.tonemap_hdr;
    let cpu_fmt = if ten && info.bit_depth > 8 && !tonemap {
        "yuv420p10le"
    } else {
        "yuv420p"
    };
    if tonemap {
        let or = |v: &str, d: &'static str| {
            if v.is_empty() {
                d.to_string()
            } else {
                v.to_string()
            }
        };
        let tin = or(&info.color_trc, "smpte2084");
        let pin = or(&info.color_primaries, "bt2020");
        let mat = or(&info.color_space, "bt2020nc");
        let size = if scaling {
            format!("w={}:h={}:filter=lanczos:", plan.width, plan.height)
        } else {
            String::new()
        };
        chain.push(format!(
            "zscale={size}tin={tin}:pin={pin}:min={mat}:t=linear:npl=100"
        ));
        chain.extend(
            [
                "format=gbrpf32le",
                "zscale=p=bt709",
                "tonemap=tonemap=hable:desat=0",
                "zscale=t=bt709:m=bt709:r=tv",
                "format=yuv420p",
            ]
            .map(String::from),
        );
        return chain.join(",");
    }

    if enc.family == Family::Nvenc && scaling {
        let algo = cuda_interp_algo(s.scaler);
        let up_fmt = if cpu_fmt == "yuv420p10le" {
            "p010le"
        } else {
            "nv12"
        };
        chain.push(format!("format={up_fmt}"));
        chain.push("hwupload_cuda".into());
        chain.push(format!(
            "scale_cuda={}:{}:interp_algo={algo}",
            plan.width, plan.height
        ));
        return chain.join(",");
    }

    if scaling {
        chain.push(format!(
            "scale={}:{}:flags={}",
            plan.width, plan.height, s.scaler
        ));
    }
    chain.push(format!("format={cpu_fmt}"));
    chain.join(",")
}

pub(crate) fn push(a: &mut Vec<String>, items: &[&str]) {
    a.extend(items.iter().map(|s| s.to_string()));
}

/// `duration` is the output length in seconds (it sizes the NVENC VBV buffer).
fn video_codec_args(
    info: &MediaInfo,
    s: &Settings,
    enc: &EncoderSpec,
    vkbps: Option<f64>,
    pass_no: Option<u32>,
    duration: f64,
) -> Vec<String> {
    let speed_i = (s.speed.clamp(1, 7) - 1) as usize;
    let ten = s.ten_bit && enc.ten_bit;
    let mut a: Vec<String> = vec!["-c:v".into(), enc.name.into()];
    // Python `int(vkbps) if vkbps else None`: 0 kbps means "no bitrate" too.
    let v = vkbps.filter(|k| *k != 0.0).map(trunc_i64);
    let kbps = |x: i64| format!("{x}k");
    let maxrate = |v: i64| kbps(trunc_i64(v as f64 * 1.5));
    let cq = s.cq.to_string();

    match enc.family {
        Family::Nvenc => {
            push(&mut a, &["-preset", NVENC_PRESETS[speed_i], "-tune", "hq"]);
            // -maxrate = -b:v and a 1 s VBV buffer (0.5 s under 30 s, 5% of the length
            // under 10 s: see rate::nvenc_vbv_secs). Single-pass
            // NVENC VBR treats -b:v as a soft goal and mostly runs at -maxrate: with the old
            // 1.5x/2x the output was 1.0-1.5x the request depending on the content, so no
            // calibration could aim it. Measured with these: 0.99-1.02x on 40 s+ clips
            // (HEVC/H.264 turbo), same VMAF at equal size, same speed.
            let vbv = |v: i64| {
                let secs = rate::nvenc_vbv_secs(enc, duration, s.turbo).unwrap_or(1.0);
                kbps(trunc_i64(v as f64 * secs).max(1))
            };
            match v {
                None => push(&mut a, &["-rc", "vbr", "-cq", &cq, "-b:v", "0"]),
                Some(v) if s.rate_control == RateControl::Cbr => {
                    push(
                        &mut a,
                        &["-rc", "cbr", "-b:v", &kbps(v), "-bufsize", &vbv(v)],
                    );
                }
                Some(v) => push(
                    &mut a,
                    &[
                        "-rc",
                        "vbr",
                        "-b:v",
                        &kbps(v),
                        "-maxrate",
                        &kbps(v),
                        "-bufsize",
                        &vbv(v),
                    ],
                ),
            }
            if s.multipass != Multipass::Disabled {
                push(&mut a, &["-multipass", s.multipass.as_str()]);
            }
            if s.spatial_aq {
                push(&mut a, &["-spatial-aq", "1"]);
            }
            if s.temporal_aq {
                push(&mut a, &["-temporal-aq", "1"]);
            }
            if s.lookahead > 0 {
                push(&mut a, &["-rc-lookahead", &s.lookahead.to_string()]);
            }
            if enc.codec == Codec::H264 {
                push(&mut a, &["-profile:v", "high"]);
            } else if ten {
                if info.bit_depth <= 8 {
                    push(&mut a, &["-highbitdepth", "1"]);
                }
                if enc.codec == Codec::Hevc {
                    push(&mut a, &["-profile:v", "main10"]);
                }
            }
        }
        // QSV and AMF keep the old 1.5x peak: there was no hardware to measure them on, and
        // their rate control may behave nothing like NVENC's. Calibration learns them.
        Family::Qsv => {
            push(&mut a, &["-preset", QSV_PRESETS[speed_i]]);
            match v {
                None => push(&mut a, &["-global_quality", &cq]),
                Some(v) => push(
                    &mut a,
                    &[
                        "-b:v",
                        &kbps(v),
                        "-maxrate",
                        &maxrate(v),
                        "-bufsize",
                        &kbps(v.saturating_mul(2)),
                    ],
                ),
            }
        }
        Family::Amf => {
            push(&mut a, &["-quality", AMF_QUALITY[speed_i]]);
            match v {
                None => push(&mut a, &["-rc", "cqp", "-qp_i", &cq, "-qp_p", &cq]),
                Some(v) => push(
                    &mut a,
                    &["-rc", "vbr_peak", "-b:v", &kbps(v), "-maxrate", &maxrate(v)],
                ),
            }
        }
        Family::Cpu => match enc.name {
            "libx264" => {
                push(&mut a, &["-preset", X26X_PRESETS[speed_i]]);
                match v {
                    None => push(&mut a, &["-crf", &cq]),
                    Some(v) => push(&mut a, &["-b:v", &kbps(v)]),
                }
                if let Some(p) = pass_no.filter(|p| *p != 0) {
                    push(
                        &mut a,
                        &["-pass", &p.to_string(), "-passlogfile", "vc2pass"],
                    );
                }
            }
            "libx265" => {
                push(&mut a, &["-preset", X26X_PRESETS[speed_i]]);
                let mut params = vec!["log-level=error".to_string()];
                match v {
                    None => push(&mut a, &["-crf", &cq]),
                    Some(v) => {
                        push(&mut a, &["-b:v", &kbps(v)]);
                        if let Some(p) = pass_no.filter(|p| *p != 0) {
                            params.push(format!("pass={p}"));
                            params.push("stats=vc2pass.log".into());
                        }
                    }
                }
                push(&mut a, &["-x265-params", &params.join(":")]);
                if ten {
                    push(&mut a, &["-profile:v", "main10"]);
                }
            }
            "libsvtav1" => {
                push(&mut a, &["-preset", SVTAV1_PRESETS[speed_i]]);
                match v {
                    None => push(
                        &mut a,
                        &["-crf", &s.cq.saturating_add(6).min(63).to_string()],
                    ),
                    Some(v) => push(&mut a, &["-b:v", &kbps(v)]),
                }
            }
            _ => {}
        },
    }
    a
}

/// (map + filter args, codec args)
pub(crate) fn audio_args(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
) -> (Vec<String>, Vec<String>) {
    if plan.audio_streams == 0 {
        return (Vec::new(), vec!["-an".into()]);
    }
    let mut maps: Vec<String> = Vec::new();
    let mut codec = s.audio_codec;
    if s.audio_mode == AudioMode::Mix && info.audio.len() > 1 {
        let n = info.audio.len();
        let ins: String = (0..n).map(|i| format!("[0:a:{i}]")).collect();
        maps.push("-filter_complex".into());
        maps.push(format!(
            "{ins}amix=inputs={n}:normalize=0:dropout_transition=0[aout]"
        ));
        push(&mut maps, &["-map", "[aout]"]);
        if codec == AudioCodec::Copy {
            codec = AudioCodec::Aac;
        }
    } else if s.audio_mode == AudioMode::All {
        push(&mut maps, &["-map", "0:a"]);
    } else {
        push(&mut maps, &["-map", "0:a:0"]);
    }

    if codec == AudioCodec::Copy {
        return (maps, vec!["-c:a".into(), "copy".into()]);
    }
    let lib = if codec == AudioCodec::Opus {
        "libopus"
    } else {
        "aac"
    };
    let mut ca: Vec<String> = vec![
        "-c:a".into(),
        lib.into(),
        "-b:a".into(),
        format!("{}k", plan.audio_kbps),
    ];
    if s.audio_mono {
        push(&mut ca, &["-ac", "1"]);
    } else if codec == AudioCodec::Opus {
        push(&mut ca, &["-ac", "2"]); // libopus chokes on some multichannel layouts
    }
    (maps, ca)
}

/// Turbo mode: fastest presets that still look decent. Measured on a 1440p60 OBS clip at
/// the same bitrate (with OBS using 42% of NVENC): H.264 2.5x -> 4.4x for -2.7 VMAF,
/// AV1 2.3x -> 4.1x for -0.6 VMAF, HEVC -> 4.1x. Returns the settings unchanged when
/// turbo is off.
///
/// hevc_nvenc runs at p1 without spatial AQ (it was p2 with it). p2 puts a B-frame between
/// every two P-frames and p1 none, which is the whole speed difference (`p2 -bf 0` took the
/// same time and gave the same VMAF as p1). Measured at equal bitrate on four clips, RTX
/// 4070 SUPER: 14-24% less encode time wherever the encoder is the limit (no change on a
/// clip limited by NVDEC), VMAF +1.7 to +5.2 and PSNR +0.2 to +1.7 dB, same size. The two
/// go together: p1 with spatial AQ left on is 1 to 3 VMAF below the old Turbo.
pub fn apply_turbo(s: &Settings) -> Settings {
    let mut t = s.clone();
    if !s.turbo {
        return t;
    }
    let enc = s.encoder_spec();
    let nvenc = enc.family == Family::Nvenc;
    let fastest = if nvenc && matches!(enc.codec, Codec::Av1 | Codec::Hevc) {
        1
    } else {
        2
    };
    t.speed = s.speed.min(fastest);
    if nvenc && enc.codec == Codec::Hevc {
        t.spatial_aq = false;
    }
    t.temporal_aq = false;
    t.lookahead = 0;
    t.multipass = Multipass::Disabled;
    t
}

/// The ffmpeg command line(s) for an encode: one command, or two for 2-pass CPU encodes
/// (x264/x265 with a bitrate). Element 0 of each command is the ffmpeg executable path.
/// `video_kbps` overrides `plan.video_kbps` (used for calibration and retries);
/// `gpu_decode` overrides the automatic NVDEC decision.
pub fn build_commands(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    out_path: &str,
    trim: Trim,
    video_kbps: Option<f64>,
    gpu_decode: Option<bool>,
) -> Vec<Vec<String>> {
    let s = apply_turbo(s);
    let enc = s.encoder_spec();
    let gpu_decode = gpu_decode.unwrap_or_else(|| use_gpu_decode(info, &s, enc));
    let (start, end) = trim_bounds(info, trim);

    let mut inp: Vec<String> = Vec::new();
    if gpu_decode {
        push(
            &mut inp,
            &[
                "-hwaccel",
                "cuda",
                "-hwaccel_output_format",
                "cuda",
                "-extra_hw_frames",
                "8",
            ],
        );
    } else if enc.family == Family::Nvenc {
        push(
            &mut inp,
            &["-init_hw_device", "cuda=cu", "-filter_hw_device", "cu"],
        );
    }
    if start > 0.01 {
        push(&mut inp, &["-ss", &fmt_fixed(start, 3)]);
    }
    if end < info.duration - 0.01 {
        push(&mut inp, &["-t", &fmt_fixed(end - start, 3)]);
    }
    if gpu_decode && gpu_transpose(info).is_some() {
        // The filter chain turns the frames itself. Clearing the source's rotation makes
        // sure none of it reaches the output, where a player would turn the upright
        // picture a second time (ffmpeg copies it there when its own rotation is off).
        push(&mut inp, &["-display_rotation:v:0", "0"]);
    }
    push(&mut inp, &["-i", &info.path]);

    let vf = video_filters(info, plan, &s, enc, gpu_decode);
    let mut common_v: Vec<String> = vec!["-map".into(), "0:v:0".into()];
    if !vf.is_empty() {
        push(&mut common_v, &["-vf", &vf]);
    }
    let (amap, acodec) = audio_args(info, plan, &s);
    finish_commands(
        info, plan, &s, video_kbps, gpu_decode, &inp, &common_v, &common_v, &amap, &acodec,
        out_path,
    )
}

/// NVENC's peak rate for a job that keeps the quality. Without one, HEVC stays below what
/// the lowest level that fits the picture allows (33 Mbps for 4K60, where a phone's own
/// recording had 61), whatever `-cq` asks for. Half a bit per pixel is far above what `-cq`
/// uses, and the levels it leads to (5 to 5.2) are ones that everything with 4K plays.
fn keep_quality_peak(plan: &Plan) -> String {
    let rate = f64::from(plan.width) * f64::from(plan.height) * plan.fps * 0.48 / 1000.0;
    format!("{}k", trunc_i64(rate.clamp(20_000.0, 150_000.0)))
}

/// Puts the command line(s) together from the input arguments, the video maps and filters
/// (`video_1` for the first pass of a 2-pass encode, `video` otherwise) and the audio
/// arguments. `s` has turbo already applied.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_commands(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    video_kbps: Option<f64>,
    gpu_decode: bool,
    inp: &[String],
    video_1: &[String],
    video: &[String],
    amap: &[String],
    acodec: &[String],
    out_path: &str,
) -> Vec<Vec<String>> {
    let enc = s.encoder_spec();
    let vk = video_kbps.or(plan.video_kbps);
    let mut base: Vec<String> = vec![tools::ffmpeg_path().to_string_lossy().into_owned()];
    push(
        &mut base,
        &[
            "-hide_banner",
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-progress",
            "pipe:1",
            "-nostats",
        ],
    );
    let mut color: Vec<String> = Vec::new();
    if info.hdr && s.tonemap_hdr && !gpu_decode {
        push(
            &mut color,
            &[
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
            ],
        );
    }
    let meta: &[&str] = if s.strip_metadata {
        &["-map_metadata", "-1", "-map_chapters", "-1"]
    } else {
        &[]
    };
    let mux: &[&str] = if s.container == Container::Mp4 {
        &["-movflags", "+faststart"]
    } else {
        &[]
    };
    let tail: &[&str] = &["-sn", "-dn", "-max_muxing_queue_size", "4096"];

    let concat = |parts: &[&[String]]| -> Vec<String> {
        parts.iter().flat_map(|p| p.iter().cloned()).collect()
    };
    let strs = |items: &[&str]| -> Vec<String> { items.iter().map(|s| s.to_string()).collect() };
    let out = vec![out_path.to_string()];

    let two_pass = matches!(enc.name, "libx264" | "libx265") && vk.is_some();
    if two_pass {
        let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let p1 = concat(&[
            &base,
            inp,
            video_1,
            &color,
            &video_codec_args(info, s, enc, vk, Some(1), plan.duration),
            &strs(&["-an", "-sn", "-dn", "-f", "null", null_dev]),
        ]);
        let p2 = concat(&[
            &base,
            inp,
            video,
            amap,
            &color,
            &video_codec_args(info, s, enc, vk, Some(2), plan.duration),
            acodec,
            &strs(meta),
            &strs(mux),
            &strs(tail),
            &out,
        ]);
        return vec![p1, p2];
    }
    let mut codec = video_codec_args(info, s, enc, vk, None, plan.duration);
    if plan.keep_quality && enc.family == Family::Nvenc {
        let peak = keep_quality_peak(plan);
        push(&mut codec, &["-maxrate", &peak, "-bufsize", &peak]);
    }
    vec![concat(&[
        &base,
        inp,
        video,
        amap,
        &color,
        &codec,
        acodec,
        &strs(meta),
        &strs(mux),
        &strs(tail),
        &out,
    ])]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Trim, make_plan};
    use crate::probe::AudioStream;

    fn info() -> MediaInfo {
        MediaInfo {
            path: "C:\\v\\my clip.mp4".into(),
            size: 100_000_000,
            duration: 60.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            fps_frac: "60/1".into(),
            vcodec: "h264".into(),
            pix_fmt: "yuv420p".into(),
            bit_depth: 8,
            rotation: 0,
            gpu_rotatable: false,
            hdr: false,
            color_trc: String::new(),
            color_primaries: String::new(),
            color_space: String::new(),
            variable_fps: false,
            vbitrate: Some(12_000_000),
            audio: vec![AudioStream {
                index: 0,
                codec: "aac".into(),
                channels: 2,
                bitrate: Some(160_000),
            }],
        }
    }

    #[test]
    fn nvenc_command_shape() {
        let i = info();
        let s = Settings::default();
        let mut plan = make_plan(&i, &s, Some(0.03), Trim::NONE);
        plan.width = 1280;
        plan.height = 720;
        plan.fps_filter = Some("30/1".into());
        plan.video_kbps = Some(1234.9);
        let cmds = build_commands(
            &i,
            &plan,
            &s,
            "out.mp4",
            Trim::new(Some(5.0), Some(20.0)),
            None,
            None,
        );
        assert_eq!(cmds.len(), 1);
        let args = &cmds[0][1..];
        let expected = [
            "-hide_banner",
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-progress",
            "pipe:1",
            "-nostats",
            "-init_hw_device",
            "cuda=cu",
            "-filter_hw_device",
            "cu",
            "-ss",
            "5.000",
            "-t",
            "15.000",
            "-i",
            "C:\\v\\my clip.mp4",
            "-map",
            "0:v:0",
            "-vf",
            "fps=30/1,format=nv12,hwupload_cuda,scale_cuda=1280:720:interp_algo=4",
            "-map",
            "0:a:0",
            "-c:v",
            "hevc_nvenc",
            "-preset",
            "p4",
            "-tune",
            "hq",
            "-rc",
            "vbr",
            "-b:v",
            "1234k",
            "-maxrate",
            "1234k",
            "-bufsize",
            "1234k",
            "-multipass",
            "qres",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            &format!("{}k", plan.audio_kbps),
            "-movflags",
            "+faststart",
            "-sn",
            "-dn",
            "-max_muxing_queue_size",
            "4096",
            "out.mp4",
        ];
        assert_eq!(args, expected);
    }

    /// -maxrate equals -b:v; the VBV buffer is 1 s of it, 0.5 s on clips under 30 s and
    /// less under 10 s; QSV keeps its old peak.
    #[test]
    fn nvenc_rate_control_buffer() {
        let i = info();
        let args_for = |s: &Settings, duration: f64| {
            let plan = Plan {
                width: 1920,
                height: 1080,
                fps: 60.0,
                duration,
                video_kbps: Some(2001.0),
                ..Default::default()
            };
            build_commands(&i, &plan, s, "o.mp4", Trim::NONE, None, Some(false))
                .remove(0)
                .join(" ")
        };
        let s = Settings::default();
        assert!(args_for(&s, 60.0).contains("-rc vbr -b:v 2001k -maxrate 2001k -bufsize 2001k "));
        assert!(args_for(&s, 29.9).contains("-rc vbr -b:v 2001k -maxrate 2001k -bufsize 1000k "));
        let cbr = Settings {
            rate_control: RateControl::Cbr,
            ..Default::default()
        };
        assert!(args_for(&cbr, 60.0).contains("-rc cbr -b:v 2001k -bufsize 2001k "));
        assert!(args_for(&cbr, 12.0).contains("-rc cbr -b:v 2001k -bufsize 1000k "));
        // Under 10 s: 5% of the clip's length, here 0.4 s and 0.15 s of 2001 kbps (hevc_nvenc
        // outside Turbo keeps 0.5 s there, see the next test).
        let h264 = Settings {
            encoder: "h264_nvenc".into(),
            ..Default::default()
        };
        let h264_cbr = Settings {
            rate_control: RateControl::Cbr,
            ..h264.clone()
        };
        assert!(args_for(&h264_cbr, 8.0).contains("-rc cbr -b:v 2001k -bufsize 800k "));
        assert!(args_for(&h264, 3.0).contains("-rc vbr -b:v 2001k -maxrate 2001k -bufsize 300k "));
        let qsv = Settings {
            encoder: "hevc_qsv".into(),
            ..Default::default()
        };
        assert!(args_for(&qsv, 8.0).contains("-b:v 2001k -maxrate 3001k -bufsize 4002k"));
    }

    /// Under 10 s the buffer is 5% of the clip, except for hevc_nvenc outside Turbo, which
    /// keeps the half second of clips under 30 s down to 1 s (its B-frames need the room).
    #[test]
    fn short_normal_hevc_nvenc_keeps_half_a_second() {
        let i = info();
        let cmd = |encoder: &str, turbo: bool, rc: RateControl, duration: f64| {
            let s = Settings {
                encoder: encoder.into(),
                turbo,
                rate_control: rc,
                ..Default::default()
            };
            let plan = Plan {
                width: 1920,
                height: 1080,
                fps: 60.0,
                duration,
                video_kbps: Some(2001.0),
                ..Default::default()
            };
            build_commands(&i, &plan, &s, "o.mp4", Trim::NONE, None, Some(false))
                .remove(0)
                .join(" ")
        };
        let (vbr, cbr) = (RateControl::Vbr, RateControl::Cbr);
        // Under 1 s: 5% of the clip, at least 0.1 s.
        assert!(cmd("hevc_nvenc", false, vbr, 0.5).contains("-maxrate 2001k -bufsize 200k "));
        for d in [1.0, 3.0, 9.99] {
            assert!(cmd("hevc_nvenc", false, vbr, d).contains("-maxrate 2001k -bufsize 1000k "));
            assert!(
                cmd("hevc_nvenc", false, cbr, d).contains("-rc cbr -b:v 2001k -bufsize 1000k ")
            );
        }
        assert!(cmd("hevc_nvenc", true, vbr, 3.0).contains("-bufsize 300k "));
        assert!(cmd("h264_nvenc", false, vbr, 3.0).contains("-bufsize 300k "));
        assert!(cmd("av1_nvenc", false, vbr, 3.0).contains("-bufsize 300k "));
        assert!(cmd("hevc_nvenc", false, vbr, 20.0).contains("-bufsize 1000k "));
        assert!(cmd("hevc_nvenc", false, vbr, 30.0).contains("-bufsize 2001k "));
        // Nothing else in the command changes: B-frames and multipass stay as they were.
        let c = cmd("hevc_nvenc", false, vbr, 3.0);
        assert!(c.contains("-bufsize 1000k -multipass qres -spatial-aq 1") && !c.contains("-bf "));
    }

    #[test]
    fn x264_two_pass_and_turbo() {
        let i = info();
        let s = Settings {
            encoder: "libx264".into(),
            turbo: true,
            speed: 6,
            ..Default::default()
        };
        let plan = make_plan(&i, &s, Some(0.03), Trim::NONE);
        let cmds = build_commands(&i, &plan, &s, "o.mp4", Trim::NONE, Some(800.0), Some(false));
        assert_eq!(cmds.len(), 2);
        let p1 = cmds[0].join(" ");
        assert!(
            p1.contains("-c:v libx264 -preset veryfast -b:v 800k -pass 1 -passlogfile vc2pass")
        );
        assert!(p1.ends_with(if cfg!(windows) {
            "-f null NUL"
        } else {
            "-f null /dev/null"
        }));
        assert!(cmds[1].join(" ").contains("-pass 2"));
        let t = apply_turbo(&Settings {
            encoder: "av1_nvenc".into(),
            turbo: true,
            ..Default::default()
        });
        assert_eq!((t.speed, t.temporal_aq), (1, false));
    }

    /// Turbo on hevc_nvenc: p1 and no spatial AQ, whatever the settings say; the other
    /// NVENC codecs keep spatial AQ, and H.264 its p2.
    #[test]
    fn turbo_hevc_nvenc_is_p1_without_spatial_aq() {
        let i = info();
        let turbo = |encoder: &str, speed: i64| Settings {
            encoder: encoder.into(),
            turbo: true,
            speed,
            lookahead: 16,
            ..Default::default()
        };
        let s = turbo("hevc_nvenc", 4);
        assert!(s.spatial_aq, "on by default");
        let plan = make_plan(&i, &s, Some(0.03), Trim::NONE);
        let cmd = build_commands(&i, &plan, &s, "o.mp4", Trim::NONE, Some(900.0), Some(false))
            .remove(0)
            .join(" ");
        assert!(
            cmd.contains(
                "-c:v hevc_nvenc -preset p1 -tune hq -rc vbr -b:v 900k -maxrate 900k \
                 -bufsize 900k -c:a aac"
            ),
            "{cmd}"
        );
        let t = apply_turbo(&turbo("hevc_nvenc", 1));
        assert_eq!((t.speed, t.spatial_aq), (1, false));
        let t = apply_turbo(&turbo("h264_nvenc", 4));
        assert_eq!((t.speed, t.spatial_aq, t.lookahead), (2, true, 0));
        let t = apply_turbo(&turbo("av1_nvenc", 4));
        assert_eq!((t.speed, t.spatial_aq), (1, true));
        let t = apply_turbo(&turbo("libx265", 4));
        assert_eq!((t.speed, t.spatial_aq), (2, true));
        let off = Settings {
            turbo: false,
            ..turbo("hevc_nvenc", 4)
        };
        assert_eq!(apply_turbo(&off), off);
    }

    /// A variable-frame-rate source is made constant at its nominal rate, unless the plan
    /// already sets a rate; a steady source gets no fps filter.
    #[test]
    fn variable_frame_rate_sources_are_made_constant() {
        let vf_of = |i: &MediaInfo, fps_filter: Option<&str>| {
            let s = Settings::default();
            let mut plan = make_plan(i, &s, Some(0.03), Trim::NONE);
            (plan.width, plan.height) = (1280, 720);
            plan.fps_filter = fps_filter.map(String::from);
            let cmd =
                build_commands(i, &plan, &s, "o.mp4", Trim::NONE, Some(900.0), None).remove(0);
            let at = cmd.iter().position(|a| a == "-vf").expect("a filter chain");
            cmd[at + 1].clone()
        };
        let steady = info();
        let variable = MediaInfo {
            variable_fps: true,
            fps_frac: "60000/1001".into(),
            ..info()
        };
        assert!(!vf_of(&steady, None).contains("fps="));
        assert!(vf_of(&variable, None).starts_with("fps=60000/1001,format=nv12,"));
        assert!(vf_of(&variable, Some("30/1")).starts_with("fps=30/1,format=nv12,"));
        // With NVDEC the filter works on the GPU frames as well.
        let hevc = MediaInfo {
            vcodec: "hevc".into(),
            ..variable
        };
        assert!(vf_of(&hevc, None).starts_with("fps=60000/1001,scale_cuda=1280:720:"));
    }

    /// A phone clip: 4K HEVC stored sideways with a -90 degree display matrix.
    fn rotated_phone_clip(rotation: i32) -> MediaInfo {
        MediaInfo {
            width: 2160,
            height: 3840,
            vcodec: "hevc".into(),
            rotation,
            gpu_rotatable: true,
            ..info()
        }
    }

    fn command_for(i: &MediaInfo, s: &Settings, gpu_decode: Option<bool>) -> Vec<String> {
        let plan = Plan {
            width: 728,
            height: 1294,
            fps: 60.0,
            duration: 60.0,
            video_kbps: Some(900.0),
            ..Default::default()
        };
        build_commands(i, &plan, s, "o.mp4", Trim::NONE, None, gpu_decode).remove(0)
    }

    fn vf(cmd: &[String]) -> &str {
        let at = cmd.iter().position(|a| a == "-vf").expect("a filter chain");
        &cmd[at + 1]
    }

    /// A rotated source whose display matrix is a plain turn is decoded by NVDEC and turned
    /// upright on the GPU before scaling; its rotation is cleared so the output doesn't
    /// carry it as well.
    #[test]
    fn rotated_sources_are_turned_on_the_gpu() {
        let s = Settings::default();
        let phone = rotated_phone_clip(-90);
        let enc = s.encoder_spec();
        assert!(use_gpu_decode(&phone, &s, enc));
        let cmd = command_for(&phone, &s, None);
        let joined = cmd.join(" ");
        assert!(
            joined.contains(
                "-hwaccel cuda -hwaccel_output_format cuda -extra_hw_frames 8 \
                 -display_rotation:v:0 0 -i C:\\v\\my clip.mp4 -map 0:v:0"
            ),
            "{joined}"
        );
        assert_eq!(
            vf(&cmd),
            "transpose_cuda=dir=clock,scale_cuda=728:1294:interp_algo=4:format=nv12"
        );
        // The frame-rate filter of a variable-rate source comes first.
        let vfr = MediaInfo {
            variable_fps: true,
            ..phone.clone()
        };
        assert_eq!(
            vf(&command_for(&vfr, &s, None)),
            "fps=60/1,transpose_cuda=dir=clock,scale_cuda=728:1294:interp_algo=4:format=nv12"
        );
        // Turbo changes the encoder settings only.
        let turbo = Settings {
            turbo: true,
            ..Default::default()
        };
        assert!(vf(&command_for(&phone, &turbo, None)).starts_with("transpose_cuda=dir=clock,"));
        // Every quarter and half turn, as ffprobe states them.
        for (rotation, dir) in [
            (-90, "clock"),
            (270, "clock"),
            (90, "cclock"),
            (-270, "cclock"),
            (180, "reversal"),
            (-180, "reversal"),
        ] {
            let i = rotated_phone_clip(rotation);
            assert_eq!(gpu_transpose(&i), Some(dir), "{rotation}");
            assert!(
                vf(&command_for(&i, &s, None)).starts_with(&format!("transpose_cuda=dir={dir},"))
            );
        }
    }

    /// Rotations the GPU path doesn't handle (mirrored or odd-angle matrices, the old
    /// `rotate` tag), CPU decoding (by choice, by the automatic choice for H.264, or as the
    /// fallback when NVDEC fails) and CPU encoders keep the 2.0.0 commands: ffmpeg turns
    /// the picture itself, and nothing about rotation is added.
    #[test]
    fn other_rotated_sources_keep_cpu_rotation() {
        let s = Settings::default();
        let untouched = |cmd: &[String]| {
            let joined = cmd.join(" ");
            !joined.contains("transpose") && !joined.contains("-display_rotation")
        };
        let cpu_path = |cmd: &[String]| {
            untouched(cmd)
                && cmd
                    .join(" ")
                    .contains("-init_hw_device cuda=cu -filter_hw_device cu -i ")
                && vf(cmd) == "format=nv12,hwupload_cuda,scale_cuda=728:1294:interp_algo=4"
        };
        let tag_only = MediaInfo {
            gpu_rotatable: false,
            ..rotated_phone_clip(-90)
        };
        assert_eq!(gpu_transpose(&tag_only), None);
        assert!(!use_gpu_decode(&tag_only, &s, s.encoder_spec()));
        assert!(cpu_path(&command_for(&tag_only, &s, None)));
        let phone = rotated_phone_clip(-90);
        assert!(
            cpu_path(&command_for(&phone, &s, Some(false))),
            "NVDEC fallback"
        );
        let cpu = Settings {
            decoder: Decoder::Cpu,
            ..Default::default()
        };
        assert!(cpu_path(&command_for(&phone, &cpu, None)));
        let h264 = MediaInfo {
            vcodec: "h264".into(),
            ..phone.clone()
        };
        assert!(
            cpu_path(&command_for(&h264, &s, None)),
            "auto decodes H.264 on the CPU"
        );
        let gpu = Settings {
            decoder: Decoder::Gpu,
            ..Default::default()
        };
        assert!(vf(&command_for(&h264, &gpu, None)).starts_with("transpose_cuda=dir=clock,"));
        // A 10-bit source is turned on the GPU only when the output keeps 10 bits.
        let ten_bit_clip = MediaInfo {
            pix_fmt: "yuv420p10le".into(),
            bit_depth: 10,
            ..phone.clone()
        };
        assert!(cpu_path(&command_for(&ten_bit_clip, &s, None)));
        let ten_bit_out = Settings {
            ten_bit: true,
            ..Default::default()
        };
        assert_eq!(
            vf(&command_for(&ten_bit_clip, &ten_bit_out, None)),
            "transpose_cuda=dir=clock,scale_cuda=728:1294:interp_algo=4:format=p010le"
        );
        // Only 4:2:0 sources: other layouts (and 12-bit) keep the CPU path, also with
        // 10-bit output and the GPU decoder chosen.
        for pix_fmt in [
            "yuv444p",
            "yuv422p",
            "yuvj420p",
            "yuv420p12le",
            "yuv444p10le",
            "",
        ] {
            let clip = MediaInfo {
                pix_fmt: pix_fmt.into(),
                bit_depth: if pix_fmt.contains('1') { 10 } else { 8 },
                ..phone.clone()
            };
            for settings in [&s, &ten_bit_out, &gpu] {
                assert!(
                    !use_gpu_decode(&clip, settings, settings.encoder_spec()),
                    "{pix_fmt}"
                );
                let cmd = command_for(&clip, settings, None);
                assert!(
                    untouched(&cmd) && !cmd.join(" ").contains("-hwaccel cuda"),
                    "{pix_fmt}"
                );
            }
        }
        let x264 = Settings {
            encoder: "libx264".into(),
            ..Default::default()
        };
        let cmd = command_for(&phone, &x264, None);
        assert!(untouched(&cmd) && !cmd.join(" ").contains("cuda"));
        // Unrotated sources are unchanged too.
        let landscape = MediaInfo {
            vcodec: "hevc".into(),
            ..info()
        };
        assert!(untouched(&command_for(&landscape, &s, None)));
    }

    #[test]
    fn audio_mix_and_quality_mode() {
        let mut i = info();
        i.audio.push(AudioStream {
            index: 1,
            codec: "aac".into(),
            channels: 2,
            bitrate: None,
        });
        let s = Settings {
            audio_mode: AudioMode::Mix,
            audio_codec: AudioCodec::Copy,
            target_mode: crate::TargetMode::Quality,
            encoder: "libsvtav1".into(),
            cq: 60,
            ..Default::default()
        };
        let plan = make_plan(&i, &s, None, Trim::NONE);
        let cmd = build_commands(&i, &plan, &s, "o.mkv", Trim::NONE, None, None)
            .remove(0)
            .join(" ");
        assert!(cmd.contains("-filter_complex [0:a:0][0:a:1]amix=inputs=2:normalize=0:dropout_transition=0[aout] -map [aout]"));
        assert!(cmd.contains("-c:v libsvtav1 -preset 7 -crf 63 -c:a aac -b:a 128k"));
    }
}
