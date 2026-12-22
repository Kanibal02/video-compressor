//! ffmpeg command lines for an edited video: kept parts joined, blur, zoom and text.
//!
//! Every kept part runs through the same chain and the parts are joined at the end:
//! the normal scaling / tonemapping filters of [`crate::command`] (on the GPU where the
//! unedited path uses it), then blur, zoom and text on frames in system memory, then
//! `concat`. Scaling comes first because the effects cost time per pixel; only a zoom keeps
//! more resolution than the output has, as much as its largest magnification can show.
//!
//! Files the filters read (texts, fonts, very long graphs) go to the job's temp
//! folder, which is ffmpeg's working directory, and are named by plain relative names, so
//! nothing the user typed or any path ever needs escaping.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::command::{self, gpu_transpose, push, use_gpu_decode, video_filters};
use crate::edit::{
    BlurShape, Edit, MAX_ZOOM, Overlay, OverlayKind, Span, ZoomKey, blur_radius, edited_duration,
    feather_alpha,
};
use crate::encoders::{Codec, EncoderSpec, Family};
use crate::error::Result;
use crate::plan::Plan;
use crate::probe::MediaInfo;
use crate::pyfmt::fmt_fixed;
use crate::settings::{AudioCodec, AudioMode, Container, FpsMode, ResMode, Settings, TargetMode};
use crate::textpic::{self, TextJob, TextPic, pic_name};

/// The kept parts are read `LEAD` seconds early, so a cut placed exactly on a frame keeps
/// that frame although its time stamp in the file is rounded (Matroska: to 1 ms).
pub(crate) const LEAD: f64 = 0.0005;

/// Most inputs opened at once. Each has its own decoder (about 250 MB of video memory for
/// 4K); with more parts than this, the ones with the smallest gaps share an input and the
/// gap between them is decoded and dropped.
const MAX_INPUTS: usize = 6;

/// Longest filter graph passed on the command line (Windows allows 32767 characters in
/// all); a longer one is read from a file.
const MAX_INLINE_GRAPH: usize = 16_000;

/// A moving zoom is drawn on the GPU from this many pixels on (100 frames of 4K): starting
/// Vulkan takes about 2 s, after which it is some four times as fast (see `Frame::moving`).
const MIN_GPU_ZOOM_PIXELS: f64 = 100.0 * 3840.0 * 2160.0;

/// Most zooms drawn on the GPU in one command; each opens a Vulkan device of its own.
const MAX_GPU_ZOOMS: usize = 4;

/// Most blurs that follow each other in one filter graph at any moment. Each takes a copy of
/// the frame and joins it again, and the work ffmpeg does to pass a frame on doubles with
/// every such fork: 8 in a row were fine, 24 didn't get to the first frame in 40 s.
const MAX_CHAINED_BLURS: usize = 4;

/// Up to this many blurs in a part simply follow each other; with more, the part is split
/// where blurs start and end (see [`Frame::blurs`]).
const FEW_BLURS: usize = 3;

/// Command lines and the files they expect in their working directory.
pub(crate) struct EditCommands {
    pub cmds: Vec<Vec<String>>,
    pub files: Vec<(String, Vec<u8>)>,
    /// Some filter needs Vulkan. Where that fails, build again without.
    pub vulkan: bool,
}

/// The settings an edited job is planned and encoded with: joining parts can't copy audio,
/// and keeping the quality overrides everything about size, picture and sound.
pub(crate) fn effective_settings(
    info: &MediaInfo,
    s: &Settings,
    segments: usize,
    edit: &Edit,
) -> Settings {
    let mut s = s.clone();
    if edit.is_keep_quality() {
        let enc = s.encoder_spec();
        s.turbo = false;
        s.target_mode = TargetMode::Quality;
        s.cq = keep_quality_cq(enc);
        s.res_mode = ResMode::Source;
        s.fps_mode = FpsMode::Source;
        // HDR needs 10 bits all the way.
        if enc.ten_bit && !zoom_moves(edit) {
            s.tonemap_hdr = false;
        }
        s.ten_bit |= info.bit_depth > 8 && !(info.hdr && s.tonemap_hdr);
        // Every track, like "Cut only".
        s.audio_mode = AudioMode::All;
        s.audio_mono = false;
        s.audio_auto = false;
        s.audio_bitrate = 256;
        let fits = |codec: &str| {
            s.container == Container::Mkv
                || ["aac", "mp3", "ac3", "eac3", "opus", "flac", "alac"].contains(&codec)
        };
        s.audio_codec = if segments <= 1 && info.audio.iter().all(|a| fits(&a.codec)) {
            AudioCodec::Copy
        } else {
            AudioCodec::Aac
        };
    } else if segments > 1 && s.audio_codec == AudioCodec::Copy {
        s.audio_codec = AudioCodec::Aac;
    }
    s
}

/// Whether the zoom moves, which the CPU can only draw with 8 bits (see [`Frame::moving`]).
fn zoom_moves(edit: &Edit) -> bool {
    let eases = edit.zoom_span.is_some() && (edit.zoom_ease_in > 0.0 || edit.zoom_ease_out > 0.0);
    let same = |w: &[ZoomKey]| (w[0].zoom, w[0].x, w[0].y) == (w[1].zoom, w[1].x, w[1].y);
    edit.zoom.iter().any(|k| k.zoom > 1.0) && (eases || !edit.zoom.windows(2).all(same))
}

/// `Settings::cq` that looks like the source. With a blur and a text drawn, against the same
/// without loss: a 1080p60 screen recording (10 Mbps) came out at VMAF 97.6 to 98.3 and 1.1
/// to 1.7 times its bitrate, a phone's 4K60 clip (61 Mbps) at 99.4 to 99.8 and 0.7 to 1.2
/// times. Intel and AMD are guesses, there was no such GPU to measure.
fn keep_quality_cq(enc: &EncoderSpec) -> i64 {
    match (enc.family, enc.codec) {
        (Family::Nvenc, Codec::H264) => 25,
        (Family::Nvenc, Codec::Hevc) => 26,
        (Family::Nvenc, Codec::Av1) => 32,
        (Family::Cpu, Codec::H264) => 18,
        (Family::Cpu, Codec::Hevc) => 17,
        // The command adds 6.
        (Family::Cpu, Codec::Av1) => 22,
        (Family::Qsv | Family::Amf, _) => 20,
    }
}

/// A number for a filter expression.
fn num(v: f64) -> String {
    let s = fmt_fixed(v, 6);
    if v < 0.0 { format!("({s})") } else { s }
}

/// `keys` (time, value) as an ffmpeg expression of the clock `var`, which runs from 0 to
/// `len` at source time `start`: linear between keys, held at the ends. Keys that don't
/// matter in that range are left out. A flat sum rather than nested `if`s, because ffmpeg
/// limits how deep an expression may nest.
fn keyed_expr(keys: &[(f64, f64)], start: f64, len: f64, var: &str) -> String {
    let keys: Vec<(f64, f64)> = keys.iter().map(|&(t, v)| (t - start, v)).collect();
    let first = keys.iter().rposition(|k| k.0 <= 0.0).unwrap_or(0);
    let last = keys
        .iter()
        .position(|k| k.0 >= len)
        .unwrap_or(keys.len().saturating_sub(1));
    let used = keys.get(first..=last.max(first)).unwrap_or(&[]);
    let (Some(a), Some(b)) = (used.first(), used.last()) else {
        return "0".into();
    };
    if used.iter().all(|k| (k.1 - a.1).abs() < 1e-9) {
        return num(a.1);
    }
    let mut e = format!("lt({var},{})*{}", num(a.0), num(a.1));
    for w in used.windows(2) {
        let (p, q) = (w[0], w[1]);
        if q.0 - p.0 < 1e-6 {
            continue;
        }
        let _ = write!(
            e,
            "+gte({var},{})*lt({var},{})*({}+({var}-{})*{})",
            num(p.0),
            num(q.0),
            num(p.1),
            num(p.0),
            num((q.1 - p.1) / (q.0 - p.0)),
        );
    }
    let _ = write!(e, "+gte({var},{})*{}", num(b.0), num(b.1));
    e
}

/// `enable=` for an overlay's span, on the part's own clock.
fn span_enable(span: Span, start: f64) -> String {
    format!(
        "enable='gte(t,{})*lt(t,{})'",
        num(span.start - start - LEAD),
        num(span.end - start - LEAD)
    )
}

/// The fades of a span as an expression of the clock `var` (0 at source time `start`), 0 to
/// 1; `None` when they do nothing during the next `len` seconds. Says nothing about times
/// outside the span.
fn fade_expr(
    span: Span,
    fade_in: f64,
    fade_out: f64,
    start: f64,
    len: f64,
    var: &str,
) -> Option<String> {
    let up = (fade_in > 0.0 && span.start + fade_in > start)
        .then(|| format!("({var}-{})/{}", num(span.start - start), num(fade_in)));
    let down = (fade_out > 0.0 && span.end - fade_out < start + len)
        .then(|| format!("({}-{var})/{}", num(span.end - start), num(fade_out)));
    match (up, down) {
        (None, None) => None,
        (Some(f), None) | (None, Some(f)) => Some(format!("clip({f},0,1)")),
        (Some(a), Some(b)) => Some(format!("clip(min({a},{b}),0,1)")),
    }
}

/// [`Overlay::opacity_at`] as an expression, for the times inside its span; `None` when it
/// shows fully all through the part.
fn opacity_expr(o: &Overlay, seg: Span, var: &str) -> Option<String> {
    let opacity = o.opacity.clamp(0.0, 1.0);
    match fade_expr(o.span, o.fade_in, o.fade_out, seg.start, seg.len(), var) {
        Some(f) => Some(format!("{}*{f}", num(opacity))),
        None if opacity < 1.0 => Some(num(opacity)),
        None => None,
    }
}

fn even(v: f64) -> u32 {
    ((v / 2.0).round().max(1.0) as u32).saturating_mul(2)
}

/// Everything about the picture that is the same for all parts.
struct Frame<'a> {
    edit: &'a Edit,
    /// Size the blur and zoom work at.
    work: (u32, u32),
    out: (u32, u32),
    /// Pixel format between the filters.
    fmt: &'static str,
    ten: bool,
    /// Output frame rate, `num/den`.
    rate: &'a str,
    /// What to multiply text colours with: an HDR picture's white is far above a page's.
    white: f64,
    /// Frames per second of the output, the number `rate` stands for.
    fps: f64,
    /// Whether a moving zoom may use Vulkan, and how many do so far.
    vulkan: bool,
    gpu_zooms: Cell<usize>,
    fonts: Fonts,
    /// Texts that are pictures.
    pics: &'a [TextPic],
    /// Files the filters read whose content depends on the part.
    levels: RefCell<Vec<(String, Vec<u8>)>>,
}

/// The font files the texts use, read once, and which overlay uses which.
#[derive(Default)]
struct Fonts {
    files: Vec<(PathBuf, Vec<u8>)>,
    /// Overlay index, index into `files`.
    used: Vec<(usize, usize)>,
}

impl Fonts {
    /// Reads them. A font that is gone or isn't a font file is replaced by Segoe UI; without
    /// that too, ffmpeg picks its default font.
    fn load(edit: &Edit) -> Self {
        let mut fonts = Self::default();
        for (i, o) in edit.overlays.iter().enumerate() {
            let OverlayKind::Text { bold, font, .. } = &o.kind else {
                continue;
            };
            let mut choices: Vec<PathBuf> = Vec::new();
            if let Some(f) = font {
                choices.extend(f.bold.clone().filter(|_| *bold));
                choices.push(f.regular.clone());
            }
            choices.extend(segoe_ui(*bold));
            for path in choices {
                let known = fonts.files.iter().position(|f| f.0 == path);
                let at = known.or_else(|| {
                    let bytes = std::fs::read(&path).ok().filter(|b| is_font(b))?;
                    fonts.files.push((path, bytes));
                    Some(fonts.files.len() - 1)
                });
                if let Some(at) = at {
                    fonts.used.push((i, at));
                    break;
                }
            }
        }
        fonts
    }

    /// The name of an overlay's font file in the work folder. A plain one: the real path may
    /// hold anything, and drawtext would need it escaped.
    fn name(&self, overlay: usize) -> Option<String> {
        let used = self.used.iter().find(|u| u.0 == overlay)?;
        Some(format!("font{}", used.1))
    }
}

/// Whether a file starts like TrueType, OpenType or a collection of them. ffmpeg fails the
/// whole encode on anything it can't open as a font.
fn is_font(bytes: &[u8]) -> bool {
    [&b"\0\x01\0\0"[..], b"OTTO", b"ttcf", b"true"]
        .iter()
        .any(|m| bytes.starts_with(m))
}

/// A stretch of a part in which the zoom does one thing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum View {
    /// Shows the same `(x, y, size)` all the time; size 1 = the whole frame.
    Still((f64, f64, f64)),
    Moving,
}

/// Largest zoom reached in the kept parts.
fn max_zoom(edit: &Edit, segs: &[Span]) -> f64 {
    let mut z = 1.0f64;
    for seg in segs {
        let on = match edit.zoom_span {
            Some(s) => Span::new(s.start.max(seg.start), s.end.min(seg.end)),
            None => *seg,
        };
        if on.is_empty() {
            continue;
        }
        // Linear between keys, so largest at a key or an end. Eases only make it smaller.
        let ends = [on.start, on.end].map(|t| 1.0 / crate::edit::view_at(&edit.zoom, t).2);
        let keys = edit.zoom.iter().filter(|k| on.contains(k.t));
        z = keys.map(|k| k.zoom).chain(ends).fold(z, f64::max);
    }
    z.min(MAX_ZOOM)
}

/// The size to work at before the zoom: the output's, times the largest zoom `z`, up to the
/// source's, so zooming in shows the detail the source has.
fn work_size(info: &MediaInfo, plan: &Plan, z: f64) -> (u32, u32) {
    let out = (plan.width, plan.height);
    if z <= 1.0 || out == (info.width, info.height) {
        return out;
    }
    let k = f64::from(plan.short_side()) / f64::from(info.short_side().max(1)) * z;
    if k >= 1.0 {
        return (info.width, info.height);
    }
    (
        even(f64::from(info.width) * k),
        even(f64::from(info.height) * k),
    )
}

impl Frame<'_> {
    /// The blur, zoom and text filters for one part, as a piece of a filter graph that goes
    /// on after `chain` and leaves its last filter unlabelled. `blurs` are the overlays to
    /// blur with, `tag` keeps labels unique.
    fn effects(&self, chain: &mut String, seg: Span, blurs: &[usize], tag: &str) {
        self.blurs(chain, seg, blurs, tag);
        self.zoom(chain, seg, tag);
        let _ = write!(chain, ",format={}", self.fmt);
        for (i, o) in self.edit.overlays.iter().enumerate() {
            if visible(o, seg) {
                self.text(chain, seg, o, i, tag);
            }
        }
    }

    /// Those of `blurs` that show in a part. A blur costs a copy of every frame even while
    /// it doesn't show, so with more than a few the part is split where they start and end,
    /// and each piece only gets its own.
    fn blurs(&self, chain: &mut String, seg: Span, blurs: &[usize], tag: &str) {
        let blurs: Vec<usize> = blurs
            .iter()
            .copied()
            .filter(|i| visible(&self.edit.overlays[*i], seg))
            .collect();
        if blurs.len() <= FEW_BLURS {
            for i in blurs {
                self.blur(chain, seg, i, &format!("{tag}b{i}"));
            }
            return;
        }
        let pieces = self.blur_pieces(&blurs, seg);
        let n = pieces.len();
        let _ = write!(chain, ",format={},split={n}", self.fmt);
        for k in 0..n {
            let _ = write!(chain, "[{tag}w{k}]");
        }
        for (k, (frames, blurs)) in pieces.iter().enumerate() {
            let _ = write!(chain, ";[{tag}w{k}]trim=start_frame={}", frames.start);
            if k + 1 < n {
                let _ = write!(chain, ":end_frame={}", frames.end);
            }
            chain.push_str(",setpts=PTS-STARTPTS");
            let at = |f: u64| seg.start + f as f64 / self.fps;
            for i in blurs {
                let sub = Span::new(at(frames.start), at(frames.end));
                self.blur(chain, sub, *i, &format!("{tag}w{k}b{i}"));
            }
            let _ = write!(chain, "[{tag}x{k}]");
        }
        chain.push(';');
        for k in 0..n {
            let _ = write!(chain, "[{tag}x{k}]");
        }
        // Every piece has all its frames, so counting them puts them in their places. Not
        // `fps`, which loses the last one in a graph that gets its frames from another.
        let _ = write!(chain, "concat=n={n},setpts=N/({})/TB", self.rate);
    }

    /// Takes the parts, joined at the label `from`, apart again (`counts` are their frames),
    /// lets `filters` go on with each of them (its index and its own clock) and ends them in
    /// the labels `{to}0`, `{to}1`, ...
    fn each_part(
        &self,
        from: &str,
        segs: &[Span],
        counts: &[u64],
        to: &str,
        filters: impl Fn(&mut String, usize, Span),
    ) -> String {
        let n = segs.len();
        let mut g = format!("[{from}]null");
        if n > 1 {
            let _ = write!(g, ",split={n}");
            for k in 0..n {
                let _ = write!(g, "[{to}p{k}]");
            }
        }
        let mut at = 0;
        for (k, (seg, frames)) in segs.iter().zip(counts).enumerate() {
            if n > 1 {
                let end = at + frames;
                let _ = write!(
                    g,
                    ";[{to}p{k}]trim=start_frame={at}:end_frame={end},setpts=PTS-STARTPTS"
                );
                at = end;
            }
            filters(&mut g, k, *seg);
            // Should a part come short, its last frame stays, so the next one starts on time.
            let _ = write!(
                g,
                ",tpad=stop=3:stop_mode=clone,setpts=N/({})/TB,trim=end_frame={frames},\
                 format={}[{to}{k}]",
                self.rate, self.fmt
            );
        }
        g
    }

    /// How many frames each part has in the joined video. Rounded where the parts end there,
    /// not one by one, so the picture never gets away from the sound.
    fn part_frames(&self, segs: &[Span]) -> Vec<u64> {
        let mut from = 0;
        (1..=segs.len())
            .map(|n| {
                let to = frame_count(&segs[..n], self.fps).max(from + 1);
                to - std::mem::replace(&mut from, to)
            })
            .collect()
    }

    /// Joins the pictures of the parts in the labels `{from}0`, `{from}1`, ...
    fn join_parts(&self, from: &str, n: usize) -> String {
        let labels: String = (0..n).map(|k| format!("[{from}{k}]")).collect();
        format!("{labels}concat=n={n},setpts=N/({})/TB", self.rate)
    }

    /// The first frame of a part at or after a source time, with the tolerance of
    /// [`span_enable`].
    fn frame_at(&self, seg: Span, t: f64) -> u64 {
        ((t - seg.start - LEAD) * self.fps).ceil().max(0.0) as u64
    }

    /// The frames of a part in which an overlay shows.
    fn frames_of(&self, seg: Span, i: usize) -> Range<u64> {
        let span = self.edit.overlays[i].span;
        let total = frame_count(&[seg], self.fps);
        let at = |t: f64| self.frame_at(seg, t).min(total);
        at(span.start)..at(span.end)
    }

    /// The blurs in groups that are drawn one after the other, so that nowhere more than
    /// [`MAX_CHAINED_BLURS`] of a group show at once.
    fn blur_groups(&self, segs: &[Span]) -> Vec<Vec<usize>> {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (i, o) in self.edit.overlays.iter().enumerate() {
            let shows = segs.iter().any(|s| visible(o, *s));
            if !matches!(o.kind, OverlayKind::Blur { .. }) || !shows {
                continue;
            }
            let Some(group) = groups.last_mut() else {
                groups.push(vec![i]);
                continue;
            };
            group.push(i);
            let crowded = segs.iter().any(|seg| {
                let on: Vec<Range<u64>> = group.iter().map(|&k| self.frames_of(*seg, k)).collect();
                // The most at once is reached where one of them starts.
                on.iter()
                    .any(|a| on.iter().filter(|b| b.contains(&a.start)).count() > MAX_CHAINED_BLURS)
            });
            if crowded {
                group.pop();
                groups.push(vec![i]);
            }
        }
        groups
    }

    /// Ranges of a part's frames that follow each other, with the blurs that show in each.
    fn blur_pieces(&self, blurs: &[usize], seg: Span) -> Vec<(Range<u64>, Vec<usize>)> {
        let total = frame_count(&[seg], self.fps);
        let ranges: Vec<(usize, Range<u64>)> =
            blurs.iter().map(|&i| (i, self.frames_of(seg, i))).collect();
        let mut edges: Vec<u64> = ranges.iter().flat_map(|r| [r.1.start, r.1.end]).collect();
        edges.extend([0, total]);
        edges.sort_unstable();
        edges.dedup();
        let mut out: Vec<(Range<u64>, Vec<usize>)> = Vec::new();
        for w in edges.windows(2) {
            let now = ranges.iter().filter(|r| r.1.contains(&w[0]));
            let now: Vec<usize> = now.map(|r| r.0).collect();
            match out.last_mut() {
                Some(last) if last.1 == now => last.0.end = w[1],
                _ => out.push((w[0]..w[1], now)),
            }
        }
        out
    }

    /// Size in pixels of a blur's box.
    fn blur_box(&self, o: &Overlay) -> (u32, u32) {
        let side = |frac: f64, full: u32| even(frac.clamp(0.0, 2.0) * f64::from(full));
        (side(o.w, self.work.0), side(o.h, self.work.1))
    }

    /// Cuts the box out, blurs it and lays it back over the frame, through a mask unless it
    /// is a plain rectangle.
    fn blur(&self, chain: &mut String, seg: Span, index: usize, tag: &str) {
        let o = &self.edit.overlays[index];
        let OverlayKind::Blur { strength, .. } = o.kind else {
            return;
        };
        let (fw, fh) = (f64::from(self.work.0), f64::from(self.work.1));
        let (bw, bh) = self.blur_box(o);
        // Left or top edge over time, on an even pixel: the chroma planes have half the
        // resolution, and both filters below must land on the same one.
        let axis = |full: f64, size: u32, pick: fn(&crate::edit::PosKey) -> f64| {
            let keys: Vec<(f64, f64)> = o
                .keys
                .iter()
                .map(|k| {
                    let c = pick(k).clamp(-1.0, 2.0);
                    (k.t, (c * full - f64::from(size) / 2.0) / 2.0)
                })
                .collect();
            let lo = keys.iter().map(|k| k.1).fold(f64::MAX, f64::min) * 2.0;
            let hi = keys.iter().map(|k| k.1).fold(f64::MIN, f64::max) * 2.0;
            // How far the box sticks out of the frame at most.
            let over = (-lo).max(hi + f64::from(size) - full);
            let margin = if over > 0.0 { even(over + 4.0) } else { 0 };
            let expr = format!(
                "2*round({})",
                keyed_expr(&keys, seg.start - LEAD, seg.len(), "t")
            );
            (expr, margin)
        };
        let (x, mx) = axis(fw, bw, |k| k.x);
        let (y, my) = axis(fh, bh, |k| k.y);
        let sigma = blur_radius(strength, fh);
        let on = span_enable(o.span, seg.start);

        let _ = write!(
            chain,
            ",format={fmt},split[{tag}m][{tag}c];[{tag}c]",
            fmt = self.fmt
        );
        if mx > 0 || my > 0 {
            // `crop` can't reach outside the frame, so the frame gets a border there,
            // filled with its edge pixels so no black is blurred in.
            let _ = write!(
                chain,
                "pad={}:{}:{mx}:{my},fillborders={mx}:{mx}:{my}:{my}:smear,",
                self.work.0 + 2 * mx,
                self.work.1 + 2 * my
            );
        }
        let _ = write!(chain, "crop={bw}:{bh}:'{x}+{mx}':'{y}+{my}'");
        // The chroma planes have half the size, so half the radius there: with the same one,
        // colours would run twice as far as the preview shows.
        let gblur = format!(
            "gblur=sigma={}:steps=3:planes=1:{on},gblur=sigma={}:steps=3:planes=6:{on}",
            fmt_fixed(sigma, 3),
            fmt_fixed(sigma / 2.0, 3)
        );
        let _ = write!(chain, ",{gblur}[{tag}p]");
        let mut patch = format!("{tag}p");
        if has_mask(o) {
            // The mask comes from a picture rather than from the video, which would be one
            // more fork for every blur (see `MAX_CHAINED_BLURS`).
            let _ = write!(
                chain,
                ";movie={}{}[{tag}k];[{tag}p][{tag}k]alphamerge[{tag}q]",
                mask_name(index),
                self.fade(o, seg, tag, true, "lutyuv", |v| format!("y=val*{}", num(v))),
            );
            patch = format!("{tag}q");
        }
        let ofmt = if self.ten { "yuv420p10" } else { "yuv420" };
        let _ = write!(
            chain,
            ";[{tag}m][{patch}]overlay=x='{x}':y='{y}':format={ofmt}:{on}"
        );
    }

    /// Filters that make a picture of one frame fade like `o` does during `seg`: nothing
    /// when it doesn't and is `still`, else a frame for each of the video's, with a list of
    /// commands that tells `filter` the opacity from frame to frame. `option` writes it as
    /// the filter's option, `name=value`.
    fn fade(
        &self,
        o: &Overlay,
        seg: Span,
        tag: &str,
        still: bool,
        filter: &str,
        option: impl Fn(f64) -> String,
    ) -> String {
        let frames = frame_count(&[seg], self.fps);
        let repeat = format!(
            ",settb=AVTB,loop=loop={}:size=1,setpts='max(0,N-0.5)/({})/TB'",
            frames - 1,
            self.rate
        );
        let repeat_if_moving = || if still { String::new() } else { repeat.clone() };
        if !fades(o) {
            // Already in the picture.
            return repeat_if_moving();
        }
        let last = (o.span.end - 1e-6).max(o.span.start);
        let level = |n: u64| {
            let t = seg.start + n as f64 / self.fps;
            (o.opacity_at(t.clamp(o.span.start, last)) * 1023.0).round() / 1023.0
        };
        let first = level(0);
        let mut commands = String::new();
        let mut now = first;
        for n in 1..frames {
            let v = level(n);
            if v != now {
                let option = option(v).replacen('=', " ", 1);
                // Half a frame early, so rounding can't make it a frame late.
                let at = fmt_fixed((n as f64 - 0.5) / self.fps, 6);
                let _ = writeln!(commands, "{at} {filter}@{tag} {option};");
                now = v;
            }
        }
        if commands.is_empty() {
            return format!("{},{filter}={}", repeat_if_moving(), option(first));
        }
        let name = format!("fade_{tag}.txt");
        let filters = format!("{repeat},sendcmd=f={name},{filter}@{tag}={}", option(first));
        self.levels.borrow_mut().push((name, commands.into_bytes()));
        filters
    }

    /// The mask of a blur: a grey picture as large as its box.
    fn mask(&self, o: &Overlay, shape: BlurShape, feather: f64) -> Vec<u8> {
        let (w, h) = self.blur_box(o);
        let max = if self.ten { 1023.0 } else { 255.0 };
        let opacity = if fades(o) {
            1.0
        } else {
            o.opacity.clamp(0.0, 1.0)
        };
        let aspect = f64::from(w) / f64::from(h);
        let mut out = format!("P5\n{w} {h}\n{max}\n").into_bytes();
        for y in 0..h {
            for x in 0..w {
                let across =
                    |at: u32, full: u32| (f64::from(at) * 2.0 + 1.0) / f64::from(full) - 1.0;
                let (u, v) = (across(x, w), across(y, h));
                let a = match shape {
                    BlurShape::Ellipse if feather <= 0.0 => ellipse_alpha(u, v, w, h),
                    _ => feather_alpha(shape, feather, u, v, aspect),
                };
                let level = (a * opacity * max).round() as u16;
                if self.ten {
                    out.extend(level.to_be_bytes());
                } else {
                    out.push(level as u8);
                }
            }
        }
        out
    }

    /// What the zoom does over a part, as ranges of its frames that follow each other. Most
    /// of a zoomed video either shows the whole frame or stands still, which needs only
    /// `crop` and `scale`; the filters that can move the picture smoothly are far slower.
    fn views(&self, seg: Span) -> Vec<(u64, u64, View)> {
        let total = frame_count(&[seg], self.fps);
        let zoom = &self.edit.zoom;
        let frame = |t: f64| self.frame_at(seg, t);
        let mut edges: Vec<u64> = zoom.iter().map(|k| frame(k.t)).collect();
        if let Some(s) = self.edit.zoom_span {
            let eased = [
                s.start,
                s.start + self.edit.zoom_ease_in,
                s.end - self.edit.zoom_ease_out,
                s.end,
            ];
            edges.extend(eased.map(frame));
        }
        edges.retain(|e| *e > 0 && *e < total);
        edges.extend([0, total]);
        edges.sort_unstable();
        edges.dedup();

        let at = |f: u64| self.edit.view_at(seg.start + LEAD + f as f64 / self.fps);
        let same = |a: (f64, f64, f64), b: (f64, f64, f64)| {
            let near = |a: f64, b: f64| (a - b).abs() < 1e-7;
            // Where the whole frame shows, the centre doesn't matter.
            near(a.0, b.0) && near(a.1, b.1) && near(a.2, b.2)
        };
        let mut out: Vec<(u64, u64, View)> = Vec::new();
        for w in edges.windows(2) {
            let (a, b) = (w[0], w[1]);
            let v = at(a);
            // Between two edges zoom and centre are at most quadratic, so three points tell.
            let still = same(v, at((a + b) / 2)) && same(v, at(b - 1));
            out.push((a, b, if still { View::Still(v) } else { View::Moving }));
        }
        let join = |list: Vec<(u64, u64, View)>| {
            let mut out: Vec<(u64, u64, View)> = Vec::new();
            for p in list {
                match out.last_mut() {
                    Some(q) if q.2 == p.2 => q.1 = p.1,
                    _ => out.push(p),
                }
            }
            out
        };
        let mut out = join(out);
        // A short rest between two moves isn't worth taking the moves apart, all the less
        // where each of them would start Vulkan.
        let moving: u64 = out
            .iter()
            .filter(|p| p.2 == View::Moving)
            .map(|p| p.1 - p.0)
            .sum();
        let rest = if self.wants_gpu(moving) { 4.0 } else { 0.5 };
        for i in 1..out.len().saturating_sub(1) {
            let short = (out[i].1 - out[i].0) as f64 <= rest * self.fps;
            if short && out[i - 1].2 == View::Moving && out[i + 1].2 == View::Moving {
                out[i].2 = View::Moving;
            }
        }
        let out = join(out);
        if out.len() > 12 {
            return vec![(0, total, View::Moving)];
        }
        out
    }

    /// Whether a zoom that moves for `frames` frames is long enough to be drawn on the GPU.
    fn wants_gpu(&self, frames: u64) -> bool {
        let pixels = frames as f64 * f64::from(self.work.0) * f64::from(self.work.1);
        self.vulkan && pixels >= MIN_GPU_ZOOM_PIXELS && self.gpu_zooms.get() < MAX_GPU_ZOOMS
    }

    /// Shows [`Edit::view_at`] and brings the picture to the output size.
    fn zoom(&self, chain: &mut String, seg: Span, tag: &str) {
        let views = self.views(seg);
        let part = |chain: &mut String, (a, b, view): (u64, u64, View)| match view {
            View::Still(v) if v.2 > 0.9999 => self.fit(chain),
            View::Still(v) => self.still(chain, v),
            View::Moving => {
                let at = |f: u64| seg.start + f as f64 / self.fps;
                self.moving(chain, Span::new(at(a), at(b)), b - a);
            }
        };
        if let [one] = views.as_slice() {
            part(chain, *one);
            return;
        }
        let n = views.len();
        let _ = write!(chain, ",split={n}");
        for i in 0..n {
            let _ = write!(chain, "[{tag}u{i}]");
        }
        for (i, v) in views.iter().enumerate() {
            let _ = write!(chain, ";[{tag}u{i}]trim=start_frame={}", v.0);
            if i + 1 < n {
                let _ = write!(chain, ":end_frame={}", v.1);
            }
            chain.push_str(",setpts=PTS-STARTPTS");
            part(chain, *v);
            let _ = write!(chain, ",format={}[{tag}v{i}]", self.fmt);
        }
        chain.push(';');
        for i in 0..n {
            let _ = write!(chain, "[{tag}v{i}]");
        }
        // unsafe: the pieces have the same size, but their pixel shapes may be rounded
        // differently. The frames are counted as in `blurs`, for the same reason.
        let _ = write!(chain, "concat=n={n}:unsafe=1,setpts=N/({})/TB", self.rate);
    }

    /// From the work size to the output's.
    fn fit(&self, chain: &mut String) {
        if self.work != self.out {
            let _ = write!(chain, ",scale={}:{}:flags=lanczos", self.out.0, self.out.1);
        }
    }

    /// A zoom that stands still: cuts a slightly larger box out, scales it and cuts the edges
    /// off again, which is right to a fraction of an output pixel (see [`still_axis`]).
    fn still(&self, chain: &mut String, (x, y, size): (f64, f64, f64)) {
        let h = still_axis(x, size, self.work.0, self.out.0);
        let v = still_axis(y, size, self.work.1, self.out.1);
        // Enlarged with the kernel `perspective` has, so nothing changes where a move ends.
        let flags = if size * f64::from(self.work.0) < f64::from(self.out.0) {
            "bicubic:param0=0:param1=0.6"
        } else {
            "lanczos"
        };
        let _ = write!(
            chain,
            ",crop={}:{}:{}:{},scale={}:{}:flags={flags},crop={}:{}:{}:{}",
            h.len,
            v.len,
            h.from,
            v.from,
            h.scaled,
            v.scaled,
            self.out.0,
            self.out.1,
            h.skip,
            v.skip,
        );
        // `scale` made up for the box's rounded shape in the pixels' shape; undo that, but
        // keep what going from the work size to the output's does.
        let ratio = |a: u32, b: u32| f64::from(a) / f64::from(b);
        let undo = ratio(h.scaled, h.len) / ratio(v.scaled, v.len)
            * ratio(self.work.0, self.work.1)
            / ratio(self.out.0, self.out.1);
        let _ = write!(chain, ",setsar=sar='sar*{}':max=10000", fmt_fixed(undo, 9));
    }

    /// A zoom that moves during `sub` (`frames` frames). It takes a filter that moves the
    /// picture by fractions of a pixel (`zoompan` and `scale`+`crop` jump by whole ones, which
    /// shows as a tremble in slow zooms): `perspective`, which works on the CPU and mostly on
    /// one core (about 45 ms per 4K frame), or for longer zooms `libplacebo` on the GPU
    /// (about 10 ms). They agree to 55 dB PSNR.
    fn moving(&self, chain: &mut String, sub: Span, frames: u64) {
        if self.wants_gpu(frames) {
            self.gpu_zooms.set(self.gpu_zooms.get() + 1);
            let edge = |full: &str, pick: fn(&ZoomKey) -> f64| {
                format!(
                    "'st(0,1/clip({},1,{MAX_ZOOM}));{full}*clip({}-ld(0)/2,0,1-ld(0))'",
                    self.zoom_expr(sub, "t"),
                    self.zoom_keys(sub, "t", pick),
                )
            };
            let size =
                |full: &str| format!("'{full}/clip({},1,{MAX_ZOOM})'", self.zoom_expr(sub, "t"));
            // Everything that would touch the colours is off.
            let _ = write!(
                chain,
                ",libplacebo=w={}:h={}:crop_x={}:crop_y={}:crop_w={}:crop_h={}:format={}\
                 :upscaler=catmull_rom:downscaler=lanczos:sigmoid=0:disable_linear=1\
                 :peak_detect=0:dithering=none:apply_dolbyvision=0:apply_filmgrain=0",
                self.out.0,
                self.out.1,
                edge("iw", |k| k.x),
                edge("ih", |k| k.y),
                size("iw"),
                size("ih"),
                self.fmt,
            );
            return;
        }
        // `perspective` knows no time, only the frame number (from 1); the frames come at
        // a constant rate from time 0. It only takes 8-bit frames.
        let clock = format!("((in-1)/({}))", self.rate);
        let z = self.zoom_expr(sub, &clock);
        // The last term: the filter puts pixel corners where centres belong, which moves the
        // picture by (1 - size) / 2 source pixels (measured on a ramp: right to 0.1 pixel).
        let edge = |full: &str, pick: fn(&ZoomKey) -> f64, far: bool| {
            format!(
                "'st(0,1/clip({z},1,{MAX_ZOOM}));{full}*(clip({}-ld(0)/2,0,1-ld(0)){})-(1-ld(0))/2'",
                self.zoom_keys(sub, &clock, pick),
                if far { "+ld(0)" } else { "" }
            )
        };
        let (l, r) = (edge("W", |k| k.x, false), edge("W", |k| k.x, true));
        let (t, b) = (edge("H", |k| k.y, false), edge("H", |k| k.y, true));
        let _ = write!(
            chain,
            ",format=yuv420p,perspective=x0={l}:y0={t}:x1={r}:y1={t}:x2={l}:y2={b}:x3={r}:y3={b}\
             :interpolation=cubic:eval=frame:enable='gt({},1.0001)'",
            self.zoom_expr(sub, "t"),
        );
        self.fit(chain);
    }

    /// One value of the zoom's keys, with the clock `var` at 0 where `sub` starts.
    fn zoom_keys(&self, sub: Span, var: &str, pick: fn(&ZoomKey) -> f64) -> String {
        let keys: Vec<(f64, f64)> = self.edit.zoom.iter().map(|k| (k.t, pick(k))).collect();
        keyed_expr(&keys, sub.start - LEAD, sub.len(), var)
    }

    /// The zoom factor of [`Edit::view_at`].
    fn zoom_expr(&self, sub: Span, var: &str) -> String {
        let z = self.zoom_keys(sub, var, |k| k.zoom);
        let Some(span) = self.edit.zoom_span else {
            return z;
        };
        let (ease_in, ease_out) = (self.edit.zoom_ease_in, self.edit.zoom_ease_out);
        let mut e = format!("1+({z}-1)");
        if span.start > sub.start {
            let _ = write!(e, "*gte({var},{})", num(span.start - sub.start - LEAD));
        }
        if span.end < sub.end {
            let _ = write!(e, "*lt({var},{})", num(span.end - sub.start - LEAD));
        }
        if let Some(f) = fade_expr(span, ease_in, ease_out, sub.start, sub.len(), var) {
            let _ = write!(e, "*{f}");
        }
        e
    }

    /// `drawtext` options for a text's letters: font, text, size and colour.
    fn letters(&self, index: usize, px: f64, color: [u8; 3]) -> String {
        let font = self.fonts.name(index);
        let font = font.map_or(String::new(), |f| format!("fontfile={f}:"));
        let [r, g, b] = color;
        format!(
            "{font}textfile={}:expansion=none:fontsize={}:fontcolor=0x{r:02x}{g:02x}{b:02x}\
             :text_align=C:y_align=font",
            text_name(index),
            fmt_fixed(px, 2),
        )
    }

    fn font_px(&self, size: f64) -> f64 {
        (size * f64::from(self.out.1)).clamp(1.0, 4000.0)
    }

    /// Colours are given for a normal picture.
    fn text_color(&self, color: [u8; 3]) -> [u8; 3] {
        color.map(|c| (f64::from(c) * self.white).round() as u8)
    }

    fn text(&self, chain: &mut String, seg: Span, o: &Overlay, index: usize, tag: &str) {
        let OverlayKind::Text {
            text,
            size,
            color,
            background,
            ..
        } = &o.kind
        else {
            return;
        };
        if text.trim().is_empty() {
            return;
        }
        let pos_at = |pick: fn(&crate::edit::PosKey) -> f64, clock: &str| {
            let keys: Vec<(f64, f64)> = o.keys.iter().map(|k| (k.t, pick(k))).collect();
            keyed_expr(&keys, seg.start - LEAD, seg.len(), clock)
        };
        let pos = |pick| pos_at(pick, "t");
        let on = span_enable(o.span, seg.start);
        if let Some(pic) = self.pics.iter().find(|p| p.index == index) {
            let tag = format!("{tag}t{index}");
            // Drawn for the first key's place, moved from there by whole pixels. `overlay`
            // only goes by two, so where it moves the odd one is made up for by cutting the
            // picture's empty margin. Both go by whole frames: they have to round alike.
            let rate = self.rate;
            let (clock, cut_clock) = (
                format!("(round(t*({rate}))/({rate}))"),
                format!("(n/({rate}))"),
            );
            let (x0, y0) = first_key(o);
            let axis = |pick: fn(&crate::edit::PosKey) -> f64, first: f64, base: i64, full: u32| {
                let by = |clock: &str| {
                    let at = pos_at(pick, clock);
                    (at != num(first)).then(|| format!("round({full}*({at}-{}))", num(first)))
                };
                match (by(&clock), by(&cut_clock)) {
                    (Some(by), Some(cut)) => (
                        format!("{base}+2*floor({by}/2)"),
                        format!("2-({cut}-2*floor({cut}/2))"),
                    ),
                    _ => (base.to_string(), "2".to_string()),
                }
            };
            let (x, cut_x) = axis(|k| k.x, x0, pic.x + 2, self.out.0);
            let (y, cut_y) = axis(|k| k.y, y0, pic.y + 2, self.out.1);
            let still = cut_x == "2" && cut_y == "2";
            let picture = self.fade(o, seg, &tag, still, "colorchannelmixer", |v| {
                format!("aa={}", num(v))
            });
            let ofmt = if self.ten { "yuv420p10" } else { "yuv420" };
            let _ = write!(
                chain,
                "[{tag}m];movie={}{picture},crop=iw-2:ih-2:'{cut_x}':'{cut_y}'[{tag}p];\
                 [{tag}m][{tag}p]overlay=x='{x}':y='{y}':format={ofmt}:{on}",
                pic_name(index),
            );
            return;
        }
        let px = self.font_px(*size);
        let _ = write!(
            chain,
            ",drawtext={}:x='w*({})-text_w/2':y='h*({})-text_h/2'",
            self.letters(index, px, self.text_color(*color)),
            pos(|k| k.x),
            pos(|k| k.y),
        );
        if *background {
            let _ = write!(chain, ":box=1:boxcolor=black@0.5:boxborderw={}", border(px));
        }
        if let Some(alpha) = opacity_expr(o, seg, "t") {
            let _ = write!(chain, ":alpha='{alpha}'");
        }
        let _ = write!(chain, ":{on}");
    }

    /// The texts that have to be drawn as pictures.
    fn text_jobs(&self, segs: &[Span]) -> Vec<TextJob> {
        let mut jobs = Vec::new();
        for (index, o) in self.edit.overlays.iter().enumerate() {
            let OverlayKind::Text {
                text,
                size,
                color,
                background,
                outline,
                shadow,
                ..
            } = &o.kind
            else {
                continue;
            };
            let outline = outline.filter(|l| l.width > 0.0);
            let shadow = shadow.filter(|s| s.opacity > 0.0);
            let see_through = fades(o) || o.opacity < 1.0;
            let plain = outline.is_none() && shadow.is_none() && !(*background && see_through);
            if plain || text.trim().is_empty() || !segs.iter().any(|s| visible(o, *s)) {
                continue;
            }
            let px = self.font_px(*size);
            let (x, y) = first_key(o);
            // The text's middle goes to the middle of the canvas, by whole pixels, so the
            // letters fall on the same fractions of a pixel as in the frame.
            let place = |at: f64, full: u32| {
                let at = at * f64::from(full);
                let offset = ((f64::from(full) - at) / 2.0).round() * 2.0;
                (offset as i64, num(offset + at))
            };
            let ((ox, cx), (oy, cy)) = (place(x, self.out.0), place(y, self.out.1));
            let letters = format!(
                "{}:x='{cx}-text_w/2':y='{cy}-text_h/2'",
                self.letters(index, px, [255; 3])
            );
            jobs.push(TextJob {
                index,
                boxed: background
                    .then(|| format!("{letters}:box=1:boxcolor=white:boxborderw={}", border(px))),
                letters,
                offset: (ox, oy),
                px,
                color: self.text_color(*color),
                outline: outline.map(|l| crate::edit::TextOutline {
                    color: self.text_color(l.color),
                    ..l
                }),
                shadow: shadow.map(|s| crate::edit::TextShadow {
                    color: self.text_color(s.color),
                    ..s
                }),
                opacity: if fades(o) {
                    1.0
                } else {
                    o.opacity.clamp(0.0, 1.0)
                },
            });
        }
        jobs
    }

    /// The files the filters read.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, o) in self.edit.overlays.iter().enumerate() {
            match &o.kind {
                OverlayKind::Blur { shape, feather, .. } => {
                    if has_mask(o) {
                        files.push((mask_name(i), self.mask(o, *shape, *feather)));
                    }
                }
                OverlayKind::Text { text, .. } => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    // drawtext draws control characters as boxes.
                    let text: String = text
                        .trim_end()
                        .chars()
                        .map(|c| if c == '\t' { ' ' } else { c })
                        .filter(|c| *c == '\n' || !c.is_control())
                        .collect();
                    files.push((text_name(i), text.into_bytes()));
                }
            }
        }
        let fonts = self.fonts.files.iter().enumerate();
        files.extend(fonts.map(|(i, f)| (format!("font{i}"), f.1.clone())));
        files.append(&mut self.levels.borrow_mut());
        files
    }
}

/// How [`Frame::still`] cuts and scales along one side of the picture, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StillAxis {
    /// The box cut out of the frame.
    from: u32,
    len: u32,
    /// What it is scaled to, and how much of that is cut off in front.
    scaled: u32,
    skip: u32,
}

/// Shows `size` of a side (from `pos`, fractions of its `full` pixels) as `out` pixels. All
/// numbers have to be even for the chroma planes, so of the boxes a little larger than what
/// is wanted this takes the one whose edges land closest.
fn still_axis(pos: f64, size: f64, full: u32, out: u32) -> StillAxis {
    let (a, len) = (pos * f64::from(full), size * f64::from(full));
    let k = f64::from(out) / len.max(1.0);
    let first = (a / 2.0 + 1e-6).floor() as u32;
    let last = ((a + len) / 2.0 - 1e-6).ceil() as u32;
    let mut best = (
        f64::MAX,
        StillAxis {
            from: 0,
            len: full,
            scaled: out,
            skip: 0,
        },
    );
    for lo in (first.saturating_sub(12)..=first).rev().map(|v| v * 2) {
        for hi in (last..=last + 12).map(|v| (v * 2).min(full)) {
            let box_len = f64::from(hi.saturating_sub(lo).max(1));
            let skip = ((a - f64::from(lo)) * k / 2.0).round().max(0.0) as u32 * 2;
            let scaled = even(box_len * k).max(skip + out);
            let real = f64::from(scaled) / box_len;
            let off = |edge: f64, at: u32| ((edge - f64::from(lo)) * real - f64::from(at)).abs();
            let err = off(a, skip).max(off(a + len, skip + out));
            if err < best.0 - 0.01 {
                let axis = StillAxis {
                    from: lo,
                    len: hi - lo,
                    scaled,
                    skip,
                };
                best = (err, axis);
            }
        }
    }
    best.1
}

fn text_name(index: usize) -> String {
    format!("text{index}.txt")
}

/// Segoe UI in the Windows fonts folder.
fn segoe_ui(bold: bool) -> Option<PathBuf> {
    let windows = std::env::var_os("SystemRoot")?;
    let path = std::path::Path::new(&windows).join("Fonts").join(if bold {
        "segoeuib.ttf"
    } else {
        "segoeui.ttf"
    });
    path.is_file().then_some(path)
}

fn mask_name(index: usize) -> String {
    format!("mask{index}.pgm")
}

fn visible(o: &Overlay, seg: Span) -> bool {
    o.span.start < seg.end && o.span.end > seg.start
}

/// Whether its opacity changes over time.
fn fades(o: &Overlay) -> bool {
    o.fade_in > 0.0 || o.fade_out > 0.0
}

/// Whether a blur is anything but a fully visible, hard-edged rectangle.
fn has_mask(o: &Overlay) -> bool {
    let OverlayKind::Blur { shape, feather, .. } = o.kind else {
        return false;
    };
    shape != BlurShape::Rect || feather > 0.0 || o.opacity < 1.0 || fades(o)
}

fn first_key(o: &Overlay) -> (f64, f64) {
    o.keys.first().map_or((0.5, 0.5), |k| (k.x, k.y))
}

/// Width of the dark box around a text.
fn border(px: f64) -> f64 {
    (px * 0.25).round()
}

/// The hard ellipse that fills a box of `w` x `h` pixels, at `(u, v)` as in
/// [`feather_alpha`]: 1 inside, with a soft edge one pixel wide. The distance to the edge
/// comes from the implicit equation and its gradient.
fn ellipse_alpha(u: f64, v: f64, w: u32, h: u32) -> f64 {
    let (rx, ry) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    let slope = (2.0 * (u / rx).hypot(v / ry)).max(1e-6);
    (0.5 - (u * u + v * v - 1.0) / slope).clamp(0.0, 1.0)
}

/// Frames per second of the output.
fn frame_rate(plan: &Plan, info: &MediaInfo) -> f64 {
    let fps = if plan.fps > 0.0 { plan.fps } else { info.fps };
    fps.max(1.0)
}

/// Frames of the whole output.
fn frame_count(segs: &[Span], fps: f64) -> u64 {
    ((edited_duration(segs) * fps).round() as u64).max(1)
}

/// Splits the parts over at most [`MAX_INPUTS`] inputs: index ranges of `segs`.
fn group_inputs(segs: &[Span]) -> Vec<std::ops::Range<usize>> {
    let mut gaps: Vec<(f64, usize)> = segs
        .windows(2)
        .enumerate()
        .map(|(i, w)| (w[1].start - w[0].end, i + 1))
        .collect();
    gaps.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut splits: Vec<usize> = gaps.iter().take(MAX_INPUTS - 1).map(|g| g.1).collect();
    splits.sort_unstable();
    let mut out = Vec::new();
    let mut at = 0;
    for s in splits.into_iter().chain([segs.len()]) {
        out.push(at..s);
        at = s;
    }
    out
}

/// What [`build_edit_commands`] and [`draw_texts`] have to agree on. `s` has turbo already
/// applied.
fn make_frame<'a>(
    info: &'a MediaInfo,
    plan: &'a Plan,
    s: &Settings,
    segs: &[Span],
    edit: &'a Edit,
    pics: &'a [TextPic],
    vulkan: bool,
) -> Frame<'a> {
    let tonemap = info.hdr && s.tonemap_hdr;
    let ten = s.ten_bit && s.encoder_spec().ten_bit && info.bit_depth > 8 && !tonemap;
    let rate = plan
        .fps_filter
        .as_deref()
        .filter(|f| !f.is_empty())
        .unwrap_or(&info.fps_frac);
    Frame {
        edit,
        work: work_size(info, plan, max_zoom(edit, segs)),
        out: (plan.width, plan.height),
        fmt: if ten { "yuv420p10le" } else { "yuv420p" },
        ten,
        rate,
        white: match info.color_trc.as_str() {
            _ if tonemap => 1.0,
            "smpte2084" => 0.58,
            "arib-std-b67" => 0.75,
            _ => 1.0,
        },
        fps: frame_rate(plan, info),
        vulkan,
        gpu_zooms: Cell::new(0),
        fonts: Fonts::load(edit),
        pics,
        levels: RefCell::default(),
    }
}

/// Makes the pictures of the texts that need one (see [`textpic`]), once per job: they are
/// the same for every attempt. `s` as for [`build_edit_commands`].
pub(crate) fn draw_texts(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    segs: &[Span],
    edit: &Edit,
    work: &Path,
) -> Result<Vec<TextPic>> {
    let s = &command::apply_turbo(s);
    let frame = make_frame(info, plan, s, segs, edit, &[], false);
    let jobs = frame.text_jobs(segs);
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    for (name, bytes) in frame.files() {
        std::fs::write(work.join(name), bytes)?;
    }
    textpic::render(&jobs, frame.out, work, s.low_priority)
}

/// Builds the command line(s) for the kept parts `segs` (not empty) of `info` with the
/// effects of `edit`. Like [`crate::build_commands`] otherwise; `s` must be the settings
/// from [`effective_settings`] and `pics` what [`draw_texts`] made. `vulkan` allows filters
/// that need it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_edit_commands(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    out_path: &str,
    segs: &[Span],
    edit: &Edit,
    pics: &[TextPic],
    video_kbps: Option<f64>,
    gpu_decode: Option<bool>,
    vulkan: bool,
) -> EditCommands {
    let s = &command::apply_turbo(s);
    let enc = s.encoder_spec();
    let gpu = gpu_decode.unwrap_or_else(|| use_gpu_decode(info, s, enc));
    let frame = make_frame(info, plan, s, segs, edit, pics, vulkan);
    let (ten, rate) = (frame.ten, frame.rate);

    // ---- inputs
    let groups = group_inputs(segs);
    let mut inp: Vec<String> = Vec::new();
    if !gpu && enc.family == Family::Nvenc {
        push(
            &mut inp,
            &["-init_hw_device", "cuda=cu", "-filter_hw_device", "cu"],
        );
    }
    let begin = |seg: Span| (seg.start - LEAD).max(0.0);
    let to_end = |seg: Span| seg.end >= info.duration - 0.01;
    for g in &groups {
        let (first, last) = (segs[g.start], segs[g.end - 1]);
        if gpu {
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
        }
        if begin(first) > 0.0 {
            push(&mut inp, &["-ss", &fmt_fixed(begin(first), 6)]);
        }
        if !to_end(last) {
            push(
                &mut inp,
                &["-t", &fmt_fixed(last.end - LEAD - begin(first), 6)],
            );
        }
        if gpu && gpu_transpose(info).is_some() {
            push(&mut inp, &["-display_rotation:v:0", "0"]);
        }
        push(&mut inp, &["-i", &info.path]);
    }

    // ---- video of each part
    let base_plan = Plan {
        width: frame.work.0,
        height: frame.work.1,
        // From time 0, so the frame number says the time (see `Frame::zoom`).
        fps_filter: Some(format!("{rate}:start_time=0")),
        ..plan.clone()
    };
    let mut base = video_filters(info, &base_plan, s, enc, gpu);
    let on_gpu = gpu || base.contains("hwupload_cuda");
    if on_gpu {
        let _ = write!(
            base,
            ",hwdownload,format={}",
            if ten { "p010le" } else { "nv12" }
        );
    }
    let n = segs.len();
    let groups_of_blurs = frame.blur_groups(segs);
    // With too many blurs at once for one graph, the parts are joined first and the groups
    // of blurs each get a graph of their own (and a thread, so they work side by side).
    // Joined, because a graph that several parts reach through others hangs: the frames of
    // the later parts fill its queue while it waits for the first part.
    let chained = groups_of_blurs.len() > 1;
    let counts = frame.part_frames(segs);
    let blurs = groups_of_blurs.first().map_or(&[][..], Vec::as_slice);
    let mut video = String::new();
    // The part's own range on the clock of an input it shares.
    let mut ranges: Vec<Option<(f64, f64)>> = Vec::with_capacity(n);
    for (i, g) in groups.iter().enumerate() {
        let shared = g.len() > 1;
        if shared {
            let _ = write!(video, "[{i}:v:0]split={}", g.len());
            for k in g.clone() {
                let _ = write!(video, "[i{k}]");
            }
            video.push(';');
        }
        for k in g.clone() {
            let seg = segs[k];
            let mut part = String::new();
            if shared {
                let a = begin(seg) - begin(segs[g.start]);
                let b = if to_end(seg) {
                    f64::from(u32::MAX)
                } else {
                    seg.end - LEAD - begin(segs[g.start])
                };
                ranges.push(Some((a, b)));
                let _ = write!(
                    part,
                    "[i{k}]trim={a}:{b},setpts=PTS-{a}/TB,",
                    a = fmt_fixed(a, 6),
                    b = fmt_fixed(b, 6)
                );
            } else {
                ranges.push(None);
                let _ = write!(part, "[{i}:v:0]");
            }
            part.push_str(&base);
            if n > 1 && !chained {
                // As many frames as fit the part's length, to the nearest: `fps` can add
                // one at the end, which would push everything after the join back. Counted
                // in frames: a time half a frame before the end rounded the wrong way at
                // some rates (30 fps), which lost the part's last frame.
                let _ = write!(part, ",trim=end_frame={}", frame_count(&[seg], frame.fps));
            }
            if chained && n > 1 {
                // The effects find the parts by counting frames.
                let _ = write!(
                    part,
                    ",tpad=stop=-1:stop_mode=clone,trim=end_frame={}",
                    counts[k]
                );
            } else if edit.has_effects() && !chained {
                frame.effects(&mut part, seg, blurs, &format!("s{k}"));
            }
            let _ = write!(video, "{part},format={}[v{k}];", frame.fmt);
        }
    }
    let mut before: Vec<String> = Vec::new();
    if chained {
        video.push_str(&frame.join_parts("v", n));
        video.push_str("[g0]");
        before.push(std::mem::take(&mut video));
        for (g, group) in groups_of_blurs.iter().enumerate() {
            let mut graph =
                frame.each_part(&format!("g{g}"), segs, &counts, "o", |chain, k, seg| {
                    frame.blurs(chain, seg, group, &format!("g{g}s{k}"));
                });
            let _ = write!(graph, ";{}[g{}]", frame.join_parts("o", n), g + 1);
            before.push(graph);
        }
        let last = format!("g{}", groups_of_blurs.len());
        video = frame.each_part(&last, segs, &counts, "v", |chain, k, seg| {
            frame.effects(chain, seg, &[], &format!("s{k}"));
        });
        video.push(';');
    }

    // ---- audio of each part (a single part goes through the normal audio arguments)
    let tracks = if plan.audio_streams == 0 {
        0
    } else {
        plan.audio_streams as usize
    };
    let mut audio = String::new();
    if n > 1 && tracks > 0 {
        let mix = s.audio_mode == AudioMode::Mix && info.audio.len() > 1;
        for (i, g) in groups.iter().enumerate() {
            let sources = if mix { info.audio.len() } else { tracks };
            for j in 0..sources {
                if g.len() > 1 {
                    let _ = write!(audio, "[{i}:a:{j}]asplit={}", g.len());
                    for k in g.clone() {
                        let _ = write!(audio, "[j{k}_{j}]");
                    }
                    audio.push(';');
                }
                for k in g.clone() {
                    if let Some((a, b)) = ranges[k] {
                        let _ = write!(
                            audio,
                            "[j{k}_{j}]atrim={a}:{b},asetpts=PTS-{a}/TB,",
                            a = fmt_fixed(a, 6),
                            b = fmt_fixed(b, 6)
                        );
                    } else {
                        let _ = write!(audio, "[{i}:a:{j}]");
                    }
                    // Exactly as long as the part, whatever the track does there (starts
                    // late, has holes, ends early), so nothing after a join shifts.
                    let _ = write!(
                        audio,
                        "aresample=async=1:first_pts=0,apad,atrim=end={}[{}{k}_{j}];",
                        fmt_fixed(segs[k].len(), 6),
                        if mix { "m" } else { "a" },
                    );
                }
            }
            if mix {
                for k in g.clone() {
                    for j in 0..sources {
                        let _ = write!(audio, "[m{k}_{j}]");
                    }
                    let _ = write!(
                        audio,
                        "amix=inputs={sources}:normalize=0:dropout_transition=0[a{k}_0];"
                    );
                }
            }
        }
    }

    // ---- join
    let join = |with_audio: bool| -> String {
        let tracks = if with_audio { tracks } else { 0 };
        let mut g = video.clone();
        if n == 1 {
            let _ = write!(g, "[v0]null[vout]");
            return g;
        }
        if with_audio {
            g.push_str(&audio);
        }
        if chained {
            // The frames are counted already.
            let _ = write!(g, "{}[vout]", frame.join_parts("v", n));
            if tracks > 0 {
                g.push(';');
                for k in 0..n {
                    for j in 0..tracks {
                        let _ = write!(g, "[a{k}_{j}]");
                    }
                }
                let _ = write!(g, "concat=n={n}:v=0:a={tracks}");
                for j in 0..tracks {
                    let _ = write!(g, "[aout{j}]");
                }
            }
            return g;
        }
        for k in 0..n {
            let _ = write!(g, "[v{k}]");
            for j in 0..tracks {
                let _ = write!(g, "[a{k}_{j}]");
            }
        }
        let _ = write!(g, "concat=n={n}:v=1:a={tracks}[joined]");
        for j in 0..tracks {
            let _ = write!(g, "[aout{j}]");
        }
        // A part that isn't a whole number of frames long leaves the next one between two
        // frames; back to an even spacing. Then a fixed number of frames: sound that outlasts
        // the picture adds some at the end, but not to the first of two passes, which has no
        // sound, and x264 fails when the second pass has more frames than the first.
        let _ = write!(
            g,
            ";[joined]fps={rate},tpad=stop=-1:stop_mode=clone,trim=end_frame={}[vout]",
            frame_count(segs, frame.fps)
        );
        g
    };

    let mut files = frame.files();
    let before_len: usize = before.iter().map(String::len).sum();
    let mut graph_args = |graph: String, name: &str| -> Vec<String> {
        let inline = before_len + graph.len() <= MAX_INLINE_GRAPH;
        let mut a = Vec::new();
        let names = (0..before.len()).map(|i| format!("before{i}.txt"));
        let graphs = before.iter().cloned().zip(names);
        for (graph, name) in graphs.chain([(graph, name.to_string())]) {
            if inline {
                a.extend(["-filter_complex".to_string(), graph]);
            } else {
                a.extend(["-/filter_complex".to_string(), name.clone()]);
                files.push((name, graph.into_bytes()));
            }
        }
        push(&mut a, &["-map", "[vout]"]);
        a
    };
    let silent = graph_args(join(false), "graph1.txt");
    let full = graph_args(join(true), "graph.txt");

    let (mut amap, mut acodec) = command::audio_args(info, plan, s);
    if n == 1 && begin(segs[0]) > 0.0 && acodec.last().is_some_and(|a| a == "copy") {
        // Copied sound would begin at the keyframe before the part, like a copied picture.
        // Matroska can't hide that: the file would start with sound that was cut off.
        push(&mut acodec, &["-copypriorss:a", "0"]);
    }
    if n > 1 {
        amap = (0..tracks)
            .flat_map(|j| ["-map".to_string(), format!("[aout{j}]")])
            .collect();
        // Chapter times would still be the source's.
        push(&mut amap, &["-map_chapters", "-1"]);
    }
    let cmds = command::finish_commands(
        info, plan, s, video_kbps, gpu, &inp, &silent, &full, &amap, &acodec, out_path,
    );
    EditCommands {
        cmds,
        files,
        vulkan: frame.gpu_zooms.get() > 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit::PosKey;

    /// All filters of a part.
    fn drawn(frame: &Frame<'_>, seg: Span) -> String {
        let groups = frame.blur_groups(&[seg]);
        let mut chain = String::new();
        frame.effects(&mut chain, seg, &groups.concat(), "s0");
        chain
    }

    #[test]
    fn keys_become_a_flat_sum() {
        let keys = [(2.0, 0.2), (4.0, 0.6), (9.0, 0.6)];
        assert_eq!(
            keyed_expr(&keys, 1.0, 5.0, "t"),
            "lt(t,1.000000)*0.200000\
             +gte(t,1.000000)*lt(t,3.000000)*(0.200000+(t-1.000000)*0.200000)\
             +gte(t,3.000000)*lt(t,8.000000)*(0.600000+(t-3.000000)*0.000000)\
             +gte(t,8.000000)*0.600000"
        );
        // Before the first and after the last key the value holds.
        assert_eq!(keyed_expr(&keys, 0.0, 1.5, "t"), "0.200000");
        assert_eq!(keyed_expr(&keys, 5.0, 2.0, "t"), "0.600000");
        assert_eq!(keyed_expr(&[(0.0, -0.5)], 5.0, 2.0, "t"), "(-0.500000)");
    }

    #[test]
    fn close_parts_share_an_input() {
        let parts = |n: usize| -> Vec<Span> {
            (0..n)
                .map(|i| Span::new(i as f64 * 2.0, i as f64 * 2.0 + 1.0))
                .collect()
        };
        assert_eq!(group_inputs(&parts(3)), [0..1, 1..2, 2..3]);
        let many = group_inputs(&parts(40));
        assert_eq!(many.len(), MAX_INPUTS);
        assert_eq!((many[0].start, many[MAX_INPUTS - 1].end), (0, 40));
        assert!(many.windows(2).all(|w| w[0].end == w[1].start));
    }

    #[test]
    fn typed_text_never_reaches_the_command_line() {
        let edit = Edit {
            overlays: vec![Overlay {
                id: 1,
                kind: OverlayKind::Text {
                    text: "it's 100%: [x];\r\n{y}\n".into(),
                    size: 0.1,
                    color: [255, 0, 16],
                    bold: false,
                    background: true,
                    font: None,
                    outline: None,
                    shadow: None,
                },
                span: Span::new(1.0, 2.0),
                w: 0.0,
                h: 0.0,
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
        let frame = Frame {
            edit: &edit,
            work: (1280, 720),
            out: (1280, 720),
            fmt: "yuv420p",
            ten: false,
            rate: "60/1",
            white: 1.0,
            fps: 60.0,
            vulkan: true,
            gpu_zooms: Cell::new(0),
            fonts: Fonts::load(&edit),
            pics: &[],
            levels: RefCell::default(),
        };
        let chain = drawn(&frame, Span::new(0.0, 5.0));
        assert!(!chain.contains("100%"), "{chain}");
        assert!(chain.contains("textfile=text0.txt:expansion=none:fontsize=72.00"));
        assert!(chain.contains("fontcolor=0xff0010"));
        assert_eq!(frame.files()[0].1, b"it's 100%: [x];\n{y}");
        // Not visible in this part: no filter at all.
        let chain = drawn(&frame, Span::new(2.0, 5.0));
        assert_eq!(chain, ",format=yuv420p");
    }

    fn frame(edit: &Edit) -> Frame<'_> {
        Frame {
            edit,
            work: (1920, 1080),
            out: (1920, 1080),
            fmt: "yuv420p",
            ten: false,
            rate: "60/1",
            white: 1.0,
            fps: 60.0,
            vulkan: true,
            gpu_zooms: Cell::new(0),
            fonts: Fonts::load(edit),
            pics: &[],
            levels: RefCell::default(),
        }
    }

    fn overlay(kind: OverlayKind) -> Overlay {
        Overlay {
            id: 1,
            kind,
            span: Span::new(1.0, 8.0),
            w: 0.5,
            h: 0.5,
            keys: vec![PosKey {
                t: 0.0,
                x: 0.5,
                y: 0.5,
            }],
            opacity: 1.0,
            fade_in: 0.0,
            fade_out: 0.0,
        }
    }

    const BLUR: OverlayKind = OverlayKind::Blur {
        shape: BlurShape::Rect,
        strength: 0.5,
        feather: 0.0,
    };

    #[test]
    fn fades_go_on_after_a_join() {
        let mut o = overlay(BLUR);
        let part = Span::new(2.0, 9.0);
        assert_eq!(opacity_expr(&o, part, "t"), None);
        o.opacity = 0.5;
        assert_eq!(opacity_expr(&o, part, "t").unwrap(), "0.500000");
        // The part begins 1 s into a fade of 3 s.
        (o.fade_in, o.fade_out) = (3.0, 2.0);
        assert_eq!(
            opacity_expr(&o, part, "t").unwrap(),
            "0.500000*clip(min((t-(-1.000000))/3.000000,(6.000000-t)/2.000000),0,1)"
        );
        // In the middle neither fade is running.
        assert_eq!(
            opacity_expr(&o, Span::new(4.0, 6.0), "t").unwrap(),
            "0.500000"
        );
    }

    #[test]
    fn only_a_see_through_blur_is_mixed_again() {
        let chain = |o: Overlay| {
            let edit = Edit {
                overlays: vec![o],
                ..Edit::default()
            };
            drawn(&frame(&edit), Span::new(0.0, 10.0))
        };
        // As cheap as it can be.
        assert_eq!(
            chain(overlay(BLUR)),
            ",format=yuv420p,split[s0b0m][s0b0c];[s0b0c]crop=960:540:'2*round(240.000000)+0':\
             '2*round(135.000000)+0',gblur=sigma=23.760:steps=3:planes=1:\
             enable='gte(t,0.999500)*lt(t,7.999500)',gblur=sigma=11.880:steps=3:planes=6:\
             enable='gte(t,0.999500)*lt(t,7.999500)'[s0b0p];[s0b0m][s0b0p]overlay=\
             x='2*round(240.000000)':y='2*round(135.000000)':format=yuv420:\
             enable='gte(t,0.999500)*lt(t,7.999500)',format=yuv420p"
        );
        // Anything else goes through a mask, which moves only while it fades.
        let mut o = overlay(BLUR);
        o.opacity = 0.5;
        let still = chain(o.clone());
        assert!(
            still.contains("movie=mask0.pgm[s0b0k];[s0b0p][s0b0k]alphamerge[s0b0q]"),
            "{still}"
        );
        o.fade_in = 1.0;
        let faded = chain(o);
        assert!(faded.contains("loop=loop=599:size=1"), "{faded}");
        assert!(faded.contains("sendcmd=f=fade_s0b0.txt,lutyuv@s0b0=y=val*0.000000"));
    }

    #[test]
    fn a_fade_is_a_list_of_levels() {
        let mut o = overlay(BLUR);
        (o.opacity, o.fade_in) = (0.8, 2.0);
        let edit = Edit {
            overlays: vec![o.clone()],
            ..Edit::default()
        };
        let f = frame(&edit);
        let run = |a, b| {
            f.fade(&o, Span::new(a, b), "x", true, "lutyuv", |v| {
                format!("y=val*{v:.3}")
            })
        };
        // 1.5 s to 3 s of a fade from 1 s to 3 s: starts at a quarter of 0.8.
        assert!(run(1.5, 4.0).ends_with(",lutyuv@x=y=val*0.200"));
        let list = String::from_utf8(f.levels.take().remove(0).1).unwrap();
        assert_eq!(list.lines().count(), 90);
        assert!(
            list.starts_with("0.008333 lutyuv@x y val*0.206;\n"),
            "{list}"
        );
        assert!(list.ends_with(" y val*0.800;\n"), "{list}");
        // Past the fade the level stands still.
        assert_eq!(run(4.0, 6.0), ",lutyuv=y=val*0.800");
    }

    #[test]
    fn masks_follow_the_feather() {
        let mask = |shape, feather, opacity| {
            let mut o = overlay(OverlayKind::Blur {
                shape,
                strength: 0.5,
                feather,
            });
            (o.w, o.h, o.opacity) = (0.1, 0.1, opacity);
            let edit = Edit {
                overlays: vec![o.clone()],
                ..Edit::default()
            };
            let mut files = frame(&edit).files();
            files.pop().map(|f| f.1)
        };
        assert_eq!(mask(BlurShape::Rect, 0.0, 1.0), None);
        let m = mask(BlurShape::Rect, 0.5, 0.5).unwrap();
        let head = b"P5\n192 108\n255\n";
        assert!(m.starts_with(head));
        let px = &m[head.len()..];
        assert_eq!(px.len(), 192 * 108);
        assert_eq!((px[0], px[54 * 192 + 96]), (0, 128));
        let hard = mask(BlurShape::Ellipse, 0.0, 1.0).unwrap();
        let px = &hard[head.len()..];
        assert_eq!((px[0], px[54 * 192 + 1], px[54 * 192 + 96]), (0, 255, 255));
    }

    #[test]
    fn many_blurs_are_split_up() {
        let blurs = |spans: &[(f64, f64)]| Edit {
            overlays: spans
                .iter()
                .map(|&(a, b)| Overlay {
                    span: Span::new(a, b),
                    ..overlay(BLUR)
                })
                .collect(),
            ..Edit::default()
        };
        let part = Span::new(0.0, 10.0);
        // One after the other: each piece has at most the blurs that show in it.
        let edit = blurs(&[(1.0, 3.0), (2.0, 4.0), (5.0, 6.0), (8.0, 12.0)]);
        let f = frame(&edit);
        assert_eq!(f.blur_groups(&[part]), [[0, 1, 2, 3]]);
        assert_eq!(
            f.blur_pieces(&[0, 1, 2, 3], part),
            [
                (0..60, vec![]),
                (60..120, vec![0]),
                (120..180, vec![0, 1]),
                (180..240, vec![1]),
                (240..300, vec![]),
                (300..360, vec![2]),
                (360..480, vec![]),
                (480..600, vec![3]),
            ]
        );
        let chain = drawn(&f, part);
        assert!(chain.contains("concat=n=8"), "{chain}");
        // Parts of 2.5 frames each keep up with the sound.
        let short = [Span::new(0.0, 2.5 / 60.0); 4];
        assert_eq!(f.part_frames(&short), [3, 2, 3, 2]);
        // All at once: never more than a few in one graph, and the parts joined before.
        let edit = blurs(&[(0.0, 10.0); 10]);
        let info: MediaInfo = serde_json::from_value(serde_json::json!({
            "path": "a.mp4", "size": 1, "duration": 20.0, "width": 1920, "height": 1080,
            "fps": 60.0, "fps_frac": "60/1", "vcodec": "h264", "pix_fmt": "yuv420p",
            "bit_depth": 8, "rotation": 0, "hdr": false, "color_trc": "",
            "color_primaries": "", "color_space": "", "vbitrate": null
        }))
        .unwrap();
        let s = Settings {
            encoder: "libx264".into(),
            target_mode: TargetMode::Quality,
            ..Settings::default()
        };
        let segs = [Span::new(0.0, 2.0), Span::new(3.0, 10.0)];
        let plan = crate::make_edit_plan(&info, &s, None, crate::Trim::NONE, &edit);
        let built = build_edit_commands(
            &info,
            &plan,
            &s,
            "o.mp4",
            &segs,
            &edit,
            &[],
            None,
            None,
            false,
        );
        let graphs: Vec<&String> = built.cmds[0]
            .windows(2)
            .filter(|w| w[0] == "-filter_complex")
            .map(|w| &w[1])
            .collect();
        let counts: Vec<usize> = graphs
            .iter()
            .map(|g| g.matches("overlay=").count())
            .collect();
        assert_eq!(counts, [0, 8, 8, 4, 0]);
        assert!(graphs[1].starts_with("[g0]null,split=2[op0][op1];[op0]trim="));
        assert!(graphs[1].contains("trim=start_frame=120:end_frame=540,setpts=PTS-STARTPTS"));
        assert!(graphs[3].ends_with("[o0][o1]concat=n=2,setpts=N/(60/1)/TB[g3]"));
        assert!(graphs[4].starts_with("[g3]null,split=2"));
    }

    #[test]
    fn only_some_texts_become_pictures() {
        let text = |background, outline: Option<f64>, fade_in| {
            let mut o = overlay(OverlayKind::Text {
                text: "a".into(),
                size: 0.1,
                color: [255; 3],
                bold: false,
                background,
                font: None,
                outline: outline.map(|width| crate::edit::TextOutline {
                    width,
                    color: [0; 3],
                }),
                shadow: None,
            });
            o.fade_in = fade_in;
            o.keys[0].x = 0.25;
            o
        };
        let edit = Edit {
            overlays: vec![
                text(true, None, 0.0),
                text(false, None, 1.0),
                text(false, Some(0.0), 0.0),
                text(false, Some(0.1), 0.0),
                text(true, None, 1.0),
            ],
            ..Edit::default()
        };
        let mut f = frame(&edit);
        let jobs = f.text_jobs(&[Span::new(0.0, 10.0)]);
        let which: Vec<usize> = jobs.iter().map(|j| j.index).collect();
        assert_eq!(which, [3, 4]);
        // The middle of the text, 480 in the frame, is at 1920 on the canvas.
        assert_eq!(jobs[0].offset, (1440, 540));
        assert!(jobs[0].letters.contains(":x='1920.000000-text_w/2'"));
        assert!(f.text_jobs(&[Span::new(9.0, 10.0)]).is_empty());
        let pics = [TextPic {
            index: 3,
            x: 400,
            y: -6,
        }];
        f.pics = &pics;
        let chain = drawn(&f, Span::new(0.0, 10.0));
        assert!(
            chain.contains(
                "movie=text3.pam,crop=iw-2:ih-2:'2':'2'[s0t3p];[s0t3m][s0t3p]overlay=\
                 x='402':y='-4':"
            ),
            "{chain}"
        );
    }

    #[test]
    fn a_missing_font_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("it's: a font.otf".replace(':', ""));
        let bad = dir.path().join("bad.ttf");
        std::fs::write(&good, b"OTTO and so on").unwrap();
        std::fs::write(&bad, b"<html>").unwrap();
        let text = |regular: &PathBuf, face: Option<&PathBuf>, bold| {
            overlay(OverlayKind::Text {
                text: "a".into(),
                size: 0.1,
                color: [0; 3],
                bold,
                background: false,
                font: Some(crate::edit::TextFont {
                    family: "F".into(),
                    regular: regular.clone(),
                    bold: face.cloned(),
                }),
                outline: None,
                shadow: None,
            })
        };
        let gone = dir.path().join("gone.ttf");
        let edit = Edit {
            overlays: vec![
                text(&good, None, true),
                text(&good, Some(&bad), true),
                text(&gone, None, false),
            ],
            ..Edit::default()
        };
        let f = frame(&edit);
        assert_eq!(f.fonts.name(0).as_deref(), Some("font0"));
        assert_eq!(f.fonts.name(1).as_deref(), Some("font0"));
        assert_ne!(f.fonts.name(2).as_deref(), Some("font0"));
        let chain = drawn(&f, Span::new(0.0, 5.0));
        assert!(chain.contains("drawtext=fontfile=font0:textfile=text0.txt"));
        assert!(!chain.contains("a font"), "{chain}");
    }

    #[test]
    fn the_zoom_is_split_where_it_moves() {
        let key = |t, zoom| ZoomKey {
            t,
            zoom,
            x: 0.5,
            y: 0.5,
        };
        let mut edit = Edit {
            zoom: vec![key(0.0, 2.0)],
            zoom_span: Some(Span::new(2.0, 8.0)),
            zoom_ease_in: 1.0,
            ..Edit::default()
        };
        let full = View::Still((0.0, 0.0, 1.0));
        let half = View::Still((0.25, 0.25, 0.5));
        let views = |e: &Edit, a, b| frame(e).views(Span::new(a, b));
        assert_eq!(
            views(&edit, 0.0, 10.0),
            [
                (0, 120, full),
                (120, 180, View::Moving),
                (180, 480, half),
                (480, 600, full)
            ]
        );
        assert_eq!(views(&edit, 4.0, 6.0), [(0, 120, half)]);
        // A part the zoom doesn't reach needs no filter and no larger work size.
        let chain = drawn(&frame(&edit), Span::new(8.0, 10.0));
        assert_eq!(chain, ",format=yuv420p");
        assert_eq!(max_zoom(&edit, &[Span::new(0.0, 2.0)]), 1.0);
        assert_eq!(max_zoom(&edit, &[Span::new(0.0, 3.0)]), 2.0);
        // A long move goes to the GPU, unless that isn't allowed.
        edit.zoom.push(key(10.0, 3.0));
        edit.zoom_span = None;
        for vulkan in [true, false] {
            let mut f = frame(&edit);
            f.vulkan = vulkan;
            let chain = drawn(&f, Span::new(0.0, 10.0));
            assert_eq!(chain.contains(",libplacebo="), vulkan);
            assert_eq!(chain.contains(",perspective="), !vulkan);
        }
    }

    #[test]
    fn a_still_zoom_lands_within_a_pixel() {
        for (pos, size, full, out) in [
            (0.0, 0.5, 1920, 1920),
            (0.123, 0.37, 3840, 3840),
            (0.63, 0.37, 2160, 1080),
            (0.875, 0.125, 1366, 1280),
            (0.3337, 0.6, 1081, 720),
        ] {
            let a = still_axis(pos, size, full, out);
            assert!(a.from + a.len <= full && a.skip + out <= a.scaled, "{a:?}");
            assert!([a.from, a.scaled, a.skip].iter().all(|v| v % 2 == 0));
            let k = f64::from(a.scaled) / f64::from(a.len);
            for (edge, at) in [(pos, a.skip), (pos + size, a.skip + out)] {
                let x = (edge * f64::from(full) - f64::from(a.from)) * k;
                assert!((x - f64::from(at)).abs() <= 1.0, "{a:?} {x} {at}");
            }
        }
    }
}
