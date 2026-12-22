//! Planning: picks output resolution, framerate and bitrates for a source and settings.
//!
//! How it picks resolution / framerate:
//! 1. A quick *complexity probe* ([`crate::analyze_complexity`]) encodes a few 1 s samples
//!    of the source at a fixed quantizer (constant QP) on the GPU. The bits that costs tell
//!    us how "hard" the content is (static screen recording vs. fast gameplay with foliage).
//! 2. From that we model how many kbps the content needs to look good at any
//!    resolution / framerate: `needed = B_src * (pixels ratio)^0.75 * (fps ratio)^0.7`
//! 3. Given the bitrate budget from the target size, we search every allowed fps and the best
//!    resolution for it, minimising a weighted loss:
//!    `w_res * (resolution drop)^2 + w_fps * (fps drop)^2 + w_q * (quality shortfall)^2`.
//!    The "priority" slider moves weight between w_res and w_fps, so you can keep 60 fps and
//!    drop resolution, keep 1440p and drop fps, or split the difference.
//! 4. Encode with a hardware encoder (NVENC etc.), check the result size and re-encode with a
//!    corrected bitrate if it overshot (cheap, because it's fast).

use serde::{Deserialize, Serialize};

use crate::edit::{Edit, edited_duration, segments};
use crate::fmt::{fmt_fps, fmt_kbps};
use crate::probe::MediaInfo;
use crate::pyfmt::{fmt_fixed, fmt_g, py_float, py_isspace, py_max, py_min, py_round};
use crate::rational::Rational;
use crate::settings::{AudioCodec, AudioMode, FpsMode, IfSmaller, ResMode, Settings, TargetMode};

/// Output heights offered when "snap to standard" is on (short side).
pub const STANDARD_HEIGHTS: [u32; 20] = [
    2160, 1800, 1440, 1296, 1200, 1080, 1008, 900, 864, 810, 720, 648, 576, 540, 480, 432, 360,
    288, 240, 144,
];

/// Reference quantizer for the complexity probe / bitrate model.
pub const PROBE_QP: i64 = 30;
/// Bits/pixel/frame at PROBE_QP with hevc_nvenc when not probed.
pub const DEFAULT_BPP: f64 = 0.03;
/// Bits needed ~ pixels^RES_EXP.
pub const RES_EXP: f64 = 0.75;
/// Bits needed ~ fps^FPS_EXP.
pub const FPS_EXP: f64 = 0.70;
/// +6 QP ~= half the bits.
pub const QP_PER_OCTAVE: f64 = 6.0;

/// Optional trim range in seconds. Serializes as Python's `(start, end)` tuple:
/// a two-element array with `null` for "not set". A zero end means "not set", as in Python.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(
    from = "(Option<f64>, Option<f64>)",
    into = "(Option<f64>, Option<f64>)"
)]
pub struct Trim {
    pub start: Option<f64>,
    pub end: Option<f64>,
}

impl Trim {
    /// No trimming.
    pub const NONE: Trim = Trim {
        start: None,
        end: None,
    };

    pub fn new(start: Option<f64>, end: Option<f64>) -> Self {
        Self { start, end }
    }
}

impl From<(Option<f64>, Option<f64>)> for Trim {
    fn from((start, end): (Option<f64>, Option<f64>)) -> Self {
        Self { start, end }
    }
}

impl From<Trim> for (Option<f64>, Option<f64>) {
    fn from(t: Trim) -> Self {
        (t.start, t.end)
    }
}

/// Python truthiness of an optional float (`None` and `0.0` are false).
fn truthy(x: Option<f64>) -> Option<f64> {
    x.filter(|v| *v != 0.0)
}

/// Effective `(start, end)` seconds of a trim, clamped to the source.
pub fn trim_bounds(info: &MediaInfo, trim: Trim) -> (f64, f64) {
    let start = py_max(0.0, truthy(trim.start).unwrap_or(0.0));
    let end = match truthy(trim.end) {
        Some(e) => py_min(info.duration, e),
        None => info.duration,
    };
    (start, py_max(start, end))
}

/// What to do with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    #[default]
    Encode,
    /// Already under the target: copy the source unchanged.
    Copy,
    /// Already under the target: leave it alone.
    Skip,
    /// "Cut only" from the cut editor: copy the kept parts without re-encoding.
    Cut,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Encode => "encode",
            Action::Copy => "copy",
            Action::Skip => "skip",
            Action::Cut => "cut",
        }
    }
}

/// The output plan for one file. Field names and JSON shape match the Python `Plan`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    pub action: Action,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Value for the `fps=` filter, `None` = keep the source rate.
    pub fps_filter: Option<String>,
    /// `None` in quality mode.
    pub video_kbps: Option<f64>,
    /// Per stream.
    pub audio_kbps: i64,
    pub audio_streams: u32,
    pub target_bytes: Option<i64>,
    /// Seconds of output (after trimming).
    pub duration: f64,
    /// Excellent / Good / OK / Low / Very low, or "CQ" in quality mode.
    pub quality: String,
    pub est_qp: Option<f64>,
    pub complexity: Option<f64>,
    pub notes: Vec<String>,
    /// Encoded without a visible loss instead of for a size ([`Edit::is_keep_quality`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub keep_quality: bool,
}

impl Plan {
    pub fn short_side(&self) -> u32 {
        self.width.min(self.height)
    }

    /// Expected output size in bytes, when there is a target or a bitrate.
    pub fn est_bytes(&self) -> Option<i64> {
        if let Some(t) = self.target_bytes.filter(|t| *t != 0) {
            return Some(t);
        }
        let vk = self.video_kbps?;
        let total = vk
            + self
                .audio_kbps
                .saturating_mul(i64::from(self.audio_streams)) as f64;
        Some((total * 1000.0 / 8.0 * self.duration).trunc() as i64)
    }

    /// One-line summary like `720p30 · 1.8 Mbps`.
    pub fn summary(&self) -> String {
        match self.action {
            Action::Skip => "skip - already small enough".into(),
            Action::Copy => "copy - already small enough".into(),
            Action::Cut => "cut only · no re-encode".into(),
            Action::Encode if self.keep_quality => format!(
                "keeps quality · {}p{} · no size target",
                self.short_side(),
                fmt_fps(self.fps)
            ),
            Action::Encode => {
                let mut s = format!("{}p{}", self.short_side(), fmt_fps(self.fps));
                if let Some(vk) = self.video_kbps {
                    s.push_str(" · ");
                    s.push_str(&fmt_kbps(vk));
                }
                s
            }
        }
    }
}

/// Parses an fps ladder like `"60, 50, 30"` (commas, semicolons or whitespace), keeping
/// numbers between 1 and 1000.
pub fn parse_ladder(text: &str) -> Vec<f64> {
    text.split(|c: char| c == ',' || c == ';' || py_isspace(c))
        .filter_map(py_float)
        .filter(|v| (1.0..=1000.0).contains(v))
        .collect()
}

/// Rough quality name for an estimated quantizer.
pub fn quality_label(qp: f64) -> &'static str {
    if qp <= 25.0 {
        "Excellent"
    } else if qp <= 29.5 {
        "Good"
    } else if qp <= 33.5 {
        "OK"
    } else if qp <= 38.0 {
        "Low"
    } else {
        "Very low"
    }
}

#[derive(Debug, Clone, PartialEq)]
struct FpsCandidate {
    fps: f64,
    filter: Option<String>,
    /// The source rate divides evenly into it (no judder).
    clean: bool,
}

fn source_rate(info: &MediaInfo) -> Rational {
    // probe() always writes a valid "num/den"; hand-made infos might not.
    Rational::parse(&info.fps_frac)
        .or_else(|| Rational::approx(info.fps))
        .unwrap_or(Rational::from_int(30))
}

fn fps_candidates(info: &MediaInfo, s: &Settings) -> Vec<FpsCandidate> {
    let src = source_rate(info);
    let src_f = src.to_f64();

    let resolve = |target: f64| -> FpsCandidate {
        if target >= src_f * 0.97 {
            return FpsCandidate {
                fps: src_f,
                filter: None,
                clean: true,
            };
        }
        let k = src_f / target;
        let rk = py_round(k);
        if (k - rk).abs() < 0.03 * k
            && (2.0..9.0e18).contains(&rk)
            && let Some(exact) = src.div_int(rk as i64)
        {
            return FpsCandidate {
                fps: exact.to_f64(),
                filter: Some(exact.to_string()),
                clean: true,
            };
        }
        FpsCandidate {
            fps: target,
            filter: Some(fmt_g(target)),
            clean: false,
        }
    };

    match s.fps_mode {
        FpsMode::Source => {
            return vec![FpsCandidate {
                fps: src_f,
                filter: None,
                clean: true,
            }];
        }
        FpsMode::Fixed => return vec![resolve(py_min(s.fixed_fps, src_f))],
        FpsMode::Auto => {}
    }

    let hi = py_min(src_f, s.max_fps);
    let lo = py_min(s.min_fps, hi);
    // Python collects these in a set (hash order) and keeps one per 3-decimal fps; here the
    // source candidate comes first, then the ladder in order, and the first one wins.
    let mut cands = vec![if src_f <= s.max_fps * 1.03 {
        resolve(src_f)
    } else {
        resolve(hi)
    }];
    for v in parse_ladder(&s.fps_ladder) {
        if lo * 0.97 <= v && v <= hi * 1.03 {
            cands.push(resolve(v));
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<FpsCandidate> = cands
        .into_iter()
        .filter(|c| seen.insert(fmt_fixed(c.fps, 3)))
        .collect();
    out.sort_by(|a, b| {
        b.fps
            .partial_cmp(&a.fps)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

fn to_u32(x: i64) -> u32 {
    u32::try_from(x.max(0)).unwrap_or(u32::MAX)
}

/// Output dimensions for a wanted short side: multiples of 8 on the short side, even on
/// the long side, source size if (nearly) unchanged.
fn round_dims(info: &MediaInfo, short: f64, snap: bool) -> (u32, u32) {
    let src_short = f64::from(info.short_side());
    if short >= src_short - 1.0 {
        return (info.width, info.height);
    }
    let mut short = short;
    if snap
        && let Some(&h) = STANDARD_HEIGHTS
            .iter()
            .find(|&&h| f64::from(h) <= short * 1.03)
    {
        short = f64::from(h);
    }
    let short = (py_round(short / 8.0) as i64).saturating_mul(8).max(64);
    let r = short as f64 / src_short;
    let w = (py_round(f64::from(info.width) * r / 2.0) as i64)
        .saturating_mul(2)
        .max(2);
    let h = (py_round(f64::from(info.height) * r / 2.0) as i64)
        .saturating_mul(2)
        .max(2);
    if info.width <= info.height {
        (to_u32(short), to_u32(h))
    } else {
        (to_u32(w), to_u32(short))
    }
}

/// Plans the output for `info` under settings `s`. `complexity` is the bits/pixel/frame
/// from [`crate::analyze_complexity`] (`None` = use a default), `trim` the cut range.
pub fn make_plan(info: &MediaInfo, s: &Settings, complexity: Option<f64>, trim: Trim) -> Plan {
    let (start, end) = trim_bounds(info, trim);
    let dur = py_max(0.1, end - start);
    let trimmed = start > 0.01 || end < info.duration - 0.01;
    plan_for(info, s, complexity, dur, trimmed, false)
}

/// Like [`make_plan`] for a job with an [`Edit`]: the output is as long as the parts that
/// are kept, and an edited file is always processed, never copied or skipped for being
/// small enough. "Cut only" gives an [`Action::Cut`] plan that doesn't depend on the
/// target. When everything is cut away the plan has a duration of 0 and [`crate::encode_edit`]
/// refuses it.
pub fn make_edit_plan(
    info: &MediaInfo,
    s: &Settings,
    complexity: Option<f64>,
    trim: Trim,
    edit: &Edit,
) -> Plan {
    if edit.is_empty() {
        return make_plan(info, s, complexity, trim);
    }
    let segs = segments(info, trim, edit);
    // An empty sum of floats is -0.
    let dur = edited_duration(&segs) + 0.0;
    if segs.is_empty() || edit.is_lossless() {
        let audio: u64 = info.audio.iter().filter_map(|a| a.bitrate).sum();
        let total = info.size as f64 * 8.0 / 1000.0 / py_max(0.1, info.duration);
        let streams = u32::try_from(info.audio.len()).unwrap_or(u32::MAX);
        let audio_kbps = audio / 1000 / u64::from(streams.max(1));
        let mut plan = Plan {
            action: if edit.is_lossless() {
                Action::Cut
            } else {
                Action::Encode
            },
            width: info.width,
            height: info.height,
            fps: info.fps,
            // The source's rates, for the size estimate.
            video_kbps: Some(py_max(0.0, total - audio as f64 / 1000.0)),
            audio_kbps: i64::try_from(audio_kbps).unwrap_or(0),
            audio_streams: streams,
            duration: dur,
            complexity,
            ..Default::default()
        };
        if segs.is_empty() {
            plan.notes.push("everything is cut away".into());
        }
        return plan;
    }
    let s = crate::editcmd::effective_settings(info, s, segs.len(), edit);
    let trimmed = dur < info.duration - 0.01;
    let mut plan = plan_for(info, &s, complexity, py_max(0.1, dur), trimmed, true);
    if edit.is_keep_quality() {
        plan.keep_quality = true;
        // Not the "CQ" of quality mode: the summary says it all.
        plan.quality.clear();
    }
    plan
}

/// The planning itself: `dur` seconds of output, `trimmed` when that isn't the whole
/// source, `always_encode` to never copy or skip.
fn plan_for(
    info: &MediaInfo,
    s: &Settings,
    complexity: Option<f64>,
    dur: f64,
    trimmed: bool,
    always_encode: bool,
) -> Plan {
    let enc = s.encoder_spec();
    let mut plan = Plan {
        action: Action::Encode,
        duration: dur,
        complexity,
        ..Default::default()
    };

    // ---- audio
    let mut n_audio: u32 = 0;
    if !info.audio.is_empty() && s.audio_mode != AudioMode::None {
        n_audio = if s.audio_mode == AudioMode::All {
            u32::try_from(info.audio.len()).unwrap_or(u32::MAX)
        } else {
            1
        };
    }
    let mut a_kbps = s.audio_bitrate;
    if s.audio_codec == AudioCodec::Copy {
        let srcs = if s.audio_mode == AudioMode::All {
            &info.audio[..]
        } else {
            &info.audio[..info.audio.len().min(1)]
        };
        a_kbps = srcs
            .iter()
            .map(|a| a.bitrate.filter(|b| *b != 0).unwrap_or(192_000) / 1000)
            .max()
            .map_or(0, |k| i64::try_from(k).unwrap_or(i64::MAX));
        if s.audio_mode == AudioMode::Mix {
            // mixing can't be stream-copied
            a_kbps = s.audio_bitrate;
        }
    }

    // ---- budget
    let tbytes = s.target_bytes(Some(info), if trimmed { Some(dur) } else { None });
    plan.target_bytes = tbytes;
    let mut budget: Option<f64> = None; // total kbps
    if let Some(tb) = tbytes.filter(|t| *t != 0) {
        if !always_encode
            && !trimmed
            && i128::from(info.size) <= i128::from(tb)
            && s.if_smaller != IfSmaller::Encode
        {
            plan.action = if s.if_smaller == IfSmaller::Skip {
                Action::Skip
            } else {
                Action::Copy
            };
            plan.width = info.width;
            plan.height = info.height;
            plan.fps = info.fps;
            return plan;
        }
        let bits = (i128::from(tb) * 8) as f64;
        // the 2 kbps is container overhead, roughly
        budget = Some(bits / dur / 1000.0 * (1.0 - s.safety_margin / 100.0) - 2.0);
    } else if s.target_mode == TargetMode::Bitrate {
        budget = Some(s.target_bitrate as f64);
    }

    if let Some(budget) = budget.filter(|_| n_audio > 0) {
        let n = i64::from(n_audio);
        if s.audio_auto
            && s.audio_codec != AudioCodec::Copy
            && a_kbps.saturating_mul(n) as f64 > budget * 0.12
        {
            const STEPS: [i64; 12] = [24, 32, 48, 64, 80, 96, 112, 128, 160, 192, 256, 320];
            let floor = if s.audio_codec == AudioCodec::Opus {
                24
            } else {
                48
            };
            let want = budget * 0.12 / n as f64;
            a_kbps = STEPS
                .iter()
                .copied()
                .filter(|&x| x as f64 <= want)
                .max()
                .unwrap_or(floor);
            a_kbps = floor.max(a_kbps.min(s.audio_bitrate));
            plan.notes.push(format!(
                "audio lowered to {a_kbps}k to leave room for video"
            ));
        }
    }
    plan.audio_kbps = a_kbps;
    plan.audio_streams = n_audio;

    let mut video: Option<f64> = None;
    if let Some(budget) = budget {
        let mut v = budget - a_kbps.saturating_mul(i64::from(n_audio)) as f64;
        if v < 60.0 {
            plan.notes
                .push("target is extremely small for this length - expect a mess".into());
            v = 60.0;
        }
        if let Some(vb) = info.vbitrate.filter(|b| *b != 0) {
            let cap = vb as f64 / 1000.0 * 1.05;
            if v > cap {
                v = cap;
            }
        }
        video = Some(v);
    }
    plan.video_kbps = video;

    // ---- resolution / fps search
    let src_short = i64::from(info.short_side());
    let fps_cands = fps_candidates(info, s);
    let (short_lo, short_hi) = match s.res_mode {
        ResMode::Source => (src_short, src_short),
        ResMode::Fixed => {
            let v = s.fixed_height.min(src_short);
            (v, v)
        }
        ResMode::Auto => {
            let hi = src_short.min(s.max_height);
            (s.min_height.min(hi), hi)
        }
    };

    let qp_target = 24.0 + s.quality_bias.saturating_mul(12) as f64 / 100.0;
    let bpp = complexity.filter(|c| *c != 0.0).unwrap_or(DEFAULT_BPP);
    // kbps at PROBE_QP, then at qp_target
    let mut need_src =
        bpp * f64::from(info.width) * f64::from(info.height) * info.fps * enc.efficiency / 1000.0;
    need_src *= 2f64.powf((PROBE_QP as f64 - qp_target) / QP_PER_OCTAVE);

    let Some(video) = video else {
        // constant-quality mode: no budget, just honour locks / caps
        if let Some(c) = fps_cands.first() {
            let (w, h) = round_dims(info, short_hi as f64, s.snap_standard);
            plan.width = w;
            plan.height = h;
            plan.fps = c.fps;
            plan.fps_filter = c.filter.clone();
        }
        plan.quality = "CQ".into();
        return plan;
    };

    let p = s.priority as f64 / 100.0;
    let w_res = (4.0 * (p - 0.5)).exp();
    let w_fps = (-4.0 * (p - 0.5)).exp();
    let w_q = 2.5;
    let k_res = 2.0 * RES_EXP; // octaves of bits per octave of short side

    let s0 = (need_src / video).log2(); // quality shortfall at source res/fps, in bit-octaves
    let a_lo = (src_short as f64 / short_hi as f64).log2();
    let a_hi = (src_short as f64 / short_lo as f64).log2();
    let mut best: Option<(f64, u32, u32, f64, Option<String>, f64)> = None;
    for c in &fps_cands {
        let f = c.fps;
        let b = if f < info.fps {
            (info.fps / f).log2()
        } else {
            0.0
        }; // octaves of frames saved
        // perceived loss: halving above 60 fps (120->60) is far less visible than 60->30
        let (hi_src, lo_src) = (py_max(info.fps, 60.0), py_min(info.fps, 60.0));
        let b_seen = (lo_src / py_min(f, lo_src)).log2() + 0.25 * (hi_src / py_max(f, 60.0)).log2();
        let rem = s0 - FPS_EXP * b;
        let mut a = if rem > 0.0 {
            k_res * w_q * rem / (w_res + k_res * k_res * w_q)
        } else {
            0.0
        };
        a = py_min(py_max(a, a_lo), a_hi);
        let short = src_short as f64 / 2f64.powf(a);
        let (wd, ht) = round_dims(info, short, s.snap_standard);
        let a = (src_short as f64 / f64::from(wd.min(ht))).log2();
        let short_fall = s0 - FPS_EXP * b - k_res * a;
        let q = py_max(0.0, short_fall);
        let mut loss = w_res * a * a + w_fps * b_seen * b_seen + w_q * (q * q);
        if s.prefer_clean_fps && !c.clean {
            loss += 0.35;
        }
        if best.as_ref().is_none_or(|b| loss < b.0) {
            best = Some((loss, wd, ht, f, c.filter.clone(), short_fall));
        }
    }

    if let Some((_, wd, ht, f, filt, short_fall)) = best {
        plan.width = wd;
        plan.height = ht;
        plan.fps = f;
        plan.fps_filter = filt;
        let est_qp = qp_target + QP_PER_OCTAVE * short_fall;
        plan.est_qp = Some(est_qp);
        plan.quality = quality_label(est_qp).into();
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::AudioStream;

    pub(crate) fn info(w: u32, h: u32, fps_frac: &str) -> MediaInfo {
        let fps = Rational::parse(fps_frac).map_or(30.0, Rational::to_f64);
        MediaInfo {
            path: "C:\\v\\clip.mp4".into(),
            size: 100_000_000,
            duration: 60.0,
            width: w,
            height: h,
            fps,
            fps_frac: fps_frac.into(),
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
    fn edited_plans() {
        let i = info(1920, 1080, "60/1");
        let cut = |a, b| Edit {
            cuts: vec![crate::edit::Span::new(a, b)],
            ..Default::default()
        };
        // Small enough to be copied, but not once something is cut out.
        let s = Settings {
            target_size: 500.0,
            ..Default::default()
        };
        assert_eq!(
            make_plan(&i, &s, None, Trim::NONE),
            make_edit_plan(&i, &s, None, Trim::NONE, &Edit::default())
        );
        assert_eq!(make_plan(&i, &s, None, Trim::NONE).action, Action::Copy);
        let p = make_edit_plan(&i, &s, None, Trim::NONE, &cut(10.0, 25.0));
        assert_eq!((p.action, p.duration), (Action::Encode, 45.0));

        let mut only = cut(10.0, 25.0);
        only.lossless = true;
        let p = make_edit_plan(&i, &s, None, Trim::NONE, &only);
        assert_eq!((p.action, p.duration), (Action::Cut, 45.0));
        assert_eq!(p.summary(), "cut only · no re-encode");
        assert_eq!(p.target_bytes, None);
        let est = p.est_bytes().unwrap() as f64;
        assert!((est / 75e6 - 1.0).abs() < 0.01, "{est}");
        let out = crate::output_path_for(&i, &p, &s, None);
        assert!(out.ends_with("clip_cut.mp4"), "{out}");

        let p = make_edit_plan(&i, &s, None, Trim::NONE, &cut(0.0, 99.0));
        assert_eq!(p.duration, 0.0);
        assert_eq!(p.notes, ["everything is cut away"]);
    }

    #[test]
    fn ladder_parsing() {
        assert_eq!(parse_ladder("60, 50 ;30"), vec![60.0, 50.0, 30.0]);
        assert_eq!(
            parse_ladder("abc, 60, -5, 0.5, 1, 1000, 1001, 1e2, nan, inf"),
            vec![60.0, 1.0, 1000.0, 100.0]
        );
        assert!(parse_ladder("").is_empty());
    }

    #[test]
    fn quality_labels() {
        assert_eq!(quality_label(25.0), "Excellent");
        assert_eq!(quality_label(25.0001), "Good");
        assert_eq!(quality_label(33.5), "OK");
        assert_eq!(quality_label(38.0), "Low");
        assert_eq!(quality_label(38.1), "Very low");
    }

    #[test]
    fn trim_bounds_python_truthiness() {
        let i = info(1920, 1080, "60/1");
        assert_eq!(trim_bounds(&i, Trim::NONE), (0.0, 60.0));
        assert_eq!(
            trim_bounds(&i, Trim::new(Some(-3.0), Some(0.0))),
            (0.0, 60.0)
        );
        assert_eq!(
            trim_bounds(&i, Trim::new(Some(10.0), Some(5.0))),
            (10.0, 10.0)
        );
        assert_eq!(trim_bounds(&i, Trim::new(None, Some(90.0))), (0.0, 60.0));
        let t: Trim = serde_json::from_str("[1.5, null]").unwrap();
        assert_eq!(t, Trim::new(Some(1.5), None));
        assert_eq!(serde_json::to_string(&t).unwrap(), "[1.5,null]");
    }

    #[test]
    fn fps_candidates_are_exact_and_sorted() {
        let i = info(1920, 1080, "60000/1001");
        let c = fps_candidates(&i, &Settings::default());
        let filters: Vec<Option<&str>> = c.iter().map(|c| c.filter.as_deref()).collect();
        assert_eq!(
            filters,
            vec![
                None,
                Some("50"),
                Some("48"),
                Some("30000/1001"),
                Some("25"),
                Some("24")
            ]
        );
        assert!(c.windows(2).all(|w| w[0].fps > w[1].fps));
        let fixed = Settings {
            fps_mode: FpsMode::Fixed,
            fixed_fps: 12.5,
            ..Default::default()
        };
        let c = fps_candidates(&info(1920, 1080, "25/1"), &fixed);
        assert_eq!(
            c,
            vec![FpsCandidate {
                fps: 12.5,
                filter: Some("25/2".into()),
                clean: true
            }]
        );
    }

    #[test]
    fn dims_rounding() {
        let i = info(1920, 1080, "60/1");
        assert_eq!(round_dims(&i, 1079.5, false), (1920, 1080));
        assert_eq!(round_dims(&i, 720.0, false), (1280, 720));
        assert_eq!(round_dims(&i, 700.0, true), (1280, 720));
        assert_eq!(round_dims(&i, 20.0, false), (114, 64));
        let portrait = info(1080, 1920, "60/1");
        assert_eq!(round_dims(&portrait, 720.0, false), (720, 1280));
    }

    #[test]
    fn copy_when_already_small() {
        let i = info(1920, 1080, "60/1");
        let s = Settings {
            target_size: 200.0,
            ..Default::default()
        };
        let p = make_plan(&i, &s, None, Trim::NONE);
        assert_eq!(p.action, Action::Copy);
        assert_eq!((p.width, p.height, p.audio_kbps), (1920, 1080, 0));
        assert_eq!(p.summary(), "copy - already small enough");
    }

    #[test]
    fn small_target_downscales() {
        let i = info(1920, 1080, "60/1");
        let p = make_plan(&i, &Settings::default(), Some(0.04), Trim::NONE);
        assert_eq!(p.action, Action::Encode);
        assert!(p.short_side() < 1080);
        assert!(p.video_kbps.is_some_and(|v| v > 1000.0));
        assert_eq!(p.target_bytes, Some(10_000_000));
        assert!(!p.quality.is_empty());
    }

    #[test]
    fn effects_at_full_quality_ignore_the_target() {
        use crate::edit::{BlurShape, Overlay, OverlayKind, PosKey, Span};
        let mut i = info(1920, 1080, "60/1");
        i.audio = ["aac", "vorbis"]
            .iter()
            .zip(0..)
            .map(|(codec, index)| AudioStream {
                index,
                codec: codec.to_string(),
                channels: 2,
                bitrate: Some(192_000),
            })
            .collect();
        let mut edit = Edit {
            lossless: true,
            overlays: vec![Overlay {
                id: 1,
                kind: OverlayKind::Blur {
                    shape: BlurShape::Rect,
                    strength: 0.5,
                    feather: 0.0,
                },
                span: Span::new(0.0, 60.0),
                w: 0.1,
                h: 0.1,
                keys: vec![PosKey {
                    t: 0.0,
                    x: 0.5,
                    y: 0.5,
                }],
                opacity: 1.0,
                fade_in: 0.0,
                fade_out: 0.0,
            }],
            ..Edit::default()
        };
        let mut s = Settings {
            turbo: true,
            max_height: 720,
            max_fps: 30.0,
            ..Settings::default()
        };
        let plan = make_edit_plan(&i, &s, None, Trim::NONE, &edit);
        assert_eq!(plan.summary(), "keeps quality · 1080p60 · no size target");
        assert_eq!((plan.target_bytes, plan.video_kbps), (None, None));
        assert_eq!((plan.audio_streams, plan.quality.as_str()), (2, ""));
        assert!(crate::output_path_for(&i, &plan, &s, None).ends_with("clip_edit.mp4"));
        let audio = |i: &MediaInfo, s: &Settings, parts| {
            let e = crate::editcmd::effective_settings(i, s, parts, &edit);
            (e.audio_codec, e.audio_bitrate, e.turbo)
        };
        // mp4 can't hold Vorbis, and parts can't be joined without encoding.
        assert_eq!(audio(&i, &s, 1), (AudioCodec::Aac, 256, false));
        s.container = crate::Container::Mkv;
        assert_eq!(audio(&i, &s, 1).0, AudioCodec::Copy);
        assert_eq!(audio(&i, &s, 2).0, AudioCodec::Aac);
        edit.lossless = false;
        let plan = make_edit_plan(&i, &s, None, Trim::NONE, &edit);
        assert!(plan.target_bytes.is_some() && !plan.keep_quality);
    }
}
