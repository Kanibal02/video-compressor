//! The "Output" tab: where and how files are written, performance, what happens when a run
//! finishes, the Explorer "Send to" entry and the update checker.

use super::{Cx, OutputBrowse};
use crate::persist::keys;
use crate::theme;
use crate::widgets::{
    card, check, check_enabled, combo, form_row, hint, label_width, spin_i64, text_field, tip,
};
use egui::{Button, RichText, Vec2};
use vidcomp_core::Container;

const CONTAINERS: [(Container, &str); 2] = [(Container::Mp4, "MP4"), (Container::Mkv, "MKV")];

const LABELS: [&str; 4] = ["Folder", "File name", "Container", "Parallel jobs"];

const BROWSE_WIDTH: f32 = 76.0;

pub fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let lw = label_width(ui, &LABELS);
    card(ui, "Files", |ui| {
        let mut same = cx.state.same_dir;
        let r = check(ui, &mut same, "Save next to the original");
        crate::probe_ui!(ui, r, "same_dir");
        if r.changed() {
            same_dir_toggled(cx, same);
        }
        // The folder row stays usable while a folder is set or the box is unticked.
        let folder_enabled = !cx.settings.output_dir.is_empty() || !cx.state.same_dir;
        form_row(ui, lw, "Folder", folder_enabled, |ui| {
            let h = ui.spacing().interact_size.y;
            let room = ui.available_width() - BROWSE_WIDTH - ui.spacing().item_spacing.x;
            ui.allocate_ui(Vec2::new(room.max(80.0), h), |ui| {
                let r = text_field(ui, "output_dir", &mut cx.settings.output_dir);
                cx.settings_changed(r);
            });
            let r = ui.add(Button::new("Browse").min_size(Vec2::new(BROWSE_WIDTH, h)));
            crate::probe_ui!(ui, r, "browse_output");
            if r.clicked() {
                cx.request_output_folder(OutputBrowse::Button);
            }
        });
        form_row(ui, lw, "File name", true, |ui| {
            let r = text_field(ui, "name_template", &mut cx.settings.name_template);
            cx.settings_changed(r);
        });
        hint(ui, "Tokens: {name} {target} {res} {fps} {codec}");
        ui.add_space(4.0);
        form_row(ui, lw, "Container", true, |ui| {
            let r = combo(ui, "container", &mut cx.settings.container, &CONTAINERS);
            cx.settings_changed(r);
        });
        let r = check(
            ui,
            &mut cx.settings.overwrite,
            "Overwrite existing files (otherwise adds (2), (3)...)",
        );
        crate::probe_ui!(ui, r, "overwrite");
        cx.settings_changed(r);
        let r = check(ui, &mut cx.settings.strip_metadata, "Strip metadata");
        crate::probe_ui!(ui, r, "strip_metadata");
        cx.settings_changed(r);
    });

    card(ui, "Performance", |ui| {
        form_row(ui, lw, "Parallel jobs", true, |ui| {
            let r = spin_i64(ui, &mut cx.settings.parallel_jobs, 1..=6, 1, "");
            crate::probe_ui!(ui, r, "parallel_jobs");
            let r = tip(
                r,
                "Files encoded at the same time. 2 gets ~1.5x more throughput on\n\
                 RTX cards; more than 3 rarely helps.",
            );
            cx.settings_changed(r);
        });
        let r = check(
            ui,
            &mut cx.settings.low_priority,
            "Low process priority (keeps the PC responsive)",
        );
        crate::probe_ui!(ui, r, "low_priority");
        cx.settings_changed(r);
    });

    card(ui, "When finished", |ui| {
        for (key, default, text) in [
            (keys::PLAY_SOUND, true, "Play a sound"),
            (keys::OPEN_FOLDER, false, "Open the output folder"),
        ] {
            let mut on = cx.ui_state.bool(key, default);
            let r = check(ui, &mut on, text);
            crate::probe_ui!(ui, r, "{key}");
            if r.changed() {
                cx.ui_state.set_bool(key, on);
            }
            cx.ui_changed(r);
        }
    });

    card(ui, "Explorer", |ui| sendto_toggle(ui, cx));

    card(ui, "Updates", |ui| {
        if cx.updates.card(ui, cx.ui_state) {
            cx.mark_ui_changed();
        }
    });
}

/// 1.x `_same_dir_toggled`: ticking clears the folder; unticking with no folder set asks
/// for one (a cancelled dialog ticks the box again, see `SettingsView::output_dir_picked`).
fn same_dir_toggled(cx: &mut Cx<'_>, same: bool) {
    cx.state.same_dir = same;
    if same {
        if !cx.settings.output_dir.is_empty() {
            cx.settings.output_dir.clear();
            cx.mark_settings_changed();
        }
    } else if cx.settings.output_dir.is_empty() {
        cx.request_output_folder(OutputBrowse::SameDirUnticked);
    }
}

fn sendto_toggle(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let sendto = &mut cx.state.sendto;
    sendto.poll(ui.ctx());
    let mut on = sendto.installed().unwrap_or(false);
    let known = sendto.installed().is_some();
    let r = check_enabled(
        ui,
        known && !sendto.busy(),
        &mut on,
        "Add to the right-click Send to menu",
    );
    crate::probe_ui!(ui, r, "sendto");
    let r = tip(
        r,
        "Adds \"Video Compressor\" to Explorer's right-click \"Send to\" menu, so selected \
         videos and folders open straight in the queue.",
    );
    if r.changed() {
        sendto.set(ui.ctx(), on);
    }
    if let Some(e) = sendto.error() {
        ui.label(
            RichText::new(format!("Send to menu: {e}"))
                .color(theme::ERROR)
                .size(theme::SMALL),
        );
    } else if !known {
        hint(ui, "Checking the Send to menu...");
    }
}
