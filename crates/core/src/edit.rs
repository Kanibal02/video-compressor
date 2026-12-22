//! What the cut editor adds to a job: parts removed from the middle, blurs, text and zoom.
//!
//! The IN/OUT points stay in the job's [`Trim`]; an [`Edit`] holds everything else. All times
//! are seconds in the **source** file, also for overlays and zoom: moving a cut never moves an
//! effect away from the picture it belongs to. All positions and sizes are fractions of the
//! display-oriented source frame (`MediaInfo::width` x `height`, after rotation), so they hold
//! at every preview and output size.
//!
//! The preview (GUI) and the export (ffmpeg filters) both use the sampling functions here or
//! reproduce them exactly: positions are linear between keys and hold before the first and
//! after the last. Order of effects: blur, then zoom, then text. A blur therefore sticks to the
//! thing it hides when the view zooms, and text stays where it was put on the output picture.

use serde::{Deserialize, Serialize};

use crate::plan::{Trim, trim_bounds};
use crate::probe::MediaInfo;

/// Kept parts shorter than this are dropped (seconds).
pub const MIN_SEGMENT: f64 = 0.02;
/// Largest zoom the editor offers.
pub const MAX_ZOOM: f64 = 8.0;

/// A time range in seconds of the source, `start < end`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Span {
    pub start: f64,
    pub end: f64,
}

impl Span {
    pub fn new(start: f64, end: f64) -> Self {
        Self { start, end }
    }

    pub fn len(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() <= 0.0
    }

    pub fn contains(&self, t: f64) -> bool {
        t >= self.start && t < self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlurShape {
    #[default]
    Rect,
    /// The ellipse that fills the box (a circle when the box is square in pixels).
    Ellipse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OverlayKind {
    Blur {
        shape: BlurShape,
        /// 0.0 (barely) to 1.0 (unrecognisable). See [`blur_radius`].
        strength: f64,
    },
    Text {
        /// May hold several lines.
        text: String,
        /// Font size as a fraction of the frame height (0.08 = 8%).
        size: f64,
        /// Red, green, blue.
        color: [u8; 3],
        bold: bool,
        /// A half-transparent black box behind the text.
        background: bool,
    },
}

/// Where an overlay's centre is at time `t`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PosKey {
    pub t: f64,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    /// Unique within the edit.
    pub id: u32,
    #[serde(flatten)]
    pub kind: OverlayKind,
    /// When it is visible.
    pub span: Span,
    /// Box size of a blur (fractions of the frame width and height). Constant over time;
    /// unused for text, whose box follows from its font size.
    pub w: f64,
    pub h: f64,
    /// Sorted by time, never empty. One key = it doesn't move.
    pub keys: Vec<PosKey>,
}

/// Zoom at time `t`: `zoom` 1.0 shows the whole frame, 2.0 a quarter of it around `(x, y)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ZoomKey {
    pub t: f64,
    pub zoom: f64,
    pub x: f64,
    pub y: f64,
}

/// Everything the editor changed besides IN and OUT.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Edit {
    /// Removed parts, in any order; they may overlap or lie outside IN..OUT.
    pub cuts: Vec<Span>,
    /// Drawn in this order.
    pub overlays: Vec<Overlay>,
    /// Sorted by time. Empty = no zoom. One key = a constant zoom.
    pub zoom: Vec<ZoomKey>,
    /// Copy the video without re-encoding ("Cut only"). Ignored while there are effects.
    pub lossless: bool,
}

impl Edit {
    /// Nothing to do beyond the job's trim.
    pub fn is_empty(&self) -> bool {
        self.cuts.is_empty() && !self.has_effects() && !self.lossless
    }

    /// Something that changes the picture, so the video has to be encoded.
    pub fn has_effects(&self) -> bool {
        !self.overlays.is_empty() || self.zoom.iter().any(|k| k.zoom > 1.0)
    }

    /// Really copies the streams: asked for, and nothing changes the picture.
    pub fn is_lossless(&self) -> bool {
        self.lossless && !self.has_effects()
    }
}

/// The parts of the source that are kept, in order: IN..OUT minus the cuts. Empty when
/// everything is cut away.
pub fn segments(info: &MediaInfo, trim: Trim, edit: &Edit) -> Vec<Span> {
    let (start, end) = trim_bounds(info, trim);
    let mut cuts: Vec<Span> = edit
        .cuts
        .iter()
        .copied()
        .filter(|c| c.end > c.start && c.end > start && c.start < end)
        .collect();
    cuts.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut out = Vec::new();
    let mut at = start;
    for c in cuts {
        if c.start - at >= MIN_SEGMENT {
            out.push(Span::new(at, c.start));
        }
        at = at.max(c.end);
    }
    if end - at >= MIN_SEGMENT {
        out.push(Span::new(at, end));
    }
    out
}

/// Seconds of output.
pub fn edited_duration(segments: &[Span]) -> f64 {
    segments.iter().map(Span::len).sum()
}

fn lerp_at<K, const N: usize>(
    keys: &[K],
    t: f64,
    time: impl Fn(&K) -> f64,
    value: impl Fn(&K) -> [f64; N],
) -> Option<[f64; N]> {
    let (first, last) = (keys.first()?, keys.last()?);
    if t <= time(first) {
        return Some(value(first));
    }
    if t >= time(last) {
        return Some(value(last));
    }
    let i = keys.partition_point(|k| time(k) <= t);
    let (a, b) = (&keys[i - 1], &keys[i]);
    let span = time(b) - time(a);
    let f = if span > 0.0 {
        (t - time(a)) / span
    } else {
        1.0
    };
    let (va, vb) = (value(a), value(b));
    Some(std::array::from_fn(|k| va[k] + (vb[k] - va[k]) * f))
}

impl Overlay {
    /// Centre `(x, y)` at `t`, fractions of the frame.
    pub fn center_at(&self, t: f64) -> (f64, f64) {
        let [x, y] = lerp_at(&self.keys, t, |k| k.t, |k| [k.x, k.y]).unwrap_or([0.5, 0.5]);
        (x, y)
    }
}

/// The visible part of the frame at `t` as `(x, y, size)`: top-left corner and size, fractions
/// of the frame (width and height are both `size` = 1 / zoom). Never reaches outside the
/// frame. Zoom and centre are linear between keys.
pub fn view_at(zoom: &[ZoomKey], t: f64) -> (f64, f64, f64) {
    let [z, cx, cy] = lerp_at(zoom, t, |k| k.t, |k| [k.zoom, k.x, k.y]).unwrap_or([1.0, 0.5, 0.5]);
    let size = 1.0 / z.clamp(1.0, MAX_ZOOM);
    let corner = |c: f64| (c - size / 2.0).clamp(0.0, 1.0 - size);
    (corner(cx), corner(cy), size)
}

/// Gaussian sigma of a blur in pixels of a frame `height` pixels high.
pub fn blur_radius(strength: f64, height: f64) -> f64 {
    height * (0.004 + 0.036 * strength.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> MediaInfo {
        serde_json::from_value(serde_json::json!({
            "path": "a.mp4", "size": 1, "duration": 20.0, "width": 1920, "height": 1080,
            "fps": 60.0, "fps_frac": "60/1", "vcodec": "h264", "pix_fmt": "yuv420p",
            "bit_depth": 8, "rotation": 0, "hdr": false, "color_trc": "", "color_primaries": "",
            "color_space": "", "vbitrate": null
        }))
        .unwrap()
    }

    #[test]
    fn cuts_leave_the_parts_between_them() {
        let cuts = |c: &[(f64, f64)]| Edit {
            cuts: c.iter().map(|&(a, b)| Span::new(a, b)).collect(),
            ..Default::default()
        };
        let s = |a, b| Span::new(a, b);
        let run = |t, e: &Edit| segments(&info(), t, e);
        assert_eq!(run(Trim::NONE, &Edit::default()), [s(0.0, 20.0)]);
        // The user's example: out goes 3-7 and 10-13.
        let e = cuts(&[(10.0, 13.0), (3.0, 7.0)]);
        assert_eq!(
            run(Trim::NONE, &e),
            [s(0.0, 3.0), s(7.0, 10.0), s(13.0, 20.0)]
        );
        assert_eq!(edited_duration(&run(Trim::NONE, &e)), 13.0);
        // Overlapping, reaching over IN and OUT, outside, empty.
        let t = Trim::new(Some(5.0), Some(12.0));
        let e = cuts(&[
            (0.0, 6.0),
            (8.0, 9.0),
            (8.5, 10.0),
            (11.0, 15.0),
            (16.0, 17.0),
            (7.0, 7.0),
        ]);
        assert_eq!(run(t, &e), [s(6.0, 8.0), s(10.0, 11.0)]);
        assert!(run(t, &cuts(&[(0.0, 20.0)])).is_empty());
    }

    #[test]
    fn keys_are_linear_and_hold_at_the_ends() {
        let o = Overlay {
            id: 1,
            kind: OverlayKind::Blur {
                shape: BlurShape::Rect,
                strength: 0.5,
            },
            span: Span::new(0.0, 9.0),
            w: 0.1,
            h: 0.1,
            keys: vec![
                PosKey {
                    t: 2.0,
                    x: 0.2,
                    y: 0.4,
                },
                PosKey {
                    t: 4.0,
                    x: 0.6,
                    y: 0.4,
                },
            ],
        };
        assert_eq!(o.center_at(0.0), (0.2, 0.4));
        assert!((o.center_at(3.0).0 - 0.4).abs() < 1e-12);
        assert_eq!(o.center_at(9.0), (0.6, 0.4));
        let json = serde_json::to_string(&o).unwrap();
        assert_eq!(serde_json::from_str::<Overlay>(&json).unwrap(), o);
    }

    #[test]
    fn the_view_stays_inside_the_frame() {
        assert_eq!(view_at(&[], 1.0), (0.0, 0.0, 1.0));
        let k = |t, zoom, x, y| ZoomKey { t, zoom, x, y };
        assert_eq!(view_at(&[k(0.0, 2.0, 0.5, 0.5)], 5.0), (0.25, 0.25, 0.5));
        assert_eq!(view_at(&[k(0.0, 2.0, 0.0, 1.0)], 5.0), (0.0, 0.5, 0.5));
        let (x, _, s) = view_at(&[k(0.0, 1.0, 0.5, 0.5), k(2.0, 3.0, 0.5, 0.5)], 1.0);
        assert!((s - 0.5).abs() < 1e-12 && (x - 0.25).abs() < 1e-12);
    }
}
