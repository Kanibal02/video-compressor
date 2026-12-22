//! The editor's right-hand panel: how to save, the parts and cuts in numbers, the list of
//! effects, and the selected one's properties.

use super::model::{self, Snap, fmt_len, fmt_time, overlay_name, set_key, zoom_key_at};
use super::{Editor, Item, SPLIT_HINT, full_width};
use crate::theme;
use crate::widgets::{Segment, card, check, hint, segmented, tip};
use egui::{Align, Button, Color32, RichText, Sense, Slider, Stroke, TextEdit, vec2};
use vidcomp_core::{BlurShape, MAX_ZOOM, OverlayKind, PosKey, Span, blur_radius};
use vidcomp_player::Seek;

const SWATCHES: [[u8; 3]; 6] = [
    [255, 255, 255],
    [0, 0, 0],
    [255, 214, 10],
    [255, 69, 58],
    [48, 209, 88],
    [100, 180, 255],
];

/// Which way a key button goes.
#[derive(Clone, Copy)]
enum KeyMove {
    Previous,
    Next,
    Toggle,
}

impl Editor {
    pub(super) fn panel(&mut self, ui: &mut egui::Ui, parts: &[Span]) {
        egui::ScrollArea::vertical()
            .id_salt("editor panel scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 11,
                        right: 13,
                        top: 10,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().button_padding.x = 8.0;
                        card(ui, "Save as", |ui| self.save_as(ui, parts));
                        card(ui, "Cut", |ui| self.cuts(ui));
                        card(ui, "Effects", |ui| self.effects(ui));
                        if let Some(item) = self.selection.item() {
                            let title = match item {
                                Item::Zoom => "Zoom",
                                Item::Overlay(id) => match self.doc.overlay(id).map(|o| &o.kind) {
                                    Some(OverlayKind::Blur { .. }) => "Blur",
                                    _ => "Text",
                                },
                            };
                            let from = ui.cursor().top();
                            card(ui, title, |ui| match item {
                                Item::Overlay(id) => self.overlay(ui, id),
                                Item::Zoom => self.zoom(ui),
                            });
                            if std::mem::take(&mut self.selection.changed) {
                                let r = egui::Rect::from_x_y_ranges(
                                    ui.max_rect().x_range(),
                                    from..=ui.cursor().top(),
                                );
                                ui.scroll_to_rect(r, None);
                            }
                        }
                    });
            });
    }

    // ------------------------------------------------------------------ save as

    fn save_as(&mut self, ui: &mut egui::Ui, parts: &[Span]) {
        let effects = self.doc.stored_edit().has_effects();
        let lossless = self.doc.edit.lossless && !effects;
        let why = if effects {
            "Not possible with effects: text, blur and zoom change the picture, so it has to \
             be compressed. Remove them to use this."
        } else {
            "Copy the video as it is. Very fast, no quality loss."
        };
        // In a row: the options follow the layout around them.
        ui.horizontal(|ui| {
            ui.spacing_mut().button_padding.x = 7.0;
            let picked = segmented(
                ui,
                Some(lossless),
                &[
                    Segment {
                        value: false,
                        label: "Cut + compress",
                        tooltip: "Compress with the settings of the queue",
                        enabled: true,
                    },
                    Segment {
                        value: true,
                        label: "Cut only",
                        tooltip: why,
                        enabled: !effects,
                    },
                ],
            );
            if let Some(v) = picked {
                self.doc.edit.lossless = v;
            }
        });
        if !lossless {
            hint(
                ui,
                "Exact to the frame, compressed to your target size and settings.",
            );
            if effects {
                hint(ui, "\"Cut only\" needs a video without effects.");
            }
            return;
        }
        hint(
            ui,
            "No quality loss and very fast. The size only shrinks by what is cut away.",
        );
        let Some(keyframes) = self.player.keyframes() else {
            hint(
                ui,
                "Parts can only start at a keyframe, so they may start a little earlier. \
                 Looking for the keyframes...",
            );
            return;
        };
        let snaps = model::early_starts(parts, &keyframes);
        if snaps.is_empty() {
            hint(ui, "Every part starts exactly where you set it.");
        }
        for s in snaps.iter().take(6) {
            let r = ui.add(
                egui::Label::new(
                    RichText::new(early_text(*s, parts.len()))
                        .size(theme::SMALL)
                        .color(theme::WARN),
                )
                .wrap(),
            );
            r.on_hover_text(format!(
                "Without compressing, a part can only start at a keyframe. The one before {} \
                 is at {}. Use \"Cut + compress\" for an exact start.",
                fmt_time(s.wanted),
                fmt_time(s.real)
            ));
        }
        if snaps.len() > 6 {
            hint(ui, &format!("... and {} more", snaps.len() - 6));
        }
    }

    // ------------------------------------------------------------------ cuts

    /// A field for a time. Returns what was typed, once it is a time and the field is left.
    fn time_field(&mut self, ui: &mut egui::Ui, id: &str, value: f64, width: f32) -> Option<f64> {
        let buf = egui::Id::unique(("editor time", id));
        let current = fmt_time(value);
        let mut text = ui
            .data(|d| d.get_temp::<String>(buf))
            .unwrap_or_else(|| current.clone());
        let r = ui.add(
            TextEdit::singleline(&mut text)
                .id_salt(("editor time", id))
                .desired_width(width),
        );
        crate::probe_ui!(ui, r, "ed_field:{id}");
        let r = r.on_hover_text("Formats: 75, 1:15, 0:01:15.5");
        if r.has_focus() {
            ui.data_mut(|d| d.insert_temp(buf, text));
            return None;
        }
        ui.data_mut(|d| d.remove::<String>(buf));
        if !r.lost_focus() || text == current || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            return None;
        }
        match model::typed_time(&text, self.fps, self.info.duration) {
            Ok(t) => Some(t),
            Err(e) => {
                self.say(e);
                None
            }
        }
    }

    fn cuts(&mut self, ui: &mut egui::Ui) {
        let (fps, duration) = (self.fps, self.info.duration);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            ui.label(RichText::new("IN").color(theme::MUTED));
            if let Some(t) = self.time_field(ui, "in", self.doc.start, 68.0) {
                self.doc.set_in(t, fps, duration);
                self.seek(t, Seek::Exact);
            }
            ui.label(RichText::new("OUT").color(theme::MUTED));
            if let Some(t) = self.time_field(ui, "out", self.doc.end, 68.0) {
                self.doc.set_out(t, fps, duration);
                self.seek(t, Seek::Exact);
            }
        });
        let cuts = self.doc.edit.cuts.clone();
        if cuts.is_empty() {
            hint(
                ui,
                "To take a piece out, press X at its start and again at its end.",
            );
            return;
        }
        ui.add_space(2.0);
        let mut restore = None;
        for (i, c) in cuts.iter().enumerate() {
            let selected = self.selection.cut() == Some(i);
            let label = format!("Cut {} · {} out", i + 1, fmt_len(c.len()));
            let (row, remove) = list_row(ui, &label, selected, "Restore this part (Delete)");
            crate::probe!(ui.ctx(), row.rect, "ed_cut{i}");
            if row.clicked() {
                self.selection.select_cut(i);
                self.seek(c.start, Seek::Exact);
            }
            if remove {
                restore = Some(i);
            }
            if selected {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.add_space(6.0);
                    if let Some(t) = self.time_field(ui, "cut start", c.start, 72.0) {
                        self.doc.move_cut_edge(i, true, t, fps, duration);
                    }
                    ui.label(RichText::new("to").color(theme::MUTED));
                    if let Some(t) = self.time_field(ui, "cut end", c.end, 72.0) {
                        self.doc.move_cut_edge(i, false, t, fps, duration);
                    }
                });
            }
        }
        if let Some(i) = restore {
            self.selection.select_cut(i);
            self.delete_selected();
        }
    }

    // ------------------------------------------------------------------ effects

    fn effects(&mut self, ui: &mut egui::Ui) {
        let t = self.mark();
        let blur = |shape| OverlayKind::Blur {
            shape,
            strength: 0.5,
            feather: 0.0,
        };
        let mut add = None;
        let half = vec2((ui.available_width() - 6.0) / 2.0, 28.0);
        let button = |ui: &mut egui::Ui, text: &str, hint: &str| {
            let r = ui.add_sized(half, Button::new(text));
            crate::probe_ui!(ui, r, "ed:{text}");
            r.on_hover_text(hint).clicked()
        };
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.horizontal(|ui| {
            if button(
                ui,
                "+ Blur box",
                "Hide something behind a blurred rectangle",
            ) {
                add = Some(blur(BlurShape::Rect));
            }
            if button(
                ui,
                "+ Blur circle",
                "Hide something behind a blurred circle",
            ) {
                add = Some(blur(BlurShape::Ellipse));
            }
        });
        ui.horizontal(|ui| {
            if button(ui, "+ Text", "Write something on the video") {
                add = Some(OverlayKind::Text {
                    text: "Text".into(),
                    size: 0.08,
                    color: [255, 255, 255],
                    bold: false,
                    background: false,
                    font: None,
                    outline: None,
                    shadow: None,
                });
            }
            let on = !self.doc.edit.zoom.is_empty();
            let label = if on { "Zoom" } else { "+ Zoom" };
            if button(ui, label, "Zoom into a part of the picture") {
                self.player.pause();
                if !on {
                    self.fresh(Item::Zoom);
                    self.doc.add_zoom(t, &self.info);
                    // On to where it has zoomed in: at its very start nothing shows yet.
                    self.seek(t + self.doc.edit.zoom_ease_in, Seek::Exact);
                }
                self.selection.select(Some(Item::Zoom));
            }
        });
        if let Some(kind) = add {
            self.player.pause();
            self.focus_text = matches!(kind, OverlayKind::Text { .. });
            let id = self.doc.add_overlay(kind, t, &self.info);
            self.fresh(Item::Overlay(id));
            self.selection.select(Some(Item::Overlay(id)));
        }

        let mut rows: Vec<(Item, String)> = self
            .doc
            .edit
            .overlays
            .iter()
            .map(|o| (Item::Overlay(o.id), overlay_name(o)))
            .collect();
        if !self.doc.edit.zoom.is_empty() {
            rows.push((Item::Zoom, "Zoom".into()));
        }
        if rows.is_empty() {
            hint(ui, "An effect starts at the playhead and stays to the end.");
            return;
        }
        ui.add_space(2.0);
        for (item, name) in rows {
            let selected = self.selection.item() == Some(item);
            let (r, remove) = list_row(ui, &name, selected, "Remove (Delete)");
            if r.clicked() {
                self.selection.select(Some(item));
                // Go to where it can be seen.
                if let Some(span) = self.doc.span(item, self.info.duration)
                    && !span.contains(t)
                {
                    let start = span.start + self.doc.fades(item).0;
                    self.player.pause();
                    self.seek(start, Seek::Exact);
                }
            }
            if remove {
                self.remove_item(item);
            }
        }
    }

    fn overlay(&mut self, ui: &mut egui::Ui, id: u32) {
        let height = f64::from(self.info.height.max(1));
        let focus = std::mem::take(&mut self.focus_text);
        let Some(o) = self.doc.overlay_mut(id) else {
            return;
        };
        let fonts = &mut self.fonts;
        match &mut o.kind {
            OverlayKind::Blur {
                shape,
                strength,
                feather: _,
            } => {
                let picked = ui.horizontal(|ui| {
                    segmented(
                        ui,
                        Some(*shape),
                        &[
                            Segment {
                                value: BlurShape::Rect,
                                label: "Box",
                                tooltip: "A blurred rectangle",
                                enabled: true,
                            },
                            Segment {
                                value: BlurShape::Ellipse,
                                label: "Circle",
                                tooltip: "A blurred circle or ellipse",
                                enabled: true,
                            },
                        ],
                    )
                });
                if let Some(s) = picked.inner {
                    *shape = s;
                }
                let r = slider(ui, "Strength", strength, 0.0..=1.0, |v| {
                    format!("{:.0}%", v * 100.0)
                });
                r.on_hover_text(format!(
                    "Blurs over about {:.0} pixels of the video",
                    blur_radius(*strength, height)
                ));
            }
            OverlayKind::Text {
                text,
                size,
                color,
                bold,
                background,
                font,
                outline: _,
                shadow: _,
            } => {
                let r = ui.add(
                    TextEdit::multiline(text)
                        .id_salt("overlay text")
                        .desired_rows(2)
                        .desired_width(ui.available_width()),
                );
                crate::probe_ui!(ui, r, "ed_text");
                if focus {
                    // With everything selected, so typing replaces the placeholder.
                    r.request_focus();
                    let mut state = TextEdit::load_state(ui.ctx(), r.id).unwrap_or_default();
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(text.chars().count()),
                        )));
                    state.store(ui.ctx(), r.id);
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Font").color(theme::MUTED));
                    fonts.picker(ui, font);
                });
                slider(ui, "Size", size, 0.02..=0.4, |v| {
                    format!("{:.0}%", v * 100.0)
                })
                .on_hover_text("Font size as a share of the picture's height");
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for c in SWATCHES {
                        if swatch(ui, c, *color == c) {
                            *color = c;
                        }
                    }
                    ui.spacing_mut().interact_size = vec2(30.0, 20.0);
                    ui.color_edit_button_srgb(color)
                        .on_hover_text("Any other colour");
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    check(ui, bold, "Bold");
                    check(ui, background, "Dark box behind");
                });
            }
        }
        let item = Item::Overlay(id);
        if let Some(o) = self.doc.overlay_mut(id) {
            let r = slider(ui, "Opacity", &mut o.opacity, 0.0..=1.0, |v| {
                format!("{:.0}%", v * 100.0)
            });
            crate::probe_ui!(ui, r, "ed_opacity");
            r.on_hover_text("How much of it shows: 100% fully, 0% not at all");
        }
        self.visible(ui, item);
        self.fade_sliders(ui, item, ["Fade in", "Fade out"]);
        self.movement(ui, item);
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let third = vec2((ui.available_width() - 12.0) / 3.0, 28.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.spacing_mut().button_padding.x = 2.0;
            let button = |ui: &mut egui::Ui, text: &str, hint: &str| {
                let r = ui.add_sized(third, Button::new(text));
                crate::probe_ui!(ui, r, "ed_do:{text}");
                r.on_hover_text(hint).clicked()
            };
            if button(ui, "Duplicate", "Make a copy of this effect (Ctrl+D)") {
                self.duplicate_selected();
            }
            if button(ui, "Split", SPLIT_HINT) {
                self.split_selected();
            }
            if button(ui, "Delete", "Remove this effect (Delete)") {
                self.remove_item(item);
            }
        });
    }

    /// How long an effect takes to appear and to disappear.
    fn fade_sliders(&mut self, ui: &mut egui::Ui, item: Item, names: [&str; 2]) {
        let Some(span) = self.doc.span(item, self.info.duration) else {
            return;
        };
        let (mut a, mut b) = self.doc.fades(item);
        let before = (a, b);
        // Long effects don't need fades as long as they are: 5 s keeps the slider usable. A
        // longer one, dragged on the timeline, stays.
        let most = |v: f64, other: f64| (span.len() - other).max(0.0).min(v.max(5.0));
        let show = |v: f64| {
            if v < 0.005 {
                "off".to_owned()
            } else {
                format!("{v:.2} s")
            }
        };
        ui.add_space(2.0);
        let (max_a, max_b) = (most(a, b), most(b, a));
        for (name, v, max) in [(names[0], &mut a, max_a), (names[1], &mut b, max_b)] {
            let r = slider(ui, name, v, 0.0..=max.max(0.01), show);
            crate::probe_ui!(ui, r, "ed_fade:{name}");
            if r.changed() {
                *v = ((*v * 20.0).round() / 20.0).min(max);
            }
            r.on_hover_text("Or drag the dot at the top corner of its bar on the timeline");
        }
        if (a, b) != before {
            // Only a zoom with a time of its own has eases.
            self.doc.set_span(item, span);
            self.doc.set_fades(item, (a, b));
        }
    }

    /// From when to when an effect is visible.
    fn visible(&mut self, ui: &mut egui::Ui, item: Item) {
        let Some(span) = self.doc.span(item, self.info.duration) else {
            return;
        };
        let (now, min) = (self.mark(), model::frame(self.fps));
        let end_now = if now >= model::last_frame(self.fps, self.info.duration) - min * 0.5 {
            self.info.duration
        } else {
            now
        };
        ui.add_space(4.0);
        let mut new = span;
        for (label, start) in [("From", true), ("To", false)] {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.add_sized(
                    vec2(34.0, 22.0),
                    egui::Label::new(RichText::new(label).color(theme::MUTED)),
                );
                let value = if start { span.start } else { span.end };
                let mut set = self.time_field(ui, label, value, 74.0);
                let r = ui.add(
                    Button::new(RichText::new("At playhead").size(theme::SMALL))
                        .min_size(vec2(0.0, 24.0)),
                );
                let what = if start {
                    "Show it from the playhead on"
                } else {
                    "Show it until the playhead"
                };
                if r.on_hover_text(what).clicked() {
                    set = Some(if start { now } else { end_now });
                }
                match set {
                    Some(t) if start => new.start = t,
                    Some(t) => new.end = t,
                    None => {}
                }
            });
        }
        if new != span {
            if new.end - new.start < min * 0.5 {
                self.say("It would never be visible: \"From\" has to be before \"To\".");
            } else {
                self.doc.set_span(item, new);
            }
        }
        if !new.contains(now) {
            let text = if item == Item::Zoom {
                "No zoom at the playhead"
            } else {
                "Not visible at the playhead"
            };
            ui.label(RichText::new(text).size(theme::SMALL).color(theme::WARN));
        }
    }

    /// The "Keyframes" switch and the key buttons.
    fn movement(&mut self, ui: &mut egui::Ui, item: Item) {
        ui.add_space(4.0);
        let mut on = self.keyed.on(&self.doc, item);
        let r = check(ui, &mut on, "Keyframes");
        crate::probe_ui!(ui, r, "ed_keyframes");
        let r = tip(
            r,
            "Off: it stays where you put it. On: dragging it sets its place at the playhead, \
             and it moves from key to key.",
        );
        if r.changed() {
            self.set_keyed(item, on);
        }
        if !on {
            return;
        }
        let t = self.mark();
        let (here, count) = match item {
            Item::Overlay(id) => self.doc.overlay(id).map_or((false, 0), |o| {
                (model::key_at(&o.keys, t, self.fps).is_some(), o.keys.len())
            }),
            Item::Zoom => (
                model::key_at(&self.doc.edit.zoom, t, self.fps).is_some(),
                self.doc.edit.zoom.len(),
            ),
        };
        let mut go = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            let button = |ui: &mut egui::Ui, on: bool, text: &str, hint: &str| {
                let r = ui.add_enabled(on, Button::new(text));
                crate::probe_ui!(ui, r, "ed_key:{text}");
                tip(r, hint).clicked()
            };
            if button(ui, true, "<", "Previous key") {
                go = Some(KeyMove::Previous);
            }
            let (text, hint) = if here {
                ("Remove key", "Remove the key at the playhead")
            } else {
                (
                    "Add key here",
                    "Keep the place it has at the playhead as a key",
                )
            };
            if button(ui, !here || count > 1, text, hint) {
                go = Some(KeyMove::Toggle);
            }
            if button(ui, true, ">", "Next key") {
                go = Some(KeyMove::Next);
            }
        });
        let s = if count == 1 { "" } else { "s" };
        hint(
            ui,
            &if count < 2 {
                format!("{count} key{s}. Move the playhead, then drag it to its next place.")
            } else {
                format!("{count} key{s}, the diamonds on the timeline.")
            },
        );
        match go {
            Some(KeyMove::Toggle) if here => self.remove_key(item, t),
            Some(KeyMove::Toggle) => self.add_key(item, t),
            Some(m) => {
                let forward = matches!(m, KeyMove::Next);
                let to = match item {
                    Item::Overlay(id) => self
                        .doc
                        .overlay(id)
                        .and_then(|o| model::neighbour(&o.keys, t, forward, self.fps)),
                    Item::Zoom => model::neighbour(&self.doc.edit.zoom, t, forward, self.fps),
                };
                if let Some(t) = to {
                    self.player.pause();
                    self.seek(t, Seek::Exact);
                }
            }
            None => {}
        }
    }

    /// Turning keyframes off keeps what is visible now; turning them on puts the first key at
    /// the playhead.
    pub(super) fn set_keyed(&mut self, item: Item, on: bool) {
        let t = self.mark();
        match item {
            Item::Overlay(id) => {
                if let Some(o) = self.doc.overlay_mut(id) {
                    let (x, y) = o.center_at(t);
                    o.keys = vec![PosKey { t, x, y }];
                }
            }
            Item::Zoom => self.doc.edit.zoom = vec![zoom_key_at(&self.doc.edit.zoom, t)],
        }
        if on {
            // The key buttons appear below: keep them in view.
            self.selection.changed = true;
            self.keyed.0.insert(item);
        } else {
            self.keyed.0.remove(&item);
        }
    }

    fn add_key(&mut self, item: Item, t: f64) {
        match item {
            Item::Overlay(id) => {
                let fps = self.fps;
                if let Some(o) = self.doc.overlay_mut(id) {
                    let (x, y) = o.center_at(t);
                    set_key(&mut o.keys, PosKey { t, x, y }, true, fps);
                }
            }
            Item::Zoom => {
                let k = zoom_key_at(&self.doc.edit.zoom, t);
                set_key(&mut self.doc.edit.zoom, k, true, self.fps);
            }
        }
    }

    fn zoom(&mut self, ui: &mut egui::Ui) {
        let t = self.mark();
        let mut k = zoom_key_at(&self.doc.edit.zoom, t);
        let r = slider(ui, "Zoom", &mut k.zoom, 1.0..=MAX_ZOOM, |v| {
            format!("{v:.1}x")
        });
        crate::probe_ui!(ui, r, "ed_zoom");
        if r.changed() {
            self.player.pause();
            let keyed = self.keyed.on(&self.doc, Item::Zoom);
            set_key(
                &mut self.doc.edit.zoom,
                model::pan(k, 0.0, 0.0),
                keyed,
                self.fps,
            );
        }
        hint(
            ui,
            "Drag the picture to choose what is shown; the mouse wheel zooms too.",
        );
        self.visible(ui, Item::Zoom);
        self.fade_sliders(ui, Item::Zoom, ["Ease in", "Ease out"]);
        self.movement(ui, Item::Zoom);
        if self.keyed.on(&self.doc, Item::Zoom) {
            hint(
                ui,
                "Keys change the zoom on the way. When it starts and ends is its bar on the \
                 timeline.",
            );
        }
        ui.add_space(4.0);
        if ui
            .add_sized(full_width(ui), Button::new("Reset zoom"))
            .on_hover_text("Show the whole picture again (Delete)")
            .clicked()
        {
            self.remove_item(Item::Zoom);
        }
    }
}

/// "Part 2 starts 0.8 s earlier, at a keyframe".
fn early_text(s: Snap, parts: usize) -> String {
    let who = if parts == 1 {
        "It".to_owned()
    } else {
        format!("Part {}", s.part + 1)
    };
    let by = s.wanted - s.real;
    let by = if by < 0.095 {
        format!("{by:.2} s")
    } else {
        fmt_len(by)
    };
    format!("{who} starts {by} earlier, at a keyframe")
}

/// A selectable line with an x at its end. Returns the line and whether x was clicked.
fn list_row(ui: &mut egui::Ui, text: &str, selected: bool, x_hint: &str) -> (egui::Response, bool) {
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
    let x_rect = egui::Rect::from_min_max(egui::pos2(rect.right() - 26.0, rect.top()), rect.max);
    let x = ui.interact(x_rect, r.id.with("x"), Sense::click());
    let (fill, line) = if selected {
        (theme::SELECTION, theme::ACCENT)
    } else if r.hovered() || x.hovered() {
        (theme::HOVER, theme::BORDER)
    } else {
        (theme::FIELD, theme::BORDER)
    };
    ui.painter().rect(
        rect,
        5.0,
        fill,
        Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
    let color = if selected {
        theme::TEXT_BRIGHT
    } else {
        theme::TEXT
    };
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        egui::FontId::proportional(theme::BODY - 0.5),
        color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 38.0);
    let galley = ui.painter().layout_job(job);
    let y = rect.center().y - galley.size().y / 2.0;
    ui.painter()
        .galley(egui::pos2(rect.left() + 9.0, y), galley, color);
    let c = x_rect.center();
    let stroke = Stroke::new(
        1.5,
        if x.hovered() {
            theme::ERROR
        } else {
            theme::MUTED
        },
    );
    for d in [vec2(3.5, 3.5), vec2(3.5, -3.5)] {
        ui.painter().line_segment([c - d, c + d], stroke);
    }
    let clicked = x.on_hover_text(x_hint).clicked();
    (r, clicked)
}

/// A labelled slider over the panel's width, with its value in words.
fn slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    show: impl Fn(f64) -> String,
) -> egui::Response {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).color(theme::MUTED));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(show(*value)).color(theme::TEXT_BRIGHT));
            });
        });
        ui.spacing_mut().slider_width = ui.available_width();
        ui.add(
            Slider::new(value, range)
                .show_value(false)
                .trailing_fill(true),
        )
    })
    .inner
}

fn swatch(ui: &mut egui::Ui, c: [u8; 3], selected: bool) -> bool {
    let (rect, r) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
    let line = if selected {
        Stroke::new(2.0, theme::ACCENT_HOVER)
    } else {
        Stroke::new(1.0, theme::CHECK_BORDER)
    };
    ui.painter().rect(
        rect.shrink(1.0),
        4.0,
        Color32::from_rgb(c[0], c[1], c[2]),
        line,
        egui::StrokeKind::Outside,
    );
    r.clicked()
}
