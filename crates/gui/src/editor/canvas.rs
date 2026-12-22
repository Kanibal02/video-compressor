//! The picture: the preview frame with the effects as the export will show them (blur, zoom,
//! text, in that order), and moving and resizing them with the mouse.

use super::blur::blur;
use super::caption::{self, Look};
use super::model::{Doc, pan, resize_box, set_key, zoom_key_at};
use super::{Item, Keyed, Selection};
use crate::theme;
use egui::emath::GuiRounding as _;
use egui::{
    Align, Align2, Color32, ColorImage, CursorIcon, FontFamily, FontId, Mesh, Pos2, Rect, Sense,
    Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2, epaint::Vertex, pos2, vec2,
};
use std::collections::HashMap;
use std::sync::Arc;
use vidcomp_core::{
    BlurShape, MAX_ZOOM, MediaInfo, Overlay, OverlayKind, PosKey, blur_radius, feather_alpha,
};
use vidcomp_player::Frame;

/// Half the side of a corner handle, and how far around it still counts.
const HANDLE: f32 = 4.5;
const HANDLE_REACH: f32 = 9.0;
/// Steps from the edge of a soft blur to where it shows fully, and points around a circle.
const SOFT_STEPS: usize = 10;
const ROUND: usize = 72;

/// What the picture needs to know from the editor.
pub struct Scene<'a> {
    pub doc: &'a mut Doc,
    pub selection: &'a mut Selection,
    pub keyed: &'a Keyed,
    pub info: &'a MediaInfo,
    pub fps: f64,
    /// The playhead: effects are shown as they are at this time.
    pub t: f64,
    pub playing: bool,
    pub frame: Option<Arc<Frame>>,
    pub error: Option<String>,
    /// The font to draw each text with, by the overlay's id.
    pub families: &'a Families,
}

pub type Families = HashMap<u32, FontFamily>;

#[derive(Debug, Clone, Copy)]
enum Drag {
    /// Moving an overlay, held this far from its centre (fractions of the frame).
    Move { id: u32, grab: (f64, f64) },
    /// Resizing a blur by this corner.
    Resize { id: u32, corner: (f64, f64) },
    /// Moving the zoomed view.
    Pan { last: Pos2 },
    /// Pressed on nothing.
    Nothing,
}

struct CachedBlur {
    frame: Arc<Frame>,
    area: Rect,
    sigma: f32,
    covers: Rect,
    texture: TextureHandle,
}

/// A text with something behind it, drawn as one picture.
struct CachedText {
    /// Kept by egui as long as the text, its font, size and colour stay the same.
    galley: Arc<egui::Galley>,
    look: Look,
    reach: [i32; 2],
    texture: Option<TextureHandle>,
    /// Its corner from the galley's, in pixels.
    at: [i32; 2],
}

#[derive(Default)]
pub struct Canvas {
    shown: Option<(Arc<Frame>, TextureHandle)>,
    blurs: HashMap<u32, CachedBlur>,
    texts: HashMap<u32, CachedText>,
    drag: Option<(Drag, Pos2)>,
}

/// Where the frame is on screen: fractions of the frame to points and back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// The visible picture on screen.
    pub rect: Rect,
    /// `(x, y, size)` as `Edit::view_at` gives it.
    pub view: (f64, f64, f64),
}

impl Mapping {
    pub fn to_screen(self, x: f64, y: f64) -> Pos2 {
        let (vx, vy, s) = self.view;
        pos2(
            self.rect.left() + ((x - vx) / s) as f32 * self.rect.width(),
            self.rect.top() + ((y - vy) / s) as f32 * self.rect.height(),
        )
    }

    pub fn to_frame(self, p: Pos2) -> (f64, f64) {
        let (vx, vy, s) = self.view;
        let f = |v: f32, len: f32| f64::from(v / len.max(1.0));
        (
            vx + f(p.x - self.rect.left(), self.rect.width()) * s,
            vy + f(p.y - self.rect.top(), self.rect.height()) * s,
        )
    }

    fn unzoomed(self) -> Self {
        Self {
            view: (0.0, 0.0, 1.0),
            ..self
        }
    }

    fn box_rect(self, o: &Overlay, t: f64) -> Rect {
        let (x, y) = o.center_at(t);
        Rect::from_two_pos(
            self.to_screen(x - o.w / 2.0, y - o.h / 2.0),
            self.to_screen(x + o.w / 2.0, y + o.h / 2.0),
        )
    }
}

/// The largest rect with the video's shape in the middle of `room`.
pub fn fit(room: Rect, width: u32, height: u32) -> Rect {
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (room.width() / w).min(room.height() / h).max(0.0);
    Rect::from_center_size(room.center(), vec2(w, h) * scale)
}

fn color_image(f: &Frame) -> ColorImage {
    ColorImage::new(
        [f.width as usize, f.height as usize],
        f.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| Color32::from_rgb(p[0], p[1], p[2]))
            .collect(),
    )
}

/// Points across a soft box as `(u or v, how much shows)`, close together where that changes.
/// `ramp` is how much of the half side the change takes.
fn soft_stops(ramp: f64) -> Vec<f64> {
    if ramp <= 0.0 {
        return vec![-1.0, 1.0];
    }
    let rise = (0..=SOFT_STEPS).map(|i| -1.0 + ramp * i as f64 / SOFT_STEPS as f64);
    let mut stops: Vec<f64> = rise.collect();
    let fall: Vec<f64> = stops.iter().rev().map(|u| -u).collect();
    stops.extend(fall);
    stops
}

/// The texture inside `rect` as a rectangle or an ellipse with soft edges; `uv` maps a screen
/// position. `opacity` applies on top.
fn soft_shape(
    texture: egui::TextureId,
    rect: Rect,
    (shape, feather): (BlurShape, f64),
    opacity: f32,
    uv: impl Fn(Pos2) -> Pos2,
) -> Mesh {
    let feather = feather.clamp(0.0, 1.0);
    let aspect = f64::from(rect.width() / rect.height().max(0.001)).max(1e-6);
    let mut mesh = Mesh::with_texture(texture);
    let mut add = |u: f64, v: f64, shows: f64| {
        let pos = rect.center() + vec2(u as f32, v as f32) * rect.size() / 2.0;
        mesh.vertices.push(Vertex {
            pos,
            uv: uv(pos),
            color: Color32::WHITE.gamma_multiply(opacity * shows as f32),
        });
    };
    match shape {
        BlurShape::Rect => {
            // As in `feather_alpha`: equally wide on all sides.
            let us = soft_stops(feather / aspect.max(1.0));
            let vs = soft_stops(feather / (1.0 / aspect).max(1.0));
            for v in &vs {
                for u in &us {
                    add(*u, *v, feather_alpha(shape, feather, *u, *v, aspect));
                }
            }
            let n = us.len() as u32;
            for y in 0..vs.len() as u32 - 1 {
                for x in 0..n - 1 {
                    let i = y * n + x;
                    mesh.indices
                        .extend([i, i + 1, i + n + 1, i, i + n + 1, i + n]);
                }
            }
        }
        BlurShape::Ellipse => {
            add(0.0, 0.0, 1.0);
            // From the edge inwards.
            let rings = if feather > 0.0 { SOFT_STEPS + 1 } else { 1 };
            for ring in 0..rings {
                let r = 1.0 - feather * ring as f64 / SOFT_STEPS as f64;
                let shows = feather_alpha(shape, feather, r, 0.0, aspect);
                for i in 0..ROUND {
                    let a = i as f64 / ROUND as f64 * std::f64::consts::TAU;
                    add(r * a.cos(), r * a.sin(), shows);
                }
            }
            let at = |ring: usize, i: usize| (1 + ring * ROUND + i % ROUND) as u32;
            for i in 0..ROUND {
                for ring in 0..rings - 1 {
                    let (a, b) = (at(ring, i), at(ring, i + 1));
                    let (c, d) = (at(ring + 1, i), at(ring + 1, i + 1));
                    mesh.indices.extend([a, b, d, a, d, c]);
                }
                mesh.indices
                    .extend([0, at(rings - 1, i), at(rings - 1, i + 1)]);
            }
        }
    }
    mesh
}

impl Canvas {
    fn upload(&mut self, ctx: &egui::Context, frame: &Arc<Frame>) -> egui::TextureId {
        if let Some((f, tex)) = &mut self.shown {
            if !Arc::ptr_eq(f, frame) {
                tex.set(color_image(frame), TextureOptions::LINEAR);
                *f = Arc::clone(frame);
            }
            return tex.id();
        }
        let tex = ctx.load_texture("preview", color_image(frame), TextureOptions::LINEAR);
        let id = tex.id();
        self.shown = Some((Arc::clone(frame), tex));
        id
    }

    fn blur_texture(
        &mut self,
        ctx: &egui::Context,
        o: &Overlay,
        strength: f64,
        frame: &Arc<Frame>,
        t: f64,
    ) -> Option<&CachedBlur> {
        let (x, y) = o.center_at(t);
        let area = Rect::from_center_size(pos2(x as f32, y as f32), vec2(o.w as f32, o.h as f32));
        let sigma = blur_radius(strength, f64::from(frame.height)) as f32;
        let fresh = self
            .blurs
            .get(&o.id)
            .is_some_and(|c| Arc::ptr_eq(&c.frame, frame) && c.area == area && c.sigma == sigma);
        if !fresh {
            let b = blur(frame, area, sigma)?;
            let texture = match self.blurs.remove(&o.id) {
                Some(mut c) => {
                    c.texture.set(b.image, TextureOptions::LINEAR);
                    c.texture
                }
                None => ctx.load_texture("blur", b.image, TextureOptions::LINEAR),
            };
            self.blurs.insert(
                o.id,
                CachedBlur {
                    frame: Arc::clone(frame),
                    area,
                    sigma,
                    covers: b.covers,
                    texture,
                },
            );
        }
        self.blurs.get(&o.id)
    }

    /// Draws the picture in `room` and handles the mouse on it. Returns true when a drag
    /// began that changes something (playback has to pause).
    pub fn show(&mut self, ui: &mut egui::Ui, room: Rect, s: &mut Scene<'_>) -> bool {
        let ctx = ui.ctx().clone();
        // On whole pixels: the two triangles of a picture round odd edges differently.
        let rect = fit(room, s.info.width, s.info.height).round_to_pixels(ctx.pixels_per_point());
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        let t = s.t;
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        crate::probe!(&ctx, rect, "ed_video");

        let r = ui.interact(rect, ui.scope_id().with("picture"), Sense::click_and_drag());
        let began = self.mouse(ui, &r, rect, t, s);

        let map = Mapping {
            rect,
            view: s.doc.edit.view_at(t),
        };
        if let Some(frame) = &s.frame {
            let id = self.upload(&ctx, frame);
            let (vx, vy, size) = map.view;
            let uv = Rect::from_min_size(pos2(vx as f32, vy as f32), Vec2::splat(size as f32));
            painter.image(id, rect, uv, Color32::WHITE);
        }
        let ids: Vec<u32> = s.doc.edit.overlays.iter().map(|o| o.id).collect();
        self.blurs.retain(|id, _| ids.contains(id));
        for o in s.doc.edit.overlays.iter() {
            let opacity = o.opacity_at(t) as f32;
            if opacity <= 0.0 {
                continue;
            }
            let OverlayKind::Blur {
                shape,
                strength,
                feather,
            } = o.kind
            else {
                continue;
            };
            let on_screen = map.box_rect(o, t);
            if let Some(frame) = &s.frame
                && let Some(b) = self.blur_texture(&ctx, o, strength, frame, t)
            {
                let covers = b.covers;
                painter.add(Shape::mesh(soft_shape(
                    b.texture.id(),
                    on_screen,
                    (shape, feather),
                    opacity,
                    |p| {
                        let (x, y) = map.to_frame(p);
                        pos2(
                            (x as f32 - covers.left()) / covers.width(),
                            (y as f32 - covers.top()) / covers.height(),
                        )
                    },
                )));
            }
        }
        self.texts.retain(|id, _| ids.contains(id));
        // All laid out before the first is drawn: each may add letters to the font atlas, and
        // a copy of it has to have them all.
        let texts: Vec<_> = s
            .doc
            .edit
            .overlays
            .iter()
            .filter(|o| matches!(o.kind, OverlayKind::Text { .. }) && o.opacity_at(t) > 0.0)
            .map(|o| (o, text_layout(&painter, o, t, rect, s.families)))
            .collect();
        let mut atlas = None;
        for (o, layout) in texts {
            self.draw_text(&painter, o, t, rect, layout, &mut atlas);
        }

        if s.frame.is_none() {
            let text = match &s.error {
                Some(e) => format!("The preview can't be shown:\n{e}"),
                None => "Loading the preview...".to_owned(),
            };
            let color = if s.error.is_some() {
                theme::WARN
            } else {
                theme::MUTED
            };
            let galley = painter.layout(
                text,
                FontId::proportional(theme::BODY),
                color,
                rect.width() - 40.0,
            );
            painter.galley(rect.center() - galley.size() / 2.0, galley, color);
        }
        if !s.playing {
            self.draw_selection(ui, map, t, s);
        }
        began
    }

    /// `atlas`: egui's font atlas, copied at most once per frame.
    fn draw_text(
        &mut self,
        painter: &egui::Painter,
        o: &Overlay,
        t: f64,
        picture: Rect,
        (galley, rect, points): (Arc<egui::Galley>, Rect, f32),
        atlas: &mut Option<ColorImage>,
    ) {
        let OverlayKind::Text {
            text,
            background,
            outline,
            shadow,
            ..
        } = &o.kind
        else {
            return;
        };
        let opacity = o.opacity_at(t) as f32;
        if text.trim().is_empty() || opacity <= 0.0 {
            return;
        }
        let look = Look {
            background: *background,
            outline: *outline,
            shadow: *shadow,
        };
        // Centred rows are laid out around x = 0.
        let origin = rect.center_top();
        if look.plain() {
            painter.add(
                egui::epaint::TextShape::new(origin, galley, Color32::WHITE)
                    .with_opacity_factor(opacity),
            );
            return;
        }
        let ctx = painter.ctx();
        let ppp = ctx.pixels_per_point();
        // The middle of a text is always in the picture, so no more than this can show.
        let most = ctx.input(|i| i.max_texture_side) as i32 / 4;
        let reach = [picture.width(), picture.height()].map(|v| ((v * ppp) as i32).min(most));
        let fresh = self
            .texts
            .get(&o.id)
            .is_some_and(|c| Arc::ptr_eq(&c.galley, &galley) && c.look == look && c.reach == reach);
        if !fresh {
            let atlas = atlas.get_or_insert_with(|| ctx.fonts(|f| f.image()));
            let old = self.texts.remove(&o.id).and_then(|c| c.texture);
            let drawn = caption::draw(&galley, atlas, points * ppp, look, reach);
            let (at, texture) = match drawn {
                Some(c) => {
                    let texture = match old {
                        Some(mut tex) => {
                            tex.set(c.image, TextureOptions::LINEAR);
                            tex
                        }
                        None => ctx.load_texture("text", c.image, TextureOptions::LINEAR),
                    };
                    (c.at, Some(texture))
                }
                None => ([0, 0], None),
            };
            let cached = CachedText {
                galley,
                look,
                reach,
                texture,
                at,
            };
            self.texts.insert(o.id, cached);
        }
        if let Some(CachedText {
            texture: Some(texture),
            at,
            ..
        }) = self.texts.get(&o.id)
        {
            // On whole pixels, as egui places its text.
            let min = origin.round_to_pixels(ppp) + vec2(at[0] as f32, at[1] as f32) / ppp;
            painter.image(
                texture.id(),
                Rect::from_min_size(min, texture.resolution_vec2() / ppp),
                Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)),
                Color32::WHITE.gamma_multiply(opacity),
            );
        }
    }

    fn draw_selection(&self, ui: &egui::Ui, map: Mapping, t: f64, s: &Scene<'_>) {
        // Handles may reach over the picture's edge.
        let painter = ui.painter().with_clip_rect(map.rect.expand(HANDLE + 2.0));
        match s.selection.item() {
            Some(Item::Overlay(id)) => {
                let Some(o) = s.doc.overlay(id) else { return };
                let (rect, blur) = overlay_rect(&painter, o, t, map, s.families);
                if !o.span.contains(t) {
                    // Not visible now: only a hint of where it would be.
                    dashed_rect(&painter, rect, theme::MUTED);
                    return;
                }
                painter.rect_stroke(
                    rect.expand(1.0),
                    0.0,
                    Stroke::new(1.5, theme::ACCENT_HOVER),
                    StrokeKind::Outside,
                );
                if blur {
                    crate::probe!(ui.ctx(), rect, "ed_blur");
                    for (corner, _) in corners(rect) {
                        painter.rect(
                            Rect::from_center_size(corner, Vec2::splat(HANDLE * 2.0)),
                            2.0,
                            Color32::WHITE,
                            Stroke::new(1.5, theme::ACCENT),
                            StrokeKind::Inside,
                        );
                    }
                }
            }
            Some(Item::Zoom) => {
                painter.rect_stroke(
                    map.rect,
                    0.0,
                    Stroke::new(2.0, theme::ACCENT),
                    StrokeKind::Inside,
                );
                let label = match s.doc.edit.zoom_span {
                    Some(span) if !span.contains(t) => {
                        "No zoom at the playhead: it is outside the zoom's bar".to_owned()
                    }
                    _ => format!("Zoom {:.1}x · drag to move the view", 1.0 / map.view.2),
                };
                pill(
                    &painter,
                    map.rect.left_top() + vec2(10.0, 10.0),
                    Align2::LEFT_TOP,
                    &label,
                );
            }
            None => {}
        }
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        r: &egui::Response,
        rect: Rect,
        t: f64,
        s: &mut Scene<'_>,
    ) -> bool {
        let map = Mapping {
            rect,
            view: s.doc.edit.view_at(t),
        };
        let (down, latest) = ui.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
        let mut began = false;
        if self.drag.is_none() {
            let hover = r.hover_pos().filter(|_| r.contains_pointer());
            if let Some(p) = hover {
                let (what, _) = self.hit(ui, p, map, t, s);
                ui.ctx().set_cursor_icon(match what {
                    Drag::Move { .. } => CursorIcon::Move,
                    Drag::Resize { corner, .. } if corner.0 * corner.1 > 0.0 => {
                        CursorIcon::ResizeNwSe
                    }
                    Drag::Resize { .. } => CursorIcon::ResizeNeSw,
                    Drag::Pan { .. } => CursorIcon::Grab,
                    Drag::Nothing => CursorIcon::Default,
                });
                if s.selection.item() == Some(Item::Zoom) {
                    let dy = ui.input(|i| i.smooth_scroll_delta().y);
                    if dy != 0.0 {
                        let mut k = zoom_key_at(&s.doc.edit.zoom, t);
                        k.zoom = (k.zoom * f64::from(dy * 0.002).exp()).clamp(1.0, MAX_ZOOM);
                        self.set_zoom(pan(k, 0.0, 0.0), s);
                    }
                }
            }
            if r.is_pointer_button_down_on() && down {
                let p = r.interact_pointer_pos().or(latest).unwrap_or(rect.center());
                let (what, select) = self.hit(ui, p, map, t, s);
                if let Some(id) = select {
                    s.selection.select(Some(Item::Overlay(id)));
                }
                began = !matches!(what, Drag::Nothing);
                self.drag = Some((what, p));
            }
            return began;
        }
        let Some((drag, origin)) = self.drag else {
            return false;
        };
        let p = latest.unwrap_or(origin);
        let moved = p.distance(origin) > 3.0;
        match drag {
            Drag::Move { id, grab } if moved => {
                let text = s
                    .doc
                    .overlay(id)
                    .is_some_and(|o| matches!(o.kind, OverlayKind::Text { .. }));
                let m = if text { map.unzoomed() } else { map };
                let (x, y) = m.to_frame(p);
                let key = PosKey {
                    t,
                    x: (x - grab.0).clamp(0.0, 1.0),
                    y: (y - grab.1).clamp(0.0, 1.0),
                };
                place(s, id, key);
            }
            Drag::Resize { id, corner } if moved => {
                let to = map.to_frame(p);
                let keyed = s.keyed.on(s.doc, Item::Overlay(id));
                if let Some(o) = s.doc.overlay_mut(id) {
                    let (x, y) = o.center_at(t);
                    // A moving blur keeps its path: it grows around its centre.
                    let (x, y, w, h) = resize_box((x, y, o.w, o.h), corner, to, keyed);
                    (o.w, o.h) = (w, h);
                    if !keyed {
                        place(s, id, PosKey { t, x, y });
                    }
                }
            }
            Drag::Pan { last } => {
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                let (a, b) = (map.to_frame(last), map.to_frame(p));
                if a != b {
                    let k = zoom_key_at(&s.doc.edit.zoom, t);
                    self.set_zoom(pan(k, a.0 - b.0, a.1 - b.1), s);
                }
                self.drag = Some((Drag::Pan { last: p }, origin));
            }
            _ => {}
        }
        if !down {
            self.drag = None;
            if !moved && !matches!(drag, Drag::Move { .. } | Drag::Resize { .. }) {
                // A click: select what is there; nothing there deselects (not the zoom,
                // whose whole point is dragging the picture).
                match self.overlay_at(ui, p, map, t, s) {
                    Some(id) => s.selection.select(Some(Item::Overlay(id))),
                    None if matches!(drag, Drag::Nothing) => s.selection.select(None),
                    None => {}
                }
            }
        }
        false
    }

    fn set_zoom(&self, key: vidcomp_core::ZoomKey, s: &mut Scene<'_>) {
        let keyed = s.keyed.on(s.doc, Item::Zoom);
        set_key(&mut s.doc.edit.zoom, key, keyed, s.fps);
    }

    /// The topmost overlay at `p`: text is drawn over blurs, later ones over earlier ones.
    fn overlay_at(
        &self,
        ui: &egui::Ui,
        p: Pos2,
        map: Mapping,
        t: f64,
        s: &Scene<'_>,
    ) -> Option<u32> {
        let hit = |want_blur: bool| {
            s.doc
                .edit
                .overlays
                .iter()
                .rev()
                .filter(|o| o.span.contains(t))
                .find(|o| {
                    let (rect, blur) = overlay_rect(ui.painter(), o, t, map, s.families);
                    blur == want_blur && rect.expand(3.0).contains(p)
                })
                .map(|o| o.id)
        };
        hit(false).or_else(|| hit(true))
    }

    /// What pressing at `p` would do, and the overlay it selects.
    fn hit(
        &self,
        ui: &egui::Ui,
        p: Pos2,
        map: Mapping,
        t: f64,
        s: &Scene<'_>,
    ) -> (Drag, Option<u32>) {
        match s.selection.item() {
            Some(Item::Zoom) => return (Drag::Pan { last: p }, None),
            Some(Item::Overlay(id)) => {
                if let Some(o) = s.doc.overlay(id).filter(|o| o.span.contains(t)) {
                    let (rect, blur) = overlay_rect(ui.painter(), o, t, map, s.families);
                    if blur
                        && let Some((_, corner)) = corners(rect)
                            .into_iter()
                            .find(|(c, _)| (*c - p).abs().max_elem() <= HANDLE_REACH)
                    {
                        return (Drag::Resize { id, corner }, Some(id));
                    }
                }
            }
            None => {}
        }
        let Some(id) = self.overlay_at(ui, p, map, t, s) else {
            return (Drag::Nothing, None);
        };
        let Some(o) = s.doc.overlay(id) else {
            return (Drag::Nothing, None);
        };
        let m = match o.kind {
            OverlayKind::Text { .. } => map.unzoomed(),
            OverlayKind::Blur { .. } => map,
        };
        let ((px, py), (cx, cy)) = (m.to_frame(p), o.center_at(t));
        let grab = (px - cx, py - cy);
        (Drag::Move { id, grab }, Some(id))
    }
}

/// Puts an overlay at a position: at this time with keyframes, else for its whole time.
fn place(s: &mut Scene<'_>, id: u32, key: PosKey) {
    let keyed = s.keyed.on(s.doc, Item::Overlay(id));
    let fps = s.fps;
    if let Some(o) = s.doc.overlay_mut(id) {
        set_key(&mut o.keys, key, keyed, fps);
    }
}

fn corners(r: Rect) -> [(Pos2, (f64, f64)); 4] {
    [
        (r.left_top(), (-1.0, -1.0)),
        (r.right_top(), (1.0, -1.0)),
        (r.left_bottom(), (-1.0, 1.0)),
        (r.right_bottom(), (1.0, 1.0)),
    ]
}

/// Where an overlay is on screen, and whether it is a blur.
fn overlay_rect(
    painter: &egui::Painter,
    o: &Overlay,
    t: f64,
    map: Mapping,
    families: &Families,
) -> (Rect, bool) {
    match &o.kind {
        OverlayKind::Blur { .. } => (map.box_rect(o, t), true),
        OverlayKind::Text { .. } => {
            let (_, rect, _) = text_layout(painter, o, t, map.rect, families);
            (rect.expand(2.0), false)
        }
    }
}

/// The laid out text, where it is, and its font size in points. ffmpeg's drawtext takes the
/// same size in pixels: both scale the font's em square to it.
fn text_layout(
    painter: &egui::Painter,
    o: &Overlay,
    t: f64,
    picture: Rect,
    families: &Families,
) -> (Arc<egui::Galley>, Rect, f32) {
    let OverlayKind::Text {
        text, size, color, ..
    } = &o.kind
    else {
        return (
            painter.layout_no_wrap(String::new(), FontId::proportional(1.0), Color32::WHITE),
            Rect::NOTHING,
            1.0,
        );
    };
    let points = (*size as f32 * picture.height()).max(1.0);
    let family = families
        .get(&o.id)
        .cloned()
        .unwrap_or(FontFamily::Proportional);
    // The export drops empty lines at the end, too.
    let shown = match text.trim_end() {
        "" => " ",
        t => t,
    };
    let mut job = egui::text::LayoutJob::simple(
        shown.to_owned(),
        FontId::new(points, family),
        Color32::from_rgb(color[0], color[1], color[2]),
        f32::INFINITY,
    );
    job.halign = Align::Center;
    let galley = painter.layout_job(job);
    let (x, y) = o.center_at(t);
    let centre = picture.min + vec2(x as f32, y as f32) * picture.size();
    let rect = Rect::from_center_size(centre, galley.size());
    (galley, rect, points)
}

fn dashed_rect(painter: &egui::Painter, r: Rect, color: Color32) {
    let path = [
        r.left_top(),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
        r.left_top(),
    ];
    painter.extend(Shape::dashed_line(&path, Stroke::new(1.0, color), 5.0, 4.0));
}

/// A short message on the picture.
pub fn pill(painter: &egui::Painter, at: Pos2, anchor: Align2, text: &str) -> Rect {
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::proportional(theme::BODY),
        theme::TEXT_BRIGHT,
    );
    let rect = anchor.anchor_size(at, galley.size() + vec2(20.0, 10.0));
    painter.rect(
        rect,
        6.0,
        theme::PANEL.gamma_multiply(0.92),
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
    painter.galley(rect.min + vec2(10.0, 5.0), galley, theme::TEXT_BRIGHT);
    rect
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_fits_and_maps_back() {
        let room = Rect::from_min_size(pos2(10.0, 20.0), vec2(800.0, 300.0));
        let r = fit(room, 1920, 1080);
        assert!((r.height() - 300.0).abs() < 0.01 && (r.width() - 533.33).abs() < 0.01);
        assert_eq!(r.center(), room.center());
        let tall = fit(room, 1080, 1920);
        assert!((tall.height() - 300.0).abs() < 0.01);
        let m = Mapping {
            rect: r,
            view: (0.25, 0.5, 0.5),
        };
        // The view's corners are the picture's corners.
        assert!(m.to_screen(0.25, 0.5).distance(r.left_top()) < 0.01);
        assert!(m.to_screen(0.75, 1.0).distance(r.right_bottom()) < 0.01);
        let (x, y) = m.to_frame(m.to_screen(0.4, 0.9));
        assert!((x - 0.4).abs() < 1e-4 && (y - 0.9).abs() < 1e-4);
    }

    /// How much of the mesh shows at a point: its triangles, interpolated.
    fn shows(mesh: &Mesh, p: Pos2) -> f32 {
        let corner = |i: u32| &mesh.vertices[i as usize];
        for t in mesh.indices.chunks(3) {
            let [a, b, c] = [corner(t[0]), corner(t[1]), corner(t[2])];
            let cross =
                |o: Pos2, a: Pos2, b: Pos2| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
            let whole = cross(a.pos, b.pos, c.pos);
            if whole.abs() < 1e-6 {
                continue;
            }
            let w = [
                cross(p, b.pos, c.pos) / whole,
                cross(p, c.pos, a.pos) / whole,
                cross(p, a.pos, b.pos) / whole,
            ];
            if w.iter().all(|w| *w >= -1e-4) {
                let alpha = |v: &Vertex| f32::from(v.color.a()) / 255.0;
                return w[0] * alpha(a) + w[1] * alpha(b) + w[2] * alpha(c);
            }
        }
        0.0
    }

    #[test]
    fn soft_edges_follow_the_contract() {
        let id = egui::TextureId::default();
        for (w, h) in [(300.0, 100.0), (80.0, 200.0)] {
            let rect = Rect::from_min_size(pos2(10.0, 20.0), vec2(w, h));
            for shape in [BlurShape::Rect, BlurShape::Ellipse] {
                for feather in [0.0, 0.05, 0.3, 1.0] {
                    let m = soft_shape(id, rect, (shape, feather), 0.8, |p| p);
                    assert!(m.is_valid());
                    for i in 0..19 {
                        for j in 0..19 {
                            let (u, v) = (f64::from(i) / 9.5 - 0.95, f64::from(j) / 9.5 - 0.95);
                            // Right at a hard edge of the circle the polygon is a little less.
                            if feather == 0.0 && (u.hypot(v) - 1.0).abs() < 0.01 {
                                continue;
                            }
                            let p = rect.center() + vec2(u as f32, v as f32) * rect.size() / 2.0;
                            let want = feather_alpha(shape, feather, u, v, f64::from(w / h)) * 0.8;
                            let got = f64::from(shows(&m, p));
                            assert!(
                                (got - want).abs() < 0.03,
                                "{shape:?} {feather} at {u:.2},{v:.2}: {got} {want}"
                            );
                        }
                    }
                }
            }
        }
    }
}
