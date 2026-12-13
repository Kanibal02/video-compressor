//! The "Audio" tab.

use super::Cx;
use crate::widgets::{card, check, combo, form_row, label_width, tip};
use vidcomp_core::{AudioCodec, AudioMode};

const MODES: [(AudioMode, &str); 4] = [
    (AudioMode::First, "First track only"),
    (AudioMode::Mix, "Mix all tracks into one"),
    (AudioMode::All, "Keep all tracks"),
    (AudioMode::None, "No audio"),
];

const CODECS: [(AudioCodec, &str); 3] = [
    (AudioCodec::Aac, "AAC (compatible)"),
    (AudioCodec::Opus, "Opus (better at low bitrate)"),
    (AudioCodec::Copy, "Copy original"),
];

/// The bitrate drop-down's values in kbps.
pub const BITRATES: [i64; 9] = [32, 48, 64, 96, 128, 160, 192, 256, 320];
const BITRATE_LABELS: [&str; 9] = [
    "32 kbps", "48 kbps", "64 kbps", "96 kbps", "128 kbps", "160 kbps", "192 kbps", "256 kbps",
    "320 kbps",
];

const LABELS: [&str; 3] = ["Tracks", "Codec", "Bitrate"];

pub fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>) {
    let lw = label_width(ui, &LABELS);
    card(ui, "Audio", |ui| {
        form_row(ui, lw, "Tracks", true, |ui| {
            let r = combo(ui, "audio_mode", &mut cx.settings.audio_mode, &MODES);
            let r = tip(
                r,
                "OBS recordings often have separate game / mic tracks - 'Mix all' merges \
                 them so Discord plays everything.",
            );
            cx.settings_changed(r);
        });
        form_row(ui, lw, "Codec", true, |ui| {
            let r = combo(ui, "audio_codec", &mut cx.settings.audio_codec, &CODECS);
            cx.settings_changed(r);
        });
        // Copying keeps the original bitrate, except that mixing has to re-encode.
        let bitrate_used =
            cx.settings.audio_codec != AudioCodec::Copy || cx.settings.audio_mode == AudioMode::Mix;
        form_row(ui, lw, "Bitrate", bitrate_used, |ui| {
            // A value from settings.json outside the list is offered too, labelled with the
            // bare number (as the 1.x app did).
            let extra = cx.state.extra_audio_bitrate.map(|v| (v, v.to_string()));
            let mut items: Vec<(i64, &str)> = BITRATES.into_iter().zip(BITRATE_LABELS).collect();
            if let Some((v, text)) = &extra {
                items.push((*v, text.as_str()));
            }
            let r = combo(ui, "audio_bitrate", &mut cx.settings.audio_bitrate, &items);
            cx.settings_changed(r);
        });
        let r = check(
            ui,
            &mut cx.settings.audio_auto,
            "Lower audio bitrate automatically when the budget is tiny",
        );
        crate::probe_ui!(ui, r, "audio_auto");
        cx.settings_changed(r);
        let r = check(ui, &mut cx.settings.audio_mono, "Downmix to mono");
        crate::probe_ui!(ui, r, "audio_mono");
        cx.settings_changed(r);
    });
}
