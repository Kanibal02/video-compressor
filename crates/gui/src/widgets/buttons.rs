use crate::theme;
use egui::{Button, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

/// The accent "Compress" button.
pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    let (fill, color) = if enabled {
        (theme::ACCENT, Color32::WHITE)
    } else {
        (theme::ACCENT_DISABLED, theme::ACCENT_DISABLED_TEXT)
    };
    let button = Button::new(RichText::new(text).color(color).strong())
        .fill(fill)
        .stroke(Stroke::NONE)
        .min_size(Vec2::new(150.0, 34.0));
    ui.scope(|ui| {
        // The disabled colours above are final (1.x's); egui would fade them once more.
        ui.visuals_mut().disabled_alpha = 1.0;
        ui.add_enabled(enabled, button)
    })
    .inner
}

/// A check box with a frame that stands out from the card behind it, filled with the accent
/// colour while ticked (the 1.x look; egui's default box is a dark square on a dark card).
pub fn check(ui: &mut egui::Ui, value: &mut bool, text: &str) -> egui::Response {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.bg_stroke = Stroke::new(1.0, theme::CHECK_BORDER);
        if *value {
            for (state, fill) in [
                (&mut w.inactive, theme::ACCENT),
                (&mut w.hovered, theme::ACCENT_HOVER),
                (&mut w.active, theme::ACCENT),
            ] {
                state.bg_fill = fill;
                state.bg_stroke = Stroke::new(1.0, fill);
                // The tick; the label keeps its own colour (below).
                state.fg_stroke = Stroke::new(2.0, Color32::WHITE);
            }
        }
        ui.add(egui::Checkbox::new(
            value,
            RichText::new(text).color(theme::TEXT),
        ))
    })
    .inner
}

/// [`check`], greyed and inert unless `enabled`.
pub fn check_enabled(
    ui: &mut egui::Ui,
    enabled: bool,
    value: &mut bool,
    text: &str,
) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| check(ui, value, text))
        .inner
}

/// A checkable button that stays highlighted while on (Turbo).
pub fn toggle_button(
    ui: &mut egui::Ui,
    on: bool,
    text: &str,
    on_color: Color32,
    on_fill: Color32,
) -> egui::Response {
    let rich = if on {
        RichText::new(text).color(on_color).strong()
    } else {
        RichText::new(text)
    };
    let mut b = Button::new(rich).min_size(Vec2::new(96.0, 34.0));
    if on {
        b = b.fill(on_fill).stroke(Stroke::new(1.0, on_color));
    }
    ui.add(b)
}

/// Small rounded preset button ("8", "10", "25"...), at least `min_width` wide.
pub fn chip(ui: &mut egui::Ui, text: &str, min_width: f32) -> egui::Response {
    ui.add(
        Button::new(RichText::new(text).size(theme::SMALL))
            .corner_radius(12)
            .min_size(Vec2::new(min_width, 24.0)),
    )
}

/// One option of a segmented control.
pub struct Segment<'a, T> {
    pub value: T,
    pub label: &'a str,
    pub tooltip: &'a str,
    pub enabled: bool,
}

/// Joined toggle buttons shown in `items` order (also inside right-to-left rows); returns
/// the value clicked this frame.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    current: Option<T>,
    items: &[Segment<'_, T>],
) -> Option<T> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(theme::FIELD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(7)
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            // Inside a right-to-left row the first item must be added last.
            let rtl = ui.layout().prefer_right_to_left();
            let ordered: Vec<&Segment<'_, T>> = if rtl {
                items.iter().rev().collect()
            } else {
                items.iter().collect()
            };
            for item in ordered {
                let sel = current == Some(item.value);
                let text = RichText::new(item.label).color(if sel {
                    Color32::WHITE
                } else {
                    theme::MUTED
                });
                let b = Button::new(if sel { text.strong() } else { text })
                    .fill(if sel {
                        theme::ACCENT
                    } else {
                        Color32::TRANSPARENT
                    })
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(5))
                    .min_size(Vec2::new(62.0, 28.0));
                let r = ui.add_enabled(item.enabled, b);
                crate::probe_ui!(ui, r, "seg:{}", item.label);
                let r = if item.enabled {
                    r.on_hover_text(item.tooltip)
                } else {
                    r.on_disabled_hover_text(item.tooltip)
                };
                if r.clicked() {
                    clicked = Some(item.value);
                }
            }
        });
    clicked
}

/// Tab strip: plain labels with an accent underline under the current one.
/// Returns the responses so callers (and the self-test) can locate the tabs.
pub fn tab_strip(ui: &mut egui::Ui, current: &mut usize, labels: &[&str]) -> Vec<egui::Response> {
    let mut out = Vec::with_capacity(labels.len());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        for (i, t) in labels.iter().enumerate() {
            let sel = *current == i;
            let r = ui.add(
                Button::new(RichText::new(*t).color(if sel {
                    theme::TEXT_BRIGHT
                } else {
                    theme::MUTED
                }))
                .frame(false)
                .min_size(Vec2::new(0.0, 30.0)),
            );
            if sel {
                let rr = r.rect;
                ui.painter().line_segment(
                    [
                        rr.left_bottom() + Vec2::new(2.0, 0.0),
                        rr.right_bottom() - Vec2::new(2.0, 0.0),
                    ],
                    Stroke::new(2.0, theme::ACCENT),
                );
            }
            if r.clicked() {
                *current = i;
            }
            out.push(r);
        }
    });
    out
}
