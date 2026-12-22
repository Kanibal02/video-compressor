//! The timeline: ruler, thumbnail strip with IN, OUT and the cuts, a row per effect, and the
//! scroll bar.

use super::model::{self, Doc, Snap, fmt_len, fmt_time, overlay_name, to_frame};
use super::{Item, Keyed, Selection};
use crate::theme;
use egui::{
    Align2, Button, Color32, CursorIcon, FontId, Painter, Pos2, Rect, Response, RichText, Sense,
    Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2, pos2, vec2,
};
use std::collections::HashMap;
use std::sync::Arc;
use vidcomp_core::{MediaInfo, Span};
use vidcomp_player::{Frame, Seek};

const RULER: f32 = 22.0;
const STRIP: f32 = 56.0;
const BAR: f32 = 22.0;
const GAP: f32 = 5.0;
/// Room left and right of the strip for the IN and OUT handles.
const SIDE: f32 = 14.0;
const HANDLE: f32 = 9.0;
/// Closest zoom: this many frames over the whole width.
const MIN_FRAMES: f64 = 12.0;

const CUT_FILL: Color32 = Color32::from_rgba_premultiplied(72, 20, 22, 170);
const CUT_LINE: Color32 = theme::ERROR;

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
    Pan,
    ScrollBar,
    /// The start (true) or end of an effect's time.
    SpanEnd(u32, bool),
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
    thumbs: HashMap<u64, TextureHandle>,
    last_t: f64,
}

#[derive(Debug, Clone, Copy)]
struct Held {
    grab: Grab,
    origin: Pos2,
    last: Pos2,
    moved: bool,
}

struct Areas {
    ruler: Rect,
    strip: Rect,
    rows: Rect,
    bar: Rect,
    row_h: f32,
}

fn row_height(rows: usize) -> f32 {
    (90.0 / rows.max(1) as f32).clamp(11.0, 20.0)
}

fn row_count(doc: &Doc) -> usize {
    doc.edit.overlays.len() + usize::from(!doc.edit.zoom.is_empty())
}

/// Height the timeline needs.
pub fn height(doc: &Doc) -> f32 {
    let n = row_count(doc);
    let rows = if n == 0 {
        0.0
    } else {
        n as f32 * row_height(n) + GAP
    };
    RULER + STRIP + GAP + rows + BAR
}

impl Timeline {
    pub fn new(duration: f64) -> Self {
        Self {
            view: TimeView::all(duration),
            drag: None,
            thumbs: HashMap::new(),
            last_t: 0.0,
        }
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    fn areas(&self, rect: Rect, doc: &Doc) -> Areas {
        let inner = Rect::from_x_y_ranges(rect.left() + SIDE..=rect.right() - SIDE, rect.y_range());
        let band = |top: f32, h: f32| Rect::from_x_y_ranges(inner.x_range(), top..=top + h);
        let n = row_count(doc);
        let strip = band(rect.top() + RULER, STRIP);
        Areas {
            ruler: band(rect.top(), RULER),
            strip,
            rows: band(strip.bottom() + GAP, n as f32 * row_height(n)),
            bar: band(rect.bottom() - BAR, BAR),
            row_h: row_height(n),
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

        // The view follows the playhead when something else moved it.
        if (k.t - self.last_t).abs() > 1e-9 && self.drag.is_none() {
            self.view = self.view.showing(k.t, k.playing, duration);
        }
        self.last_t = k.t;

        if let Some(p) = r.hover_pos().filter(|_| r.contains_pointer()) {
            let (d, pinch) = ui.input(|i| (i.smooth_scroll_delta(), i.zoom_delta()));
            let around = self.view.t(p.x, a.strip).clamp(0.0, duration);
            if d.y != 0.0 || pinch != 1.0 {
                let f = f64::from(d.y * 0.004).exp() * f64::from(pinch);
                self.view = self.view.zoomed(f, around, duration, min_span);
            }
            if d.x != 0.0 {
                // egui turns Shift+wheel into sideways scrolling.
                let dt = -f64::from(d.x / a.strip.width().max(1.0)) * self.view.span;
                self.view = self.view.panned(dt, duration);
            }
        }
        let seek = self.mouse(ui, &r, &a, k);
        self.scroll_bar(ui, &a, k, min_span);

        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        self.draw_ruler(&painter, a.ruler);
        self.draw_strip(ui, &painter, a.strip, k);
        self.draw_rows(ui, &painter, &a, k);
        self.draw_playhead(ui, &painter, &r, &a, k);
        seek
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        r: &Response,
        a: &Areas,
        k: &mut Track<'_>,
    ) -> Option<(f64, Seek)> {
        let duration = k.info.duration;
        let (down, latest, shift) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.latest_pos(),
                i.modifiers.shift,
            )
        });
        let head = Rect::from_center_size(
            pos2(self.view.x(k.t, a.strip), a.ruler.bottom() - 6.0),
            vec2(16.0, 14.0),
        );
        let hit = |view: TimeView, k: &Track<'_>, p: Pos2| -> Option<Grab> {
            if head.contains(p) {
                return Some(Grab::Playhead);
            }
            if p.y < a.strip.top() {
                return Some(Grab::Pan);
            }
            if p.y <= a.strip.bottom() + GAP * 0.5 {
                if shift {
                    let t = to_frame(view.t(p.x, a.strip), k.fps).clamp(0.0, duration);
                    return Some(Grab::Range(t));
                }
                return grab_strip(p.x, a.strip, view, k.doc, k.selection.cut())
                    .or(Some(Grab::Playhead));
            }
            let row = ((p.y - a.rows.top()) / a.row_h).floor();
            if row < 0.0 {
                return None;
            }
            let o = k.doc.edit.overlays.get(row as usize)?;
            let (x0, x1) = (view.x(o.span.start, a.strip), view.x(o.span.end, a.strip));
            if (p.x - x0).abs() <= 6.0 {
                Some(Grab::SpanEnd(o.id, true))
            } else if (p.x - x1).abs() <= 6.0 {
                Some(Grab::SpanEnd(o.id, false))
            } else {
                None
            }
        };
        let mut seek = None;
        if self.drag.is_none() {
            if let Some(p) = r.hover_pos().filter(|_| r.contains_pointer()) {
                match hit(self.view, k, p) {
                    Some(Grab::In | Grab::Out | Grab::CutEdge(..) | Grab::SpanEnd(..)) => {
                        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                    }
                    Some(Grab::Pan) => ui.ctx().set_cursor_icon(CursorIcon::Grab),
                    _ => {}
                }
            }
            if !(r.is_pointer_button_down_on() && down) {
                return None;
            }
            let p = r.interact_pointer_pos().or(latest)?;
            // Diamonds lie on the bars, also on their ends: they come first.
            let grab = if let Some((item, t)) = self.key_under(a, k, p) {
                k.selection.select_key(item, t);
                seek = Some((t, Seek::Exact));
                Grab::Click
            } else {
                hit(self.view, k, p).unwrap_or(Grab::Click)
            };
            match grab {
                Grab::CutEdge(i, _) => k.selection.select_cut(i),
                Grab::SpanEnd(id, _) => k.selection.select(Some(Item::Overlay(id))),
                Grab::Click if seek.is_none() && p.y >= a.rows.top() => {
                    let row = ((p.y - a.rows.top()) / a.row_h) as usize;
                    match k.doc.edit.overlays.get(row) {
                        Some(o) => k.selection.select(Some(Item::Overlay(o.id))),
                        None if row < row_count(k.doc) => k.selection.select(Some(Item::Zoom)),
                        None => {}
                    }
                }
                Grab::Playhead => {
                    seek = Some((self.time_at(p.x, a, k), Seek::Scrub));
                }
                _ => {}
            }
            self.drag = Some(Held {
                grab,
                origin: p,
                last: p,
                moved: false,
            });
            return seek;
        }

        let mut held = self.drag?;
        let p = latest.unwrap_or(held.last);
        held.moved |= p.distance(held.origin) > 3.0;
        let how = if down { Seek::Scrub } else { Seek::Exact };
        let t = self.time_at(p.x, a, k);
        if held.moved {
            // Near the ends of a zoomed-in strip, dragging scrolls it along.
            if down && !matches!(held.grab, Grab::Pan | Grab::Click) {
                let over = (p.x - a.strip.right()).max(0.0) + (p.x - a.strip.left()).min(0.0);
                if over != 0.0 {
                    let dt = f64::from(over.clamp(-60.0, 60.0) / a.strip.width()) * self.view.span;
                    self.view = self.view.panned(dt * 0.3, duration);
                    ui.ctx().request_repaint();
                }
            }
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
                Grab::SpanEnd(id, start) => {
                    let (min, end) = (model::frame(k.fps), self.end_at(p.x, a, k));
                    if let Some(o) = k.doc.overlay_mut(id) {
                        if start {
                            o.span.start = t.min(o.span.end - min).max(0.0);
                        } else {
                            o.span.end = end.max(o.span.start + min);
                        }
                    }
                }
                Grab::Pan => {
                    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                    let dt = f64::from((held.last.x - p.x) / a.strip.width().max(1.0));
                    self.view = self.view.panned(dt * self.view.span, duration);
                }
                _ => {}
            }
        }
        // The picture follows whatever is dragged.
        if (held.moved && !matches!(held.grab, Grab::Pan | Grab::Click))
            || held.grab == Grab::Playhead
        {
            seek = Some((t, how));
        }
        held.last = p;
        self.drag = Some(held);
        if !down {
            self.drag = None;
            match held.grab {
                Grab::Range(from) if held.moved => {
                    let to = self.end_at(p.x, a, k);
                    if let Some(i) = k.doc.cut(from, to, k.fps, duration) {
                        k.selection.select_cut(i);
                    }
                }
                // A click on the ruler moves the playhead, on a cut it also selects it.
                Grab::Pan if !held.moved => seek = Some((t, Seek::Exact)),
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

    fn key_rows(k: &Track<'_>) -> Vec<(Item, Vec<f64>)> {
        let mut rows: Vec<(Item, Vec<f64>)> = k
            .doc
            .edit
            .overlays
            .iter()
            .map(|o| (Item::Overlay(o.id), o.keys.iter().map(|p| p.t).collect()))
            .collect();
        if !k.doc.edit.zoom.is_empty() {
            rows.push((Item::Zoom, k.doc.edit.zoom.iter().map(|z| z.t).collect()));
        }
        for (item, times) in &mut rows {
            // Without keyframes the one key's time means nothing.
            if !k.keyed.on(k.doc, *item) {
                times.clear();
            }
        }
        rows
    }

    fn key_under(&self, a: &Areas, k: &Track<'_>, p: Pos2) -> Option<(Item, f64)> {
        if p.y < a.rows.top() {
            return None;
        }
        let row = ((p.y - a.rows.top()) / a.row_h) as usize;
        let (item, times) = Self::key_rows(k).into_iter().nth(row)?;
        times
            .into_iter()
            .map(|t| (t, (self.view.x(t, a.strip) - p.x).abs()))
            .filter(|(_, d)| *d <= 7.0)
            .min_by(|x, y| x.1.total_cmp(&y.1))
            .map(|(t, _)| (item, t))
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
            if ui
                .put(minus, small("-"))
                .on_hover_text("Zoom the timeline out (mouse wheel)")
                .clicked()
            {
                self.view = self.view.zoomed(0.5, around, duration, min_span);
            }
            if ui
                .put(fit, small("Show all"))
                .on_hover_text("Show the whole video on the timeline")
                .clicked()
            {
                self.view = TimeView::all(duration);
            }
            if ui
                .put(plus, small("+"))
                .on_hover_text("Zoom the timeline in (mouse wheel)")
                .clicked()
            {
                self.view = self.view.zoomed(2.0, around, duration, min_span);
            }
        });
        let track = Rect::from_min_max(
            pos2(a.bar.left(), a.bar.top() + 8.0),
            pos2(minus.left() - 10.0, a.bar.bottom() - 5.0),
        );
        let r = ui
            .interact(
                track.expand2(vec2(0.0, 4.0)),
                ui.scope_id().with("time scroll"),
                Sense::click_and_drag(),
            )
            .on_hover_text("Drag to move along the video (Shift + mouse wheel)");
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
        if row_count(k.doc) == 0 {
            return;
        }
        let painter = outer.with_clip_rect(Rect::from_x_y_ranges(
            a.strip.left() - 7.0..=a.strip.right() + 7.0,
            a.rows.y_range(),
        ));
        for (row, (item, keys)) in Self::key_rows(k).into_iter().enumerate() {
            let (span, name) = match item {
                Item::Overlay(id) => match k.doc.overlay(id) {
                    Some(o) => (o.span, overlay_name(o)),
                    None => continue,
                },
                Item::Zoom => (Span::new(0.0, k.info.duration), "Zoom".to_owned()),
            };
            let selected = k.selection.item() == Some(item);
            let top = a.rows.top() + row as f32 * a.row_h;
            let bar = Rect::from_x_y_ranges(
                self.view.x(span.start, a.strip)..=self.view.x(span.end, a.strip),
                top + 1.0..=top + a.row_h - 2.0,
            );
            crate::probe!(ui.ctx(), bar, "ed_row{row}");
            let (fill, line, text) = if selected {
                (theme::SELECTION, theme::ACCENT_HOVER, theme::TEXT_BRIGHT)
            } else {
                (theme::HOVER, theme::CHECK_BORDER, theme::CELL)
            };
            painter.rect(bar, 3.0, fill, Stroke::new(1.0, line), StrokeKind::Inside);
            if matches!(item, Item::Overlay(_)) {
                for x in [bar.left() + 2.5, bar.right() - 2.5] {
                    painter.rect_filled(
                        Rect::from_center_size(
                            pos2(x, bar.center().y),
                            vec2(2.0, bar.height() * 0.5),
                        ),
                        1.0,
                        line,
                    );
                }
            }
            if a.row_h >= 14.0 {
                let from = bar.left().max(a.strip.left());
                painter.with_clip_rect(bar.shrink2(vec2(6.0, 0.0))).text(
                    pos2(from + 9.0, bar.center().y),
                    Align2::LEFT_CENTER,
                    name,
                    FontId::proportional(theme::SMALL),
                    text,
                );
            }
            for t in keys {
                let c = pos2(self.view.x(t, a.strip), bar.center().y);
                let picked = selected && k.selection.key().is_some_and(|s| (s - t).abs() < 1e-6);
                let (r, fill) = if picked {
                    (6.5, theme::TURBO)
                } else {
                    (5.0, theme::TEXT_BRIGHT)
                };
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
                pos2(x - 6.0, y - 12.0),
                pos2(x + 6.0, y - 12.0),
                pos2(x + 6.0, y - 6.0),
                pos2(x, y),
                pos2(x - 6.0, y - 6.0),
            ],
            Color32::WHITE,
            Stroke::new(1.0, theme::BG),
        ));
        if matches!(self.drag, Some(h) if h.moved && !matches!(h.grab, Grab::Pan | Grab::ScrollBar | Grab::Click))
        {
            time_tag(painter, x, a, &fmt_time(k.t), theme::ACCENT);
        }
    }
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
    use vidcomp_core::Edit;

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
