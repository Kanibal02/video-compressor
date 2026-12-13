use crate::theme;
use egui::{Id, Key, RichText, Vec2};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogButton {
    Ok,
    Yes,
    No,
}

impl DialogButton {
    fn label(self) -> &'static str {
        match self {
            DialogButton::Ok => "OK",
            DialogButton::Yes => "Yes",
            DialogButton::No => "No",
        }
    }
}

/// An in-window message box (no native dialog: the CPU host has a single native window, and
/// nothing here may block the UI thread).
#[derive(Debug, Clone)]
pub struct MessageDialog {
    pub title: String,
    pub text: String,
    /// Left to right. The first one has keyboard focus (Enter); Esc and a click outside
    /// answer with the last one.
    pub buttons: &'static [DialogButton],
    pub warning: bool,
}

impl MessageDialog {
    pub fn info(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            text: text.into(),
            buttons: &[DialogButton::Ok],
            warning: false,
        }
    }

    pub fn warning(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            warning: true,
            ..Self::info(title, text)
        }
    }

    pub fn question(title: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            buttons: &[DialogButton::Yes, DialogButton::No],
            ..Self::info(title, text)
        }
    }
}

/// The frame of every in-window dialog: roomier than egui's popup frame.
pub fn dialog_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::popup(&ctx.global_style())
        .inner_margin(egui::Margin::same(18))
        .corner_radius(10)
}

/// Shows `dialog` as a modal; returns the button chosen this frame.
pub fn message_dialog(ctx: &egui::Context, id: Id, dialog: &MessageDialog) -> Option<DialogButton> {
    let mut answer = None;
    let modal = egui::Modal::new(id)
        .frame(dialog_frame(ctx))
        .show(ctx, |ui| {
            ui.set_min_width(340.0);
            ui.set_max_width(520.0);
            ui.label(
                RichText::new(&dialog.title)
                    .size(theme::BODY + 1.0)
                    .strong(),
            );
            ui.add_space(6.0);
            let text = RichText::new(&dialog.text);
            ui.add(egui::Label::new(if dialog.warning {
                text.color(theme::WARN)
            } else {
                text
            }));
            ui.add_space(12.0);
            // Right-aligned, added in reading order so Tab follows what is shown.
            super::trailing_row(
                ui,
                "dialog buttons",
                |_| {},
                |ui| {
                    for (i, b) in dialog.buttons.iter().enumerate() {
                        let r =
                            ui.add(egui::Button::new(b.label()).min_size(Vec2::new(84.0, 30.0)));
                        crate::probe_ui!(ui, r, "dialog:{}", b.label());
                        if i == 0
                            && !ui.memory(|m| m.has_focus(r.id))
                            && ui.memory(|m| m.focused().is_none())
                        {
                            r.request_focus();
                        }
                        if r.clicked() {
                            answer = Some(*b);
                        }
                    }
                },
            );
        });
    if answer.is_none() && modal.should_close() {
        answer = dialog.buttons.last().copied();
    }
    if answer.is_none() && ctx.input(|i| i.key_pressed(Key::Enter)) {
        // Enter on the focused button is handled by egui; Enter with nothing focused means
        // the default (first) button.
        if ctx.memory(|m| m.focused().is_none()) {
            answer = dialog.buttons.first().copied();
        }
    }
    answer
}
