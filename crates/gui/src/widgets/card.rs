use crate::theme;
use egui::{Align, Layout, Margin, RichText, Stroke, TextStyle, Vec2};

/// A titled settings group: accent title above a bordered card.
pub fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.label(
        RichText::new(title)
            .color(theme::ACCENT)
            .size(theme::SMALL + 0.5)
            .strong(),
    );
    ui.add_space(2.0);
    let r = egui::Frame::new()
        .fill(theme::BG)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(8)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner;
    ui.add_space(12.0);
    r
}

/// Gap between the label column and the controls.
const LABEL_GAP: f32 = 14.0;

/// Room the controls of a form row get at least, so a narrow panel squeezes the labels
/// (which then wrap) rather than the controls.
const CONTROL_MIN: f32 = 200.0;
/// Horizontal space a card's frame takes (margins and border).
const CARD_CHROME: f32 = 26.0;

/// Width of the label column for a set of form labels (like a Qt form layout: as wide as the
/// widest label), so the controls of every card on a tab line up. In a narrow panel it gives
/// way to the controls; longer labels then wrap. Call it outside the cards, on the tab's
/// `Ui`.
pub fn label_width(ui: &egui::Ui, labels: &[&str]) -> f32 {
    let font = TextStyle::Body.resolve(ui.style());
    let widest = ui.ctx().fonts_mut(|f| {
        labels
            .iter()
            .map(|t| {
                f.layout_no_wrap((*t).to_owned(), font.clone(), theme::TEXT)
                    .size()
                    .x
            })
            .fold(0.0, f32::max)
    });
    let inner = ui.available_width() - CARD_CHROME;
    let spacing = ui.spacing().item_spacing.x;
    let cap = (inner - CONTROL_MIN - spacing - LABEL_GAP).max(inner * 0.3);
    widest.ceil().min(cap).max(48.0) + LABEL_GAP
}

/// One "label: control" row of a settings card. `label_w` comes from [`label_width`]. When
/// `enabled` is false the label is greyed and every control added by `add` is disabled
/// (the 1.x app's `setEnabled` rules).
pub fn form_row<R>(
    ui: &mut egui::Ui,
    label_w: f32,
    label: &str,
    enabled: bool,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let r = ui
        .horizontal(|ui| {
            let h = ui.spacing().interact_size.y;
            ui.allocate_ui_with_layout(
                Vec2::new(label_w, h),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_min_size(Vec2::new(label_w, h));
                    ui.set_max_width(label_w - LABEL_GAP);
                    let rich = RichText::new(label);
                    ui.add(
                        egui::Label::new(if enabled {
                            rich
                        } else {
                            rich.color(theme::FAINT)
                        })
                        .wrap(),
                    );
                },
            );
            // The label cell already holds the gap.
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_enabled_ui(enabled, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                add(ui)
            })
            .inner
        })
        .inner;
    ui.add_space(2.0);
    r
}

/// Small grey explanatory text that wraps.
pub fn hint(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED).size(theme::SMALL)).wrap())
}

/// Attaches a tooltip that also shows while the widget is disabled (Qt shows tooltips on
/// disabled controls too, and they explain why a control matters).
pub fn tip(r: egui::Response, text: &str) -> egui::Response {
    r.on_hover_text(text).on_disabled_hover_text(text)
}
