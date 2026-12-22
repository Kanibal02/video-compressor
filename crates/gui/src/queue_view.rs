//! The queue: toolbar, the virtualised job table (selection, tooltips, context menu,
//! double-click), the empty-queue hint and the trim dialog. It only reads rows and returns
//! [`QueueAction`]s; the app applies them to the queue.

use crate::theme;
use crate::widgets::{progress_cell, trailing_row};
use egui::{Align, Color32, FontId, Key, Layout, Modifiers, RichText, Sense, Vec2};
use egui_extras::{Column, TableBuilder};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use vidcomp_core::{
    Trim, complexity_label, edited_duration, fmt_dur, fmt_kbps, fmt_size, segments,
};
use vidcomp_queue::{JobId, JobStatus, JobView, trim_from_text};

const HEADERS: [&str; 6] = [
    "File",
    "Source",
    "Output plan",
    "Cut / edit",
    "Progress",
    "Result",
];
const ROW_HEIGHT: f32 = 32.0;
/// The File column takes what is left, but never less than this.
const FILE_MIN: f32 = 120.0;
/// Preferred and minimum widths of the other columns (Source .. Result).
const COL_PREF: [f32; 5] = [172.0, 200.0, 122.0, 130.0, 105.0];
const COL_MIN: [f32; 5] = [60.0, 70.0, 68.0, 78.0, 54.0];

#[derive(Debug, Clone, PartialEq)]
pub enum QueueAction {
    AddFiles,
    AddFolder,
    ClearFinished,
    ClearAll,
    Remove(Vec<JobId>),
    Reset(Vec<JobId>),
    SetTrim(JobId, Trim),
    CopyOutputs(Vec<PathBuf>),
    Reveal(PathBuf),
    Open(PathBuf),
    /// Open the cut editor.
    Edit(JobId),
}

/// An open trim dialog.
struct TrimDialog {
    id: JobId,
    name: String,
    duration: f64,
    start: String,
    end: String,
    error: Option<String>,
    focused: bool,
}

#[derive(Default)]
pub struct QueueView {
    selected: HashSet<JobId>,
    /// Where Shift+click / Shift+arrow ranges start.
    anchor: Option<JobId>,
    trim: Option<TrimDialog>,
    scroll_to: Option<usize>,
    /// The context menu opened from the keyboard (Shift+F10 / the Menu key) on this row;
    /// `true` until the row was drawn and the menu opened.
    key_menu: Option<(JobId, bool)>,
    fit: ColumnFit,
}

/// Keeps the columns inside the table when the table gets narrower (a smaller window or a
/// wider settings panel): the 1.x table showed a scroll bar instead, egui would clip them.
#[derive(Default)]
struct ColumnFit {
    /// Table width last frame.
    width: f32,
    /// Width the columns need besides their contents (margins, lines), measured.
    overhead: f32,
    /// The File column was at its minimum last frame (the others may overflow).
    file_at_min: bool,
    /// The other columns were narrowed below their preferred widths.
    squeezed: bool,
}

impl ColumnFit {
    /// Widths for the Source..Result columns that fit `width`, and whether the stored widths
    /// must be reset to them this frame.
    fn plan(&mut self, width: f32) -> ([f32; 5], bool) {
        let overhead = if self.overhead > 0.0 {
            self.overhead
        } else {
            60.0
        };
        let room = (width - overhead - FILE_MIN).max(0.0);
        let widths = share(room);
        let scale = room / COL_PREF.iter().sum::<f32>();
        let shrank = self.width > 0.0 && width < self.width - 0.5;
        let grew = self.width > 0.0 && width > self.width + 0.5;
        // Only on a size change: a column the user dragged wider is left alone.
        let reset = (shrank && self.file_at_min) || (grew && self.squeezed);
        if reset || self.width == 0.0 {
            self.squeezed = scale < 1.0;
        }
        self.width = width;
        (widths, reset)
    }

    /// What the table actually used this frame.
    fn measured(&mut self, width: f32, used: &[f32]) {
        let Some(&file) = used.first() else { return };
        self.file_at_min = file <= FILE_MIN + 1.0;
        if !self.file_at_min {
            self.overhead = (width - used.iter().sum::<f32>()).max(0.0);
        }
    }
}

/// The preferred widths, or as much of them as fits `room`: all shrink by the same share, but
/// none below its minimum (the others make up for it).
fn share(room: f32) -> [f32; 5] {
    let at =
        |scale: f32| -> [f32; 5] { std::array::from_fn(|i| (COL_PREF[i] * scale).max(COL_MIN[i])) };
    let (mut low, mut high) = (0.0, 1.0);
    if at(1.0).iter().sum::<f32>() <= room {
        return COL_PREF;
    }
    for _ in 0..20 {
        let mid = (low + high) / 2.0;
        if at(mid).iter().sum::<f32>() <= room {
            low = mid;
        } else {
            high = mid;
        }
    }
    at(low)
}

/// The 1.x app's trim field text: whole seconds as `m:ss`, anything else with 2 decimals.
fn trim_text(v: Option<f64>) -> String {
    match v {
        None => String::new(),
        Some(t) if t == t.trunc() => fmt_dur(t),
        Some(t) => format!("{t:.2}"),
    }
}

impl QueueView {
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    pub fn selected(&self) -> &HashSet<JobId> {
        &self.selected
    }

    pub fn dialog_open(&self) -> bool {
        self.trim.is_some()
    }

    /// Selected jobs in row order.
    fn selected_ids(&self, rows: &[JobView]) -> Vec<JobId> {
        rows.iter()
            .filter(|j| self.selected.contains(&j.id))
            .map(|j| j.id)
            .collect()
    }

    /// Forgets selected rows that are gone.
    pub fn rows_changed(&mut self, rows: &[JobView]) {
        if self.selected.is_empty() && self.anchor.is_none() {
            return;
        }
        let ids: HashSet<JobId> = rows.iter().map(|j| j.id).collect();
        self.selected.retain(|id| ids.contains(id));
        if self.anchor.is_some_and(|a| !ids.contains(&a)) {
            self.anchor = None;
        }
        if let Some(t) = &self.trim
            && !ids.contains(&t.id)
        {
            self.trim = None;
        }
    }

    pub fn select_all(&mut self, rows: &[JobView]) {
        self.selected = rows.iter().map(|j| j.id).collect();
    }

    fn click(&mut self, rows: &[JobView], idx: usize, mods: Modifiers) {
        let Some(id) = rows.get(idx).map(|j| j.id) else {
            return;
        };
        let anchor_idx = self
            .anchor
            .and_then(|a| rows.iter().position(|j| j.id == a));
        if mods.shift {
            let a = anchor_idx.unwrap_or(idx);
            if !mods.command {
                self.selected.clear();
            }
            let (lo, hi) = if a <= idx { (a, idx) } else { (idx, a) };
            self.selected.extend(rows[lo..=hi].iter().map(|j| j.id));
            if anchor_idx.is_none() {
                self.anchor = Some(id);
            }
        } else if mods.command {
            if !self.selected.remove(&id) {
                self.selected.insert(id);
            }
            self.anchor = Some(id);
        } else {
            self.selected.clear();
            self.selected.insert(id);
            self.anchor = Some(id);
        }
    }

    /// Delete, Ctrl+A and the arrow keys. Call only when no text field or dialog has the
    /// keyboard.
    pub fn handle_keys(&mut self, ctx: &egui::Context, rows: &[JobView]) -> Vec<QueueAction> {
        let mut out = Vec::new();
        let (delete, all, up, down, shift, menu) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Delete),
                i.consume_key(Modifiers::COMMAND, Key::A),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.modifiers.shift,
                i.consume_key(Modifiers::SHIFT, Key::F10)
                    || i.consume_key(Modifiers::NONE, Key::Menu),
            )
        });
        if menu {
            // The menu of the selection, shown at the row in focus (like Explorer).
            let target = self
                .anchor
                .filter(|a| self.selected.contains(a))
                .or_else(|| self.selected_ids(rows).first().copied());
            if let Some(id) = target
                && let Some(idx) = rows.iter().position(|j| j.id == id)
            {
                self.key_menu = Some((id, true));
                self.scroll_to = Some(idx);
            }
        }
        if delete && !self.selected.is_empty() {
            out.push(QueueAction::Remove(self.selected_ids(rows)));
        }
        if all {
            self.select_all(rows);
        }
        if (up || down) && !rows.is_empty() {
            let current = self
                .anchor
                .and_then(|a| rows.iter().position(|j| j.id == a));
            let next = match (current, up) {
                (None, _) => 0,
                (Some(i), true) => i.saturating_sub(1),
                (Some(i), false) => (i + 1).min(rows.len() - 1),
            };
            if shift {
                let keep = self.anchor;
                self.click(rows, next, Modifiers::SHIFT);
                self.anchor = keep.or(self.anchor);
                // Shift+arrow moves the far end, so track it separately from the anchor.
                self.selected.insert(rows[next].id);
            } else {
                self.click(rows, next, Modifiers::NONE);
            }
            self.scroll_to = Some(next);
        }
        out
    }

    pub fn show(&mut self, ui: &mut egui::Ui, rows: &[JobView]) -> Vec<QueueAction> {
        let mut out = Vec::new();
        self.toolbar(ui, rows, &mut out);
        ui.add_space(6.0);
        let table_rect = ui.available_rect_before_wrap();
        egui::Frame::new()
            .fill(theme::PANEL)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.table(ui, rows, &mut out);
            });
        crate::probe!(ui.ctx(), table_rect, "table");
        if rows.is_empty() {
            // Every line centred, like the 1.x label (`Align2` alone only centres the block).
            let mut job = egui::text::LayoutJob::simple(
                "Drop videos or folders here\n\nor use  + Add files\n\n\
                 Then compress them, or press  Edit  to cut them,\n\
                 blur something, add text or zoom in"
                    .to_owned(),
                FontId::proportional(17.0),
                theme::FAINT,
                f32::INFINITY,
            );
            job.halign = Align::Center;
            let galley = ui.painter().layout_job(job);
            // Centred rows are laid out around x = 0.
            let pos = table_rect.center() - Vec2::new(0.0, galley.size().y / 2.0);
            ui.painter().galley(pos, galley, theme::FAINT);
        }
        self.trim_dialog(ui.ctx(), &mut out);
        out
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, rows: &[JobView], out: &mut Vec<QueueAction>) {
        let count = rows.len();
        let lead = |ui: &mut egui::Ui| {
            ui.label(
                RichText::new("Queue")
                    .size(theme::TITLE)
                    .strong()
                    .color(theme::TEXT_BRIGHT),
            );
            // In the narrowest window the buttons need the room.
            if count > 0 && ui.available_width() > 64.0 {
                let files = if count == 1 { "file" } else { "files" };
                ui.label(
                    RichText::new(format!("{count} {files}"))
                        .color(theme::MUTED)
                        .size(theme::SMALL),
                );
            }
        };
        let buttons = [
            ("+ Add files", QueueAction::AddFiles, "Add videos (Ctrl+O)"),
            (
                "+ Add folder",
                QueueAction::AddFolder,
                "Add every video in a folder and its subfolders",
            ),
            (
                "Clear finished",
                QueueAction::ClearFinished,
                "Remove done, failed and cancelled files",
            ),
            (
                "Clear all",
                QueueAction::ClearAll,
                "Remove every file (only finished ones while compressing)",
            ),
        ];
        // One selected file that isn't being compressed.
        let mut picked = rows.iter().filter(|j| self.selected.contains(&j.id));
        let (one, more) = (picked.next(), picked.next().is_some());
        let editable = one.filter(|j| !more && j.can_trim());
        let edit_tip = if editable.is_some() {
            "Cut the selected video, or add blur, text and zoom"
        } else if more {
            "Select just one file to edit it"
        } else if one.is_some_and(|j| j.status.is_busy()) {
            "This file is being worked on"
        } else if one.is_some() {
            "This file could not be read"
        } else {
            "Click a file in the list first, then edit it here"
        };
        trailing_row(ui, "toolbar", lead, |ui| {
            // Five buttons have to fit the narrowest window.
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.spacing_mut().button_padding.x = 8.0;
            let r = edit_button(ui, "Edit video", editable.is_some());
            crate::probe_ui!(ui, r, "btn:Edit video");
            if crate::widgets::tip(r, edit_tip).clicked()
                && let Some(j) = editable
            {
                out.push(QueueAction::Edit(j.id));
            }
            for (label, action, tip) in buttons {
                let r = ui.add(egui::Button::new(label).min_size(Vec2::new(0.0, 30.0)));
                crate::probe_ui!(ui, r, "btn:{label}");
                if r.on_hover_text(tip).clicked() {
                    out.push(action);
                }
            }
        });
    }

    fn table(&mut self, ui: &mut egui::Ui, rows: &[JobView], out: &mut Vec<QueueAction>) {
        // Labels are text-selectable by default and would eat the clicks meant for the row.
        ui.style_mut().interaction.selectable_labels = false;
        ui.visuals_mut().selection.bg_fill = theme::SELECTION;
        let mods = ui.input(|i| i.modifiers);
        let mut click: Option<(usize, Modifiers)> = None;
        let mut menu: Option<MenuChoice> = None;
        let mut double: Option<usize> = None;
        let mut edit: Option<JobId> = None;
        let selected = &self.selected;
        let key_menu = self.key_menu;
        let mut key_menu_opened = false;
        let mut key_menu_gone = key_menu.is_some_and(|(_, pending)| !pending);
        let ctx = ui.ctx().clone();
        let table_width = ui.available_width();
        let (widths, reset) = self.fit.plan(table_width);
        let mut used_widths = Vec::new();

        let mut tb = TableBuilder::new(ui)
            .id_salt("queue")
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(FILE_MIN).clip(true));
        for (w, min) in widths.iter().zip(COL_MIN) {
            tb = tb.column(Column::initial(*w).at_least(min).clip(true));
        }
        let mut tb = tb.auto_shrink([false, false]);
        if reset {
            tb.reset();
        }
        if let Some(i) = self.scroll_to.take() {
            tb = tb.scroll_to_row(i, None);
        }
        tb.header(30.0, |mut h| {
            for t in HEADERS {
                h.col(|ui| {
                    ui.label(
                        RichText::new(t)
                            .color(theme::MUTED)
                            .size(theme::SMALL)
                            .strong(),
                    );
                });
            }
        })
        .body(|body| {
            used_widths = body.widths().to_vec();
            // Lays out only the visible rows.
            body.rows(ROW_HEIGHT, rows.len(), |mut row| {
                let i = row.index();
                let j = &rows[i];
                let sel = selected.contains(&j.id);
                row.set_selected(sel);
                // Muted text is too dark on the selection colour.
                let muted = if sel {
                    theme::MUTED_SELECTED
                } else {
                    theme::MUTED
                };
                let mut in_cell = false;
                let mut cell = |r: egui::Response| in_cell |= r.double_clicked();
                let (_, r) = row.col(|ui| file_cell(ui, j));
                cell(r);
                let (_, r) = row.col(|ui| source_cell(ui, j, muted));
                cell(r);
                let (rect, r) = row.col(|ui| plan_cell(ui, j));
                if i < 40 {
                    crate::probe!(&ctx, rect, "plan{i}");
                }
                cell(r);
                let (rect, r) = row.col(|ui| {
                    if edit_cell(ui, j, muted) {
                        edit = Some(j.id);
                    }
                });
                if i < 40 {
                    crate::probe!(&ctx, rect, "trim{i}");
                }
                cell(r);
                let (rect, r) = row.col(|ui| progress_column(ui, j));
                if j.stage.contains("retry") {
                    crate::probe!(&ctx, rect, "prog_long");
                }
                cell(r);
                let (rect, r) = row.col(|ui| result_cell(ui, j));
                if j.result.as_ref().is_some_and(|r| r.over_target) {
                    crate::probe!(&ctx, rect, "result_over");
                }
                cell(r);
                let r = row.response();
                if i < 40 {
                    crate::probe!(&ctx, r.rect, "row{i}");
                }
                if in_cell || r.double_clicked() {
                    double = Some(i);
                } else if r.clicked() {
                    click = Some((i, mods));
                }
                if r.secondary_clicked() && !selected.contains(&j.id) {
                    click = Some((i, Modifiers::NONE));
                }
                let mut popup = egui::Popup::context_menu(&r);
                let by_key = key_menu.filter(|(id, _)| *id == j.id);
                if let Some((_, open_now)) = by_key {
                    popup = popup.at_position(r.rect.left_bottom() + Vec2::new(24.0, 0.0));
                    if open_now {
                        popup = popup.open_memory(Some(egui::SetOpenCommand::Bool(true)));
                        key_menu_opened = true;
                    }
                }
                let shown = popup.show(|ui| {
                    // A right-click on an unselected row acts on that row alone (it becomes
                    // the selection this frame).
                    let ids: Vec<&JobView> = if selected.contains(&j.id) {
                        rows.iter().filter(|r| selected.contains(&r.id)).collect()
                    } else {
                        vec![j]
                    };
                    if let Some(c) = context_menu(ui, &ids) {
                        menu = Some(c);
                        ui.close();
                    }
                });
                if by_key.is_some() && shown.is_some() {
                    key_menu_gone = false;
                }
            });
        });
        self.fit.measured(table_width, &used_widths);
        if key_menu_opened {
            self.key_menu = key_menu.map(|(id, _)| (id, false));
        } else if key_menu_gone {
            self.key_menu = None;
        }

        if let Some((i, m)) = click {
            self.click(rows, i, m);
        }
        if let Some(id) = edit {
            // Selected as well, so it is easy to find again afterwards.
            self.selected = HashSet::from([id]);
            self.anchor = Some(id);
            out.push(QueueAction::Edit(id));
        }
        if let Some(i) = double {
            let j = &rows[i];
            if let Some(out_path) = done_output(j) {
                out.push(QueueAction::Reveal(out_path));
            } else if j.can_trim() {
                out.push(QueueAction::Edit(j.id));
            }
        }
        match menu {
            Some(MenuChoice::Action(a)) => out.push(a),
            Some(MenuChoice::Trim(id)) => {
                if let Some(j) = rows.iter().find(|j| j.id == id) {
                    self.open_trim(j);
                }
            }
            None => {}
        }
    }

    fn open_trim(&mut self, j: &JobView) {
        let duration = j.info.as_ref().map_or(0.0, |i| i.duration);
        self.trim = Some(TrimDialog {
            id: j.id,
            name: j.name.to_string(),
            duration,
            start: trim_text(j.trim.start),
            end: trim_text(j.trim.end),
            error: None,
            focused: false,
        });
    }

    fn trim_dialog(&mut self, ctx: &egui::Context, out: &mut Vec<QueueAction>) {
        let Some(d) = &mut self.trim else { return };
        let mut ok = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique("trim dialog"))
            .frame(crate::widgets::dialog_frame(ctx))
            .show(ctx, |ui| {
                ui.set_width(380.0);
                // One line even for very long names (elided in the middle, full in the tip).
                let title = format!("Trim - {}", d.name);
                let font = FontId::proportional(theme::BODY + 1.0);
                let shown = elide_middle(ui, &title, &font, ui.available_width());
                ui.add(
                    egui::Label::new(RichText::new(shown.as_ref()).font(font).strong()).truncate(),
                )
                .on_hover_text(&title);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Duration: {}   (formats: 75, 1:15, 0:01:15.5)",
                        fmt_dur(d.duration)
                    ))
                    .color(theme::MUTED),
                );
                ui.add_space(8.0);
                egui::Grid::new("trim grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Start");
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut d.start)
                                .hint_text("0:00")
                                .desired_width(200.0),
                        );
                        crate::probe!(ui.ctx(), r.rect, "trim_start");
                        if !d.focused {
                            r.request_focus();
                            d.focused = true;
                        }
                        ui.end_row();
                        ui.label("End");
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut d.end)
                                .hint_text(fmt_dur(d.duration))
                                .desired_width(200.0),
                        );
                        crate::probe!(ui.ctx(), r.rect, "trim_end");
                        ui.end_row();
                    });
                if let Some(e) = &d.error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(e).color(theme::ERROR));
                }
                ui.add_space(10.0);
                trailing_row(
                    ui,
                    "trim buttons",
                    |_| {},
                    |ui| {
                        let o = ui.add(egui::Button::new("OK").min_size(Vec2::new(84.0, 30.0)));
                        crate::probe_ui!(ui, o, "trim_ok");
                        let c = ui.add(egui::Button::new("Cancel").min_size(Vec2::new(84.0, 30.0)));
                        crate::probe_ui!(ui, c, "trim_cancel");
                        cancel |= c.clicked();
                        ok |= o.clicked();
                    },
                );
                // Enter in either field confirms, as in the 1.x dialog. Enter on a focused
                // button clicks that button instead (egui), so it never overrides Cancel.
                ok |= !cancel && ui.input(|i| i.key_pressed(Key::Enter));
            });
        if !ok && modal.should_close() {
            cancel = true;
        }
        if ok {
            match trim_from_text(&d.start, &d.end, d.duration) {
                Ok(trim) => {
                    out.push(QueueAction::SetTrim(d.id, trim));
                    self.trim = None;
                }
                Err(e) => d.error = Some(e),
            }
        } else if cancel {
            self.trim = None;
        }
    }
}

enum MenuChoice {
    Action(QueueAction),
    Trim(JobId),
}

fn done_output(j: &JobView) -> Option<PathBuf> {
    match (&j.status, &j.result) {
        (JobStatus::Done, Some(r)) if !r.output.is_empty() => Some(PathBuf::from(&r.output)),
        _ => None,
    }
}

/// The 1.x context menu, with the same availability rules.
fn context_menu(ui: &mut egui::Ui, jobs: &[&JobView]) -> Option<MenuChoice> {
    ui.set_min_width(250.0);
    let mut choice = None;
    let item = |ui: &mut egui::Ui, label: &str| {
        let r = ui.button(label);
        crate::probe!(ui.ctx(), r.rect, "menu:{label}");
        r.clicked()
    };
    let one = if jobs.len() == 1 { jobs.first() } else { None };
    let done: Vec<PathBuf> = jobs.iter().filter_map(|j| done_output(j)).collect();
    if let Some(first) = done.first().cloned() {
        if item(ui, "Copy output file (paste into Discord)") {
            choice = Some(QueueAction::CopyOutputs(done.clone()));
        }
        if item(ui, "Show output in Explorer") {
            choice = Some(QueueAction::Reveal(first.clone()));
        }
        if item(ui, "Play output") {
            choice = Some(QueueAction::Open(first));
        }
        ui.separator();
    }
    if let Some(j) = one {
        if item(ui, "Play original") {
            choice = Some(QueueAction::Open(j.path.to_path_buf()));
        }
        if item(ui, "Show original in Explorer") {
            choice = Some(QueueAction::Reveal(j.path.to_path_buf()));
        }
    }
    let idle: Vec<&&JobView> = jobs.iter().filter(|j| !j.status.is_busy()).collect();
    if let Some(j) = one.filter(|j| j.info.is_some() && !j.status.is_busy()) {
        ui.separator();
        if item(ui, "Edit (cut, blur, text, zoom)...") {
            choice = Some(QueueAction::Edit(j.id));
        }
        if item(ui, "Set trim...") {
            return Some(MenuChoice::Trim(j.id));
        }
        if j.trim != Trim::NONE && item(ui, "Clear trim") {
            choice = Some(QueueAction::SetTrim(j.id, Trim::NONE));
        }
    }
    if !idle.is_empty() {
        ui.separator();
        let redo: Vec<JobId> = idle
            .iter()
            .filter(|j| j.status.is_finished())
            .map(|j| j.id)
            .collect();
        if !redo.is_empty() && item(ui, "Reset to ready (compress again)") {
            choice = Some(QueueAction::Reset(redo));
        }
        if item(ui, "Remove") {
            choice = Some(QueueAction::Remove(jobs.iter().map(|j| j.id).collect()));
        }
    }
    choice.map(MenuChoice::Action)
}

/// A cell's text, elided in the middle like the 1.x table (`Qt::ElideMiddle`), so the end of
/// a long file name (its extension) and of the other texts stays visible.
fn cell_label(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let shown = elide_middle(ui, text, &font, ui.available_width());
    // `truncate` as well: rounding can leave the elided text a fraction too wide.
    ui.add(egui::Label::new(RichText::new(shown.as_ref()).color(color)).truncate())
}

/// `text` shortened to `max` points by cutting out its middle (`…`). Sums glyph advances in
/// one pass instead of laying out candidates: table cells call this every frame while a
/// list scrolls. Kerning is ignored, hence a small safety margin (the label also truncates).
pub fn elide_middle<'a>(ui: &egui::Ui, text: &'a str, font: &FontId, max: f32) -> Cow<'a, str> {
    ui.ctx().fonts_mut(|f| {
        let widths: Vec<f32> = text.chars().map(|c| f.glyph_width(font, c)).collect();
        if max <= 0.0 || widths.iter().sum::<f32>() <= max {
            return Cow::Borrowed(text);
        }
        let budget = max - f.glyph_width(font, '…') - 2.0;
        let chars: Vec<char> = text.chars().collect();
        let (mut left, mut right) = (0, chars.len());
        let mut used = 0.0;
        let mut from_left = true;
        while left < right {
            let i = if from_left { left } else { right - 1 };
            if used + widths[i] > budget {
                break;
            }
            used += widths[i];
            if from_left {
                left += 1;
            } else {
                right -= 1;
            }
            from_left = !from_left;
        }
        let mut out: String = chars[..left].iter().collect();
        out.push('…');
        out.extend(&chars[right..]);
        Cow::Owned(out)
    })
}

fn file_cell(ui: &mut egui::Ui, j: &JobView) {
    cell_label(ui, &j.name, theme::TEXT).on_hover_ui(|ui| {
        ui.label(j.path.display().to_string());
    });
}

fn source_cell(ui: &mut egui::Ui, j: &JobView, muted: Color32) {
    match &j.info {
        Some(info) => {
            cell_label(ui, &info.describe(), muted)
                .on_hover_ui(|ui| {
                    let hdr = if info.hdr { ", HDR" } else { "" };
                    ui.label(format!(
                        "{}x{} @ {:.3} fps\nCodec: {} ({}{hdr})\nAudio tracks: {}\nContent complexity: {}",
                        info.width,
                        info.height,
                        info.fps,
                        info.vcodec,
                        info.pix_fmt,
                        info.audio.len(),
                        complexity_label(j.complexity)
                    ));
                });
        }
        None => {
            let t = if j.status == JobStatus::Analysing {
                "reading..."
            } else {
                "-"
            };
            ui.label(RichText::new(t).color(muted));
        }
    }
}

/// The button that opens the editor: "Edit", or what was done there or trimmed in a few words
/// (in full in the tooltip). True when clicked. A file that can't be edited now only shows the
/// text.
fn edit_cell(ui: &mut egui::Ui, j: &JobView, muted: Color32) -> bool {
    let trim = j.trim_label();
    let edited = crate::editor::cell_label(j.info.as_ref(), j.trim, &j.edit);
    let trimmed = j.trim != Trim::NONE;
    let mut tip = Vec::new();
    if let Some((_, full)) = &edited {
        tip.push(format!("Edited: {full}"));
    }
    if trimmed {
        tip.push(format!("Trim: {trim}"));
    }
    if let Some(info) = j.info.as_ref().filter(|_| !tip.is_empty()) {
        let kept = edited_duration(&segments(info, j.trim, &j.edit));
        tip.push(format!(
            "Length: {} of {}",
            fmt_dur(kept),
            fmt_dur(info.duration)
        ));
    }
    let done = edited.map(|(short, _)| short).or(trimmed.then_some(trim));
    if !j.can_trim() {
        let r = cell_label(ui, done.as_deref().unwrap_or("-"), muted);
        if !tip.is_empty() {
            r.on_hover_text(tip.join("\n"));
        }
        return false;
    }
    tip.push(if done.is_some() {
        "Click to change it in the editor".into()
    } else {
        "Cut this video, or add blur, text and zoom".to_owned()
    });
    let size = Vec2::new(ui.available_width().max(24.0), ROW_HEIGHT - 8.0);
    let (rect, r) = ui.allocate_exact_size(size, Sense::click());
    let hot = r.hovered() || r.has_focus();
    let (fill, line) = if hot {
        (theme::ACCENT.gamma_multiply(0.55), theme::ACCENT_HOVER)
    } else {
        (theme::BANNER, theme::ACCENT.gamma_multiply(0.75))
    };
    ui.painter().rect(
        rect,
        6.0,
        fill,
        egui::Stroke::new(1.0, line),
        egui::StrokeKind::Inside,
    );
    let color = match done {
        Some(_) if !hot => theme::ACCENT_TEXT,
        _ => theme::TEXT_BRIGHT,
    };
    let font = FontId::proportional(theme::BODY - 0.5);
    let text = done.as_deref().unwrap_or("Edit");
    let mut from = 27.0;
    let mut shown = elide_middle(ui, text, &font, rect.width() - from - 5.0);
    if shown != text {
        // In a narrow window the words say more than the scissors.
        from = 7.0;
        shown = elide_middle(ui, text, &font, rect.width() - from - 5.0);
    } else {
        let icon = rect.left_center() + Vec2::new(15.0, 0.0);
        crate::editor::draw_scissors(ui.painter(), icon, color);
    }
    ui.painter()
        .with_clip_rect(rect.intersect(ui.clip_rect()))
        .text(
            rect.left_center() + Vec2::new(from, 0.0),
            egui::Align2::LEFT_CENTER,
            shown.as_ref(),
            font,
            color,
        );
    r.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Edit {}", j.name))
    });
    r.on_hover_text(tip.join("\n")).clicked()
}

/// A button with scissors.
fn edit_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.scope(|ui| {
        let pad = ui.spacing().button_padding;
        let (fill, line) = (theme::BANNER, theme::ACCENT.gamma_multiply(0.75));
        if enabled {
            let v = &mut ui.visuals_mut().widgets.inactive;
            (v.weak_bg_fill, v.bg_stroke.color) = (fill, line);
        }
        // The leading space is where the icon goes.
        let r = ui.add_enabled(
            enabled,
            egui::Button::new(format!("      {text}")).min_size(Vec2::new(0.0, 30.0)),
        );
        let color = if enabled {
            theme::TEXT_BRIGHT
        } else {
            theme::FAINT
        };
        let icon = r.rect.left_center() + Vec2::new(pad.x + 7.0, 0.0);
        crate::editor::draw_scissors(ui.painter(), icon, color);
        r
    })
    .inner
}

fn plan_cell(ui: &mut egui::Ui, j: &JobView) {
    if j.edit.is_lossless() && j.info.is_some() {
        cell_label(ui, "Cut only, no quality loss", theme::quality_color("CQ")).on_hover_text(
            "The video is copied, not compressed: very fast, and the target size and the \
             other settings don't apply. Parts start at a keyframe.",
        );
        return;
    }
    let Some(p) = &j.plan else {
        ui.label(j.plan_label());
        return;
    };
    let keep = j.edit.is_keep_quality();
    let color = theme::quality_color(if keep { "CQ" } else { &p.quality });
    cell_label(ui, &j.plan_label(), color).on_hover_ui(|ui| {
        let mut tip = vec![format!(
            "Output: {}x{} @ {:.3} fps",
            p.width, p.height, p.fps
        )];
        if keep {
            tip.push(
                "Keep quality: encoded so well that you won't see a difference. The target size \
                 doesn't apply, and the file can get larger than the original."
                    .into(),
            );
        }
        if let Some(v) = p.video_kbps {
            tip.push(format!("Video: {}", fmt_kbps(v)));
        }
        if p.audio_streams > 0 {
            tip.push(format!("Audio: {} kbps x{}", p.audio_kbps, p.audio_streams));
        }
        if let Some(b) = p.est_bytes().filter(|b| *b != 0) {
            tip.push(format!("Expected size: ≤ {}", fmt_size(Some(b as f64))));
        }
        tip.push(format!(
            "Content complexity: {}",
            complexity_label(j.complexity)
        ));
        if let Some(qp) = p.est_qp {
            tip.push(format!("Predicted quality: {} (≈QP {qp:.0})", p.quality));
        }
        tip.extend(p.notes.iter().map(|n| format!("Note: {n}")));
        ui.label(tip.join("\n"));
    });
}

fn progress_column(ui: &mut egui::Ui, j: &JobView) {
    let (fraction, color) = match j.status {
        JobStatus::Encoding => (Some(j.progress as f32), theme::ACCENT),
        JobStatus::Done => (Some(1.0), theme::DONE),
        JobStatus::Failed => (Some(1.0), theme::FAILED),
        _ => (None, theme::ACCENT),
    };
    ui.add_space(4.0);
    let full = j.progress_label();
    // Long stage texts ("Pass 2/2 (retry 2/3)", "Waiting for a free GPU encoder") don't fit
    // a narrow column: then the percentage and speed, or the percentage alone.
    let mut texts = vec![full.as_str()];
    let short;
    let pct;
    if j.status == JobStatus::Encoding {
        pct = format!("{:.0}%", j.progress * 100.0);
        short = match j.speed {
            Some(sp) if sp != 0.0 => format!("{pct} · {sp:.1}x"),
            _ => pct.clone(),
        };
        texts.extend([short.as_str(), pct.as_str()]);
    }
    let (r, shortened) = progress_cell(ui, fraction, color, &texts);
    if j.status == JobStatus::Failed && !j.error.is_empty() {
        r.on_hover_text(&*j.error);
    } else if shortened {
        r.on_hover_text(full);
    }
}

fn result_cell(ui: &mut egui::Ui, j: &JobView) {
    let text = j.result_label();
    match (j.status, &j.result) {
        (JobStatus::Done, Some(r)) => {
            let color = if r.over_target {
                theme::WARN
            } else {
                theme::CELL
            };
            cell_label(ui, &text, color).on_hover_ui(|ui| {
                let mut tip = Vec::new();
                if !r.output.is_empty() {
                    tip.push(format!("Output: {}", r.output));
                }
                if let Some(info) = j.info.as_ref().filter(|i| i.size > 0 && r.size > 0) {
                    tip.push(format!(
                        "{} → {} ({:.1}%)",
                        fmt_size(Some(info.size as f64)),
                        fmt_size(Some(r.size as f64)),
                        r.size as f64 / info.size as f64 * 100.0
                    ));
                }
                if r.attempts > 1 {
                    tip.push(format!("Took {} attempts to fit the target", r.attempts));
                }
                if r.over_target {
                    tip.push(
                        "⚠ Still over the target size - lower the target or raise attempts/margin"
                            .into(),
                    );
                }
                if r.gpu_fallback {
                    tip.push("GPU decode failed for this file, used CPU decode".into());
                }
                tip.push(format!("Time: {:.1}s", r.elapsed));
                ui.label(tip.join("\n"));
            });
        }
        (JobStatus::Failed, _) => {
            ui.label(RichText::new(text).color(theme::ERROR))
                .on_hover_text(&*j.error);
        }
        _ => {
            ui.label(text);
        }
    }
}
