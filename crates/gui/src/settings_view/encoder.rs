//! The "Encoder" tab: video encoder, rate control and processing options.

use super::Cx;
use crate::bottom_bar::codec_tip;
use crate::widgets::{
    FIELD_MAX, captioned_slider, card, check, check_enabled, combo, combo_tip, form_row, hint,
    label_width, tip,
};
use egui::Button;
use vidcomp_core::{
    Decoder, ENCODERS, EncoderSpec, Family, Multipass, RateControl, Scaler, encoder_by_name,
};

const RATE_CONTROLS: [(RateControl, &str); 2] = [
    (RateControl::Vbr, "VBR (better quality)"),
    (RateControl::Cbr, "CBR (strict size)"),
];

const MULTIPASS: [(Multipass, &str); 3] = [
    (Multipass::Disabled, "Off"),
    (Multipass::Qres, "Quarter-res pre-pass"),
    (Multipass::Fullres, "Full-res pre-pass"),
];

const DECODERS: [(Decoder, &str); 3] = [
    (Decoder::Auto, "Auto"),
    (Decoder::Cpu, "CPU (all cores)"),
    (Decoder::Gpu, "GPU (NVDEC)"),
];

const SCALERS: [(Scaler, &str); 3] = [
    (Scaler::Lanczos, "Lanczos (sharpest)"),
    (Scaler::Bicubic, "Bicubic"),
    (Scaler::Bilinear, "Bilinear (fastest)"),
];

const LABELS: [&str; 7] = [
    "Codec",
    "Speed",
    "Mode",
    "NVENC multipass",
    "Lookahead",
    "Decoder",
    "Scaler",
];

const NOT_AVAILABLE: &str = "  (not available)";

fn speed_label(v: i64) -> String {
    if v == 4 {
        format!("{v}  (recommended)")
    } else {
        v.to_string()
    }
}

/// The 1.x encoder hint: the codec's tooltip on one line plus where it runs.
fn encoder_hint(enc: &EncoderSpec) -> String {
    let runs = if enc.family == Family::Cpu {
        "  Runs on the CPU - much slower but slightly more efficient."
    } else {
        "  Runs on the GPU - very fast."
    };
    format!("{}{runs}", codec_tip(enc.codec).replace('\n', " "))
}

/// The encoder drop-down: every known encoder in table order; once detection has finished,
/// the ones that don't work on this PC are greyed and marked "(not available)".
fn encoder_combo(ui: &mut egui::Ui, cx: &mut Cx<'_>) -> egui::Response {
    let available = |e: &EncoderSpec| {
        cx.encoders
            .is_none_or(|l| l.iter().any(|a| a.name == e.name))
    };
    let label = |e: &EncoderSpec| {
        if available(e) {
            e.label.to_owned()
        } else {
            format!("{}{NOT_AVAILABLE}", e.label)
        }
    };
    let selected = encoder_by_name(&cx.settings.encoder)
        .map(label)
        .unwrap_or_default();
    let mut picked: Option<&'static str> = None;
    let width = ui.available_width().clamp(90.0, FIELD_MAX);
    let mut r = egui::ComboBox::from_id_salt("encoder")
        .width(width)
        .truncate()
        .selected_text(&selected)
        .show_ui(ui, |ui| {
            for e in &ENCODERS {
                let on = e.name == cx.settings.encoder;
                let item = ui.add_enabled(available(e), Button::selectable(on, label(e)));
                crate::probe_ui!(ui, item, "encoder={}", e.name);
                if item.clicked() && !on {
                    picked = Some(e.name);
                }
            }
        })
        .response;
    crate::probe_ui!(ui, r, "encoder");
    if let Some(name) = picked {
        cx.settings.encoder = name.to_owned();
        r.mark_changed();
    }
    // "(recommended)", "(plays everywhere)"... are cut off in a narrow panel.
    combo_tip(r, &selected, width)
}

pub fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let lw = label_width(ui, &LABELS);
    card(ui, "Encoder", |ui| {
        form_row(ui, lw, "Codec", true, |ui| {
            let r = encoder_combo(ui, cx);
            cx.settings_changed(r);
        });
        if let Some(enc) = encoder_by_name(&cx.settings.encoder) {
            hint(ui, &encoder_hint(enc));
            ui.add_space(4.0);
        }
        form_row(ui, lw, "Speed", true, |ui| {
            let r = captioned_slider(
                ui,
                &mut cx.settings.speed,
                1..=7,
                "Fastest",
                "Slowest",
                speed_label,
            );
            crate::probe_ui!(ui, r, "speed");
            let r = tip(
                r,
                "NVENC presets p1-p7. Measured on a 1440p60 clip: p4 is ~40% faster than p5 \
                 with the same quality;\np5-p7 barely improve anything. AV1 loses almost \
                 nothing even at 2-3.",
            );
            cx.settings_changed(r);
        });
    });

    let enc = encoder_by_name(&cx.settings.encoder);
    let nvenc = enc.is_some_and(|e| e.family == Family::Nvenc);
    let gpu = enc.is_some_and(|e| e.family != Family::Cpu);
    let ten_bit = enc.is_some_and(|e| e.ten_bit);
    card(ui, "Rate control", |ui| {
        form_row(ui, lw, "Mode", gpu, |ui| {
            let r = combo(
                ui,
                "rate_control",
                &mut cx.settings.rate_control,
                &RATE_CONTROLS,
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "NVENC multipass", nvenc, |ui| {
            let r = combo(ui, "multipass", &mut cx.settings.multipass, &MULTIPASS);
            let r = tip(
                r,
                "NVENC's built-in 2-pass. Costs little speed on RTX cards.",
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Lookahead", nvenc, |ui| {
            let r = crate::widgets::spin_i64(ui, &mut cx.settings.lookahead, 0..=60, 1, " frames");
            crate::probe_ui!(ui, r, "lookahead");
            cx.settings_changed(r);
        });
        for (value, text, enabled, name) in [
            (
                &mut cx.settings.spatial_aq,
                "Spatial AQ (more bits to flat areas, less banding)",
                nvenc,
                "spatial_aq",
            ),
            (
                &mut cx.settings.temporal_aq,
                "Temporal AQ (better on static parts of the frame)",
                nvenc,
                "temporal_aq",
            ),
            (
                &mut cx.settings.ten_bit,
                "10-bit output (HEVC/AV1 - less banding, slightly less compatible)",
                ten_bit,
                "ten_bit",
            ),
        ] {
            let r = check_enabled(ui, enabled, value, text);
            crate::probe_ui!(ui, r, "{name}");
            cx.changed.settings |= r.changed();
        }
    });

    card(ui, "Processing", |ui| {
        form_row(ui, lw, "Decoder", nvenc, |ui| {
            let r = combo(ui, "decoder", &mut cx.settings.decoder, &DECODERS);
            let r = tip(
                r,
                "Auto uses CPU decode (usually fastest) and NVDEC for heavy 4K HEVC/AV1.\n\
                 Falls back to CPU automatically if the GPU can't decode a file.",
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Scaler", true, |ui| {
            let r = combo(ui, "scaler", &mut cx.settings.scaler, &SCALERS);
            cx.settings_changed(r);
        });
        let r = check(
            ui,
            &mut cx.settings.tonemap_hdr,
            "Convert HDR to SDR (fixes washed-out phone HDR clips)",
        );
        crate::probe_ui!(ui, r, "tonemap_hdr");
        cx.settings_changed(r);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_matches_the_1x_text() {
        let hevc = encoder_by_name("hevc_nvenc").map(encoder_hint);
        assert_eq!(
            hevc.as_deref(),
            Some(
                "H.265 - ~25% smaller than H.264 at the same quality. Plays on phones, Macs \
                 and PCs with a hardware HEVC decoder (most GPUs since ~2016). Some browsers \
                 / very old PCs can't play it.  Runs on the GPU - very fast."
            )
        );
        let x264 = encoder_by_name("libx264").map(encoder_hint);
        assert!(x264.is_some_and(|h| h.ends_with(
            "for the same quality.  Runs on the CPU - much slower but slightly more efficient."
        )));
        assert_eq!(speed_label(4), "4  (recommended)");
        assert_eq!(speed_label(5), "5");
    }
}
