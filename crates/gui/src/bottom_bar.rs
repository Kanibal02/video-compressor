//! The bar under the queue: overall progress, status text, the quick codec picker (mirrors
//! the Encoder tab's dropdown), Turbo, Stop and Compress.

use crate::theme;
use crate::widgets::{Segment, primary_button, segmented, thin_bar, toggle_button, trailing_row};
use egui::{RichText, Vec2};
use vidcomp_core::{Codec, EncoderSpec, encoder_by_name};

const H264_TIP: &str = "H.264 - plays everywhere: every browser, phone and Discord client.\n\
                        Needs the most bits for the same quality.";
const HEVC_TIP: &str = "H.265 - ~25% smaller than H.264 at the same quality.\n\
                        Plays on phones, Macs and PCs with a hardware HEVC decoder (most GPUs since ~2016).\n\
                        Some browsers / very old PCs can't play it.";
const AV1_TIP: &str = "AV1 - best quality per MB (~40% better than H.264).\n\
                       Discord desktop and Chrome decode it in software if the GPU can't, so it plays there;\n\
                       older phones (esp. older iPhones) and some browsers may not play it.";
const NO_ENCODER_TIP: &str = "No encoder for this codec is available on this PC.";
const TURBO_TIP: &str = "Fastest encoder settings, slightly lower quality at the same file size.\n\
                         Measured on a 1440p60 clip (OBS running):\n  \
                         H.264: 2.5x → 4.4x realtime, a bit softer in fast motion\n  \
                         AV1:   2.3x → 4.1x realtime, practically no visible difference\n  \
                         HEVC:  → 4.1x realtime";

/// The codec tooltip texts of the 1.x app, also used for the Encoder tab's hint.
pub fn codec_tip(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => H264_TIP,
        Codec::Hevc => HEVC_TIP,
        Codec::Av1 => AV1_TIP,
    }
}

pub struct BottomBar<'a> {
    pub status: &'a str,
    pub overall: f32,
    pub running: bool,
    /// Compress was pressed and the run is being started.
    pub starting: bool,
    pub encoder: &'a str,
    pub turbo: bool,
    pub encoders: Option<&'a [&'static EncoderSpec]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottomAction {
    Compress,
    Stop,
    PickCodec(Codec),
    ToggleTurbo,
}

pub fn show(ui: &mut egui::Ui, bar: &BottomBar<'_>) -> Option<BottomAction> {
    let mut action = None;
    ui.add_space(8.0);
    thin_bar(ui, bar.overall);
    ui.add_space(8.0);
    // The status takes whatever the buttons leave, from the left edge, cut off if too long.
    let status = |ui: &mut egui::Ui| {
        ui.add(egui::Label::new(RichText::new(bar.status).color(theme::MUTED)).truncate())
            .on_hover_text(bar.status);
    };
    trailing_row(ui, "bottom bar", status, |ui| {
        ui.add_space(4.0);
        let current = encoder_by_name(bar.encoder).map(|e| e.codec);
        let available = |c: Codec| {
            bar.encoders
                .is_none_or(|list| list.iter().any(|e| e.codec == c))
        };
        let seg = |value: Codec, label, tip| {
            let enabled = available(value);
            Segment {
                value,
                label,
                tooltip: if enabled { tip } else { NO_ENCODER_TIP },
                enabled,
            }
        };
        let items = [
            seg(Codec::H264, "H.264", H264_TIP),
            seg(Codec::Hevc, "H.265", HEVC_TIP),
            seg(Codec::Av1, "AV1", AV1_TIP),
        ];
        if let Some(c) = segmented(ui, current, &items) {
            action = Some(BottomAction::PickCodec(c));
        }
        ui.add_space(8.0);
        let r = toggle_button(ui, bar.turbo, "⚡ Turbo", theme::TURBO, theme::TURBO_BG)
            .on_hover_text(TURBO_TIP);
        crate::probe_ui!(ui, r, "btn:Turbo");
        if r.clicked() {
            action = Some(BottomAction::ToggleTurbo);
        }
        let r = ui.add_enabled(
            bar.running,
            egui::Button::new("Stop").min_size(Vec2::new(84.0, 34.0)),
        );
        crate::probe_ui!(ui, r, "btn:Stop");
        if r.clicked() {
            action = Some(BottomAction::Stop);
        }
        let r = primary_button(ui, "Compress", !bar.running && !bar.starting);
        crate::probe_ui!(ui, r, "btn:Compress");
        if r.clicked() {
            action = Some(BottomAction::Compress);
        }
    });
    ui.add_space(6.0);
    action
}
