//! The cut editor: a full-window view over the queue with the picture, a timeline to cut on,
//! and the few effects there are (blur, text, zoom). It changes a copy of the job's trim and
//! edit; "Done" hands them back.

mod blur;
mod canvas;
mod icons;
mod model;
mod panel;
mod timeline;

pub use model::cell_label;

use crate::queue_view::elide_middle;
use crate::theme;
use crate::widgets::{DialogButton, MessageDialog, message_dialog, primary_button, tip};
use canvas::{Canvas, Scene, pill};
use egui::{
    Align, Align2, Button, FontId, Key, Layout, Modifiers, Rect, RichText, Slider, UiBuilder, Vec2,
    pos2, vec2,
};
use icons::{Icon, icon_button};
use model::{Busy, Doc, History, Snap, fmt_time};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use timeline::{Timeline, Track};
use vidcomp_core::{Edit, MediaInfo, Span, Trim, edited_duration};
use vidcomp_player::{Player, Seek};
use vidcomp_queue::{JobId, JobView};

const TOP: f32 = 48.0;
const TRANSPORT: f32 = 44.0;
const PANEL: f32 = 268.0;
/// How long a message stays on the picture.
const NOTICE: Duration = Duration::from_secs(4);

/// Something in the list of effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Item {
    Overlay(u32),
    Zoom,
}

/// What is selected: nothing, a cut, or an effect and maybe one of its keys.
#[derive(Debug, Default)]
pub struct Selection {
    item: Option<Item>,
    cut: Option<usize>,
    key: Option<f64>,
    /// The panel should scroll to the selected thing.
    changed: bool,
}

impl Selection {
    pub fn select(&mut self, item: Option<Item>) {
        self.changed |= item.is_some() && item != self.item;
        (self.item, self.cut, self.key) = (item, None, None);
    }

    pub fn select_cut(&mut self, i: usize) {
        self.changed |= self.cut != Some(i);
        (self.item, self.cut, self.key) = (None, Some(i), None);
    }

    pub fn select_key(&mut self, item: Item, t: f64) {
        self.select(Some(item));
        self.key = Some(t);
    }

    pub fn item(&self) -> Option<Item> {
        self.item
    }

    pub fn cut(&self) -> Option<usize> {
        self.cut
    }

    pub fn key(&self) -> Option<f64> {
        self.key
    }

    /// Forgets what the document no longer has (after an undo).
    fn check(&mut self, doc: &Doc) {
        let gone = match self.item {
            Some(Item::Overlay(id)) => doc.overlay(id).is_none(),
            Some(Item::Zoom) => doc.edit.zoom.is_empty(),
            None => false,
        };
        if gone {
            self.select(None);
        }
        if self.cut.is_some_and(|i| i >= doc.edit.cuts.len()) {
            self.cut = None;
        }
    }
}

/// Effects whose "Keyframes" switch is on. One with several keys always counts as on, so an
/// undo can't leave a moving effect that is edited as a still one.
#[derive(Debug, Default)]
pub struct Keyed(HashSet<Item>);

impl Keyed {
    pub fn on(&self, doc: &Doc, item: Item) -> bool {
        let keys = match item {
            Item::Overlay(id) => doc.overlay(id).map_or(0, |o| o.keys.len()),
            Item::Zoom => doc.edit.zoom.len(),
        };
        keys > 1 || self.0.contains(&item)
    }
}

/// How the editor was left.
pub enum Outcome {
    /// Nothing to store.
    Close,
    Store(JobId, Trim, Arc<Edit>),
}

pub struct Editor {
    id: JobId,
    name: String,
    info: Arc<MediaInfo>,
    fps: f64,
    player: Player,
    doc: Doc,
    original: Doc,
    history: History,
    selection: Selection,
    keyed: Keyed,
    /// Where "Cut out from here" was pressed.
    pending: Option<f64>,
    timeline: Timeline,
    canvas: Canvas,
    volume: f32,
    muted: bool,
    notice: Option<(String, Instant)>,
    confirm: Option<MessageDialog>,
    /// The question came from closing the window, which goes on once it is answered.
    quitting: bool,
    /// A text field had the keyboard, or a popup was open, last frame: Esc belongs to them.
    typing: bool,
    popup: bool,
    focus_text: bool,
    /// Playback was interrupted by dragging on the timeline and goes on afterwards.
    resume: bool,
    /// The parts playback was started with.
    playing_parts: Vec<Span>,
}

impl Editor {
    /// `None` when the job can't be edited (not analysed, or being compressed).
    /// `volume` and `muted` as last used (`None`: the player's default).
    pub fn open(
        ctx: &egui::Context,
        job: &JobView,
        volume: Option<f32>,
        muted: bool,
    ) -> Option<Self> {
        let info = Arc::clone(job.info.as_ref()?);
        if !job.can_trim() {
            return None;
        }
        let doc = Doc::new(&info, job.trim, &job.edit);
        let c = ctx.clone();
        // Pixels the picture can take up at this window size.
        let room = (ctx.content_rect().size() - vec2(PANEL, 200.0)).max(vec2(640.0, 360.0))
            * ctx.pixels_per_point();
        let mut player = Player::open(
            Arc::clone(&info),
            (room.x as u32, room.y as u32),
            Arc::new(move || c.request_repaint()),
        );
        player.seek(doc.start, Seek::Exact);
        let volume = volume.unwrap_or_else(|| player.volume());
        player.set_volume(if muted { 0.0 } else { volume });
        log::info!("editor: opened");
        Some(Self {
            id: job.id,
            name: job.name.to_string(),
            fps: if info.fps > 0.0 { info.fps } else { 30.0 },
            timeline: Timeline::new(info.duration),
            info,
            volume,
            player,
            original: doc.clone(),
            history: History::new(doc.clone()),
            doc,
            selection: Selection::default(),
            keyed: Keyed::default(),
            pending: None,
            canvas: Canvas::default(),
            muted,
            notice: None,
            confirm: None,
            quitting: false,
            typing: false,
            popup: false,
            focus_text: false,
            resume: false,
            playing_parts: Vec::new(),
        })
    }

    /// The volume slider and the mute button, to be remembered.
    pub fn sound(&self) -> (f32, bool) {
        (self.volume, self.muted)
    }

    fn now(&self) -> f64 {
        self.player.position()
    }

    /// The playhead for setting something there: while playing, the frame that is on screen
    /// (the sound the position follows runs between frames).
    fn mark(&self) -> f64 {
        if self.player.is_playing() {
            match self.player.frame() {
                Some(f) => f.time,
                None => model::to_frame(self.now(), self.fps),
            }
        } else {
            self.now()
        }
    }

    fn seek(&mut self, t: f64, how: Seek) {
        let t = t.clamp(0.0, model::last_frame(self.fps, self.info.duration));
        self.player.seek(t, how);
    }

    fn parts(&self) -> Vec<Span> {
        self.doc.parts(&self.info)
    }

    /// Parts a "Cut only" export starts early, once the keyframes are known.
    fn snaps(&self, parts: &[Span]) -> Vec<Snap> {
        match self.player.keyframes() {
            Some(k) if self.doc.edit.is_lossless() => model::early_starts(parts, &k),
            _ => Vec::new(),
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now()));
    }

    fn dirty(&self) -> bool {
        self.doc != self.original
    }

    // ------------------------------------------------------------------ actions

    fn play_pause(&mut self) {
        if self.player.is_playing() {
            self.player.pause();
            return;
        }
        let parts = self.parts();
        if parts.is_empty() {
            self.say("Everything is cut out, so there is nothing to play.");
            return;
        }
        self.playing_parts.clone_from(&parts);
        self.player.play(parts);
    }

    fn set_in(&mut self) {
        let t = self.mark();
        let end = self.doc.end;
        self.doc.set_in(t, self.fps, self.info.duration);
        if self.doc.end != end {
            self.say("IN is after the old OUT, so OUT went back to the end of the video.");
        }
    }

    fn set_out(&mut self) {
        let t = self.mark();
        let start = self.doc.start;
        self.doc.set_out(t, self.fps, self.info.duration);
        if self.doc.start != start {
            self.say("OUT is before the old IN, so IN went back to the start of the video.");
        }
    }

    /// Starts a cut at the playhead, or finishes the started one there.
    fn cut_here(&mut self) {
        let t = self.mark();
        let Some(from) = self.pending.take() else {
            self.pending = Some(t);
            self.selection.select(None);
            return;
        };
        match self.doc.cut(from, t, self.fps, self.info.duration) {
            Some(i) => self.selection.select_cut(i),
            None => {
                self.pending = Some(from);
                self.say("Move the playhead to where the cut should end first.");
            }
        }
    }

    fn undo(&mut self, redo: bool) {
        let done = if redo {
            self.history.redo(&mut self.doc)
        } else {
            self.history.undo(&mut self.doc)
        };
        if done {
            self.selection.check(&self.doc);
        }
    }

    /// Delete: a selected key, else the selected cut (which restores it) or effect.
    fn delete_selected(&mut self) {
        if let Some(i) = self.selection.cut() {
            if i < self.doc.edit.cuts.len() {
                self.doc.edit.cuts.remove(i);
            }
            self.selection.select(None);
        } else if let Some(item) = self.selection.item() {
            match self.selection.key() {
                Some(t) => self.remove_key(item, t),
                None => self.remove_item(item),
            }
        }
    }

    fn remove_item(&mut self, item: Item) {
        match item {
            Item::Overlay(id) => self.doc.edit.overlays.retain(|o| o.id != id),
            Item::Zoom => self.doc.edit.zoom.clear(),
        }
        self.keyed.0.remove(&item);
        self.selection.select(None);
    }

    /// The last key stays: an effect always has a position.
    fn remove_key(&mut self, item: Item, t: f64) {
        fn drop_key<K: model::Key>(keys: &mut Vec<K>, t: f64, fps: f64) {
            if keys.len() > 1
                && let Some(i) = model::key_at(keys, t, fps)
            {
                keys.remove(i);
            }
        }
        // Down to one key the switch must stay on (several keys alone kept it on).
        self.keyed.0.insert(item);
        match item {
            Item::Overlay(id) => {
                if let Some(o) = self.doc.overlay_mut(id) {
                    drop_key(&mut o.keys, t, self.fps);
                }
            }
            Item::Zoom => drop_key(&mut self.doc.edit.zoom, t, self.fps),
        }
        self.selection.key = None;
    }

    fn reset_all(&mut self) {
        self.doc = Doc {
            start: 0.0,
            end: self.info.duration,
            edit: Edit::default(),
        };
        self.keyed = Keyed::default();
        self.pending = None;
        self.selection.select(None);
        self.say("Everything is reset. Undo brings it back.");
    }

    fn step_seconds(&mut self, by: f64) {
        let t = model::to_frame(self.now() + by, self.fps);
        self.player.pause();
        self.seek(t, Seek::Exact);
    }

    fn step_frames(&mut self, by: i32) {
        // The player steps in the file's own frames; only the ends are guarded here.
        let last = model::last_frame(self.fps, self.info.duration);
        if by > 0 && self.now() >= last - model::frame(self.fps) * 0.5 {
            self.player.pause();
            return;
        }
        self.player.step(by);
    }

    fn jump(&mut self, forward: bool) {
        let points = self.doc.edit_points(self.info.duration);
        let to = model::next_point(points.into_iter(), self.now(), forward, self.fps);
        self.player.pause();
        if let Some(t) = to {
            self.seek(t, Seek::Exact);
        }
    }

    /// The window is being closed: true when that has to wait for the question about unsaved
    /// changes.
    pub fn asks_before_quit(&mut self) -> bool {
        self.quitting = self.dirty() && self.cancel().is_none();
        self.quitting
    }

    /// Closing the editor closes the window, too.
    pub fn quitting(&self) -> bool {
        self.quitting
    }

    fn cancel(&mut self) -> Option<Outcome> {
        if !self.dirty() {
            return Some(Outcome::Close);
        }
        self.player.pause();
        self.confirm = Some(MessageDialog::question(
            "Close the editor",
            "Discard the changes made here?",
        ));
        None
    }

    fn done(&mut self) -> Option<Outcome> {
        if self.parts().is_empty() {
            self.say("Everything is cut out. Restore a part first.");
            return None;
        }
        self.player.pause();
        if !self.dirty() {
            return Some(Outcome::Close);
        }
        let trim = self.doc.stored_trim(self.info.duration);
        Some(Outcome::Store(
            self.id,
            trim,
            Arc::new(self.doc.stored_edit()),
        ))
    }

    fn keys(&mut self, ui: &egui::Ui) -> Option<Outcome> {
        if self.typing || self.popup {
            return None;
        }
        let hit = |m: Modifiers, k: Key| ui.input_mut(|i| i.consume_key(m, k));
        const NONE: Modifiers = Modifiers::NONE;
        // The variants with more modifiers first: egui ignores an extra Shift.
        if hit(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) || hit(Modifiers::COMMAND, Key::Y) {
            self.undo(true);
        }
        if hit(Modifiers::COMMAND, Key::Z) {
            self.undo(false);
        }
        if ui.input(|i| i.modifiers.command) {
            return None;
        }
        if hit(NONE, Key::Space) {
            self.play_pause();
        }
        if hit(Modifiers::SHIFT, Key::ArrowLeft) {
            self.step_seconds(-1.0);
        }
        if hit(Modifiers::SHIFT, Key::ArrowRight) {
            self.step_seconds(1.0);
        }
        if hit(NONE, Key::ArrowLeft) {
            self.step_frames(-1);
        }
        if hit(NONE, Key::ArrowRight) {
            self.step_frames(1);
        }
        if hit(NONE, Key::ArrowUp) {
            self.jump(false);
        }
        if hit(NONE, Key::ArrowDown) {
            self.jump(true);
        }
        if hit(NONE, Key::Home) {
            self.seek(0.0, Seek::Exact);
        }
        if hit(NONE, Key::End) {
            self.seek(self.info.duration, Seek::Exact);
        }
        if hit(NONE, Key::I) {
            self.set_in();
        }
        if hit(NONE, Key::O) {
            self.set_out();
        }
        if hit(NONE, Key::X) {
            self.cut_here();
        }
        if hit(NONE, Key::Delete) {
            self.delete_selected();
        }
        if hit(NONE, Key::Escape) {
            if self.pending.take().is_some() {
                return None;
            }
            return self.cancel();
        }
        None
    }

    // ------------------------------------------------------------------ layout

    /// Draws the editor over all of `ui`. `blocked`: a dialog of the app is open.
    pub fn show(&mut self, ui: &mut egui::Ui, blocked: bool) -> Option<Outcome> {
        let ctx = ui.ctx().clone();
        // The wheel zooms the picture over several frames: one step as well.
        let busy = if ui.input(|i| {
            i.pointer.any_down()
                || i.pointer.any_released()
                || i.smooth_scroll_delta() != Vec2::ZERO
        }) {
            Busy::Pointer
        } else if ctx.egui_wants_keyboard_input() {
            Busy::Typing
        } else {
            Busy::No
        };
        self.history.frame(&self.doc, busy);

        let mut out = None;
        if let Some(d) = &self.confirm {
            match message_dialog(&ctx, egui::Id::unique("editor question"), d) {
                Some(DialogButton::Yes) => out = Some(Outcome::Close),
                Some(_) => (self.confirm, self.quitting) = (None, false),
                None => {}
            }
        } else if !blocked {
            out = self.keys(ui);
        }

        let all = ui.max_rect();
        let timeline_h = timeline::height(&self.doc) + 10.0;
        let below = all.bottom() - timeline_h;
        let top = Rect::from_min_max(all.min, pos2(all.right(), all.top() + TOP));
        let transport = Rect::from_min_max(
            pos2(all.left(), below - TRANSPORT),
            pos2(all.right(), below),
        );
        let panel = Rect::from_min_max(
            pos2(all.right() - PANEL, top.bottom()),
            pos2(all.right(), transport.top()),
        );
        let picture = Rect::from_min_max(
            pos2(all.left(), top.bottom()),
            pos2(panel.left(), transport.top()),
        );
        let lower = Rect::from_min_max(transport.min, all.max);
        for r in [top, panel, lower] {
            ui.painter().rect_filled(r, 0.0, theme::PANEL);
        }
        let line = egui::Stroke::new(1.0, theme::BORDER);
        ui.painter().hline(all.x_range(), top.bottom(), line);
        ui.painter().hline(all.x_range(), lower.top(), line);
        ui.painter().vline(panel.left(), panel.y_range(), line);

        let parts = self.parts();
        let row = |ui: &mut egui::Ui, id: &str, r: Rect| {
            ui.new_child(
                UiBuilder::new()
                    .id_salt(id)
                    .max_rect(r)
                    .layout(Layout::left_to_right(Align::Center)),
            )
        };
        let mut top_ui = row(ui, "editor top", top.shrink2(vec2(14.0, 7.0)));
        if let Some(o) = self.top_bar(&mut top_ui, &parts) {
            out = Some(o);
        }
        self.picture(ui, picture.shrink(10.0));
        let mut panel_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("editor panel")
                .max_rect(panel.shrink2(vec2(1.0, 1.0))),
        );
        self.panel(&mut panel_ui, &parts);
        let mut transport_ui = row(ui, "transport", transport.shrink2(vec2(14.0, 0.0)));
        self.transport(&mut transport_ui);

        // Edited this frame: the timeline shows it at once.
        let parts = self.parts();
        let snaps = self.snaps(&parts);
        let mut track = Track {
            t: self.player.position(),
            playing: self.player.is_playing(),
            doc: &mut self.doc,
            selection: &mut self.selection,
            keyed: &self.keyed,
            info: &self.info,
            fps: self.fps,
            pending: self.pending,
            parts: &parts,
            thumbs: self.player.thumbnails(),
            keyframes: self.player.keyframes(),
            snaps: &snaps,
        };
        let area = Rect::from_min_max(
            pos2(all.left(), below),
            pos2(all.right(), all.bottom() - 6.0),
        );
        let seek = self.timeline.show(ui, area, &mut track);
        if let Some((t, how)) = seek {
            // Every seek restarts playback, so it rests while something is dragged.
            if self.timeline.dragging() && self.player.is_playing() {
                self.player.pause();
                self.resume = true;
            }
            self.seek(t, how);
        }
        if self.resume && !self.timeline.dragging() {
            self.resume = false;
            if !self.player.is_playing() {
                self.play_pause();
            }
        }

        if self.player.is_playing() {
            let parts = self.parts();
            let settled = !ui.input(|i| i.pointer.any_down());
            if parts.is_empty() {
                self.player.pause();
            } else if settled && parts != self.playing_parts {
                self.playing_parts.clone_from(&parts);
                self.player.play(parts);
            }
            // The player wakes the UI for every frame; this only keeps the playhead moving
            // should it fall behind.
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        self.typing = ctx.text_edit_focused();
        self.popup = egui::Popup::is_any_open(&ctx);
        out
    }

    fn picture(&mut self, ui: &mut egui::Ui, room: Rect) {
        let t = self.now();
        let mut scene = Scene {
            doc: &mut self.doc,
            selection: &mut self.selection,
            keyed: &self.keyed,
            info: &self.info,
            fps: self.fps,
            t,
            playing: self.player.is_playing(),
            frame: self.player.frame(),
            error: self.player.error(),
        };
        if self.canvas.show(ui, room, &mut scene) {
            self.player.pause();
        }

        let message = match (self.pending, &self.notice) {
            (_, Some((text, at))) if at.elapsed() < NOTICE => {
                ui.ctx().request_repaint_after(NOTICE - at.elapsed());
                text.clone()
            }
            (Some(from), _) => format!(
                "Cutting out from {}. Move the playhead, then press \"to here\" (X). Esc cancels.",
                fmt_time(from)
            ),
            _ => {
                self.notice = None;
                return;
            }
        };
        let painter = ui.painter().with_clip_rect(room.expand(8.0));
        pill(
            &painter,
            room.center_bottom() - vec2(0.0, 8.0),
            Align2::CENTER_BOTTOM,
            &message,
        );
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, parts: &[Span]) -> Option<Outcome> {
        let mut out = None;
        let (can_undo, can_redo) = (
            self.history.can_undo(&self.doc),
            self.history.can_redo(&self.doc),
        );
        let name = self.name.clone();
        let duration = self.info.duration;
        let summary = model::summary(parts, duration);
        let whole = parts.len() == 1 && edited_duration(parts) >= duration - 0.0005;
        crate::widgets::trailing_row(
            ui,
            "editor top row",
            |ui| {
                let font = FontId::proportional(theme::TITLE - 2.0);
                let room = (ui.available_width() - 210.0).max(80.0);
                let shown = elide_middle(ui, &name, &font, room);
                ui.label(
                    RichText::new(shown.as_ref())
                        .font(font)
                        .strong()
                        .color(theme::TEXT_BRIGHT),
                )
                .on_hover_text(&name);
                ui.add_space(6.0);
                let (text, color) = if whole {
                    (
                        format!("{}, not cut", model::fmt_len(duration)),
                        theme::MUTED,
                    )
                } else if parts.is_empty() {
                    ("Everything is cut out".to_owned(), theme::WARN)
                } else {
                    (summary, theme::ACCENT_TEXT)
                };
                let r = ui.label(RichText::new(text).color(color).strong());
                crate::probe!(ui.ctx(), r.rect, "ed_summary");
                tip(
                    r,
                    "How long the result will be, and how many parts are joined",
                );
            },
            |ui| {
                let button = |ui: &mut egui::Ui, on: bool, text: &str, hint: &str| {
                    let r = ui.add_enabled(on, Button::new(text).min_size(vec2(0.0, 30.0)));
                    crate::probe_ui!(ui, r, "ed:{text}");
                    tip(r, hint).clicked()
                };
                if button(ui, can_undo, "Undo", "Undo the last change (Ctrl+Z)") {
                    self.undo(false);
                }
                if button(ui, can_redo, "Redo", "Redo what was undone (Ctrl+Y)") {
                    self.undo(true);
                }
                let changed = self.doc.trim(self.info.duration) != Trim::NONE
                    || self.doc.edit != Edit::default();
                if button(
                    ui,
                    changed,
                    "Reset all",
                    "Remove every cut and effect and keep the whole video",
                ) {
                    self.reset_all();
                }
                ui.add_space(10.0);
                if button(
                    ui,
                    true,
                    "Cancel",
                    "Close without keeping the changes (Esc)",
                ) {
                    out = self.cancel();
                }
                let r = primary_button(ui, "Done", !parts.is_empty());
                crate::probe_ui!(ui, r, "ed:Done");
                if tip(r, "Keep the changes and go back to the queue").clicked() {
                    out = self.done();
                }
            },
        );
        out
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        let playing = self.player.is_playing();
        ui.spacing_mut().item_spacing.x = 4.0;
        if icon_button(ui, Icon::ToStart, "To the start (Home)") {
            self.seek(0.0, Seek::Exact);
        }
        if icon_button(
            ui,
            Icon::Back,
            "One frame back (Left; Shift+Left: one second)",
        ) {
            self.step_frames(-1);
        }
        let icon = if playing { Icon::Pause } else { Icon::Play };
        if icon_button(ui, icon, "Play what is kept, or pause (Space)") {
            self.play_pause();
        }
        if icon_button(
            ui,
            Icon::Forward,
            "One frame on (Right; Shift+Right: one second)",
        ) {
            self.step_frames(1);
        }
        if icon_button(ui, Icon::ToEnd, "To the end (End)") {
            self.seek(self.info.duration, Seek::Exact);
        }
        ui.add_space(8.0);
        let t = self.now();
        ui.vertical(|ui| {
            ui.set_width(118.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(5.0);
            let r = ui.label(
                RichText::new(fmt_time(t))
                    .size(theme::TITLE)
                    .color(theme::TEXT_BRIGHT)
                    .strong(),
            );
            crate::probe!(ui.ctx(), r.rect, "ed_time");
            ui.label(
                RichText::new(format!(
                    "Frame {} of {}",
                    model::frame_number(t, self.fps) + 1,
                    model::frame_number(model::last_frame(self.fps, self.info.duration), self.fps)
                        + 1
                ))
                .size(theme::SMALL)
                .color(theme::MUTED),
            );
        });
        ui.add_space(8.0);
        let button = |ui: &mut egui::Ui, b: Button<'_>, id: &str, hint: &str| {
            let r = ui.add(b.min_size(vec2(0.0, 30.0)));
            crate::probe_ui!(ui, r, "ed:{id}");
            r.on_hover_text(hint).clicked()
        };
        if button(
            ui,
            Button::new("Set IN"),
            "Set IN",
            "Start the video at the playhead (I). Or drag the left handle.",
        ) {
            self.set_in();
        }
        if button(
            ui,
            Button::new("Set OUT"),
            "Set OUT",
            "End the video at the playhead (O). Or drag the right handle.",
        ) {
            self.set_out();
        }
        ui.add_space(8.0);
        if self.pending.is_some() {
            let b = Button::new(RichText::new("... to here").color(theme::WARN).strong())
                .stroke(egui::Stroke::new(1.0, theme::WARN));
            if button(ui, b, "cut", "Take out everything up to the playhead (X)") {
                self.cut_here();
            }
            if button(ui, Button::new("Cancel cut"), "cancel cut", "Keep it (Esc)") {
                self.pending = None;
            }
        } else if button(
            ui,
            Button::new("Cut out from here..."),
            "cut",
            "Take a piece out: press here at its start, move the playhead to its end, \
             press again (X both times). Or hold Shift and drag over it on the timeline.",
        ) {
            self.cut_here();
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().slider_width = 90.0;
            let before = (self.volume, self.muted);
            let r = ui.add(
                Slider::new(&mut self.volume, 0.0..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            );
            crate::probe_ui!(ui, r, "ed_volume");
            if r.changed() {
                self.muted = false;
            }
            r.on_hover_text("Preview volume. It doesn't change the video.");
            let icon = if self.muted || self.volume <= 0.0 {
                Icon::Muted
            } else {
                Icon::Sound
            };
            if icon_button(ui, icon, "Mute the preview") {
                self.muted = !self.muted;
            }
            if before != (self.volume, self.muted) {
                self.player
                    .set_volume(if self.muted { 0.0 } else { self.volume });
            }
        });
    }
}

/// What the self-test can ask for.
#[cfg(feature = "selftest")]
impl Editor {
    pub fn test_value(&self, key: &str) -> serde_json::Value {
        match key {
            "time" => fmt_time(self.now()).into(),
            "at_out" => {
                let left = self.doc.end - self.now();
                (left > 0.0 && left < model::frame(self.fps) * 1.5).into()
            }
            "summary" => model::summary(&self.parts(), self.info.duration).into(),
            "cuts" => self.doc.edit.cuts.len().into(),
            "overlays" => self.doc.edit.overlays.len().into(),
            "pending" => self.pending.is_some().into(),
            "question" => self.confirm.is_some().into(),
            "playing" => self.player.is_playing().into(),
            "volume" => ((f64::from(self.player.volume()) * 100.0).round() / 100.0).into(),
            "preview" => (self.player.frame().is_some() && self.player.error().is_none()).into(),
            _ => serde_json::Value::Null,
        }
    }
}

/// Room for a button that must not grow the panel.
fn full_width(ui: &egui::Ui) -> Vec2 {
    vec2(ui.available_width(), 28.0)
}
