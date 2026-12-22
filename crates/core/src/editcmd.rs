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

use std::cell::Cell;
use std::fmt::Write as _;
use std::path::PathBuf;

use crate::command::{self, gpu_transpose, push, use_gpu_decode, video_filters};
use crate::edit::{
    BlurShape, Edit, MAX_ZOOM, Overlay, OverlayKind, Span, ZoomKey, blur_radius, edited_duration,
};
use crate::encoders::Family;
use crate::plan::Plan;
use crate::probe::MediaInfo;
use crate::pyfmt::fmt_fixed;
use crate::settings::{AudioCodec, AudioMode, Settings};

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

/// Command lines and the files they expect in their working directory.
pub(crate) struct EditCommands {
    pub cmds: Vec<Vec<String>>,
    pub files: Vec<(String, Vec<u8>)>,
    /// Some filter needs Vulkan. Where that fails, build again without.
    pub vulkan: bool,
}

/// The settings an edited job is planned and encoded with: joining parts can't copy audio.
pub(crate) fn effective_settings(s: &Settings, segments: usize) -> Settings {
    let mut s = s.clone();
    if segments > 1 && s.audio_codec == AudioCodec::Copy {
        s.audio_codec = AudioCodec::Aac;
    }
    s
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
    /// on after `chain` and leaves its last filter unlabelled. `tag` keeps labels unique.
    fn effects(&self, chain: &mut String, seg: Span, tag: &str) {
        let visible = |o: &&(usize, &Overlay)| o.1.span.start < seg.end && o.1.span.end > seg.start;
        let overlays: Vec<(usize, &Overlay)> = self.edit.overlays.iter().enumerate().collect();
        for (i, o) in overlays.iter().filter(visible) {
            if let OverlayKind::Blur {
                shape,
                strength,
                feather: _,
            } = o.kind
            {
                self.blur(chain, seg, o, shape, strength, &format!("{tag}b{i}"));
            }
        }
        self.zoom(chain, seg, tag);
        let _ = write!(chain, ",format={}", self.fmt);
        for (i, o) in overlays.iter().filter(visible) {
            self.text(chain, seg, o, *i);
        }
    }

    /// Size in pixels of a blur's box.
    fn blur_box(&self, o: &Overlay) -> (u32, u32) {
        let side = |frac: f64, full: u32| even(frac.clamp(0.0, 2.0) * f64::from(full));
        (side(o.w, self.work.0), side(o.h, self.work.1))
    }

    /// Cuts the box out, blurs it and lays it back over the frame. An ellipse mixes the
    /// blurred and the sharp box through a mask first.
    fn blur(
        &self,
        chain: &mut String,
        seg: Span,
        o: &Overlay,
        shape: BlurShape,
        strength: f64,
        tag: &str,
    ) {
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
        // Less than fully visible: the result is mixed with the sharp box once more.
        let opacity = opacity_expr(o, seg, "T");
        let done = if opacity.is_some() { "r" } else { "p" };
        if opacity.is_some() {
            let _ = write!(chain, ",split=3[{tag}s][{tag}a][{tag}b];[{tag}b]null");
        }
        match shape {
            BlurShape::Rect => {
                let _ = write!(chain, ",{gblur}[{tag}{done}]");
            }
            BlurShape::Ellipse => {
                // The mask is drawn once, over the part's first frame rather than a picture
                // of its own: with other colour tags ffmpeg would convert it like a video
                // frame and let the sharp picture through.
                let max = if self.ten { 1023 } else { 255 };
                let _ = write!(
                    chain,
                    ",split=3[{tag}o][{tag}g][{tag}f];[{tag}g]{gblur}[{tag}q];\
                     [{tag}f]trim=end_frame=1,geq=lum='{luma}':cb='{chroma}':cr='{chroma}'[{tag}k];\
                     [{tag}o][{tag}q][{tag}k]maskedmerge[{tag}{done}]",
                    luma = ellipse_expr(bw, bh, max),
                    chroma = ellipse_expr(bw / 2, bh / 2, max),
                );
            }
        }
        if let Some(expr) = opacity {
            // The mask is one grey level over the whole box, worked out on a tiny picture and
            // blown up, because `geq` is slow. Like the ellipse it is made from the video, and
            // only once when it never changes.
            let max = if self.ten { 1023 } else { 255 };
            let once = if expr.contains('T') {
                ""
            } else {
                "trim=end_frame=1,"
            };
            let _ = write!(
                chain,
                ";[{tag}a]{once}scale=16:16:flags=neighbor,\
                 geq=lum='{max}*{expr}':cb='{max}*{expr}':cr='{max}*{expr}',\
                 scale={bw}:{bh}:flags=neighbor[{tag}l];\
                 [{tag}s][{tag}r][{tag}l]maskedmerge[{tag}p]"
            );
        }
        let ofmt = if self.ten { "yuv420p10" } else { "yuv420" };
        let _ = write!(
            chain,
            ";[{tag}m][{tag}p]overlay=x='{x}':y='{y}':format={ofmt}:{on}"
        );
    }

    /// What the zoom does over a part, as ranges of its frames that follow each other. Most
    /// of a zoomed video either shows the whole frame or stands still, which needs only
    /// `crop` and `scale`; the filters that can move the picture smoothly are far slower.
    fn views(&self, seg: Span) -> Vec<(u64, u64, View)> {
        let total = frame_count(&[seg], self.fps);
        let zoom = &self.edit.zoom;
        // The first frame at or after a source time, with the tolerance of `span_enable`.
        let frame = |t: f64| ((t - seg.start - LEAD) * self.fps).ceil().max(0.0) as u64;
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
        // differently.
        let _ = write!(chain, "concat=n={n}:unsafe=1,fps={}", self.rate);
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

    fn text(&self, chain: &mut String, seg: Span, o: &Overlay, index: usize) {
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
        let px = (size * f64::from(self.out.1)).clamp(1.0, 4000.0);
        let pos = |pick: fn(&crate::edit::PosKey) -> f64| {
            let keys: Vec<(f64, f64)> = o.keys.iter().map(|k| (k.t, pick(k))).collect();
            keyed_expr(&keys, seg.start - LEAD, seg.len(), "t")
        };
        let [r, g, b] = color.map(|c| (f64::from(c) * self.white).round() as u8);
        let _ = write!(chain, ",drawtext=");
        if let Some(font) = self.fonts.name(index) {
            let _ = write!(chain, "fontfile={font}:");
        }
        let _ = write!(
            chain,
            "textfile={}:expansion=none:fontsize={}:fontcolor=0x{r:02x}{g:02x}{b:02x}\
             :text_align=C:y_align=font:x='w*({})-text_w/2':y='h*({})-text_h/2'",
            text_name(index),
            fmt_fixed(px, 2),
            pos(|k| k.x),
            pos(|k| k.y),
        );
        if *background {
            let _ = write!(
                chain,
                ":box=1:boxcolor=black@0.5:boxborderw={}",
                (px * 0.25).round()
            );
        }
        if let Some(alpha) = opacity_expr(o, seg, "t") {
            // Fades the box too.
            let _ = write!(chain, ":alpha='{alpha}'");
        }
        let _ = write!(chain, ":{}", span_enable(o.span, seg.start));
    }

    /// The files the filters read.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, o) in self.edit.overlays.iter().enumerate() {
            match &o.kind {
                OverlayKind::Blur { .. } => {}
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

/// The mask of an ellipse that fills a plane of `w` x `h`, for `geq`: `max` inside, with a
/// soft edge one pixel wide. The distance to the edge comes from the implicit equation and
/// its gradient.
fn ellipse_expr(w: u32, h: u32, max: u32) -> String {
    let (rx, ry) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    format!(
        "st(0,(X+0.5-{rx})/{rx});st(1,(Y+0.5-{ry})/{ry});\
         {max}*clip(0.5-(ld(0)*ld(0)+ld(1)*ld(1)-1)\
         /max(2*hypot(ld(0)/{rx},ld(1)/{ry}),0.000001),0,1)"
    )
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

/// Builds the command line(s) for the kept parts `segs` (not empty) of `info` with the
/// effects of `edit`. Like [`crate::build_commands`] otherwise; `s` must be the settings
/// from [`effective_settings`]. `vulkan` allows filters that need it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_edit_commands(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    out_path: &str,
    segs: &[Span],
    edit: &Edit,
    video_kbps: Option<f64>,
    gpu_decode: Option<bool>,
    vulkan: bool,
) -> EditCommands {
    let s = &command::apply_turbo(s);
    let enc = s.encoder_spec();
    let gpu = gpu_decode.unwrap_or_else(|| use_gpu_decode(info, s, enc));
    let tonemap = info.hdr && s.tonemap_hdr;
    let ten = s.ten_bit && enc.ten_bit && info.bit_depth > 8 && !tonemap;
    let rate = plan
        .fps_filter
        .as_deref()
        .filter(|f| !f.is_empty())
        .unwrap_or(&info.fps_frac);
    let frame = Frame {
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
    };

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
            if shared {
                let a = begin(seg) - begin(segs[g.start]);
                let b = if to_end(seg) {
                    f64::from(u32::MAX)
                } else {
                    seg.end - LEAD - begin(segs[g.start])
                };
                ranges.push(Some((a, b)));
                let _ = write!(
                    video,
                    "[i{k}]trim={a}:{b},setpts=PTS-{a}/TB,",
                    a = fmt_fixed(a, 6),
                    b = fmt_fixed(b, 6)
                );
            } else {
                ranges.push(None);
                let _ = write!(video, "[{i}:v:0]");
            }
            video.push_str(&base);
            if n > 1 {
                // As many frames as fit the part's length, to the nearest: `fps` can add
                // one at the end, which would push everything after the join back. Counted
                // in frames: a time half a frame before the end rounded the wrong way at
                // some rates (30 fps), which lost the part's last frame.
                let _ = write!(video, ",trim=end_frame={}", frame_count(&[seg], frame.fps));
            }
            if edit.has_effects() {
                frame.effects(&mut video, seg, &format!("s{k}"));
            }
            let _ = write!(video, ",format={}[v{k}];", frame.fmt);
        }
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
    let mut graph_args = |graph: String, name: &str| -> Vec<String> {
        let mut a = if graph.len() > MAX_INLINE_GRAPH {
            files.push((name.to_string(), graph.into_bytes()));
            vec!["-/filter_complex".to_string(), name.to_string()]
        } else {
            vec!["-filter_complex".to_string(), graph]
        };
        push(&mut a, &["-map", "[vout]"]);
        a
    };
    let silent = graph_args(join(false), "graph1.txt");
    let full = graph_args(join(true), "graph.txt");

    let (mut amap, acodec) = command::audio_args(info, plan, s);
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
        };
        let mut chain = String::new();
        frame.effects(&mut chain, Span::new(0.0, 5.0), "s0");
        assert!(!chain.contains("100%"), "{chain}");
        assert!(chain.contains("textfile=text0.txt:expansion=none:fontsize=72.00"));
        assert!(chain.contains("fontcolor=0xff0010"));
        assert_eq!(frame.files()[0].1, b"it's 100%: [x];\n{y}");
        // Not visible in this part: no filter at all.
        let mut chain = String::new();
        frame.effects(&mut chain, Span::new(2.0, 5.0), "s0");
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
            let mut chain = String::new();
            frame(&edit).effects(&mut chain, Span::new(0.0, 10.0), "s0");
            chain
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
        let mut o = overlay(BLUR);
        o.opacity = 0.5;
        assert!(chain(o.clone()).contains("trim=end_frame=1,scale=16:16"));
        o.fade_in = 1.0;
        let faded = chain(o);
        assert!(!faded.contains("trim=end_frame"), "{faded}");
        assert!(faded.contains("[s0b0s][s0b0r][s0b0l]maskedmerge[s0b0p]"));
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
        let mut chain = String::new();
        f.effects(&mut chain, Span::new(0.0, 5.0), "s0");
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
        let mut chain = String::new();
        frame(&edit).effects(&mut chain, Span::new(8.0, 10.0), "s0");
        assert_eq!(chain, ",format=yuv420p");
        assert_eq!(max_zoom(&edit, &[Span::new(0.0, 2.0)]), 1.0);
        assert_eq!(max_zoom(&edit, &[Span::new(0.0, 3.0)]), 2.0);
        // A long move goes to the GPU, unless that isn't allowed.
        edit.zoom.push(key(10.0, 3.0));
        edit.zoom_span = None;
        for vulkan in [true, false] {
            let mut f = frame(&edit);
            f.vulkan = vulkan;
            let mut chain = String::new();
            f.effects(&mut chain, Span::new(0.0, 10.0), "s0");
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
