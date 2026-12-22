//! Reading source file properties with ffprobe, and the content complexity probe.

use std::path::Path;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::edit::Span;
use crate::encoders::hevc_nvenc_for_samples;
use crate::error::{Error, Result};
use crate::fmt::{fmt_dur, fmt_fps, fmt_size};
use crate::plan::{PROBE_QP, Trim, trim_bounds};
use crate::pyfmt::{fmt_fixed, py_float, py_int, py_strip, trunc_i64};
use crate::rational::Rational;
use crate::tools;

/// One audio stream of the source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioStream {
    /// Index among the audio streams (0 = first audio stream).
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    /// Bits per second, when known.
    pub bitrate: Option<u64>,
}

/// What ffprobe found out about a source file. Field names and JSON shape match the Python
/// `MediaInfo` dataclass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// Seconds.
    pub duration: f64,
    /// Display width (after rotation).
    pub width: u32,
    /// Display height (after rotation).
    pub height: u32,
    pub fps: f64,
    /// Exact frame rate as `"num/den"`.
    pub fps_frac: String,
    pub vcodec: String,
    pub pix_fmt: String,
    pub bit_depth: u32,
    /// Degrees, as ffprobe states them (the display matrix's counter-clockwise rotation;
    /// the old `rotate` tag when there is no matrix).
    pub rotation: i32,
    /// The rotation comes from a display matrix that is a plain quarter or half turn (90,
    /// 180 or 270 degrees, not mirrored), which the GPU can apply with `transpose_cuda`
    /// (see [`crate::command`]). False for unrotated sources and for mirrored, odd-angle or
    /// tag-only rotations, which ffmpeg turns on the CPU. Left out of the JSON when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu_rotatable: bool,
    pub hdr: bool,
    pub color_trc: String,
    pub color_primaries: String,
    pub color_space: String,
    /// The frames don't come at a steady rate (see [`has_irregular_frame_times`]); `fps` is
    /// then the rate of the fastest stretches, and encodes are made constant-rate at it.
    /// Left out of the JSON when false, which keeps the shape the Python version wrote.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub variable_fps: bool,
    /// Video bits per second, when known.
    pub vbitrate: Option<u64>,
    #[serde(default)]
    pub audio: Vec<AudioStream>,
}

impl MediaInfo {
    /// The shorter of width and height ("1080p" for both landscape and portrait 1080p).
    pub fn short_side(&self) -> u32 {
        self.width.min(self.height)
    }

    /// One-line summary like `1080p60 · 1:05 · 12.3 MB`.
    pub fn describe(&self) -> String {
        format!(
            "{}p{} · {} · {}",
            self.short_side(),
            fmt_fps(self.fps),
            fmt_dur(self.duration),
            fmt_size(Some(self.size as f64))
        )
    }
}

/// Python `_frac`: a positive frame rate, or `None` for missing/`0/0`/unparsable values.
fn frac(v: Option<&Value>) -> Option<Rational> {
    let s = v?.as_str()?;
    if s.is_empty() || s == "0/0" || s == "0" {
        return None;
    }
    Rational::parse(s).filter(|r| r.is_positive())
}

fn get_str<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str)
}

/// Python truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `float(x)` on a JSON value.
fn value_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => py_float(s),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// Python `int(x)` on a JSON value (floats truncate, strings must be integers).
fn value_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(trunc_i64)),
        Value::String(s) => py_int(s),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Bitrate from `bit_rate`, else from a `BPS*` tag (Matroska statistics tags).
fn bitrate(d: &Map<String, Value>) -> Option<u64> {
    if let Some(v) = d.get("bit_rate").and_then(value_i64) {
        return u64::try_from(v).ok();
    }
    let tags = d.get("tags").and_then(Value::as_object)?;
    for (k, val) in tags {
        if k.to_uppercase().starts_with("BPS")
            && let Some(v) = val.as_str().and_then(py_int).or_else(|| val.as_i64())
        {
            return u64::try_from(v).ok();
        }
    }
    None
}

/// `re.search(r"(10|12)(le|be)?$", pix_fmt) or "p010" in pix_fmt`
fn is_high_bit_depth(pix_fmt: &str) -> bool {
    // Python's `$` also matches just before a trailing newline.
    let s = pix_fmt.strip_suffix('\n').unwrap_or(pix_fmt);
    let ends = |x: &str| x.ends_with("10") || x.ends_with("12");
    let without_endian = s.strip_suffix("le").or_else(|| s.strip_suffix("be"));
    ends(s) || without_endian.is_some_and(ends) || pix_fmt.contains("p010")
}

/// Runs ffprobe on `path` and collects what the planner needs.
pub fn probe(path: &Path) -> Result<MediaInfo> {
    let mut cmd = tools::command(tools::ffprobe_path(), false);
    cmd.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        // The time stamps of the first seconds' packets, to spot a variable frame rate.
        // Costs nothing measurable (0-7 ms on files from 2 MB to 1.9 GB).
        "-show_entries",
        "packet=stream_index,pts_time",
        "-read_intervals",
        VFR_WINDOW,
    ])
    .arg(path);
    let out = tools::run_with_timeout(&cmd, Duration::from_secs(60), "ffprobe")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = py_strip(&err);
        return Err(Error::Encode(if msg.is_empty() {
            "ffprobe failed".into()
        } else {
            msg.into()
        }));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let text = if stdout.is_empty() { "{}" } else { &stdout };
    let data: Value = serde_json::from_str(text)
        .map_err(|e| Error::Encode(format!("Could not read ffprobe output: {e}")))?;
    let size_on_disk = || std::fs::metadata(path).map(|m| m.len());
    parse_probe(&path.to_string_lossy(), &data, size_on_disk)
}

/// What [`probe`] asks ffprobe to list packets for: the first 5 seconds.
const VFR_WINDOW: &str = "%+5";

/// True when the video packets listed in `data` (those of stream `index`) are spaced
/// unevenly: more than a tenth of the gaps between frames differ from the usual gap by more
/// than a quarter. A steady rate has equal gaps (to a millisecond in Matroska); a camera's
/// slight jitter and the odd dropped frame stay under the limits.
///
/// Why it matters: ffmpeg tells the encoder the stream's nominal rate, and a rate-controlled
/// encoder budgets its bits per frame. Frames that come at half the nominal rate then get
/// half the bitrate: measured 52-55% of the target size on such files, in mp4 and mkv.
fn has_irregular_frame_times(data: &Value, index: Option<i64>) -> bool {
    let Some(packets) = data.get("packets").and_then(Value::as_array) else {
        return false;
    };
    let mut times: Vec<f64> = packets
        .iter()
        .filter_map(Value::as_object)
        .filter(|p| p.get("stream_index").and_then(value_i64) == index)
        .filter_map(|p| p.get("pts_time").and_then(value_f64))
        .filter(|t| t.is_finite())
        .collect();
    times.sort_by(f64::total_cmp);
    let mut gaps: Vec<f64> = times
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|g| *g > 0.0)
        .collect();
    if gaps.len() < 20 {
        return false;
    }
    gaps.sort_by(f64::total_cmp);
    let usual = gaps[gaps.len() / 2];
    let odd = gaps
        .iter()
        .filter(|g| (*g - usual).abs() > 0.25 * usual)
        .count();
    odd * 10 > gaps.len()
}

/// True when the display matrix of a side-data entry only turns the picture: its 2x2 part
/// is a rotation by a multiple of 90 degrees (entries 0 or +-1.0 in 16.16 fixed point, a
/// positive determinant), so no mirroring and no scaling. ffprobe prints the matrix as
/// three rows of `index: a b u`. False when it is missing or unreadable.
fn display_matrix_turns_only(sd: &Map<String, Value>) -> bool {
    let Some(text) = get_str(sd, "displaymatrix") else {
        return false;
    };
    let rows: Vec<Vec<i64>> = text
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(_, rest)| {
            rest.split_whitespace()
                .map_while(|n| n.parse().ok())
                .collect()
        })
        .collect();
    let [a, b, c, d] = match rows.as_slice() {
        [r0, r1, _] if r0.len() == 3 && r1.len() == 3 => [r0[0], r0[1], r1[0], r1[1]],
        _ => return false,
    };
    const ONE: i64 = 1 << 16;
    [a, b, c, d].iter().all(|x| [0, ONE, -ONE].contains(x)) && a * d - b * c > 0
}

/// The part of [`probe`] that interprets ffprobe's JSON (separate so it can be tested).
/// The end of the last video (`v`) or audio track, when all of them state a duration.
fn media_end(v: &Map<String, Value>, streams: &[Value]) -> Option<f64> {
    let stream_duration = |s: &Map<String, Value>| {
        s.get("duration")
            .and_then(value_f64)
            .filter(|d| d.is_finite())
    };
    let mut end = stream_duration(v)?;
    for a in streams
        .iter()
        .filter_map(Value::as_object)
        .filter(|s| get_str(s, "codec_type") == Some("audio"))
    {
        end = end.max(stream_duration(a)?);
    }
    Some(end)
}

fn parse_probe(
    path: &str,
    data: &Value,
    size_on_disk: impl FnOnce() -> std::io::Result<u64>,
) -> Result<MediaInfo> {
    let empty = Map::new();
    let streams: &[Value] = data
        .get("streams")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let fmt = data
        .get("format")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let v = streams
        .iter()
        .filter_map(Value::as_object)
        .find(|s| {
            get_str(s, "codec_type") == Some("video")
                && !truthy(s.get("disposition").and_then(|d| d.get("attached_pic")))
        })
        .ok_or_else(|| Error::Encode("No video stream found".into()))?;

    let mut rate = frac(v.get("avg_frame_rate"));
    let rrate = frac(v.get("r_frame_rate"));
    if rate.is_none_or(|r| r.gt_int(480)) {
        rate = rrate;
    }
    let mut rate = rate.unwrap_or(Rational::from_int(30));
    // Deliberately different from Python: a variable frame rate is noticed, and the file is
    // then planned and encoded as a constant-rate one at its nominal rate (see
    // `has_irregular_frame_times` and `command::video_filters`).
    let variable_fps = has_irregular_frame_times(data, v.get("index").and_then(value_i64));
    if variable_fps && let Some(nominal) = rrate.filter(|r| !r.gt_int(480)) {
        rate = nominal;
    }

    let mut rotation: i64 = 0;
    let mut gpu_rotatable = false;
    if let Some(list) = v.get("side_data_list").and_then(Value::as_array) {
        for sd in list.iter().filter_map(Value::as_object) {
            if let Some(r) = sd.get("rotation")
                && let Some(f) = value_f64(r).filter(|f| f.is_finite())
            {
                rotation = trunc_i64(f);
                gpu_rotatable = f == rotation as f64
                    && rotation.rem_euclid(90) == 0
                    && rotation.rem_euclid(360) != 0
                    && display_matrix_turns_only(sd);
            }
        }
    }
    if rotation == 0
        && let Some(r) = v
            .get("tags")
            .and_then(|t| t.get("rotate"))
            .and_then(value_i64)
    {
        rotation = r;
    }
    let rotation = i32::try_from(rotation).unwrap_or(0);
    let dim = |key: &str| {
        v.get(key)
            .and_then(value_i64)
            .and_then(|x| u32::try_from(x).ok())
            .unwrap_or(0)
    };
    let (mut w, mut h) = (dim("width"), dim("height"));
    if rotation.unsigned_abs() % 180 == 90 {
        (w, h) = (h, w);
    }

    // Same loop as Python: a value that parses but isn't positive is kept unless a later
    // one parses.
    let mut duration = 0.0;
    for src in [fmt.get("duration"), v.get("duration")] {
        if let Some(d) = src.and_then(value_f64) {
            duration = d;
            if duration > 0.0 {
                break;
            }
        }
    }
    if duration <= 0.0 {
        return Err(Error::Encode("Could not determine duration".into()));
    }
    // Deliberately different from Python: the container's duration covers every track,
    // including data/timecode tracks that encodes drop (-dn). When those outlast the video
    // and audio by more than half a second (a stream-copy cut: video 8.09 s, timecode
    // 9.06 s), the output is only as long as its video and audio, and planning over the
    // longer span landed 11% under the target. Only applied when every video/audio track
    // states its duration.
    if let Some(end) = media_end(v, streams).filter(|e| *e > 0.0 && duration - e > 0.5) {
        duration = end;
    }

    let pix_fmt = get_str(v, "pix_fmt").unwrap_or("").to_string();
    let bit_depth = if is_high_bit_depth(&pix_fmt) { 10 } else { 8 };
    let trc = get_str(v, "color_transfer").unwrap_or("").to_string();
    let hdr = trc == "smpte2084" || trc == "arib-std-b67";

    let audio = streams
        .iter()
        .filter_map(Value::as_object)
        .filter(|s| get_str(s, "codec_type") == Some("audio"))
        .enumerate()
        .map(|(i, a)| AudioStream {
            index: u32::try_from(i).unwrap_or(u32::MAX),
            codec: get_str(a, "codec_name").unwrap_or("?").to_string(),
            channels: a
                .get("channels")
                .and_then(value_i64)
                .filter(|&c| c != 0)
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(2),
            bitrate: bitrate(a),
        })
        .collect();

    let size = match fmt
        .get("size")
        .filter(|s| truthy(Some(s)))
        .and_then(value_i64)
    {
        Some(s) => u64::try_from(s).unwrap_or(0),
        None => size_on_disk()?,
    };
    Ok(MediaInfo {
        path: path.to_string(),
        size,
        duration,
        width: w,
        height: h,
        fps: rate.to_f64(),
        fps_frac: rate.to_string(),
        vcodec: get_str(v, "codec_name").unwrap_or("?").to_string(),
        pix_fmt,
        bit_depth,
        rotation,
        gpu_rotatable,
        hdr,
        variable_fps,
        color_trc: trc,
        color_primaries: get_str(v, "color_primaries").unwrap_or("").to_string(),
        color_space: get_str(v, "color_space").unwrap_or("").to_string(),
        vbitrate: bitrate(v),
        audio,
    })
}

/// Encodes a few short samples at constant QP and returns bits/pixel/frame, a measure of
/// how hard the content is to compress (static screen recording vs. fast gameplay with
/// foliage).
///
/// Uses hevc_nvenc when available (very fast), otherwise libx264 ultrafast (scaled to
/// match); if any NVENC sample fails (typically no free encoder session) the samples are
/// redone with libx264. Returns `None` if probing fails - the planner then falls back to a
/// default. Blocks on the sample encodes (run in parallel) and, before them, on the NVENC
/// test encodes of encoder detection - not on the rest of detection, which the CLI runs
/// while its first file is probed and analysed.
pub fn analyze_complexity(info: &MediaInfo, trim: Trim) -> Option<f64> {
    const SAMPLES: u32 = 5;
    const SEG_LEN: f64 = 1.0;
    let (start, end) = trim_bounds(info, trim);
    let span = end - start;
    if span <= 0.0 {
        return None;
    }
    let points: Vec<(f64, f64)> = if span < f64::from(SAMPLES) * SEG_LEN * 3.0 {
        vec![(start, crate::pyfmt::py_min(span, 6.0))]
    } else {
        (0..SAMPLES)
            .map(|k| {
                let pos = 0.08 + 0.84 * f64::from(k) / f64::from(SAMPLES - 1);
                (start + span * pos, SEG_LEN)
            })
            .collect()
    };

    measure_points(info, &points)
}

/// Like [`analyze_complexity`] over the parts of an edited video that are kept.
pub fn analyze_segments(info: &MediaInfo, segs: &[Span]) -> Option<f64> {
    match segs {
        [] => None,
        [one] => analyze_complexity(info, Trim::new(Some(one.start), Some(one.end))),
        _ => measure_points(info, &segment_points(segs)),
    }
}

/// Sample positions and lengths spread over the kept parts: the first 6 s of a short
/// result (from at most 6 parts), five 1 s samples of a longer one, as for whole files.
fn segment_points(segs: &[Span]) -> Vec<(f64, f64)> {
    let total: f64 = segs.iter().map(Span::len).sum();
    if total < 15.0 {
        let mut left = 6.0;
        let mut points = Vec::new();
        for seg in segs.iter().take(6) {
            let len = seg.len().min(left);
            if len > 0.0 {
                points.push((seg.start, len));
            }
            left -= len;
        }
        return points;
    }
    (0..5)
        .filter_map(|k| {
            let mut pos = total * (0.08 + 0.84 * f64::from(k) / 4.0);
            let seg = segs.iter().find(|s| {
                let inside = pos < s.len();
                if !inside {
                    pos -= s.len();
                }
                inside
            })?;
            // A sample must not run into a removed part.
            let len = seg.len().min(1.0);
            Some((seg.start + pos.min(seg.len() - len), len))
        })
        .collect()
}

/// Bits/pixel/frame over samples at `points` (start, length).
fn measure_points(info: &MediaInfo, points: &[(f64, f64)]) -> Option<f64> {
    let nvenc = hevc_nvenc_for_samples();
    let mut probe = ProbeEncoder::new(nvenc);
    let mut results = run_samples(info, points, &probe);
    // NVENC refuses new sessions while other apps (or our own parallel encodes) hold them
    // all ("OpenEncodeSessionEx failed"). Python averaged whichever samples got a session,
    // so the value depended on GPU load and was None when none did; measure the whole set
    // on the CPU instead.
    if nvenc && results.iter().any(|r| matches!(r, Some(s) if !s.exited_ok)) {
        probe = ProbeEncoder::new(false);
        results = run_samples(info, points, &probe);
    }
    // Python lets any failing sample abort the whole probe.
    let mut frames: u64 = 0;
    let mut bits = 0.0;
    let mut any = false;
    for r in results {
        let s = r?;
        if s.frames > 0 {
            frames += s.frames;
            bits += s.bits;
            any = true;
        }
    }
    let pixels = f64::from(info.width) * f64::from(info.height);
    if !any || pixels == 0.0 {
        return None;
    }
    Some(bits / frames as f64 / pixels * probe.scale)
}

/// The constant-QP encoder used for complexity samples.
struct ProbeEncoder {
    args: Vec<String>,
    /// libx264 ultrafast produces more bits than hevc_nvenc at the same QP; this scales it
    /// to match.
    scale: f64,
}

impl ProbeEncoder {
    fn new(nvenc: bool) -> Self {
        let qp = PROBE_QP.to_string();
        let (args, scale): (Vec<&str>, f64) = if nvenc {
            (
                vec![
                    "-c:v",
                    "hevc_nvenc",
                    "-preset",
                    "p4",
                    "-rc",
                    "constqp",
                    "-qp",
                    &qp,
                ],
                1.0,
            )
        } else {
            (
                vec![
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-qp",
                    &qp,
                    "-threads",
                    "4",
                ],
                0.6,
            )
        };
        Self {
            args: args.into_iter().map(String::from).collect(),
            scale,
        }
    }
}

/// Runs the sample encodes in parallel.
fn run_samples(
    info: &MediaInfo,
    points: &[(f64, f64)],
    probe: &ProbeEncoder,
) -> Vec<Option<SampleStats>> {
    thread::scope(|scope| {
        let handles: Vec<_> = points
            .iter()
            .map(|&(ss, dur)| scope.spawn(move || sample(info, ss, dur, &probe.args)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    })
}

/// What one sample encode measured.
struct SampleStats {
    /// 0 means "ran but produced no frames" (ignored).
    frames: u64,
    bits: f64,
    exited_ok: bool,
}

/// One sample encode. `None` means a failure that makes the whole probe return `None`.
fn sample(info: &MediaInfo, ss: f64, dur: f64, venc: &[String]) -> Option<SampleStats> {
    let mut cmd = tools::command(tools::ffmpeg_path(), true);
    cmd.args(["-hide_banner", "-nostdin", "-threads", "4", "-ss"])
        .arg(fmt_fixed(ss, 3))
        .arg("-t")
        .arg(fmt_fixed(dur, 3))
        .arg("-i")
        .arg(&info.path)
        .args(["-map", "0:v:0", "-an", "-vf", "format=yuv420p"])
        .args(venc)
        .args(["-f", "null", "-"]);
    let out = tools::run_with_timeout(&cmd, Duration::from_secs(120), "ffmpeg").ok()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (frames, bits) = parse_sample_stats(&stderr)?;
    Some(SampleStats {
        frames,
        bits,
        exited_ok: out.status.success(),
    })
}

/// Frames (last `frame=` value) and video bits (from the `video:123KiB` summary) in
/// ffmpeg's stderr. `Some((0, 0.0))` if either is missing, `None` if the size is malformed.
fn parse_sample_stats(stderr: &str) -> Option<(u64, f64)> {
    let Some(frames) = last_frame_count(stderr) else {
        return Some((0, 0.0));
    };
    let Some((number, unit)) = video_size(stderr) else {
        return Some((0, 0.0));
    };
    let kb = py_float(number)? * if unit == 'M' { 1024.0 } else { 1.0 };
    let frames: u64 = frames.parse().ok()?;
    Some((frames, kb * 1024.0 * 8.0))
}

/// `re.findall(r"frame=\s*(\d+)", text)[-1]`
fn last_frame_count(text: &str) -> Option<&str> {
    text.match_indices("frame=")
        .filter_map(|(i, m)| {
            let rest = text[i + m.len()..].trim_start_matches(char::is_whitespace);
            let n = rest.bytes().take_while(u8::is_ascii_digit).count();
            (n > 0).then(|| &rest[..n])
        })
        .last()
}

/// `re.search(r"video:\s*([\d.]+)\s*(K|k|M)i?B", text)` -> (number, unit letter)
fn video_size(text: &str) -> Option<(&str, char)> {
    text.match_indices("video:").find_map(|(i, m)| {
        let rest = text[i + m.len()..].trim_start_matches(char::is_whitespace);
        let n = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        if n == 0 {
            return None;
        }
        let (number, after) = rest.split_at(n);
        let after = after.trim_start_matches(char::is_whitespace);
        let unit = after
            .chars()
            .next()
            .filter(|c| matches!(c, 'K' | 'k' | 'M'))?;
        let after = &after[1..];
        let after = after.strip_prefix('i').unwrap_or(after);
        after.starts_with('B').then_some((number, unit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn no_disk() -> std::io::Result<u64> {
        Err(std::io::Error::other("no disk"))
    }

    #[test]
    fn parses_ffprobe_json() {
        let data = json!({
            "streams": [
                {"codec_type": "video", "codec_name": "mjpeg", "disposition": {"attached_pic": 1},
                 "width": 300, "height": 300},
                {"codec_type": "video", "codec_name": "hevc", "width": 1920, "height": 1080,
                 "avg_frame_rate": "0/0", "r_frame_rate": "60000/1001", "pix_fmt": "yuv420p10le",
                 "color_transfer": "smpte2084", "color_primaries": "bt2020",
                 "side_data_list": [{"rotation": -90}], "tags": {"BPS-eng": "8000000"}},
                {"codec_type": "audio", "codec_name": "aac", "channels": 6, "bit_rate": "384000"},
                {"codec_type": "audio", "codec_name": "opus", "channels": 0, "bit_rate": "N/A"},
            ],
            "format": {"duration": "N/A", "size": "123456"}
        });
        let mut data = data;
        data["streams"][1]["duration"] = json!("12.5");
        let info = parse_probe("x.mkv", &data, no_disk).unwrap();
        assert_eq!((info.width, info.height), (1080, 1920));
        assert_eq!(info.rotation, -90);
        assert_eq!(info.fps_frac, "60000/1001");
        assert_eq!(info.fps, 60000.0 / 1001.0);
        assert_eq!(info.duration, 12.5);
        assert_eq!(info.bit_depth, 10);
        assert!(info.hdr);
        assert_eq!(info.vcodec, "hevc");
        assert_eq!(info.size, 123_456);
        assert_eq!(info.vbitrate, Some(8_000_000));
        assert_eq!(info.audio.len(), 2);
        assert_eq!(info.audio[0].channels, 6);
        assert_eq!(info.audio[0].bitrate, Some(384_000));
        assert_eq!(info.audio[1].channels, 2);
        assert_eq!(info.audio[1].bitrate, None);
        assert_eq!(info.audio[1].index, 1);
    }

    #[test]
    fn probe_errors_and_fallbacks() {
        let no_video = json!({"streams": [{"codec_type": "audio"}], "format": {"duration": "3"}});
        assert_eq!(
            parse_probe("a", &no_video, no_disk)
                .unwrap_err()
                .to_string(),
            "No video stream found"
        );
        let no_dur = json!({"streams": [{"codec_type": "video"}], "format": {}});
        assert_eq!(
            parse_probe("a", &no_dur, no_disk).unwrap_err().to_string(),
            "Could not determine duration"
        );
        let fast = json!({"streams": [{"codec_type": "video", "avg_frame_rate": "1000/1",
                                       "r_frame_rate": "90000/1", "tags": {"rotate": "90"}}],
                          "format": {"duration": "2.0"}});
        let info = parse_probe("a", &fast, || Ok(77)).unwrap();
        assert_eq!(info.fps_frac, "90000/1");
        assert_eq!(info.rotation, 90);
        assert!(!info.gpu_rotatable, "the old rotate tag is left to ffmpeg");
        assert_eq!(info.size, 77);
        assert_eq!(info.vcodec, "?");
        let none = json!({"streams": [{"codec_type": "video"}], "format": {"duration": 2}});
        assert_eq!(parse_probe("a", &none, || Ok(1)).unwrap().fps_frac, "30/1");
    }

    /// Only a display matrix that plainly turns the picture by a quarter or half turn can be
    /// applied on the GPU; mirrored, odd-angle, unreadable and tag-only rotations can't.
    /// The matrices are what ffprobe printed for an S24 Ultra clip and for copies made with
    /// ffmpeg's -display_rotation / -display_hflip.
    #[test]
    fn display_matrix_turns() {
        let matrix = |a: i64, b: i64, c: i64, d: i64| {
            format!(
                "\n00000000: {a:>12} {b:>11} {:>11}\n00000001: {c:>12} {d:>11} {:>11}\n\
                 00000002: {:>12} {:>11}  1073741824\n",
                0, 0, 0, 0
            )
        };
        let probe_with = |rotation: Value, displaymatrix: Option<String>| {
            let mut sd = json!({"side_data_type": "Display Matrix", "rotation": rotation});
            if let Some(m) = displaymatrix {
                sd["displaymatrix"] = json!(m);
            }
            let data = json!({"streams": [{"codec_type": "video", "codec_name": "hevc",
                                           "width": 3840, "height": 2160,
                                           "side_data_list": [sd]}],
                              "format": {"duration": "79.6", "size": "1"}});
            parse_probe("a.mp4", &data, no_disk).unwrap()
        };
        const ONE: i64 = 65536;
        let phone = probe_with(json!(-90), Some(matrix(0, ONE, -ONE, 0)));
        assert_eq!(
            (
                phone.rotation,
                phone.gpu_rotatable,
                phone.width,
                phone.height
            ),
            (-90, true, 2160, 3840)
        );
        assert!(probe_with(json!(90), Some(matrix(0, -ONE, ONE, 0))).gpu_rotatable);
        let upside_down = probe_with(json!(-180), Some(matrix(-ONE, 0, 0, -ONE)));
        assert!(upside_down.gpu_rotatable);
        assert_eq!((upside_down.width, upside_down.height), (3840, 2160));
        // Turned and mirrored: ffprobe still says 90.
        assert!(!probe_with(json!(90), Some(matrix(0, -ONE, -ONE, 0))).gpu_rotatable);
        // Scaled, an odd angle, no rotation, no matrix text.
        assert!(!probe_with(json!(-90), Some(matrix(0, 2 * ONE, -2 * ONE, 0))).gpu_rotatable);
        assert!(!probe_with(json!(-45.5), Some(matrix(0, ONE, -ONE, 0))).gpu_rotatable);
        assert!(!probe_with(json!(0), Some(matrix(ONE, 0, 0, ONE))).gpu_rotatable);
        assert!(!probe_with(json!(-90), None).gpu_rotatable);
        assert!(!probe_with(json!(-90), Some("garbage".into())).gpu_rotatable);
        // The flag stays out of the JSON when false, as the Python version wrote it.
        let json = serde_json::to_string(&phone).unwrap();
        assert!(json.contains("\"gpu_rotatable\":true"));
        let plain = probe_with(json!(0), None);
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("gpu_rotatable")
        );
    }

    /// A timecode/data track that outlasts the video and audio doesn't count; small
    /// differences and tracks without a duration leave the container's value alone.
    #[test]
    fn duration_ignores_longer_data_tracks() {
        let data = |audio_dur: Value| {
            json!({"streams": [
                {"codec_type": "video", "duration": "8.088050"},
                {"codec_type": "audio", "duration": audio_dur},
                {"codec_type": "data", "duration": "9.059050"}],
              "format": {"duration": "9.059050", "size": "1"}})
        };
        let d = |v: Value| parse_probe("a", &v, no_disk).unwrap().duration;
        assert_eq!(d(data(json!("8.016"))), 8.08805);
        assert_eq!(d(data(json!("8.7"))), 9.05905, "within half a second");
        assert_eq!(
            d(data(Value::Null)),
            9.05905,
            "an audio track without a duration"
        );
    }

    /// Packet times as ffprobe lists them: evenly spaced ones are a constant rate, also
    /// with Matroska's millisecond rounding, some jitter and a few dropped frames; frames
    /// that come and go are not, and the file then counts as its nominal rate.
    #[test]
    fn variable_frame_rate_is_spotted_from_packet_times() {
        let probe_of = |avg: &str, times: &[f64]| {
            let mut packets: Vec<Value> = times
                .iter()
                .map(|t| json!({"stream_index": 1, "pts_time": format!("{t:.6}")}))
                .collect();
            // Audio packets and unusable entries are ignored.
            packets.push(json!({"stream_index": 0, "pts_time": "0.500000"}));
            packets.push(json!({"stream_index": 1, "pts_time": "N/A"}));
            let data = json!({
                "packets": packets,
                "streams": [
                    {"index": 0, "codec_type": "audio", "codec_name": "aac", "channels": 2},
                    {"index": 1, "codec_type": "video", "codec_name": "hevc", "width": 1280,
                     "height": 720, "avg_frame_rate": avg, "r_frame_rate": "60/1"},
                ],
                "format": {"duration": "6.0", "size": "1000"}
            });
            parse_probe("v.mp4", &data, no_disk).unwrap()
        };
        let steady: Vec<f64> = (0..300).map(|n| f64::from(n) / 60.0).collect();
        let info = probe_of("60/1", &steady);
        assert!(!info.variable_fps);
        assert_eq!(info.fps_frac, "60/1");
        assert!(
            !serde_json::to_string(&info)
                .unwrap()
                .contains("variable_fps")
        );

        let rounded: Vec<f64> = steady
            .iter()
            .map(|t| (t * 1000.0).round() / 1000.0)
            .collect();
        assert!(!probe_of("60/1", &rounded).variable_fps);
        // Decode order (B-frames) doesn't matter, nor does one frame in twenty missing.
        let mut dropped: Vec<f64> = steady.iter().copied().rev().collect();
        dropped.retain(|t| ((t * 60.0).round() as u32) % 20 != 7);
        assert!(!probe_of("57/1", &dropped).variable_fps);

        // Every other frame, and now and then two in a row: 31 fps in a 60 fps stream.
        let uneven: Vec<f64> = (0..300)
            .filter(|n| n % 2 == 0 || n % 14 == 1)
            .map(|n| f64::from(n) / 60.0)
            .collect();
        let info = probe_of("220/7", &uneven);
        assert!(info.variable_fps);
        assert_eq!((info.fps, info.fps_frac.as_str()), (60.0, "60/1"));
        let again: MediaInfo =
            serde_json::from_str(&serde_json::to_string(&info).unwrap()).unwrap();
        assert!(again.variable_fps);
        // Too few packets to tell, or none listed: assumed steady.
        assert!(!probe_of("220/7", &uneven[..10]).variable_fps);
        assert!(!probe_of("220/7", &[]).variable_fps);
    }

    #[test]
    fn bit_depth_detection() {
        for (p, ten) in [
            ("yuv420p10le", true),
            ("yuv420p12", true),
            ("p010le", true),
            ("yuv420p", false),
            ("gbrp10be", true),
            ("yuv420p10lex", false),
            ("", false),
        ] {
            assert_eq!(is_high_bit_depth(p), ten, "{p}");
        }
    }

    #[test]
    fn sample_stats() {
        let err = "frame=   12 fps=0.0 q=30.0 size=N/A\nframe=   30 fps=0.0 q=30.0 Lsize=N/A\n\
                   video:93KiB audio:0KiB subtitle:0KiB other streams:0KiB";
        assert_eq!(parse_sample_stats(err), Some((30, 93.0 * 1024.0 * 8.0)));
        assert_eq!(
            parse_sample_stats("frame=5 video:1.5MiB"),
            Some((5, 1.5 * 1024.0 * 1024.0 * 8.0))
        );
        assert_eq!(
            parse_sample_stats("frame=5 video: 2 kB"),
            Some((5, 2.0 * 8192.0))
        );
        assert_eq!(parse_sample_stats("nothing"), Some((0, 0.0)));
        assert_eq!(parse_sample_stats("frame=5 video:1.2.3KiB"), None);
    }
}
