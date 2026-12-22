//! ffmpeg command lines for an edited video: kept parts joined, blur, zoom and text.
//!
//! Every kept part runs through the same chain and the parts are joined at the end:
//! the normal scaling / tonemapping filters of [`crate::command`] (on the GPU where the
//! unedited path uses it), then blur, zoom and text on frames in system memory, then
//! `concat`. Scaling comes first because the effects cost time per pixel; only a zoom keeps
//! more resolution than the output has, as much as its largest magnification can show.
//!
//! Files the filters read (texts, fonts, masks, very long graphs) go to the job's temp
//! folder, which is ffmpeg's working directory, and are named by plain relative names, so
//! nothing the user typed or any path ever needs escaping.

use std::fmt::Write as _;

use crate::command::{self, gpu_transpose, push, use_gpu_decode, video_filters};
use crate::edit::{
    BlurShape, Edit, MAX_ZOOM, Overlay, OverlayKind, Span, ZoomKey, blur_radius, view_at,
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

/// Command lines and the files they expect in their working directory.
pub(crate) struct EditCommands {
    pub cmds: Vec<Vec<String>>,
    pub files: Vec<(String, Vec<u8>)>,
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
}

/// Largest zoom reached.
fn max_zoom(zoom: &[ZoomKey]) -> f64 {
    zoom.iter()
        .map(|k| k.zoom)
        .fold(1.0, f64::max)
        .min(MAX_ZOOM)
}

/// The size to work at before the zoom: the output's, times the largest zoom, up to the
/// source's, so zooming in shows the detail the source has.
fn work_size(info: &MediaInfo, plan: &Plan, zoom: &[ZoomKey]) -> (u32, u32) {
    let z = max_zoom(zoom);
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
            if let OverlayKind::Blur { shape, strength } = o.kind {
                self.blur(chain, seg, o, shape, strength, *i, &format!("{tag}b{i}"));
            }
        }
        self.zoom(chain, seg);
        if self.work != self.out {
            let _ = write!(chain, ",scale={}:{}:flags=lanczos", self.out.0, self.out.1);
        }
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
    #[allow(clippy::too_many_arguments)]
    fn blur(
        &self,
        chain: &mut String,
        seg: Span,
        o: &Overlay,
        shape: BlurShape,
        strength: f64,
        index: usize,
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
        let sigma = fmt_fixed(blur_radius(strength, fh), 3);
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
        let gblur = format!("gblur=sigma={sigma}:steps=3:{on}");
        match shape {
            BlurShape::Rect => {
                let _ = write!(chain, ",{gblur}[{tag}p]");
            }
            BlurShape::Ellipse => {
                // The mask is one still picture; its chroma planes are the same at half size.
                let gray = if self.ten { "gray10le" } else { "gray" };
                let _ = write!(
                    chain,
                    ",split[{tag}o][{tag}g];[{tag}g]{gblur}[{tag}q];\
                     movie={mask},format={gray},split[{tag}y][{tag}h];\
                     [{tag}h]scale={cw}:{ch},format={gray},split[{tag}u][{tag}v];\
                     [{tag}y][{tag}u][{tag}v]mergeplanes=0x001020:{fmt}[{tag}k];\
                     [{tag}o][{tag}q][{tag}k]maskedmerge[{tag}p]",
                    mask = mask_name(index),
                    cw = bw / 2,
                    ch = bh / 2,
                    fmt = self.fmt,
                );
            }
        }
        let ofmt = if self.ten { "yuv420p10" } else { "yuv420" };
        let _ = write!(
            chain,
            ";[{tag}m][{tag}p]overlay=x='{x}':y='{y}':format={ofmt}:{on}"
        );
    }

    /// Shows [`view_at`] with `perspective`, the one filter that moves the picture by
    /// fractions of a pixel (`zoompan` and `scale`+`crop` jump by whole ones, which shows
    /// as a tremble in slow zooms). It only takes 8-bit frames.
    fn zoom(&self, chain: &mut String, seg: Span) {
        let zoom = &self.edit.zoom;
        if max_zoom(zoom) <= 1.0 {
            return;
        }
        let start = seg.start - LEAD;
        // `perspective` knows no time, only the frame number (from 1); the frames come at
        // a constant rate from time 0.
        let clock = format!("((in-1)/({}))", self.rate);
        let keyed = |pick: fn(&ZoomKey) -> f64, var: &str| {
            let keys: Vec<(f64, f64)> = zoom.iter().map(|k| (k.t, pick(k))).collect();
            keyed_expr(&keys, start, seg.len(), var)
        };
        let moves = {
            let (a, b) = (view_at(zoom, seg.start), view_at(zoom, seg.end));
            a != b || zoom.iter().any(|k| seg.contains(k.t))
        };
        if !moves && view_at(zoom, seg.start).2 >= 1.0 {
            return;
        }
        let z = keyed(|k| k.zoom, &clock);
        // The last term undoes the filter's own offset, which moved the picture by zoom - 1
        // pixels up and left (measured on a test pattern).
        let edge = |full: &str, pick: fn(&ZoomKey) -> f64, far: bool| {
            format!(
                "'st(0,1/clip({z},1,{MAX_ZOOM}));{full}*(clip({}-ld(0)/2,0,1-ld(0)){})-(1-ld(0))'",
                keyed(pick, &clock),
                if far { "+ld(0)" } else { "" }
            )
        };
        let (l, r) = (edge("W", |k| k.x, false), edge("W", |k| k.x, true));
        let (t, b) = (edge("H", |k| k.y, false), edge("H", |k| k.y, true));
        let _ = write!(
            chain,
            ",format=yuv420p,perspective=x0={l}:y0={t}:x1={r}:y1={t}:x2={l}:y2={b}:x3={r}:y3={b}\
             :interpolation=cubic:eval={}:enable='gt({},1.0001)'",
            if moves { "frame" } else { "init" },
            keyed(|k| k.zoom, "t"),
        );
    }

    fn text(&self, chain: &mut String, seg: Span, o: &Overlay, index: usize) {
        let OverlayKind::Text {
            text,
            size,
            color,
            bold,
            background,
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
        if font_file(*bold).is_some() {
            let _ = write!(chain, "fontfile={}:", font_name(*bold));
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
        let _ = write!(chain, ":{}", span_enable(o.span, seg.start));
    }

    /// The files the filters read.
    fn files(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for (i, o) in self.edit.overlays.iter().enumerate() {
            match &o.kind {
                OverlayKind::Blur {
                    shape: BlurShape::Ellipse,
                    ..
                } => {
                    let (w, h) = self.blur_box(o);
                    files.push((mask_name(i), ellipse_mask(w, h)));
                }
                OverlayKind::Blur { .. } => {}
                OverlayKind::Text { text, bold, .. } => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    // drawtext draws control characters as boxes.
                    let text: String = text
                        .trim_end()
                        .chars()
                        .map(|c| if c == '\t' { ' ' } else { c })
                        .filter(|c| *c == '\n' || !c.is_control())
                        .collect();
                    files.push((text_name(i), text.into_bytes()));
                    let font = font_name(*bold);
                    if !files.iter().any(|f| f.0 == font)
                        && let Some(bytes) = font_file(*bold).and_then(|p| std::fs::read(p).ok())
                    {
                        files.push((font.into(), bytes));
                    }
                }
            }
        }
        files
    }
}

fn mask_name(index: usize) -> String {
    format!("mask{index}.pgm")
}

fn text_name(index: usize) -> String {
    format!("text{index}.txt")
}

fn font_name(bold: bool) -> &'static str {
    if bold { "bold.ttf" } else { "regular.ttf" }
}

/// Segoe UI in the Windows fonts folder; without it ffmpeg picks its default font.
fn font_file(bold: bool) -> Option<std::path::PathBuf> {
    let windows = std::env::var_os("SystemRoot")?;
    let path = std::path::Path::new(&windows).join("Fonts").join(if bold {
        "segoeuib.ttf"
    } else {
        "segoeui.ttf"
    });
    path.is_file().then_some(path)
}

/// A grey picture (PGM), white inside the ellipse that fills it, with a soft edge one
/// pixel wide.
fn ellipse_mask(w: u32, h: u32) -> Vec<u8> {
    let mut out = format!("P5\n{w} {h}\n255\n").into_bytes();
    let (rx, ry) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    for y in 0..h {
        let dy = (f64::from(y) + 0.5 - ry) / ry;
        for x in 0..w {
            let dx = (f64::from(x) + 0.5 - rx) / rx;
            // Distance to the edge in pixels, from the implicit equation and its gradient.
            let f = dx * dx + dy * dy - 1.0;
            let grad = 2.0 * ((dx / rx).powi(2) + (dy / ry).powi(2)).sqrt();
            let d = if grad > 0.0 { f / grad } else { -1.0 };
            out.push(((0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    out
}

/// Frames per second of the output.
fn frame_rate(plan: &Plan, info: &MediaInfo) -> f64 {
    let fps = if plan.fps > 0.0 { plan.fps } else { info.fps };
    fps.max(1.0)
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
/// from [`effective_settings`].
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
        work: work_size(info, plan, &edit.zoom),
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
                // one at the end, which would push everything after the join back.
                let end = (seg.len() - 0.5 / frame_rate(plan, info)).max(0.0);
                let _ = write!(video, ",trim=end={}", fmt_fixed(end, 6));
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
        // frames; back to an even spacing.
        let _ = write!(g, ";[joined]fps={rate}[vout]");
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
    EditCommands { cmds, files }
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
    fn the_mask_is_an_ellipse() {
        let m = ellipse_mask(40, 20);
        let px = &m[m.len() - 800..];
        assert!(m.starts_with(b"P5\n40 20\n255\n"));
        assert_eq!((px[0], px[10 * 40 + 20]), (0, 255));
        let area = px.iter().map(|p| f64::from(*p) / 255.0).sum::<f64>();
        assert!((area / 800.0 - std::f64::consts::FRAC_PI_4).abs() < 0.01);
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
                },
                span: Span::new(1.0, 2.0),
                w: 0.0,
                h: 0.0,
                keys: vec![PosKey {
                    t: 0.0,
                    x: 0.5,
                    y: 0.5,
                }],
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
}
