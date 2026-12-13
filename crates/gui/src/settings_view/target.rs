//! The "Target" tab: how big the output may be and how the budget is spent.

use super::Cx;
use crate::widgets::{
    captioned_slider, card, check, chip, combo, combo_sized, form_row, hint, label_width, spin_f64,
    spin_i64, tip,
};
use egui::Vec2;
use vidcomp_core::{IfSmaller, SizeUnit, TargetMode};

const MODES: [(TargetMode, &str); 4] = [
    (TargetMode::Size, "File size"),
    (TargetMode::Percent, "% of original size"),
    (TargetMode::Bitrate, "Bitrate (total)"),
    (TargetMode::Quality, "Constant quality (no size limit)"),
];

const UNITS: [(SizeUnit, &str); 2] = [(SizeUnit::MB, "MB"), (SizeUnit::MiB, "MiB")];

const IF_SMALLER: [(IfSmaller, &str); 3] = [
    (IfSmaller::Copy, "Copy the original"),
    (IfSmaller::Skip, "Skip it"),
    (IfSmaller::Encode, "Re-encode anyway"),
];

/// Size presets in MB, with the service each one fits.
const PRESETS: [(u32, &str); 6] = [
    (8, ""),
    (10, "Discord free"),
    (25, ""),
    (50, "Discord Nitro Basic"),
    (100, ""),
    (500, "Discord Nitro"),
];

/// Width the six preset chips need at their roomy size (6 x ~32.5 + 5 gaps of 4).
const CHIPS_ROOMY: f32 = 218.0;

const LABELS: [&str; 9] = [
    "Mode",
    "Size",
    "Presets",
    "Percent",
    "Bitrate",
    "Quality (CQ/CRF)",
    "Safety margin",
    "Max attempts",
    "If already small enough",
];

const UNIT_WIDTH: f32 = 76.0;

fn balanced(v: i64) -> String {
    if (40..=60).contains(&v) {
        "balanced".into()
    } else {
        v.to_string()
    }
}

pub fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let lw = label_width(ui, &LABELS);
    let mode = cx.settings.target_mode;
    card(ui, "Target", |ui| {
        form_row(ui, lw, "Mode", true, |ui| {
            let r = combo(ui, "target_mode", &mut cx.settings.target_mode, &MODES);
            cx.settings_changed(r);
        });

        // Only the field the mode uses is shown, as in the 1.x app.
        match mode {
            TargetMode::Size => {
                form_row(ui, lw, "Size", true, |ui| {
                    let room = ui.available_width() - UNIT_WIDTH - ui.spacing().item_spacing.x;
                    let h = ui.spacing().interact_size.y;
                    ui.allocate_ui(Vec2::new(room.max(60.0), h), |ui| {
                        let r = spin_f64(
                            ui,
                            &mut cx.settings.target_size,
                            0.5..=100_000.0,
                            1.0,
                            1,
                            "",
                        );
                        crate::probe_ui!(ui, r, "target_size");
                        cx.settings_changed(r);
                    });
                    let r = combo_sized(
                        ui,
                        "size_unit",
                        &mut cx.settings.size_unit,
                        &UNITS,
                        UNIT_WIDTH,
                    );
                    let r = tip(r, "MB = 1,000,000 bytes (safer), MiB = 1,048,576 bytes");
                    cx.settings_changed(r);
                });

                form_row(ui, lw, "Presets", true, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        // Compact, so the six presets fit one line at the default width, and
                        // tighter still in the narrowest panel (minimum window size).
                        let tight = ui.available_width() < CHIPS_ROOMY;
                        let (gap, pad, min_w) = if tight {
                            (3.0, 4.0, 28.0)
                        } else {
                            (4.0, 6.0, 32.0)
                        };
                        ui.spacing_mut().item_spacing = Vec2::new(gap, 4.0);
                        ui.spacing_mut().button_padding.x = pad;
                        for (mb, text) in PRESETS {
                            let mut r = chip(ui, &mb.to_string(), min_w);
                            crate::probe!(ui.ctx(), r.rect, "preset{mb}");
                            if !text.is_empty() {
                                r = r.on_hover_text(text);
                            }
                            if r.clicked() {
                                cx.settings.target_size = f64::from(mb);
                                cx.settings.target_mode = TargetMode::Size;
                                cx.mark_settings_changed();
                            }
                        }
                    });
                });
            }
            TargetMode::Percent => {
                form_row(ui, lw, "Percent", true, |ui| {
                    let r = spin_f64(
                        ui,
                        &mut cx.settings.target_percent,
                        1.0..=100.0,
                        1.0,
                        2,
                        " %",
                    );
                    crate::probe_ui!(ui, r, "target_percent");
                    cx.settings_changed(r);
                });
            }
            TargetMode::Bitrate => {
                form_row(ui, lw, "Bitrate", true, |ui| {
                    let r = spin_i64(
                        ui,
                        &mut cx.settings.target_bitrate,
                        100..=200_000,
                        250,
                        " kbps",
                    );
                    crate::probe_ui!(ui, r, "target_bitrate");
                    cx.settings_changed(r);
                });
            }
            TargetMode::Quality => {
                form_row(ui, lw, "Quality (CQ/CRF)", true, |ui| {
                    let r = spin_i64(ui, &mut cx.settings.cq, 10..=51, 1, "");
                    crate::probe_ui!(ui, r, "cq");
                    let r = tip(
                        r,
                        "Lower = better quality & bigger file. ~23-28 is visually good.",
                    );
                    cx.settings_changed(r);
                });
            }
        }
    });

    // The sliders steer the automatic resolution/fps choice, which quality mode doesn't make.
    let auto = mode != TargetMode::Quality;
    card(ui, "How to hit the target", |ui| {
        ui.add_enabled_ui(auto, |ui| {
            let r = captioned_slider(
                ui,
                &mut cx.settings.priority,
                0..=100,
                "Keep smoothness (fps)",
                "Keep detail (resolution)",
                balanced,
            );
            crate::probe_ui!(ui, r, "priority");
            cx.settings_changed(r);
            hint(
                ui,
                "When the budget is tight, which do you sacrifice first? Left keeps 60 fps and \
                 lowers resolution, right keeps 1440p and lowers fps.",
            );
            ui.add_space(8.0);
            let r = captioned_slider(
                ui,
                &mut cx.settings.quality_bias,
                0..=100,
                "Cleaner frames",
                "More pixels",
                balanced,
            );
            crate::probe_ui!(ui, r, "quality_bias");
            cx.settings_changed(r);
            hint(
                ui,
                "Left downscales more so each frame stays crisp and artifact-free; right keeps \
                 resolution higher and accepts more compression artifacts.",
            );
        });
        ui.add_space(6.0);
        let r = check(
            ui,
            &mut cx.settings.smart_probe,
            "Smart analysis (measure how hard the content is to compress)",
        );
        crate::probe_ui!(ui, r, "smart_probe");
        let r = tip(
            r,
            "Encodes a few short samples on the GPU when files are added (~1-3 s),\n\
             so fast action gets downscaled more than static footage.",
        );
        cx.settings_changed(r);
    });

    // Margin and retries only make sense when there is a size to hit.
    let sized = matches!(mode, TargetMode::Size | TargetMode::Percent);
    card(ui, "Accuracy", |ui| {
        form_row(ui, lw, "Safety margin", sized, |ui| {
            let r = spin_f64(ui, &mut cx.settings.safety_margin, 0.0..=25.0, 1.0, 2, " %");
            crate::probe_ui!(ui, r, "safety_margin");
            let r = tip(
                r,
                "Aims this much below the target size.\n\
                 Files under the target are always kept; only files over it are re-encoded.",
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Max attempts", sized, |ui| {
            let r = spin_i64(ui, &mut cx.settings.max_attempts, 1..=5, 1, "");
            crate::probe_ui!(ui, r, "max_attempts");
            let r = tip(
                r,
                "If the result is over the target, re-encode with a corrected bitrate.",
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "If already small enough", sized, |ui| {
            let r = combo(ui, "if_smaller", &mut cx.settings.if_smaller, &IF_SMALLER);
            cx.settings_changed(r);
        });
    });
}
