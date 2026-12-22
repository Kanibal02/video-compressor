//! The editor's logic without any UI: the document and its undo history, cutting, position
//! and zoom keys, and frame/time rounding.

use std::sync::Arc;
use vidcomp_core::{
    BlurShape, Edit, MAX_ZOOM, MediaInfo, Overlay, OverlayKind, PosKey, Span, Trim, ZoomKey,
    edited_duration, parse_time, segments, trim_bounds, view_at,
};
use vidcomp_player::keyframe_at_or_before;

/// Smallest side of a blur box (fraction of the frame).
pub const MIN_BOX: f64 = 0.02;

/// Everything Undo restores: IN, OUT and the edit.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    /// IN, seconds.
    pub start: f64,
    /// OUT, seconds.
    pub end: f64,
    pub edit: Edit,
}

impl Doc {
    pub fn new(info: &MediaInfo, trim: Trim, edit: &Edit) -> Self {
        let (start, end) = trim_bounds(info, trim);
        // Back from the whole milliseconds of `stored_trim` to the frame that was meant.
        let snap = |t: f64| {
            let f = to_frame(t, info.fps);
            if (f - t).abs() < 0.001 { f } else { t }
        };
        let end = if end < info.duration { snap(end) } else { end };
        let start = snap(start);
        let mut edit = edit.clone();
        edit.cuts = merged(&edit.cuts);
        Self { start, end, edit }
    }

    /// IN/OUT as the job's trim: the file's own start and end are "not set".
    pub fn trim(&self, duration: f64) -> Trim {
        Trim::new(
            Some(self.start).filter(|s| *s > 0.0005),
            Some(self.end).filter(|e| *e < duration - 0.0005),
        )
    }

    /// The trim to store: a plain trim goes to ffmpeg in whole milliseconds, and rounding IN
    /// up would lose its frame (at 60 fps every third one), OUT up would add one.
    pub fn stored_trim(&self, duration: f64) -> Trim {
        let ms = |t: f64| (t * 1000.0 + 1e-6).floor() / 1000.0;
        let t = self.trim(duration);
        Trim::new(t.start.map(ms), t.end.map(ms))
    }

    /// The edit to store: a zoom that never zooms is dropped.
    pub fn stored_edit(&self) -> Edit {
        let mut e = self.edit.clone();
        if e.zoom.iter().all(|k| k.zoom <= 1.0) {
            e.zoom.clear();
        }
        e
    }

    /// The kept parts, also when IN/OUT are untouched.
    pub fn parts(&self, info: &MediaInfo) -> Vec<Span> {
        segments(info, self.trim(info.duration), &self.edit)
    }

    /// IN at `t`. Past OUT, OUT goes back to the end of the file.
    pub fn set_in(&mut self, t: f64, fps: f64, duration: f64) {
        self.start = t.clamp(0.0, (duration - frame(fps)).max(0.0));
        if self.end < self.start + frame(fps) * 0.5 {
            self.end = duration;
        }
    }

    /// OUT at `t`. Before IN, IN goes back to the start of the file.
    pub fn set_out(&mut self, t: f64, fps: f64, duration: f64) {
        self.end = to_end(t, fps, duration).max(frame(fps).min(duration));
        if self.start > self.end - frame(fps) * 0.5 {
            self.start = 0.0;
        }
    }

    /// Takes `a..b` (either order) out, merged with cuts it touches. Returns the resulting
    /// cut's index, or `None` for less than a frame.
    pub fn cut(&mut self, a: f64, b: f64, fps: f64, duration: f64) -> Option<usize> {
        let (a, b) = (a.min(b).max(0.0), to_end(a.max(b), fps, duration));
        if b - a < frame(fps) * 0.5 {
            return None;
        }
        self.edit.cuts.push(Span::new(a, b));
        self.edit.cuts = merged(&self.edit.cuts);
        self.edit
            .cuts
            .iter()
            .position(|c| c.start <= a && c.end >= b)
    }

    /// Moves one edge of cut `i`; it stops at the other edge and at the neighbouring cuts.
    pub fn move_cut_edge(&mut self, i: usize, start: bool, t: f64, fps: f64, duration: f64) {
        let before = i
            .checked_sub(1)
            .and_then(|p| self.edit.cuts.get(p))
            .map_or(0.0, |c| c.end);
        let after = self.edit.cuts.get(i + 1).map_or(duration, |c| c.start);
        let Some(c) = self.edit.cuts.get_mut(i) else {
            return;
        };
        if start {
            c.start = t.min(c.end - frame(fps)).max(before);
        } else {
            c.end = to_end(t, fps, duration)
                .max(c.start + frame(fps))
                .min(after);
        }
    }

    /// The id for a new overlay.
    pub fn next_id(&self) -> u32 {
        self.edit.overlays.iter().map(|o| o.id).max().unwrap_or(0) + 1
    }

    pub fn overlay(&self, id: u32) -> Option<&Overlay> {
        self.edit.overlays.iter().find(|o| o.id == id)
    }

    pub fn overlay_mut(&mut self, id: u32) -> Option<&mut Overlay> {
        self.edit.overlays.iter_mut().find(|o| o.id == id)
    }

    /// Adds an effect in the middle of what is visible at `t`, shown from `t` to the end of
    /// the video.
    pub fn add_overlay(&mut self, kind: OverlayKind, t: f64, info: &MediaInfo) -> u32 {
        let id = self.next_id();
        // At the very end it would have no time to be seen in.
        let t = t.min(last_frame(info.fps, info.duration));
        let (vx, vy, size) = view_at(&self.edit.zoom, t);
        let (mut x, mut y, mut w, mut h) = (0.5, 0.5, 0.0, 0.0);
        if let OverlayKind::Blur { .. } = kind {
            // Square in pixels, so the ellipse starts as a circle. Text isn't zoomed, a blur
            // is: it goes where the view looks.
            (x, y) = (vx + size / 2.0, vy + size / 2.0);
            let (fw, fh) = (f64::from(info.width.max(1)), f64::from(info.height.max(1)));
            let side = 0.25 * fw.min(fh) * size;
            (w, h) = (side / fw, side / fh);
        }
        self.edit.overlays.push(Overlay {
            id,
            kind,
            span: Span::new(t, info.duration.max(t)),
            w,
            h,
            keys: vec![PosKey { t, x, y }],
            opacity: 1.0,
            fade_in: 0.0,
            fade_out: 0.0,
        });
        id
    }

    /// A copy, a little aside of the original.
    pub fn duplicate(&mut self, id: u32) -> Option<u32> {
        let new_id = self.next_id();
        let mut o = self.overlay(id)?.clone();
        o.id = new_id;
        for k in &mut o.keys {
            k.x = (k.x + 0.04).min(1.0);
            k.y = (k.y + 0.04).min(1.0);
        }
        self.edit.overlays.push(o);
        Some(new_id)
    }

    /// Points where something starts, ends or changes: where Up and Down jump to.
    pub fn edit_points(&self, duration: f64) -> Vec<f64> {
        let mut p = vec![0.0, self.start, self.end, duration];
        p.extend(self.edit.cuts.iter().flat_map(|c| [c.start, c.end]));
        for o in &self.edit.overlays {
            p.extend([o.span.start, o.span.end]);
            if o.keys.len() > 1 {
                p.extend(o.keys.iter().map(|k| k.t));
            }
        }
        if self.edit.zoom.len() > 1 {
            p.extend(self.edit.zoom.iter().map(|k| k.t));
        }
        p.sort_by(f64::total_cmp);
        p.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        p
    }
}

/// Sorted, with overlapping and touching spans joined and empty ones dropped.
pub fn merged(cuts: &[Span]) -> Vec<Span> {
    let mut v: Vec<Span> = cuts.iter().copied().filter(|c| c.end > c.start).collect();
    v.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut out: Vec<Span> = Vec::with_capacity(v.len());
    for c in v {
        match out.last_mut() {
            Some(l) if c.start <= l.end + 1e-6 => l.end = l.end.max(c.end),
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------- frames and times

/// Seconds of one frame.
pub fn frame(fps: f64) -> f64 {
    1.0 / if fps > 0.0 { fps } else { 30.0 }
}

pub fn frame_number(t: f64, fps: f64) -> i64 {
    (t / frame(fps)).round() as i64
}

/// The time of the frame nearest to `t`.
pub fn to_frame(t: f64, fps: f64) -> f64 {
    frame_number(t, fps) as f64 * frame(fps)
}

/// The time of the last frame: as far as the playhead goes.
pub fn last_frame(fps: f64, duration: f64) -> f64 {
    ((duration / frame(fps) - 0.01).ceil() - 1.0).max(0.0) * frame(fps)
}

/// The end of a range: with the playhead on the last frame, the end of the file (otherwise
/// that frame could never be included).
fn to_end(t: f64, fps: f64, duration: f64) -> f64 {
    if t >= last_frame(fps, duration) - frame(fps) * 0.5 {
        duration
    } else {
        t
    }
}

/// `m:ss.mmm` (or `h:mm:ss.mmm`), which the app's time parser reads back.
pub fn fmt_time(t: f64) -> String {
    let ms = (t.max(0.0) * 1000.0).round() as u64;
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{ms:03}")
    } else {
        format!("{m}:{s:02}.{ms:03}")
    }
}

/// A typed time, on a frame of the file. Text that isn't one gives a message.
pub fn typed_time(text: &str, fps: f64, duration: f64) -> Result<f64, String> {
    match parse_time(text) {
        Ok(Some(t)) if t.is_finite() => Ok(if t >= duration {
            duration
        } else {
            to_frame(t.max(0.0), fps).min(duration)
        }),
        _ => Err(format!(
            "\"{text}\" is not a time. Try 75, 1:15 or 0:01:15.5"
        )),
    }
}

/// "13.0 s", or minutes and seconds from a minute on.
pub fn fmt_len(t: f64) -> String {
    if t < 60.0 {
        format!("{t:.1} s")
    } else {
        let tenths = (t * 10.0).round() as u64;
        format!("{}:{:04.1}", tenths / 600, (tenths % 600) as f64 / 10.0)
    }
}

/// "13.0 s of 20.0 s, 3 parts".
pub fn summary(parts: &[Span], duration: f64) -> String {
    let n = parts.len();
    let s = if n == 1 { "" } else { "s" };
    format!(
        "{} of {} · {n} part{s}",
        fmt_len(edited_duration(parts)),
        fmt_len(duration)
    )
}

// ---------------------------------------------------------------------- cut only

/// A part of a lossless cut and where it really starts (the keyframe before it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Snap {
    pub part: usize,
    pub wanted: f64,
    pub real: f64,
}

/// The parts that a lossless cut starts earlier than asked.
pub fn early_starts(parts: &[Span], keyframes: &[f64]) -> Vec<Snap> {
    parts
        .iter()
        .enumerate()
        .filter_map(|(part, p)| {
            let real = keyframe_at_or_before(keyframes, p.start)?;
            (p.start - real > 0.002).then_some(Snap {
                part,
                wanted: p.start,
                real,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------- keys

/// What position and zoom keys have in common.
pub trait Key: Clone {
    fn time(&self) -> f64;
    fn set_time(&mut self, t: f64);
}

impl Key for PosKey {
    fn time(&self) -> f64 {
        self.t
    }
    fn set_time(&mut self, t: f64) {
        self.t = t;
    }
}

impl Key for ZoomKey {
    fn time(&self) -> f64 {
        self.t
    }
    fn set_time(&mut self, t: f64) {
        self.t = t;
    }
}

/// The key on the frame at `t`.
pub fn key_at<K: Key>(keys: &[K], t: f64, fps: f64) -> Option<usize> {
    keys.iter()
        .position(|k| (k.time() - t).abs() < frame(fps) * 0.5)
}

/// Stores `value`: with keyframes on as the key at its time (updating one that is there), off
/// as the only key.
pub fn set_key<K: Key>(keys: &mut Vec<K>, value: K, keyed: bool, fps: f64) {
    if !keyed {
        let mut v = value;
        if let Some(first) = keys.first() {
            v.set_time(first.time());
        }
        *keys = vec![v];
    } else if let Some(i) = key_at(keys, value.time(), fps) {
        let t = keys[i].time();
        keys[i] = value;
        keys[i].set_time(t);
    } else {
        let i = keys.partition_point(|k| k.time() < value.time());
        keys.insert(i, value);
    }
}

/// The nearest key before (`forward` = false) or after `t`.
pub fn neighbour<K: Key>(keys: &[K], t: f64, forward: bool, fps: f64) -> Option<f64> {
    next_point(keys.iter().map(Key::time), t, forward, fps)
}

/// The nearest of `points` that is at least about a frame away from `t` in that direction.
pub fn next_point(
    points: impl Iterator<Item = f64>,
    t: f64,
    forward: bool,
    fps: f64,
) -> Option<f64> {
    let eps = frame(fps) * 0.5;
    if forward {
        points.filter(|p| *p > t + eps).min_by(f64::total_cmp)
    } else {
        points.filter(|p| *p < t - eps).max_by(f64::total_cmp)
    }
}

/// The zoom at `t` as a key: the visible part's own centre, so moving it further reacts at
/// once instead of first using up what the frame's edge had cut off.
pub fn zoom_key_at(zoom: &[ZoomKey], t: f64) -> ZoomKey {
    let (x, y, size) = view_at(zoom, t);
    ZoomKey {
        t,
        zoom: 1.0 / size,
        x: x + size / 2.0,
        y: y + size / 2.0,
    }
}

/// Moves the view by a fraction of the frame, kept inside it.
pub fn pan(mut k: ZoomKey, dx: f64, dy: f64) -> ZoomKey {
    let half = 0.5 / k.zoom.clamp(1.0, MAX_ZOOM);
    k.x = (k.x + dx).clamp(half, 1.0 - half);
    k.y = (k.y + dy).clamp(half, 1.0 - half);
    k
}

/// Resizes the box around its fixed centre, or against the opposite corner. `corner` says
/// which corner is held (-1 or 1 each), `to` is where it is now. Returns `(x, y, w, h)`.
pub fn resize_box(
    (x, y, w, h): (f64, f64, f64, f64),
    corner: (f64, f64),
    to: (f64, f64),
    around_centre: bool,
) -> (f64, f64, f64, f64) {
    if around_centre {
        let nw = ((to.0 - x) * corner.0 * 2.0).clamp(MIN_BOX, 1.0);
        let nh = ((to.1 - y) * corner.1 * 2.0).clamp(MIN_BOX, 1.0);
        return (x, y, nw, nh);
    }
    let fixed = (x - corner.0 * w / 2.0, y - corner.1 * h / 2.0);
    let nw = ((to.0 - fixed.0) * corner.0).clamp(MIN_BOX, 1.0);
    let nh = ((to.1 - fixed.1) * corner.1).clamp(MIN_BOX, 1.0);
    (
        fixed.0 + corner.0 * nw / 2.0,
        fixed.1 + corner.1 * nh / 2.0,
        nw,
        nh,
    )
}

// ---------------------------------------------------------------------- names

/// How an effect is called in the list and on the timeline.
pub fn overlay_name(o: &Overlay) -> String {
    match &o.kind {
        OverlayKind::Blur { shape, .. } => match shape {
            BlurShape::Rect => "Blur (box)".into(),
            BlurShape::Ellipse => "Blur (circle)".into(),
        },
        OverlayKind::Text { text, .. } => {
            let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            if line.is_empty() {
                "Text (empty)".into()
            } else {
                format!("Text: {line}")
            }
        }
    }
}

/// The Trim cell of an edited job, "2 cuts" or "3 parts · blur", and all of it for the
/// tooltip (the cell has no room to name several effects). `None` without an edit.
pub fn cell_label(
    info: Option<&Arc<MediaInfo>>,
    trim: Trim,
    edit: &Edit,
) -> Option<(String, String)> {
    if edit.is_empty() {
        return None;
    }
    let mut bits = Vec::new();
    let cuts = edit.cuts.len();
    if cuts > 0 {
        let parts = info.map_or(0, |i| segments(i, trim, edit).len());
        let (n, what) = if trim == Trim::NONE {
            (cuts, "cut")
        } else {
            (parts, "part")
        };
        bits.push(format!("{n} {what}{}", if n == 1 { "" } else { "s" }));
    } else if trim != Trim::NONE {
        bits.push("trim".into());
    }
    let cut_bits = bits.len();
    let blurred = |o: &Overlay| matches!(o.kind, OverlayKind::Blur { .. });
    if edit.overlays.iter().any(blurred) {
        bits.push("blur".into());
    }
    if edit.overlays.iter().any(|o| !blurred(o)) {
        bits.push("text".into());
    }
    if edit.zoom.iter().any(|k| k.zoom > 1.0) {
        bits.push("zoom".into());
    }
    if bits.is_empty() {
        bits.push("cut only".into());
    }
    let full = bits.join(" · ");
    if bits.len() - cut_bits > 1 {
        bits.truncate(cut_bits);
        bits.push("effects".into());
    }
    Some((bits.join(" · "), full))
}

// ---------------------------------------------------------------------- undo

/// What the user is in the middle of; a change made during it is one undo step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    No,
    Pointer,
    Typing,
}

/// Undo and redo by comparing whole documents, so nothing that changes one can be forgotten.
#[derive(Debug)]
pub struct History {
    /// The document as of the last undo step.
    current: Doc,
    past: Vec<Doc>,
    future: Vec<Doc>,
    busy: Busy,
}

impl History {
    pub fn new(doc: Doc) -> Self {
        Self {
            current: doc,
            past: Vec::new(),
            future: Vec::new(),
            busy: Busy::No,
        }
    }

    /// Call at the start of a frame, before anything changes `doc`: what changed so far
    /// becomes a step once the drag or the typing that did it is over.
    pub fn frame(&mut self, doc: &Doc, busy: Busy) {
        if busy == Busy::No || busy != self.busy {
            self.commit(doc);
        }
        self.busy = busy;
    }

    pub fn commit(&mut self, doc: &Doc) {
        if *doc != self.current {
            self.past
                .push(std::mem::replace(&mut self.current, doc.clone()));
            self.future.clear();
        }
    }

    pub fn can_undo(&self, doc: &Doc) -> bool {
        !self.past.is_empty() || *doc != self.current
    }

    pub fn can_redo(&self, doc: &Doc) -> bool {
        !self.future.is_empty() && *doc == self.current
    }

    pub fn undo(&mut self, doc: &mut Doc) -> bool {
        self.commit(doc);
        let Some(p) = self.past.pop() else {
            return false;
        };
        self.future.push(std::mem::replace(&mut self.current, p));
        *doc = self.current.clone();
        true
    }

    pub fn redo(&mut self, doc: &mut Doc) -> bool {
        self.commit(doc);
        let Some(n) = self.future.pop() else {
            return false;
        };
        self.past.push(std::mem::replace(&mut self.current, n));
        *doc = self.current.clone();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: f64 = 50.0;

    fn info() -> MediaInfo {
        serde_json::from_value(serde_json::json!({
            "path": "a.mp4", "size": 1, "duration": 20.0, "width": 1920, "height": 1080,
            "fps": 50.0, "fps_frac": "50/1", "vcodec": "h264", "pix_fmt": "yuv420p",
            "bit_depth": 8, "rotation": 0, "hdr": false, "color_trc": "", "color_primaries": "",
            "color_space": "", "vbitrate": null
        }))
        .unwrap()
    }

    fn doc() -> Doc {
        Doc::new(&info(), Trim::NONE, &Edit::default())
    }

    fn blur() -> OverlayKind {
        OverlayKind::Blur {
            shape: BlurShape::Rect,
            strength: 0.5,
        }
    }

    #[test]
    fn cutting_merges_and_reports() {
        let mut d = doc();
        assert_eq!(d.trim(20.0), Trim::NONE);
        assert_eq!(d.cut(7.0, 3.0, FPS, 20.0), Some(0));
        assert_eq!(d.cut(10.0, 13.0, FPS, 20.0), Some(1));
        assert_eq!(
            summary(&d.parts(&info()), 20.0),
            "13.0 s of 20.0 s · 3 parts"
        );
        // Less than a frame is no cut.
        assert_eq!(d.cut(15.0, 15.001, FPS, 20.0), None);
        // Overlapping both: one cut left.
        assert_eq!(d.cut(6.0, 11.0, FPS, 20.0), Some(0));
        assert_eq!(d.edit.cuts, [Span::new(3.0, 13.0)]);
        // The last frame belongs to a cut that ends on it.
        d.cut(18.0, 19.98, FPS, 20.0);
        assert_eq!(d.edit.cuts[1], Span::new(18.0, 20.0));
        // Edges stop at the neighbour and at the other edge.
        d.move_cut_edge(1, true, 5.0, FPS, 20.0);
        assert_eq!(d.edit.cuts[1].start, 13.0);
        d.move_cut_edge(0, false, 1.0, FPS, 20.0);
        assert!((d.edit.cuts[0].end - 3.02).abs() < 1e-9);
        d.move_cut_edge(9, false, 1.0, FPS, 20.0);
    }

    #[test]
    fn in_and_out_never_cross() {
        let mut d = doc();
        d.set_in(5.0, FPS, 20.0);
        d.set_out(15.0, FPS, 20.0);
        assert_eq!(d.trim(20.0), Trim::new(Some(5.0), Some(15.0)));
        d.set_in(16.0, FPS, 20.0);
        assert_eq!((d.start, d.end), (16.0, 20.0));
        d.set_out(4.0, FPS, 20.0);
        assert_eq!((d.start, d.end), (0.0, 4.0));
        d.set_out(19.98, FPS, 20.0);
        assert_eq!(d.trim(20.0), Trim::NONE);
        d.set_out(0.0, FPS, 20.0);
        assert!(d.end > d.start);
    }

    #[test]
    fn stored_trims_keep_the_frame() {
        let mut i = info();
        i.fps = 60.0;
        let mut d = doc();
        d.set_in(181.0 / 60.0, 60.0, 20.0);
        d.set_out(301.0 / 60.0, 60.0, 20.0);
        let t = d.stored_trim(20.0);
        assert_eq!(t, Trim::new(Some(3.016), Some(5.016)));
        // Opened again it is the same frame, and stored again the same trim.
        let again = Doc::new(&i, t, &Edit::default());
        assert!((again.start - d.start).abs() < 1e-9 && (again.end - d.end).abs() < 1e-9);
        assert_eq!(again.stored_trim(20.0), t);
        assert_eq!(doc().stored_trim(20.0), Trim::NONE);
        let typed = Trim::new(Some(1.505), None);
        assert_eq!(Doc::new(&i, typed, &Edit::default()).start, 1.505);
    }

    #[test]
    fn times_are_frames() {
        assert_eq!(frame_number(1.0, 60.0), 60);
        assert_eq!(to_frame(0.029, FPS), 0.02);
        assert!((last_frame(60.0, 10.0) - 599.0 / 60.0).abs() < 1e-9);
        assert_eq!(last_frame(60.0, 0.0), 0.0);
        for t in [0.0, 3.5, 75.02, 3725.48] {
            assert_eq!(typed_time(&fmt_time(t), FPS, 9999.0), Ok(to_frame(t, FPS)));
        }
        assert_eq!(fmt_time(75.5), "1:15.500");
        assert_eq!(fmt_time(3725.48), "1:02:05.480");
        assert_eq!(typed_time("99", FPS, 20.0), Ok(20.0));
        assert_eq!(typed_time("-4", FPS, 20.0), Ok(0.0));
        assert!(typed_time("abc", FPS, 20.0).is_err());
        assert!(typed_time("", FPS, 20.0).is_err());
        assert!(typed_time("nan", FPS, 20.0).is_err());
        assert_eq!(fmt_len(13.04), "13.0 s");
        assert_eq!(fmt_len(75.0), "1:15.0");
    }

    #[test]
    fn keys_update_insert_or_replace() {
        let k = |t, x| PosKey { t, x, y: 0.5 };
        let mut keys = vec![k(2.0, 0.1)];
        // Off: the one key keeps its time and gets the new position.
        set_key(&mut keys, k(9.0, 0.3), false, FPS);
        assert_eq!(keys, [k(2.0, 0.3)]);
        set_key(&mut keys, k(9.0, 0.4), true, FPS);
        set_key(&mut keys, k(5.0, 0.5), true, FPS);
        // The same frame: updated, not doubled.
        set_key(&mut keys, k(5.004, 0.6), true, FPS);
        assert_eq!(keys, [k(2.0, 0.3), k(5.0, 0.6), k(9.0, 0.4)]);
        assert_eq!(key_at(&keys, 5.005, FPS), Some(1));
        assert_eq!(neighbour(&keys, 5.0, true, FPS), Some(9.0));
        assert_eq!(neighbour(&keys, 5.0, false, FPS), Some(2.0));
        assert_eq!(neighbour(&keys, 9.0, true, FPS), None);
    }

    #[test]
    fn the_view_moves_at_once_and_stays_inside() {
        // Centre far outside what a 2x zoom can show.
        let z = [ZoomKey {
            t: 0.0,
            zoom: 2.0,
            x: 0.0,
            y: 1.0,
        }];
        let k = zoom_key_at(&z, 3.0);
        assert_eq!((k.zoom, k.x, k.y), (2.0, 0.25, 0.75));
        assert_eq!(pan(k, 0.1, 0.4).x, 0.35);
        assert_eq!(pan(k, 0.1, 0.4).y, 0.75);
        assert_eq!(zoom_key_at(&[], 1.0).zoom, 1.0);
    }

    #[test]
    fn boxes_resize_against_the_other_corner_or_the_centre() {
        let near = |a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)| {
            (a.0 - b.0).abs() + (a.1 - b.1).abs() + (a.2 - b.2).abs() + (a.3 - b.3).abs() < 1e-9
        };
        let b = (0.5, 0.5, 0.2, 0.2);
        let r = resize_box(b, (1.0, 1.0), (0.8, 0.7), false);
        assert!(near(r, (0.6, 0.55, 0.4, 0.3)), "{r:?}");
        let r = resize_box(b, (-1.0, 1.0), (0.3, 0.7), true);
        assert!(near(r, (0.5, 0.5, 0.4, 0.4)), "{r:?}");
        // Dragged past the other corner: the smallest box, never inside out.
        let r = resize_box(b, (1.0, 1.0), (0.1, 0.1), false);
        assert_eq!((r.2, r.3), (MIN_BOX, MIN_BOX));
    }

    #[test]
    fn a_drag_is_one_undo_step() {
        let mut d = doc();
        let mut h = History::new(d.clone());
        assert!(!h.can_undo(&d));
        for t in [1.0, 2.0, 3.0] {
            h.frame(&d, Busy::Pointer);
            d.start = t;
        }
        h.frame(&d, Busy::No);
        // Typing, then a drag right after it: two steps.
        h.frame(&d, Busy::Typing);
        let id = d.add_overlay(blur(), 1.0, &info());
        h.frame(&d, Busy::Pointer);
        d.end = 9.0;
        assert!(h.can_undo(&d) && !h.can_redo(&d));
        assert!(h.undo(&mut d));
        assert_eq!((d.start, d.end, d.edit.overlays.len()), (3.0, 20.0, 1));
        assert!(h.undo(&mut d) && d.overlay(id).is_none());
        assert!(h.undo(&mut d));
        assert_eq!(d, doc());
        assert!(!h.undo(&mut d));
        assert!(h.redo(&mut d) && h.redo(&mut d) && h.redo(&mut d) && !h.redo(&mut d));
        assert_eq!(d.end, 9.0);
        h.undo(&mut d);
        // A new change drops the redo steps.
        d.start = 4.0;
        h.frame(&d, Busy::No);
        assert!(!h.can_redo(&d));
    }

    #[test]
    fn effects_start_in_the_visible_middle() {
        let mut d = doc();
        d.edit.zoom = vec![ZoomKey {
            t: 0.0,
            zoom: 2.0,
            x: 0.75,
            y: 0.25,
        }];
        let id = d.add_overlay(blur(), 4.0, &info());
        let o = d.overlay(id).unwrap();
        assert_eq!(o.center_at(4.0), (0.75, 0.25));
        assert_eq!(o.span, Span::new(4.0, 20.0));
        assert!((o.w * 1920.0 - o.h * 1080.0).abs() < 1e-9);
        let last = d.add_overlay(blur(), 20.0, &info());
        assert!(!d.overlay(last).unwrap().span.is_empty());
        d.edit.overlays.pop();
        let copy = d.duplicate(id).unwrap();
        assert_ne!(copy, id);
        assert_eq!(d.duplicate(99), None);
        assert_eq!(d.edit_points(20.0), [0.0, 4.0, 20.0]);
    }

    #[test]
    fn lossless_parts_start_at_keyframes() {
        let parts = [
            Span::new(0.0, 3.0),
            Span::new(7.0, 9.0),
            Span::new(10.0, 12.0),
        ];
        let s = early_starts(&parts, &[0.0, 6.2, 10.0]);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].part, s[0].real), (1, 6.2));
        assert!(early_starts(&parts, &[]).is_empty());
    }

    #[test]
    fn the_queue_cell_is_brief() {
        let i = Arc::new(info());
        let label = |t, e: &Edit| cell_label(Some(&i), t, e).map(|l| l.0);
        let mut d = doc();
        assert_eq!(label(Trim::NONE, &d.edit), None);
        d.edit.lossless = true;
        assert_eq!(label(Trim::NONE, &d.edit).unwrap(), "cut only");
        d.cut(3.0, 7.0, FPS, 20.0);
        d.cut(10.0, 13.0, FPS, 20.0);
        assert_eq!(label(Trim::NONE, &d.edit).unwrap(), "2 cuts");
        d.add_overlay(blur(), 0.0, &info());
        let t = Trim::new(Some(1.0), None);
        assert_eq!(label(t, &d.edit).unwrap(), "3 parts · blur");
        let text = OverlayKind::Text {
            text: "a".into(),
            size: 0.1,
            color: [0; 3],
            bold: false,
            background: false,
            font: None,
        };
        d.add_overlay(text, 0.0, &info());
        let (short, full) = cell_label(Some(&i), t, &d.edit).unwrap();
        assert_eq!(short, "3 parts · effects");
        assert_eq!(full, "3 parts · blur · text");
        // A zoom of 1x is none.
        d.edit.zoom = vec![zoom_key_at(&[], 0.0)];
        assert!(d.stored_edit().zoom.is_empty());
    }
}
