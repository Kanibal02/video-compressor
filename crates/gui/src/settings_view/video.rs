//! The "Res / FPS" tab: output resolution and framerate policy.

use super::Cx;
use crate::widgets::{
    card, check, check_enabled, combo, editable_combo, form_row, hint, label_width, spin_f64,
    spin_i64, text_field, tip,
};
use vidcomp_core::{FpsMode, ResMode};

const RES_MODES: [(ResMode, &str); 3] = [
    (ResMode::Auto, "Auto (calculated)"),
    (ResMode::Source, "Lock to source"),
    (ResMode::Fixed, "Fixed"),
];

const FPS_MODES: [(FpsMode, &str); 3] = [
    (FpsMode::Auto, "Auto (calculated)"),
    (FpsMode::Source, "Lock to source"),
    (FpsMode::Fixed, "Fixed"),
];

/// The "Fixed height" suggestions of the 1.x app; any other whole number can be typed.
const HEIGHTS: [i64; 9] = [2160, 1440, 1200, 1080, 900, 720, 540, 480, 360];

const LABELS: [&str; 6] = [
    "Mode",
    "Fixed height",
    "Never below",
    "Never above",
    "Fixed fps",
    "Allowed fps",
];

/// The 1.x field took `int(float(text))`. Unlike it, zero and negative heights (which
/// make no sense and break planning) are refused, as is anything not finite.
fn parse_height(text: &str) -> Option<i64> {
    let v: f64 = text.trim().parse().ok()?;
    // NaN fails the range test too.
    (1.0..1e9).contains(&v).then(|| v.trunc() as i64)
}

pub fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let lw = label_width(ui, &LABELS);
    card(ui, "Resolution", |ui| {
        form_row(ui, lw, "Mode", true, |ui| {
            let r = combo(ui, "res_mode", &mut cx.settings.res_mode, &RES_MODES);
            cx.settings_changed(r);
        });
        let res_mode = cx.settings.res_mode;
        form_row(ui, lw, "Fixed height", res_mode == ResMode::Fixed, |ui| {
            let r = editable_combo(
                ui,
                "fixed_height",
                &mut cx.settings.fixed_height,
                &HEIGHTS,
                parse_height,
            );
            cx.settings_changed(r);
        });
        let auto = res_mode == ResMode::Auto;
        form_row(ui, lw, "Never below", auto, |ui| {
            let r = spin_i64(ui, &mut cx.settings.min_height, 144..=4320, 8, "p");
            crate::probe_ui!(ui, r, "min_height");
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Never above", auto, |ui| {
            let r = spin_i64(ui, &mut cx.settings.max_height, 144..=4320, 8, "p");
            crate::probe_ui!(ui, r, "max_height");
            cx.settings_changed(r);
        });
        let r = check(
            ui,
            &mut cx.settings.snap_standard,
            "Snap to standard sizes (1080, 900, 720...)",
        );
        crate::probe_ui!(ui, r, "snap_standard");
        cx.settings_changed(r);
        hint(
            ui,
            "Heights mean the short side, so a 1080x1920 phone video counts as 1080p.",
        );
    });

    card(ui, "Framerate", |ui| {
        form_row(ui, lw, "Mode", true, |ui| {
            let r = combo(ui, "fps_mode", &mut cx.settings.fps_mode, &FPS_MODES);
            cx.settings_changed(r);
        });
        let fps_mode = cx.settings.fps_mode;
        form_row(ui, lw, "Fixed fps", fps_mode == FpsMode::Fixed, |ui| {
            let r = spin_f64(ui, &mut cx.settings.fixed_fps, 1.0..=240.0, 1.0, 2, "");
            crate::probe_ui!(ui, r, "fixed_fps");
            cx.settings_changed(r);
        });
        let auto = fps_mode == FpsMode::Auto;
        form_row(ui, lw, "Never below", auto, |ui| {
            let r = spin_f64(ui, &mut cx.settings.min_fps, 1.0..=240.0, 1.0, 0, "");
            crate::probe_ui!(ui, r, "min_fps");
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Never above", auto, |ui| {
            let r = spin_f64(ui, &mut cx.settings.max_fps, 1.0..=480.0, 1.0, 0, "");
            crate::probe_ui!(ui, r, "max_fps");
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Allowed fps", auto, |ui| {
            let r = text_field(ui, "fps_ladder", &mut cx.settings.fps_ladder);
            let r = tip(
                r,
                "Framerates Auto is allowed to pick from (plus the source fps).",
            );
            cx.settings_changed(r);
        });
        let r = check_enabled(
            ui,
            auto,
            &mut cx.settings.prefer_clean_fps,
            "Prefer even divisions (60→30, not 60→48, avoids judder)",
        );
        crate::probe_ui!(ui, r, "prefer_clean_fps");
        cx.settings_changed(r);
    });
}

#[cfg(test)]
mod tests {
    use super::parse_height;

    #[test]
    fn fixed_height_text_like_int_float() {
        assert_eq!(parse_height("720"), Some(720));
        assert_eq!(parse_height(" 1080.9 "), Some(1080));
        assert_eq!(parse_height("1e3"), Some(1000));
        assert_eq!(parse_height(""), None);
        assert_eq!(parse_height("72o"), None);
        assert_eq!(parse_height("0"), None);
        assert_eq!(parse_height("-480"), None);
        assert_eq!(parse_height("inf"), None);
        assert_eq!(parse_height("NaN"), None);
    }
}
