//! The timeline: ruler, thumbnail strip with IN, OUT and the cuts, a row per effect, and the
//! scroll bar.

use super::model::{self, Doc, Snap, fmt_len, fmt_time, overlay_name, to_frame};
use super::{Item, Keyed, Selection, tip_above, tip_at};
use crate::theme;
use egui::{
    Align2, Button, Color32, CursorIcon, FontId, Painter, PointerButton, Pos2, Rect, RectAlign,
    Response, RichText, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
    pos2, vec2,
};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use vidcomp_core::{Edit, MediaInfo, Overlay, OverlayKind, Span};
use vidcomp_player::{Frame, Seek};

const RULER: f32 = 24.0;
/// Height of the thumbnail strip, which the user can change; everything else follows it.
pub const STRIP: f32 = 90.0;
pub const STRIP_MIN: f32 = 48.0;
pub const STRIP_MAX: f32 = 240.0;
const BAR: f32 = 22.0;
const GAP: f32 = 5.0;
/// Room left and right of the strip for the IN and OUT handles.
const SIDE: f32 = 16.0;
const HANDLE: f32 = 9.0;
/// The ends of an effect's bar can be taken this far inside and outside of it.
const GRIP: f32 = 8.0;
const GRIP_OUT: f32 = 6.0;
/// Height of the keys' lane at the bottom of a bar.
const LANE: f32 = 11.0;
/// A bar's fade handle keeps this far from the bar's end, where the grip is.
const FADE_INSET: f32 = 16.0;
/// Bars narrower than this have no fade handles.
const FADE_ROOM: f32 = 64.0;
/// Ends of bars snap to other things this near.
const SNAP: f32 = 7.0;
/// Dragging this near to an end of a zoomed-in timeline scrolls it.
const EDGE: f32 = 24.0;
/// How many effects are shown before the rows scroll.
const ROWS_SHOWN: f32 = 4.5;
/// Closest zoom: this many frames over the whole width.
const MIN_FRAMES: f64 = 12.0;

const CUT_FILL: Color32 = Color32::from_rgba_premultiplied(72, 20, 22, 170);
const CUT_LINE: Color32 = theme::ERROR;
const BLUR_BAR: Color32 = Color32::from_rgb(0x2c, 0x4a, 0x78);
const TEXT_BAR: Color32 = Color32::from_rgb(0x57, 0x3f, 0x8c);
const ZOOM_BAR: Color32 = Color32::from_rgb(0x24, 0x5f, 0x58);

/// The visible stretch of time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeView {
    pub start: f64,
    pub span: f64,
}

impl TimeView {
    pub fn all(duration: f64) -> Self {
        Self {
            start: 0.0,
            span: duration.max(0.001),
        }
    }

    pub fn x(self, t: f64, area: Rect) -> f32 {
        area.left() + ((t - self.start) / self.span) as f32 * area.width()
    }

    pub fn t(self, x: f32, area: Rect) -> f64 {
        self.start + f64::from((x - area.left()) / area.width().max(1.0)) * self.span
    }

    fn clamped(mut self, duration: f64, min_span: f64) -> Self {
        let duration = duration.max(0.001);
        self.span = self.span.clamp(min_span.min(duration), duration);
        self.start = self.start.clamp(0.0, duration - self.span);
        self
    }

    /// Shows `factor` times less, with `around` staying where it is.
    pub fn zoomed(self, factor: f64, around: f64, duration: f64, min_span: f64) -> Self {
        let span = (self.span / factor).clamp(min_span.min(duration), duration.max(0.001));
        let at = (around - self.start) / self.span;
        Self {
            start: around - at * span,
            span,
        }
        .clamped(duration, min_span)
    }

    pub fn panned(self, dt: f64, duration: f64) -> Self {
        Self {
            start: self.start + dt,
            ..self
        }
        .clamped(duration, 0.0)
    }

    /// Scrolled just far enough to show `t`; by a page while playing.
    pub fn showing(self, t: f64, page: bool, duration: f64) -> Self {
        if t >= self.start && t <= self.start + self.span {
            return self;
        }
        let start = if page || t < self.start {
            t - self.span * 0.05
        } else {
            t - self.span * 0.95
        };
        Self { start, ..self }.clamped(duration, 0.0)
    }
}

/// Seconds between labelled ruler ticks at least `min_px` apart, and how many small ticks
/// divide them.
pub fn tick_step(seconds_per_point: f64, min_px: f64) -> (f64, u32) {
    const STEPS: [(f64, u32); 19] = [
        (0.05, 5),
        (0.1, 5),
        (0.2, 4),
        (0.5, 5),
        (1.0, 5),
        (2.0, 4),
        (5.0, 5),
        (10.0, 5),
        (15.0, 3),
        (30.0, 6),
        (60.0, 6),
        (120.0, 4),
        (300.0, 5),
        (600.0, 5),
        (900.0, 3),
        (1800.0, 6),
        (3600.0, 6),
        (7200.0, 4),
        (18000.0, 5),
    ];
    let need = seconds_per_point * min_px;
    STEPS
        .iter()
        .copied()
        .find(|(s, _)| *s >= need)
        .unwrap_or(STEPS[STEPS.len() - 1])
}

fn tick_label(t: f64, step: f64) -> String {
    let full = fmt_time(t);
    let drop = if step >= 1.0 {
        4
    } else if step >= 0.1 {
        2
    } else {
        1
    };
    full[..full.len() - drop].to_owned()
}

/// Which part of the strip a press takes hold of.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Grab {
    In,
    Out,
    CutEdge(usize, bool),
    Playhead,
    /// Shift+drag: marks a range, starting here.
    Range(f64),
    ScrollBar,
    /// The start (true) or end of an effect's bar.
    BarEnd(Item, bool),
    /// A whole bar, moved in time with its keys.
    Bar(Item),
    /// The length of the fade at the start (true) or end.
    Fade(Item, bool),
    /// An effect's key, by its index.
    Key(Item, usize),
    /// Only selected something.
    Click,
}

/// Hit test on the strip. IN's handle lies left of its line and OUT's right of it, so both
/// can be taken when they are close; the selected cut goes before its neighbours.
pub fn grab_strip(
    x: f32,
    area: Rect,
    view: TimeView,
    doc: &Doc,
    selected: Option<usize>,
) -> Option<Grab> {
    let xi = view.x(doc.start, area);
    let xo = view.x(doc.end, area);
    if (xi - HANDLE - 1.0..=xi + 3.0).contains(&x) {
        return Some(Grab::In);
    }
    if (xo - 3.0..=xo + HANDLE + 1.0).contains(&x) {
        return Some(Grab::Out);
    }
    let edge = |i: usize, reach: f32| {
        let c = doc.edit.cuts.get(i)?;
        let (a, b) = (
            (view.x(c.start, area) - x).abs(),
            (view.x(c.end, area) - x).abs(),
        );
        (a.min(b) <= reach).then_some(Grab::CutEdge(i, a <= b))
    };
    selected
        .and_then(|i| edge(i, 7.0))
        .or_else(|| (0..doc.edit.cuts.len()).find_map(|i| edge(i, 4.0)))
}

/// Which part of an effect's bar is under the pointer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Part {
    End(bool),
    Fade(bool),
    Key(usize),
    Body,
}

/// Where the fade handles of a bar are, for fades this many points long; `None` when it is too
/// short to have any.
fn fade_handles(bar: Rect, (a, b): (f32, f32)) -> Option<(f32, f32)> {
    (bar.width() >= FADE_ROOM).then(|| {
        (
            bar.left() + a.max(FADE_INSET),
            bar.right() - b.max(FADE_INSET),
        )
    })
}

/// Hit test on the row of a bar. `keys`: where its keys are, if they are shown. Keys have the
/// lower part of the bar for themselves, so one at the very start doesn't hide the grip.
pub fn grab_bar(p: Pos2, bar: Rect, fades: (f32, f32), keys: &[f32]) -> Option<Part> {
    if p.y >= bar.bottom() - LANE {
        let near = |x: &f32| (x - p.x).abs();
        let key = keys
            .iter()
            .enumerate()
            .min_by(|a, b| near(a.1).total_cmp(&near(b.1)))
            .filter(|(_, x)| near(x) <= 7.0);
        if let Some((i, _)) = key {
            return Some(Part::Key(i));
        }
    }
    if p.y <= bar.top() + 10.0
        && let Some((a, b)) = fade_handles(bar, fades)
    {
        let (da, db) = ((p.x - a).abs(), (p.x - b).abs());
        if da.min(db) <= 7.0 {
            return Some(Part::Fade(da <= db));
        }
    }
    if p.x < bar.left() - GRIP_OUT || p.x > bar.right() + GRIP_OUT {
        return None;
    }
    // A short bar keeps a middle to take it by.
    let inside = GRIP.min(bar.width() / 3.0);
    let (a, b) = (p.x - bar.left(), bar.right() - p.x);
    Some(if a.min(b) <= inside {
        Part::End(a <= b)
    } else {
        Part::Body
    })
}

/// How far (in points) a pointer at `x` is into the zone that scrolls the timeline.
fn edge_push(x: f32, area: Rect) -> f32 {
    ((x - area.right() + EDGE).max(0.0) + (x - area.left() - EDGE).min(0.0)).clamp(-80.0, 80.0)
}

/// Heights of the parts that can change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heights {
    pub strip: f32,
    /// One effect's row, and as much of all rows as is shown.
    pub row: f32,
    pub rows: f32,
}

impl Heights {
    /// For a strip `strip` high and `n` effects, in at most `room` points. Without enough
    /// room the rows give way first (they scroll), then the strip.
    pub fn new(strip: f32, n: usize, room: f32) -> Self {
        let mut strip = strip.clamp(STRIP_MIN, STRIP_MAX);
        let row = (strip * 0.3).clamp(25.0, 38.0);
        let full = n as f32 * row;
        let mut rows = full.min(ROWS_SHOWN * row);
        let over = |strip: f32, rows: f32| Self { strip, row, rows }.total() - room;
        rows = (rows - over(strip, rows).max(0.0)).max(full.min(1.5 * row));
        strip = (strip - over(strip, rows).max(0.0)).max(STRIP_MIN);
        Self { strip, row, rows }
    }

    pub fn total(self) -> f32 {
        let rows = if self.rows > 0.0 {
            self.rows + GAP
        } else {
            0.0
        };
        RULER + self.strip + GAP + rows + BAR
    }

    /// The strip height that makes everything `total` high.
    pub fn strip_for(total: f32, n: usize) -> f32 {
        let (mut low, mut high) = (STRIP_MIN, STRIP_MAX);
        for _ in 0..20 {
            let mid = (low + high) / 2.0;
            if Self::new(mid, n, f32::INFINITY).total() < total {
                low = mid;
            } else {
                high = mid;
            }
        }
        // Whole points: nothing to see of the rest, and the settings stay readable.
        ((low + high) / 2.0).round()
    }
}

/// What the timeline draws and changes.
pub struct Track<'a> {
    pub doc: &'a mut Doc,
    pub selection: &'a mut Selection,
    pub keyed: &'a Keyed,
    pub info: &'a MediaInfo,
    pub fps: f64,
    pub t: f64,
    pub playing: bool,
    /// Start of a cut that isn't finished yet.
    pub pending: Option<f64>,
    pub parts: &'a [Span],
    pub thumbs: Arc<Vec<Arc<Frame>>>,
    pub keyframes: Option<Arc<Vec<f64>>>,
    /// Where a lossless cut really starts.
    pub snaps: &'a [Snap],
}

pub struct Timeline {
    view: TimeView,
    drag: Option<Held>,
    /// The edit as it was when the bar, fade or key being dragged was taken.
    before: Option<Edit>,
    /// Where the dragged thing snapped to.
    snapped: Option<f64>,
    /// The middle button is panning.
    panning: bool,
    thumbs: HashMap<u64, TextureHandle>,
    last_t: f64,
    /// Height of the strip as the user set it.
    strip: f32,
    /// How far the effects' rows are scrolled, and the effect last scrolled to.
    scroll: f32,
    shown: Option<Item>,
    /// Timeline height and pointer position when the divider was taken.
    resize: Option<(f32, f32)>,
}

#[derive(Debug, Clone, Copy)]
struct Held {
    grab: Grab,
    origin: Pos2,
    last: Pos2,
    /// The time under the pointer when it was pressed, and the playhead then.
    from: f64,
    playhead: f64,
    moved: bool,
}

struct Areas {
    ruler: Rect,
    strip: Rect,
    /// The visible part of the effects' rows.
    rows: Rect,
    bar: Rect,
    row_h: f32,
}

impl Timeline {
    pub fn new(duration: f64, strip: f32) -> Self {
        Self {
            view: TimeView::all(duration),
            drag: None,
            before: None,
            snapped: None,
            panning: false,
            thumbs: HashMap::new(),
            last_t: 0.0,
            strip: strip.clamp(STRIP_MIN, STRIP_MAX),
            scroll: 0.0,
            shown: None,
            resize: None,
        }
    }

    /// The visible seconds, for the self-test.
    #[cfg(feature = "selftest")]
    pub fn shown(&self) -> [f64; 2] {
        [self.view.start, self.view.start + self.view.span]
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// The strip's height as the user set it, to be remembered.
    pub fn strip(&self) -> f32 {
        self.strip
    }

    /// Height of the timeline when `room` points can be had.
    pub fn height(&self, doc: &Doc, room: f32) -> f32 {
        Heights::new(self.strip, doc.items().len(), room).total()
    }

    /// The line above the timeline at `y`: dragging it changes the timeline's height.
    pub fn divider(&mut self, ui: &egui::Ui, y: f32, room: f32, doc: &Doc) {
        let rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), y - 5.0..=y + 5.0);
        let r = ui.interact(
            rect,
            ui.scope_id().with("timeline divider"),
            Sense::click_and_drag(),
        );
        crate::probe!(ui.ctx(), rect, "ed_divider");
        let n = doc.items().len();
        let held = r.is_pointer_button_down_on();
        let pointer = ui.input(|i| i.pointer.latest_pos());
        if r.double_clicked() {
            self.strip = STRIP;
            self.resize = None;
        } else if held && let Some(p) = pointer {
            let (height, from) = *self.resize.get_or_insert((self.height(doc, room), p.y));
            // The press alone changes nothing, and a double-click starts with one.
            if (p.y - from).abs() > 2.0 {
                let total = (height + from - p.y).min(room);
                self.strip = Heights::strip_for(total, n);
            }
        } else {
            self.resize = None;
        }
        let hot = held || r.hovered();
        if hot {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
        }
        let color = if hot {
            ui.painter()
                .hline(rect.x_range(), y, Stroke::new(2.0, theme::ACCENT_HOVER));
            theme::ACCENT_HOVER
        } else {
            theme::CHECK_BORDER
        };
        let grip = Rect::from_center_size(pos2(rect.center().x, y), vec2(56.0, 9.0));
        ui.painter().rect(
            grip,
            4.5,
            theme::PANEL,
            Stroke::new(1.0, color),
            StrokeKind::Inside,
        );
        for dx in [-8.0, 0.0, 8.0] {
            ui.painter()
                .circle_filled(grip.center() + vec2(dx, 0.0), 1.3, color);
        }
        tip_above(
            r,
            "Drag to make the timeline larger or smaller. Double-click: default size.",
        );
    }

    fn areas(&self, rect: Rect, doc: &Doc) -> Areas {
        let inner = Rect::from_x_y_ranges(rect.left() + SIDE..=rect.right() - SIDE, rect.y_range());
        let band = |top: f32, h: f32| Rect::from_x_y_ranges(inner.x_range(), top..=top + h);
        let h = Heights::new(self.strip, doc.items().len(), rect.height() + 0.5);
        let strip = band(rect.top() + RULER, h.strip);
        Areas {
            ruler: band(rect.top(), RULER),
            strip,
            rows: band(strip.bottom() + GAP, h.rows),
            bar: band(rect.bottom() - BAR, BAR),
            row_h: h.row,
        }
    }

    /// The bar of an effect in row `row`.
    fn bar_rect(&self, a: &Areas, row: usize, span: Span) -> Rect {
        let top = a.rows.top() + row as f32 * a.row_h - self.scroll;
        Rect::from_x_y_ranges(
            self.view.x(span.start, a.strip)..=self.view.x(span.end, a.strip),
            top + 1.0..=top + a.row_h - 2.0,
        )
    }

    /// Lengths of an effect's fades in points.
    fn fade_points(&self, a: &Areas, doc: &Doc, item: Item) -> (f32, f32) {
        let per_second = a.strip.width() / self.view.span as f32;
        let (x, y) = doc.fades(item);
        (x as f32 * per_second, y as f32 * per_second)
    }

    /// The row under `p`.
    fn row_at(&self, a: &Areas, p: Pos2) -> Option<usize> {
        a.rows
            .y_range()
            .contains(p.y)
            .then(|| ((p.y - a.rows.top() + self.scroll) / a.row_h) as usize)
    }

    /// The effect under `p`, and which part of its bar.
    fn bar_at(&self, a: &Areas, k: &Track<'_>, p: Pos2) -> Option<(Item, Option<Part>)> {
        let row = self.row_at(a, p)?;
        let item = *k.doc.items().get(row)?;
        let bar = self.bar_rect(a, row, k.doc.span(item, k.info.duration)?);
        let keys: Vec<f32> = shown_keys(k, item)
            .iter()
            .map(|t| self.view.x(*t, a.strip))
            .collect();
        Some((
            item,
            grab_bar(p, bar, self.fade_points(a, k.doc, item), &keys),
        ))
    }

    /// Keeps the rows' scroll position in range, and brings a newly selected effect into view.
    fn scroll_rows(&mut self, a: &Areas, k: &Track<'_>) {
        let items = k.doc.items();
        let selected = k.selection.item();
        if selected != self.shown {
            self.shown = selected;
            if let Some(row) = items.iter().position(|i| Some(*i) == selected) {
                let top = row as f32 * a.row_h;
                self.scroll = self
                    .scroll
                    .clamp((top + a.row_h - a.rows.height()).min(top), top);
            }
        }
        let most = items.len() as f32 * a.row_h - a.rows.height();
        self.scroll = self.scroll.clamp(0.0, most.max(0.0));
    }

    /// The scroll bar beside the rows, when not all of them fit.
    fn row_scroll_bar(&mut self, ui: &egui::Ui, a: &Areas, k: &Track<'_>) {
        let full = k.doc.items().len() as f32 * a.row_h;
        if full <= a.rows.height() + 0.5 {
            return;
        }
        let track = Rect::from_x_y_ranges(
            a.rows.right() + SIDE - 7.0..=a.rows.right() + SIDE - 2.0,
            a.rows.y_range(),
        );
        let r = ui.interact(
            track.expand2(vec2(2.0, 0.0)),
            ui.scope_id().with("rows scroll"),
            Sense::click_and_drag(),
        );
        let scale = track.height() / full;
        if r.dragged() {
            let most = full - a.rows.height();
            self.scroll = (self.scroll + r.drag_delta().y / scale).clamp(0.0, most);
        }
        let top = track.top() + self.scroll * scale;
        let thumb = Rect::from_x_y_ranges(track.x_range(), top..=top + a.rows.height() * scale);
        ui.painter().rect_filled(track, 2.5, theme::PROGRESS_TRACK);
        let fill = if r.hovered() || r.dragged() {
            theme::MUTED
        } else {
            theme::CHECK_BORDER
        };
        ui.painter().rect_filled(thumb, 2.5, fill);
    }

    /// Says that there are effects above or below the visible rows. A click goes there.
    fn more_rows(&mut self, ui: &egui::Ui, a: &Areas, k: &Track<'_>) {
        let items = k.doc.items();
        let (above, below) = hidden_rows(items.len(), a.row_h, a.rows.height(), self.scroll);
        for (up, rows) in [(true, above), (false, below)] {
            let hidden = items.get(rows).unwrap_or(&[]);
            if hidden.is_empty() {
                continue;
            }
            let painter = ui.painter();
            let font = FontId::proportional(theme::SMALL);
            let galley = painter.layout_no_wrap(more_label(hidden), font, theme::TEXT_BRIGHT);
            let size = vec2(galley.size().x + 32.0, 17.0);
            let y = if up {
                a.rows.top() + size.y / 2.0
            } else {
                a.rows.bottom() - size.y / 2.0
            };
            let rect = Rect::from_center_size(pos2(a.rows.center().x, y), size);
            let id = ui.scope_id().with(("more rows", up));
            let r = ui.interact(rect, id, Sense::click());
            crate::probe_ui!(ui, r, "ed_more:{}", if up { "up" } else { "down" });
            let fill = if r.hovered() {
                theme::ACCENT_HOVER
            } else {
                theme::ACCENT
            };
            painter.rect(
                rect,
                8.5,
                fill,
                Stroke::new(1.0, theme::BG),
                StrokeKind::Outside,
            );
            let c = rect.left_center() + vec2(12.0, 0.0);
            let dy = if up { -2.5 } else { 2.5 };
            painter.line(
                vec![c + vec2(-4.0, -dy), c + vec2(0.0, dy), c + vec2(4.0, -dy)],
                Stroke::new(1.5, theme::TEXT_BRIGHT),
            );
            let at = pos2(rect.left() + 22.0, rect.center().y - galley.size().y / 2.0);
            painter.galley(at, galley, theme::TEXT_BRIGHT);
            if r.clicked() {
                let page = (a.rows.height() - a.row_h).max(a.row_h);
                self.scroll += if up { -page } else { page };
                self.scroll_rows(a, k);
                ui.ctx().request_repaint();
            }
        }
    }

    /// Draws everything and handles the mouse. Returns where the playhead should go.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        k: &mut Track<'_>,
    ) -> Option<(f64, Seek)> {
        let duration = k.info.duration;
        let min_span = model::frame(k.fps) * MIN_FRAMES;
        let a = self.areas(rect, k.doc);
        let r = ui.interact(
            Rect::from_min_max(rect.min, pos2(rect.right(), a.bar.top())),
            ui.scope_id().with("timeline"),
            Sense::click_and_drag(),
        );
        crate::probe!(ui.ctx(), a.strip, "ed_strip");
        crate::probe!(ui.ctx(), a.ruler, "ed_ruler");
        self.scroll_rows(&a, k);

        // The view follows the playhead when something else moved it.
        if (k.t - self.last_t).abs() > 1e-9 && self.drag.is_none() {
            self.view = self.view.showing(k.t, k.playing, duration);
        }
        self.last_t = k.t;

        if let Some(p) = r.hover_pos().filter(|_| r.contains_pointer()) {
            let (d, pinch) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
            let around = self.view.t(p.x, a.strip).clamp(0.0, duration);
            let many = k.doc.items().len() as f32 * a.row_h > a.rows.height() + 0.5;
            if many && pinch == 1.0 && a.rows.y_range().contains(p.y) {
                self.scroll -= d.y;
                self.scroll_rows(&a, k);
            } else if d.y != 0.0 || pinch != 1.0 {
                let f = f64::from(d.y * 0.004).exp() * f64::from(pinch);
                self.view = self.view.zoomed(f, around, duration, min_span);
            }
            if d.x != 0.0 {
                // egui turns Shift+wheel into sideways scrolling.
                let dt = -f64::from(d.x / a.strip.width().max(1.0)) * self.view.span;
                self.view = self.view.panned(dt, duration);
            }
        }
        self.pan(ui, &r, &a, duration);
        let seek = self.mouse(ui, &r, &a, k);
        self.scroll_bar(ui, &a, k, min_span);
        self.row_scroll_bar(ui, &a, k);

        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        self.draw_ruler(&painter, a.ruler);
        self.draw_strip(ui, &painter, a.strip, k);
        self.draw_rows(ui, &painter, &a, k);
        self.draw_playhead(ui, &painter, &r, &a, k);
        self.more_rows(ui, &a, k);
        seek
    }

    /// Dragging with the middle button moves the view.
    fn pan(&mut self, ui: &egui::Ui, r: &Response, a: &Areas, duration: f64) {
        let (pressed, down, delta) = ui.input(|i| {
            (
                i.pointer.button_pressed(PointerButton::Middle),
                i.pointer.button_down(PointerButton::Middle),
                i.pointer.delta().x,
            )
        });
        self.panning = down && (self.panning || (pressed && r.contains_pointer()));
        if self.panning {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            let dt = -f64::from(delta / a.strip.width().max(1.0)) * self.view.span;
            self.view = self.view.panned(dt, duration);
        }
    }

    /// What a press at `p` takes hold of.
    fn hit(&self, a: &Areas, k: &Track<'_>, p: Pos2, shift: bool) -> Option<Grab> {
        if p.y < a.strip.top() {
            return Some(Grab::Playhead);
        }
        if p.y <= a.strip.bottom() + GAP * 0.5 {
            if shift {
                let t = to_frame(self.view.t(p.x, a.strip), k.fps).clamp(0.0, k.info.duration);
                return Some(Grab::Range(t));
            }
            return grab_strip(p.x, a.strip, self.view, k.doc, k.selection.cut())
                .or(Some(Grab::Playhead));
        }
        let (item, part) = self.bar_at(a, k, p)?;
        part.map(|part| match part {
            Part::End(start) => Grab::BarEnd(item, start),
            Part::Fade(start) => Grab::Fade(item, start),
            Part::Key(i) => Grab::Key(item, i),
            Part::Body => Grab::Bar(item),
        })
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        r: &Response,
        a: &Areas,
        k: &mut Track<'_>,
    ) -> Option<(f64, Seek)> {
        let duration = k.info.duration;
        let (down, latest, mods) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.latest_pos(),
                i.modifiers,
            )
        });
        if self.drag.is_none() {
            self.snapped = None;
            if let Some(p) = r.hover_pos().filter(|_| r.contains_pointer())
                && let Some(icon) = self.hit(a, k, p, mods.shift).and_then(|g| cursor(g, false))
                && !self.panning
            {
                ui.ctx().set_cursor_icon(icon);
            }
            if !(r.is_pointer_button_down_on() && down) {
                return None;
            }
            let p = r.interact_pointer_pos().or(latest)?;
            let grab = self.hit(a, k, p, mods.shift).unwrap_or(Grab::Click);
            let mut seek = None;
            self.before = None;
            match grab {
                Grab::CutEdge(i, _) => k.selection.select_cut(i),
                Grab::BarEnd(item, _) | Grab::Bar(item) | Grab::Fade(item, _) => {
                    k.selection.select(Some(item));
                    self.before = Some(k.doc.edit.clone());
                }
                Grab::Key(item, i) => {
                    if let Some(t) = k.doc.key_times(item).get(i) {
                        k.selection.select_key(item, *t);
                    }
                    self.before = Some(k.doc.edit.clone());
                }
                // Beside the bar in its row.
                Grab::Click => {
                    if let Some((item, _)) = self.bar_at(a, k, p) {
                        k.selection.select(Some(item));
                    }
                }
                Grab::Playhead => {
                    seek = Some((self.time_at(p.x, a, k), Seek::Scrub));
                }
                _ => {}
            }
            // What was just taken is in view already.
            self.shown = k.selection.item();
            self.drag = Some(Held {
                grab,
                origin: p,
                last: p,
                from: self.view.t(p.x, a.strip),
                playhead: k.t,
                moved: false,
            });
            return seek;
        }

        let mut held = self.drag?;
        let p = latest.unwrap_or(held.last);
        held.moved |= p.distance(held.origin) > 3.0;
        if let Some(icon) = cursor(held.grab, true) {
            ui.ctx().set_cursor_icon(icon);
        }
        // Near the ends of a zoomed-in timeline, dragging scrolls it along.
        if held.moved
            && down
            && !matches!(held.grab, Grab::Click | Grab::ScrollBar | Grab::Fade(..))
        {
            let push = f64::from(edge_push(p.x, a.strip) / a.strip.width().max(1.0));
            let view = self.view.panned(push * self.view.span * 0.2, duration);
            if view != self.view {
                self.view = view;
                ui.ctx().request_repaint();
            }
        }
        let how = if down { Seek::Scrub } else { Seek::Exact };
        let t = self.time_at(p.x, a, k);
        let mut seek = None;
        if held.moved {
            match held.grab {
                Grab::In => k.doc.start = t.min(k.doc.end - model::frame(k.fps)).max(0.0),
                Grab::Out => {
                    k.doc.end = self
                        .end_at(p.x, a, k)
                        .max(k.doc.start + model::frame(k.fps));
                }
                Grab::CutEdge(i, start) => {
                    k.doc.move_cut_edge(i, start, t, k.fps, duration);
                }
                Grab::BarEnd(..) | Grab::Bar(_) | Grab::Fade(..) | Grab::Key(..) => {
                    let dt = self.view.t(p.x, a.strip) - held.from;
                    self.drag_bar(a, k, held, dt, !mods.alt);
                }
                _ => {}
            }
        }
        // The picture follows the playhead and what is cut. Effects are placed against a
        // playhead that stands still.
        if held.grab == Grab::Playhead
            || (held.moved
                && matches!(
                    held.grab,
                    Grab::In | Grab::Out | Grab::CutEdge(..) | Grab::Range(_)
                ))
        {
            seek = Some((t, how));
        }
        held.last = p;
        self.drag = Some(held);
        if !down {
            self.drag = None;
            self.before = None;
            match held.grab {
                Grab::Range(from) if held.moved => {
                    let to = self.end_at(p.x, a, k);
                    if let Some(i) = k.doc.cut(from, to, k.fps, duration) {
                        k.selection.select_cut(i);
                    }
                }
                // A click on a key goes there.
                Grab::Key(..) if !held.moved => {
                    seek = k.selection.key().map(|t| (t, Seek::Exact));
                }
                // A click on a cut also selects it.
                Grab::Playhead if !held.moved && p.y >= a.strip.top() => {
                    let at = self.view.t(p.x, a.strip);
                    match k.doc.edit.cuts.iter().position(|c| c.contains(at)) {
                        Some(i) => k.selection.select_cut(i),
                        None if k.selection.cut().is_some() => k.selection.select(None),
                        None => {}
                    }
                }
                _ => {}
            }
        }
        seek
    }

    /// Applies dragging a bar, one of its ends, fades or keys by `dt` seconds since it was
    /// taken. Always worked out from how it was then, so nothing adds up on the way.
    fn drag_bar(&mut self, a: &Areas, k: &mut Track<'_>, held: Held, dt: f64, snapping: bool) {
        let duration = k.info.duration;
        let (fps, min) = (k.fps, model::frame(k.fps));
        let Some(before) = &self.before else { return };
        let (Grab::BarEnd(item, _) | Grab::Bar(item) | Grab::Fade(item, _) | Grab::Key(item, _)) =
            held.grab
        else {
            return;
        };
        k.doc.edit.clone_from(before);
        let Some(span) = k.doc.span(item, duration) else {
            return;
        };
        let points = if snapping {
            k.doc.snap_points(item, held.playhead, duration)
        } else {
            Vec::new()
        };
        let reach = f64::from(SNAP / a.strip.width().max(1.0)) * self.view.span;
        self.snapped = None;
        match held.grab {
            Grab::BarEnd(_, start) => {
                let raw = if start { span.start } else { span.end } + dt;
                self.snapped = model::snap(raw, &points, reach);
                let t = self.snapped.unwrap_or_else(|| to_frame(raw, fps));
                let new = if start {
                    Span::new(t.min(span.end - min).max(0.0), span.end)
                } else {
                    Span::new(span.start, t.max(span.start + min).min(duration))
                };
                k.doc.set_span(item, new);
            }
            Grab::Bar(_) => {
                let (snapped, at) = model::snap_move(span, dt, &points, reach);
                self.snapped = at;
                let dt = if at.is_some() {
                    snapped
                } else {
                    to_frame(span.start + dt, fps) - span.start
                };
                k.doc.shift(item, dt, duration);
            }
            Grab::Fade(_, start) => {
                let (x, y) = k.doc.fades(item);
                let twentieth = |v: f64| (v * 20.0).round() / 20.0;
                let new = if start {
                    (twentieth(x + dt).min(span.len() - y).max(0.0), y)
                } else {
                    (x, twentieth(y - dt).min(span.len() - x).max(0.0))
                };
                // Only a zoom with a time of its own has eases.
                k.doc.set_span(item, span);
                k.doc.set_fades(item, new);
            }
            Grab::Key(_, i) => {
                let Some(from) = k.doc.key_times(item).get(i).copied() else {
                    return;
                };
                self.snapped = model::snap(from + dt, &points, reach);
                let t = self.snapped.unwrap_or_else(|| to_frame(from + dt, fps));
                let t = k.doc.move_key(item, i, t, fps, duration);
                k.selection.select_key(item, t);
            }
            _ => {}
        }
    }

    /// The frame under `x`.
    fn time_at(&self, x: f32, a: &Areas, k: &Track<'_>) -> f64 {
        to_frame(self.view.t(x, a.strip), k.fps)
            .clamp(0.0, model::last_frame(k.fps, k.info.duration))
    }

    /// The same for the end of a range, which may be the end of the file.
    fn end_at(&self, x: f32, a: &Areas, k: &Track<'_>) -> f64 {
        let t = to_frame(self.view.t(x, a.strip), k.fps);
        if t > model::last_frame(k.fps, k.info.duration) {
            k.info.duration
        } else {
            t.max(0.0)
        }
    }

    fn scroll_bar(&mut self, ui: &mut egui::Ui, a: &Areas, k: &Track<'_>, min_span: f64) {
        let duration = k.info.duration;
        let small = |t: &str| Button::new(RichText::new(t).size(theme::SMALL));
        let mut x = a.bar.right();
        let mut place = |w: f32| {
            let r = Rect::from_min_size(pos2(x - w, a.bar.top() + 3.0), vec2(w, BAR - 3.0));
            x -= w + 4.0;
            r
        };
        let (plus, fit, minus) = (place(24.0), place(56.0), place(24.0));
        ui.scope(|ui| {
            ui.spacing_mut().button_padding = vec2(4.0, 0.0);
            ui.spacing_mut().interact_size.y = 16.0;
            let around = k.t.clamp(self.view.start, self.view.start + self.view.span);
            // Beside the buttons: above them is the timeline.
            let beside = |r: Response, text: &str| tip_at(r, RectAlign::LEFT, text).clicked();
            if beside(
                ui.put(minus, small("-")),
                "Zoom the timeline out (mouse wheel)",
            ) {
                self.view = self.view.zoomed(0.5, around, duration, min_span);
            }
            if beside(
                ui.put(fit, small("Show all")),
                "Show the whole video on the timeline",
            ) {
                self.view = TimeView::all(duration);
            }
            let r = ui.put(plus, small("+"));
            crate::probe_ui!(ui, r, "ed_timeline:+");
            if beside(r, "Zoom the timeline in (mouse wheel)") {
                self.view = self.view.zoomed(2.0, around, duration, min_span);
            }
        });
        let track = Rect::from_min_max(
            pos2(a.bar.left(), a.bar.top() + 8.0),
            pos2(minus.left() - 10.0, a.bar.bottom() - 5.0),
        );
        let r = ui.interact(
            track.expand2(vec2(0.0, 4.0)),
            ui.scope_id().with("time scroll"),
            Sense::click_and_drag(),
        );
        let whole = TimeView::all(duration);
        let (x0, x1) = (
            whole.x(self.view.start, track),
            whole.x(self.view.start + self.view.span, track),
        );
        if r.is_pointer_button_down_on()
            && let Some(p) = r.interact_pointer_pos()
        {
            let delta = ui.input(|i| i.pointer.delta().x);
            if self.drag.is_none() && !(x0..=x1).contains(&p.x) {
                let dt = whole.t(p.x, track) - (self.view.start + self.view.span / 2.0);
                self.view = self.view.panned(dt, duration);
            } else {
                let dt = f64::from(delta / track.width().max(1.0)) * duration;
                self.view = self.view.panned(dt, duration);
            }
            self.drag.get_or_insert(Held {
                grab: Grab::ScrollBar,
                origin: p,
                last: p,
                from: 0.0,
                playhead: k.t,
                moved: true,
            });
        } else if matches!(self.drag, Some(h) if h.grab == Grab::ScrollBar) {
            self.drag = None;
        }
        let p = ui.painter();
        p.rect_filled(track, 4.0, theme::PROGRESS_TRACK);
        let thumb = Rect::from_x_y_ranges(x0..=x1.max(x0 + 12.0), track.y_range());
        let all = self.view.span >= duration * 0.999;
        let fill = if all {
            theme::HOVER
        } else if r.hovered() || r.is_pointer_button_down_on() {
            theme::MUTED
        } else {
            theme::CHECK_BORDER
        };
        p.rect_filled(thumb, 4.0, fill);
    }

    fn draw_ruler(&self, painter: &Painter, ruler: Rect) {
        let per_point = self.view.span / f64::from(ruler.width().max(1.0));
        let (step, sub) = tick_step(per_point, 74.0);
        let small = step / f64::from(sub);
        let first = (self.view.start / small).floor() as i64;
        let last = ((self.view.start + self.view.span) / small).ceil() as i64;
        for i in first..=last {
            let t = i as f64 * small;
            let x = self.view.x(t, ruler);
            if x < ruler.left() - 0.5 || x > ruler.right() + 0.5 || t < -1e-9 {
                continue;
            }
            let big = i.rem_euclid(i64::from(sub)) == 0;
            let len = if big { 7.0 } else { 3.0 };
            painter.line_segment(
                [
                    pos2(x, ruler.bottom() - 2.0 - len),
                    pos2(x, ruler.bottom() - 2.0),
                ],
                Stroke::new(1.0, if big { theme::MUTED } else { theme::FAINT }),
            );
            if big && x < ruler.right() - 40.0 {
                painter.text(
                    pos2(x + 4.0, ruler.top() + 1.0),
                    Align2::LEFT_TOP,
                    tick_label(t, step),
                    FontId::proportional(theme::SMALL - 0.5),
                    theme::MUTED,
                );
            }
        }
    }

    fn draw_strip(&mut self, ui: &egui::Ui, outer: &Painter, strip: Rect, k: &Track<'_>) {
        let view = self.view;
        let painter = outer.with_clip_rect(strip);
        painter.rect_filled(strip, 0.0, theme::FIELD);
        self.draw_thumbs(ui, &painter, strip, k);

        // Keyframes: where a lossless cut can start.
        if let Some(keys) = &k.keyframes {
            let from = keys.partition_point(|t| *t < view.start);
            let to = keys.partition_point(|t| *t <= view.start + view.span);
            if (to - from) as f32 * 5.0 < strip.width() {
                for t in &keys[from..to] {
                    let x = view.x(*t, strip);
                    painter.line_segment(
                        [pos2(x, strip.bottom() - 7.0), pos2(x, strip.bottom())],
                        Stroke::new(1.5, theme::TURBO),
                    );
                }
            }
        }

        let span_rect = |a: f64, b: f64| {
            Rect::from_x_y_ranges(view.x(a, strip)..=view.x(b, strip), strip.y_range())
        };
        // Outside IN..OUT.
        let shade = theme::BG.gamma_multiply(0.82);
        for (a, b) in [(0.0, k.doc.start), (k.doc.end, k.info.duration)] {
            if b > a {
                let r = span_rect(a, b);
                painter.rect_filled(r, 0.0, shade);
                hatch(&painter, r, theme::FAINT.gamma_multiply(0.45));
            }
        }
        for (i, c) in k.doc.edit.cuts.iter().enumerate() {
            let selected = k.selection.cut() == Some(i);
            self.draw_cut(&painter, strip, *c, selected, false);
        }
        if let Some(from) = k.pending {
            self.draw_cut(&painter, strip, ordered(from, k.t), true, true);
        }
        if let Some(Held {
            grab: Grab::Range(from),
            last,
            moved: true,
            ..
        }) = self.drag
        {
            let to = to_frame(view.t(last.x, strip), k.fps);
            self.draw_cut(&painter, strip, ordered(from, to), true, true);
        }
        // What is kept gets a frame.
        for p in k.parts {
            let r = span_rect(p.start, p.end);
            painter.rect_stroke(r, 0.0, Stroke::new(2.0, theme::ACCENT), StrokeKind::Inside);
        }
        // A lossless part really starts at the keyframe before.
        for s in k.snaps {
            let r = span_rect(s.real, s.wanted);
            painter.rect_filled(r, 0.0, theme::WARN.gamma_multiply(0.35));
            painter.line_segment(
                [r.left_top(), r.left_bottom()],
                Stroke::new(2.0, theme::WARN),
            );
            let x = r.left();
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(x, strip.top()),
                    pos2(x + 8.0, strip.top()),
                    pos2(x, strip.top() + 9.0),
                ],
                theme::WARN,
                Stroke::NONE,
            ));
        }
        for (t, left) in [(k.doc.start, true), (k.doc.end, false)] {
            let x = view.x(t, strip);
            if x < strip.left() - 1.0 || x > strip.right() + 1.0 {
                continue;
            }
            let r = if left {
                Rect::from_x_y_ranges(x - HANDLE..=x, strip.y_range())
            } else {
                Rect::from_x_y_ranges(x..=x + HANDLE, strip.y_range())
            };
            let round = if left {
                egui::CornerRadius {
                    nw: 4,
                    sw: 4,
                    ..Default::default()
                }
            } else {
                egui::CornerRadius {
                    ne: 4,
                    se: 4,
                    ..Default::default()
                }
            };
            outer.rect_filled(r, round, theme::ACCENT_HOVER);
            let c = r.center();
            for dx in [-1.5, 1.5] {
                outer.line_segment(
                    [pos2(c.x + dx, c.y - 7.0), pos2(c.x + dx, c.y + 7.0)],
                    Stroke::new(1.0, Color32::from_white_alpha(190)),
                );
            }
        }
    }

    fn draw_cut(&self, painter: &Painter, strip: Rect, c: Span, selected: bool, pending: bool) {
        let r = Rect::from_x_y_ranges(
            self.view.x(c.start, strip)..=self.view.x(c.end, strip),
            strip.y_range(),
        );
        painter.rect_filled(r, 0.0, CUT_FILL);
        hatch(painter, r, CUT_LINE.gamma_multiply(0.4));
        let width = if selected { 2.0 } else { 1.0 };
        let line = if pending { theme::WARN } else { CUT_LINE };
        painter.rect_stroke(r, 0.0, Stroke::new(width, line), StrokeKind::Inside);
        let label = format!("-{}", fmt_len(c.len()));
        let font = FontId::proportional(theme::SMALL);
        let galley = painter.layout_no_wrap(label, font, Color32::WHITE);
        if r.width() > galley.size().x + 14.0 {
            let back = Rect::from_center_size(r.center(), galley.size() + vec2(10.0, 4.0));
            painter.rect_filled(back, 4.0, Color32::from_black_alpha(170));
            painter.galley(back.min + vec2(5.0, 2.0), galley, Color32::WHITE);
        }
        if selected && !pending {
            for x in [r.left() + 3.5, r.right() - 3.5] {
                painter.rect_filled(
                    Rect::from_center_size(pos2(x, r.center().y), vec2(3.0, 18.0)),
                    1.5,
                    Color32::WHITE,
                );
            }
        }
    }

    fn draw_thumbs(&mut self, ui: &egui::Ui, painter: &Painter, strip: Rect, k: &Track<'_>) {
        let Some(first) = k.thumbs.first() else {
            return;
        };
        for f in k.thumbs.iter() {
            self.thumbs.entry(f.time.to_bits()).or_insert_with(|| {
                let size = [f.width as usize, f.height as usize];
                let pixels = f
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| Color32::from_rgb(p[0], p[1], p[2]))
                    .collect();
                ui.ctx().load_texture(
                    "thumbnail",
                    egui::ColorImage::new(size, pixels),
                    TextureOptions::LINEAR,
                )
            });
        }
        let aspect = first.width.max(1) as f32 / first.height.max(1) as f32;
        let w = (strip.height() * aspect).max(20.0);
        // Counted from the start of the video, so scrolling moves the pictures along.
        let zero = self.view.x(0.0, strip);
        let mut i = ((strip.left() - zero) / w).floor();
        loop {
            let x = zero + i * w;
            if x > strip.right() || x > self.view.x(k.info.duration, strip) {
                break;
            }
            let t = self.view.t(x + w / 2.0, strip);
            if let Some(f) = nearest(&k.thumbs, t)
                && let Some(tex) = self.thumbs.get(&f.time.to_bits())
            {
                painter.image(
                    tex.id(),
                    Rect::from_min_size(pos2(x, strip.top()), vec2(w, strip.height())),
                    Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            i += 1.0;
        }
    }

    fn draw_rows(&self, ui: &egui::Ui, outer: &Painter, a: &Areas, k: &Track<'_>) {
        let room = Rect::from_x_y_ranges(
            a.strip.left() - 7.0..=a.strip.right() + 7.0,
            a.rows.y_range(),
        );
        let painter = outer.with_clip_rect(room);
        let pointer = ui.input(|i| i.pointer.hover_pos());
        let under = match self.drag {
            Some(_) => None,
            None => pointer
                .filter(|p| room.contains(*p))
                .and_then(|p| self.bar_at(a, k, p)),
        };
        for (row, item) in k.doc.items().into_iter().enumerate() {
            let Some(span) = k.doc.span(item, k.info.duration) else {
                continue;
            };
            let (name, tint) = match item {
                Item::Overlay(id) => match k.doc.overlay(id) {
                    Some(o) => (
                        bar_label(o),
                        match o.kind {
                            OverlayKind::Blur { .. } => BLUR_BAR,
                            OverlayKind::Text { .. } => TEXT_BAR,
                        },
                    ),
                    None => continue,
                },
                Item::Zoom => ("Zoom".to_owned(), ZOOM_BAR),
            };
            let bar = self.bar_rect(a, row, span);
            if !bar.intersects(room) {
                continue;
            }
            crate::probe!(ui.ctx(), bar, "ed_row{row}");
            let selected = k.selection.item() == Some(item);
            let part = under.filter(|(i, _)| *i == item).map(|(_, part)| part);
            self.draw_bar(&painter, a, k, item, bar, tint, selected, part.is_some());

            // The name keeps clear of the keys' lane and starts where the bar can be seen.
            let keys = shown_keys(k, item);
            let below = if keys.is_empty() { 0.0 } else { LANE - 2.0 };
            // Past the fade handle, and past a fade if that leaves room for it.
            let font = FontId::proportional(theme::SMALL);
            let name = painter.layout_no_wrap(name, font, Color32::PLACEHOLDER);
            let fade = self.fade_points(a, k.doc, item).0 * 0.8;
            let mut from = bar.left().max(a.strip.left()) + FADE_INSET + 8.0;
            if bar.left() + fade > from && bar.left() + fade + name.size().x + 30.0 < bar.right() {
                from = bar.left() + fade;
            }
            let text = if selected {
                theme::TEXT_BRIGHT
            } else {
                theme::TEXT
            };
            painter
                .with_clip_rect(bar.shrink2(vec2(GRIP, 0.0)).intersect(painter.clip_rect()))
                .galley(
                    pos2(from, bar.center().y - (below + name.size().y) / 2.0),
                    name,
                    text,
                );
            for (i, t) in keys.into_iter().enumerate() {
                let c = pos2(self.view.x(t, a.strip), bar.bottom() - 5.5);
                let picked = selected && k.selection.key().is_some_and(|s| (s - t).abs() < 1e-6);
                let hot = part == Some(Some(Part::Key(i)));
                let fill = if picked {
                    theme::TURBO
                } else if span.contains(t) || t == span.end {
                    theme::TEXT_BRIGHT
                } else {
                    // Outside the bar it only says where a movement comes from.
                    theme::MUTED
                };
                diamond(&painter, c, if picked || hot { 5.5 } else { 4.5 }, fill);
            }
        }
    }

    /// An effect's bar with its grips and fades.
    #[allow(clippy::too_many_arguments)]
    fn draw_bar(
        &self,
        painter: &Painter,
        a: &Areas,
        k: &Track<'_>,
        item: Item,
        bar: Rect,
        tint: Color32,
        selected: bool,
        hovered: bool,
    ) {
        let (fill, line) = if selected {
            (tint.gamma_multiply(1.0), theme::ACCENT_HOVER)
        } else if hovered {
            (tint.gamma_multiply(0.85), theme::MUTED)
        } else {
            (tint.gamma_multiply(0.65), theme::CHECK_BORDER)
        };
        painter.rect_filled(bar, 4.0, fill);
        let fades = self.fade_points(a, k.doc, item);
        // A fade cuts the corner off: as high as the bar is, as visible is the effect.
        let slope = |x: f32, length: f32, side: f32| {
            if length < 1.0 {
                return;
            }
            let (corner, foot) = (
                pos2(x + side * length, bar.top()),
                pos2(x + side, bar.bottom() - 1.0),
            );
            painter.add(Shape::convex_polygon(
                vec![pos2(x, bar.top()), corner, foot],
                theme::BG.gamma_multiply(0.72),
                Stroke::NONE,
            ));
            painter.line_segment([foot, corner], Stroke::new(1.0, theme::MUTED));
        };
        slope(bar.left(), fades.0, 1.0);
        slope(bar.right(), fades.1, -1.0);
        let width = if selected { 1.5 } else { 1.0 };
        painter.rect_stroke(bar, 4.0, Stroke::new(width, line), StrokeKind::Inside);

        let grip = (GRIP - 1.0).min(bar.width() / 3.0);
        for left in [true, false] {
            let x = if left { bar.left() } else { bar.right() - grip };
            let r = Rect::from_x_y_ranges(x..=x + grip, bar.y_range());
            let round = if left {
                egui::CornerRadius {
                    nw: 4,
                    sw: 4,
                    ..Default::default()
                }
            } else {
                egui::CornerRadius {
                    ne: 4,
                    se: 4,
                    ..Default::default()
                }
            };
            painter.rect_filled(r, round, line);
            if grip >= 5.0 {
                let c = r.center();
                painter.line_segment(
                    [c - vec2(0.0, 4.5), c + vec2(0.0, 4.5)],
                    Stroke::new(1.5, Color32::from_white_alpha(200)),
                );
            }
        }
        if (selected || hovered)
            && let Some((x0, x1)) = fade_handles(bar, fades)
        {
            if selected {
                let handle =
                    |x: f32| Rect::from_center_size(pos2(x, bar.top() + 3.5), Vec2::splat(4.0));
                crate::probe!(painter.ctx(), handle(x0), "ed_fade_in");
                crate::probe!(painter.ctx(), handle(x1), "ed_fade_out");
            }
            for x in [x0, x1] {
                painter.circle(
                    pos2(x, bar.top() + 3.5),
                    3.5,
                    Color32::WHITE,
                    Stroke::new(1.0, theme::BG),
                );
            }
        }
    }

    /// What the tag at the playhead's height says while something of a bar is dragged.
    fn drag_tag(&self, k: &Track<'_>) -> Option<(f64, String)> {
        let held = self.drag.filter(|h| h.moved)?;
        let span = |item| k.doc.span(item, k.info.duration);
        match held.grab {
            Grab::BarEnd(item, start) => {
                let s = span(item)?;
                let t = if start { s.start } else { s.end };
                Some((t, format!("{} · {}", fmt_time(t), fmt_len(s.len()))))
            }
            Grab::Bar(item) => span(item).map(|s| (s.start, fmt_time(s.start))),
            Grab::Fade(item, start) => {
                let (s, (x, y)) = (span(item)?, k.doc.fades(item));
                let what = if item == Item::Zoom { "Ease" } else { "Fade" };
                Some(if start {
                    (s.start + x, format!("{what} in {x:.2} s"))
                } else {
                    (s.end - y, format!("{what} out {y:.2} s"))
                })
            }
            Grab::Key(..) => k.selection.key().map(|t| (t, fmt_time(t))),
            _ => None,
        }
    }

    fn draw_playhead(
        &self,
        ui: &egui::Ui,
        painter: &Painter,
        r: &Response,
        a: &Areas,
        k: &Track<'_>,
    ) {
        let bottom = a.strip.bottom().max(a.rows.bottom());
        // The time under the mouse.
        if let Some(p) = r.hover_pos().filter(|p| {
            r.contains_pointer() && self.drag.is_none() && a.strip.y_range().contains(p.y)
        }) {
            let t = self.time_at(p.x, a, k);
            painter.line_segment(
                [pos2(p.x, a.strip.top()), pos2(p.x, a.strip.bottom())],
                Stroke::new(1.0, Color32::from_white_alpha(90)),
            );
            time_tag(painter, p.x, a, &fmt_time(t), theme::HOVER);
        }
        if let Some(t) = self.snapped {
            let x = self.view.x(t, a.strip);
            painter.line_segment(
                [pos2(x, a.strip.top()), pos2(x, a.rows.bottom())],
                Stroke::new(1.5, theme::TURBO),
            );
        }
        if let Some((t, text)) = self.drag_tag(k) {
            time_tag(painter, self.view.x(t, a.strip), a, &text, theme::ACCENT);
        }
        let x = self.view.x(k.t, a.strip);
        if x < a.strip.left() - 1.0 || x > a.strip.right() + 1.0 {
            return;
        }
        crate::probe!(
            ui.ctx(),
            Rect::from_center_size(pos2(x, a.ruler.bottom() - 6.0), Vec2::splat(4.0)),
            "ed_playhead"
        );
        painter.line_segment(
            [pos2(x, a.ruler.bottom() - 3.0), pos2(x, bottom)],
            Stroke::new(3.0, Color32::from_black_alpha(140)),
        );
        painter.line_segment(
            [pos2(x, a.ruler.bottom() - 3.0), pos2(x, bottom)],
            Stroke::new(1.5, Color32::WHITE),
        );
        let y = a.ruler.bottom();
        painter.add(Shape::convex_polygon(
            vec![
                pos2(x - 7.0, y - 14.0),
                pos2(x + 7.0, y - 14.0),
                pos2(x + 7.0, y - 7.0),
                pos2(x, y),
                pos2(x - 7.0, y - 7.0),
            ],
            Color32::WHITE,
            Stroke::new(1.0, theme::BG),
        ));
        let follows = matches!(
            self.drag,
            Some(Held {
                grab: Grab::Playhead | Grab::In | Grab::Out | Grab::CutEdge(..) | Grab::Range(_),
                moved: true,
                ..
            })
        );
        if follows {
            time_tag(painter, x, a, &fmt_time(k.t), theme::ACCENT);
        }
    }
}

/// The rows that are more than half hidden above and below the visible stretch.
fn hidden_rows(n: usize, row: f32, height: f32, scroll: f32) -> (Range<usize>, Range<usize>) {
    let middle = |i: usize| (i as f32 + 0.5) * row - scroll;
    let first = (0..n).find(|i| middle(*i) >= 0.0).unwrap_or(n);
    let end = (first..n).find(|i| middle(*i) > height).unwrap_or(n);
    (0..first, end..n)
}

/// "3 more", with the zoom by its name: there is only one.
fn more_label(hidden: &[Item]) -> String {
    match (hidden.contains(&Item::Zoom), hidden.len()) {
        (true, 1) => "Zoom".into(),
        (true, n) => format!("Zoom and {} more", n - 1),
        (false, n) => format!("{n} more"),
    }
}

/// The pointer over something, or dragging it.
fn cursor(grab: Grab, held: bool) -> Option<CursorIcon> {
    match grab {
        Grab::In | Grab::Out | Grab::CutEdge(..) | Grab::BarEnd(..) | Grab::Fade(..) => {
            Some(CursorIcon::ResizeHorizontal)
        }
        Grab::Bar(_) | Grab::Key(..) if held => Some(CursorIcon::Grabbing),
        Grab::Bar(_) => Some(CursorIcon::Grab),
        Grab::Key(..) => Some(CursorIcon::PointingHand),
        _ => None,
    }
}

/// The keys to show: without keyframes the one key's time means nothing.
fn shown_keys(k: &Track<'_>, item: Item) -> Vec<f64> {
    if k.keyed.on(k.doc, item) {
        k.doc.key_times(item)
    } else {
        Vec::new()
    }
}

fn bar_label(o: &Overlay) -> String {
    if o.opacity < 0.995 {
        format!("{} · {:.0}%", overlay_name(o), o.opacity * 100.0)
    } else {
        overlay_name(o)
    }
}

fn diamond(painter: &Painter, c: Pos2, r: f32, fill: Color32) {
    painter.add(Shape::convex_polygon(
        vec![
            c - vec2(0.0, r),
            c + vec2(r, 0.0),
            c + vec2(0.0, r),
            c - vec2(r, 0.0),
        ],
        fill,
        Stroke::new(1.0, theme::BG),
    ));
}

fn time_tag(painter: &Painter, x: f32, a: &Areas, text: &str, fill: Color32) {
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::proportional(theme::SMALL),
        theme::TEXT_BRIGHT,
    );
    let size = galley.size() + vec2(10.0, 2.0);
    let left = (x + 9.0).min(a.strip.right() - size.x).max(a.strip.left());
    let rect = Rect::from_min_size(pos2(left, a.ruler.top()), size);
    painter.rect_filled(rect, 4.0, fill);
    painter.galley(rect.min + vec2(5.0, 1.0), galley, theme::TEXT_BRIGHT);
}

fn ordered(a: f64, b: f64) -> Span {
    Span::new(a.min(b), a.max(b))
}

fn nearest(thumbs: &[Arc<Frame>], t: f64) -> Option<&Arc<Frame>> {
    let i = thumbs.partition_point(|f| f.time < t);
    match (i.checked_sub(1).and_then(|p| thumbs.get(p)), thumbs.get(i)) {
        (Some(a), Some(b)) => Some(if t - a.time <= b.time - t { a } else { b }),
        (a, b) => a.or(b),
    }
}

/// Slanted lines over `r`: "this is gone".
fn hatch(painter: &Painter, r: Rect, color: Color32) {
    let clip = r.intersect(painter.clip_rect());
    if !clip.is_positive() {
        return;
    }
    let p = painter.with_clip_rect(clip);
    let h = r.height();
    // Anchored to the window, so the lines stand still while an edge is dragged.
    let mut x = ((clip.left() - h) / 9.0).floor() * 9.0;
    while x < clip.right() {
        p.line_segment(
            [pos2(x, r.bottom()), pos2(x + h, r.top())],
            Stroke::new(1.0, color),
        );
        x += 9.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::from_min_size(pos2(100.0, 0.0), vec2(1000.0, 50.0))
    }

    #[test]
    fn times_and_positions_map_both_ways() {
        let v = TimeView {
            start: 5.0,
            span: 10.0,
        };
        assert_eq!(v.x(5.0, area()), 100.0);
        assert_eq!(v.x(15.0, area()), 1100.0);
        assert!((v.t(600.0, area()) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn zooming_keeps_the_time_under_the_pointer() {
        let v = TimeView::all(20.0);
        let z = v.zoomed(2.0, 5.0, 20.0, 0.2);
        assert_eq!(z.span, 10.0);
        assert!((z.x(5.0, area()) - v.x(5.0, area())).abs() < 0.01);
        // Never closer than the limit, never wider than the video.
        assert_eq!(v.zoomed(1e6, 5.0, 20.0, 0.2).span, 0.2);
        assert_eq!(z.zoomed(0.01, 5.0, 20.0, 0.2), v);
        // A video shorter than the limit.
        assert_eq!(TimeView::all(0.1).zoomed(2.0, 0.0, 0.1, 0.2).span, 0.1);
        assert_eq!(z.panned(100.0, 20.0).start, 10.0);
        assert_eq!(z.panned(-100.0, 20.0).start, 0.0);
    }

    #[test]
    fn the_view_follows_the_playhead() {
        let v = TimeView {
            start: 0.0,
            span: 10.0,
        };
        assert_eq!(v.showing(5.0, false, 60.0), v);
        assert!((v.showing(10.5, false, 60.0).start - 1.0).abs() < 1e-9);
        assert!((v.showing(10.5, true, 60.0).start - 10.0).abs() < 1e-9);
        assert_eq!(v.showing(60.0, true, 60.0).start, 50.0);
    }

    #[test]
    fn ticks_are_round_and_far_enough_apart() {
        for per_point in [0.0001, 0.001, 0.02, 0.3, 5.0] {
            let (step, _) = tick_step(per_point, 74.0);
            assert!(step / per_point >= 74.0, "{per_point}: {step}");
        }
        assert_eq!(tick_step(20.0 / 1000.0, 74.0).0, 2.0);
        assert_eq!(tick_label(65.0, 5.0), "1:05");
        assert_eq!(tick_label(65.5, 0.5), "1:05.5");
        assert_eq!(tick_label(0.05, 0.05), "0:00.05");
    }

    #[test]
    fn handles_are_found_where_they_are_drawn() {
        let mut d = Doc {
            start: 2.0,
            end: 18.0,
            edit: Edit::default(),
        };
        d.edit.cuts = vec![Span::new(5.0, 8.0), Span::new(8.1, 10.0)];
        let v = TimeView::all(20.0);
        let at = |t: f64, dx: f32, sel| grab_strip(v.x(t, area()) + dx, area(), v, &d, sel);
        assert_eq!(at(2.0, -5.0, None), Some(Grab::In));
        assert_eq!(at(18.0, 5.0, None), Some(Grab::Out));
        assert_eq!(at(5.0, 2.0, None), Some(Grab::CutEdge(0, true)));
        assert_eq!(at(8.0, 0.0, None), Some(Grab::CutEdge(0, false)));
        // Two edges 5 points apart: the selected cut's wins.
        assert_eq!(at(8.0, 0.0, Some(1)), Some(Grab::CutEdge(1, true)));
        assert_eq!(at(6.5, 0.0, None), None);
        assert_eq!(at(13.0, 0.0, Some(9)), None);
    }

    #[test]
    fn bars_have_grips_fades_keys_and_a_middle() {
        let bar = Rect::from_min_size(pos2(16.0, 100.0), vec2(400.0, 25.0));
        let at = |x: f32, y: f32| grab_bar(pos2(x, y), bar, (0.0, 80.0), &[16.0, 200.0]);
        // The left end can be taken from outside, also where the timeline begins.
        assert_eq!(at(11.0, 105.0), Some(Part::End(true)));
        assert_eq!(at(24.0, 112.0), Some(Part::End(true)));
        assert_eq!(at(415.0, 112.0), Some(Part::End(false)));
        assert_eq!(at(9.0, 105.0), None);
        // A key on the start only has the lane at the bottom.
        assert_eq!(at(17.0, 120.0), Some(Part::Key(0)));
        assert_eq!(at(203.0, 120.0), Some(Part::Key(1)));
        assert_eq!(at(203.0, 108.0), Some(Part::Body));
        // Fades: beside the grip when there is none yet, else where it ends.
        assert_eq!(at(33.0, 102.0), Some(Part::Fade(true)));
        assert_eq!(at(336.0, 102.0), Some(Part::Fade(false)));
        assert_eq!(at(336.0, 112.0), Some(Part::Body));
        // A very short bar still has all three.
        let short = Rect::from_min_size(pos2(50.0, 0.0), vec2(9.0, 25.0));
        let at = |x: f32| grab_bar(pos2(x, 5.0), short, (0.0, 0.0), &[]);
        assert_eq!(
            [at(51.0), at(54.5), at(58.0)],
            [
                Some(Part::End(true)),
                Some(Part::Body),
                Some(Part::End(false))
            ]
        );
    }

    #[test]
    fn the_timeline_takes_the_height_it_is_given() {
        const MUCH: f32 = 1000.0;
        let h = Heights::new(STRIP, 0, MUCH);
        assert_eq!((h.strip, h.rows), (STRIP, 0.0));
        // Rows are added below without squeezing anything, up to a point.
        let three = Heights::new(STRIP, 3, MUCH);
        assert_eq!((three.strip, three.rows), (STRIP, 3.0 * three.row));
        let many = Heights::new(STRIP, 20, MUCH);
        assert_eq!((many.row, many.rows), (three.row, ROWS_SHOWN * three.row));
        // Little room: first the rows scroll, then the strip shrinks, never below its minimum.
        let tight = Heights::new(STRIP, 4, many.total() - 60.0);
        assert!(tight.strip == STRIP && tight.rows < 4.0 * tight.row);
        let tiny = Heights::new(STRIP_MAX, 4, 60.0);
        assert_eq!(tiny.strip, STRIP_MIN);
        assert!(tiny.rows > tiny.row);
        // Dragging the divider finds the strip for a height.
        for (strip, n) in [(60.0, 0), (90.0, 2), (200.0, 9)] {
            let total = Heights::new(strip, n, MUCH).total();
            assert!((Heights::strip_for(total, n) - strip).abs() <= 1.0);
        }
        assert_eq!(Heights::strip_for(0.0, 1), STRIP_MIN);
        assert_eq!(Heights::strip_for(9999.0, 1), STRIP_MAX);
    }

    #[test]
    fn hidden_rows_are_counted() {
        // 10 rows of 20 points, 70 points of them visible.
        assert_eq!(hidden_rows(10, 20.0, 70.0, 0.0), (0..0, 4..10));
        assert_eq!(hidden_rows(10, 20.0, 70.0, 35.0), (0..2, 5..10));
        assert_eq!(hidden_rows(10, 20.0, 70.0, 130.0), (0..6, 10..10));
        assert_eq!(hidden_rows(3, 20.0, 60.0, 0.0), (0..0, 3..3));
        assert_eq!(hidden_rows(0, 20.0, 0.0, 0.0), (0..0, 0..0));
        assert_eq!(more_label(&[Item::Zoom]), "Zoom");
        assert_eq!(
            more_label(&[Item::Overlay(1), Item::Zoom]),
            "Zoom and 1 more"
        );
        assert_eq!(more_label(&[Item::Overlay(1); 3]), "3 more");
    }

    #[test]
    fn dragging_near_an_end_scrolls() {
        assert_eq!(edge_push(600.0, area()), 0.0);
        assert_eq!(edge_push(1090.0, area()), 14.0);
        assert_eq!(edge_push(95.0, area()), -29.0);
        assert_eq!(edge_push(5000.0, area()), 80.0);
    }

    #[test]
    fn the_nearest_thumbnail() {
        let f = |time| {
            Arc::new(Frame {
                time,
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            })
        };
        let v = [f(0.0), f(2.0), f(4.0)];
        let n = |t| nearest(&v, t).map(|f| f.time);
        assert_eq!(
            (n(-1.0), n(0.9), n(1.1), n(9.0)),
            (Some(0.0), Some(0.0), Some(2.0), Some(4.0))
        );
        assert!(nearest(&[], 1.0).is_none());
    }
}
