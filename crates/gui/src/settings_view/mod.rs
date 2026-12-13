//! The right-hand settings panel: a tab strip and one function per tab.
//!
//! Pattern for every tab (see `target.rs`):
//! - a tab is `fn show(ui: &mut egui::Ui, cx: &mut Cx<'_>)`;
//! - controls bind straight to `cx.settings` (or `cx.ui_state` for GUI-only preferences)
//!   through the helpers in `crate::widgets` and report edits with
//!   `cx.settings_changed(resp)` / `cx.ui_changed(resp)`; the app then replans 120 ms and
//!   saves 800 ms after the last edit (debounced in `App`), exactly like the 1.x app;
//! - enable/visibility rules (which rows apply to the current encoder and modes) are
//!   evaluated inline from the current settings every frame, so they can never go stale;
//!   hidden rows are simply not drawn;
//! - layout: `card(title)` groups; `form_row(label_w, label, enabled, ..)` rows whose label
//!   column (`label_width` over all labels of the tab) lines the controls up; `hint(text)`
//!   for grey notes; `tip(resp, text)` for tooltips with the 1.x texts;
//! - every control is recorded with `probe_ui!` so the self-test can find and check it.

mod audio;
mod encoder;
mod output;
mod target;
mod video;

use crate::persist::UiState;
use crate::platform::SendTo;
use crate::updates::Updates;
use std::path::PathBuf;
use vidcomp_core::{EncoderSpec, Settings};

pub const TABS: [&str; 5] = ["Target", "Res / FPS", "Encoder", "Audio", "Output"];

/// What the tabs work on, plus what they changed this frame.
pub struct Cx<'a> {
    pub settings: &'a mut Settings,
    pub ui_state: &'a mut UiState,
    /// Encoders usable on this PC; `None` until detection finished.
    pub encoders: Option<&'a [&'static EncoderSpec]>,
    pub state: &'a mut PanelState,
    /// The update checker (the Output tab's "Updates" card).
    pub updates: &'a mut Updates,
    changed: Changes,
}

/// Why the output-folder dialog was opened; decides what a cancel means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputBrowse {
    /// The "Browse" button: cancelling changes nothing.
    Button,
    /// "Save next to the original" was unticked with no folder set: cancelling ticks it
    /// again (1.x `_same_dir_toggled`).
    SameDirUnticked,
}

/// Edits made in the settings panel during one frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Changes {
    /// A `Settings` field changed: replan and save.
    pub settings: bool,
    /// Only GUI preferences (the settings.json "ui" map) changed: save.
    pub ui: bool,
    /// The Output tab wants a folder dialog; the app opens it (without blocking) and hands
    /// the answer to [`SettingsView::output_dir_picked`].
    pub browse_output_dir: Option<OutputBrowse>,
}

impl Cx<'_> {
    /// Records a settings edit if the widget reported a change; returns the response.
    pub fn settings_changed(&mut self, r: egui::Response) -> egui::Response {
        self.changed.settings |= r.changed();
        r
    }

    /// Records an edit of a GUI-only preference.
    pub fn ui_changed(&mut self, r: egui::Response) -> egui::Response {
        self.changed.ui |= r.changed();
        r
    }

    /// For edits made without a widget response (preset chips, linked fields).
    pub fn mark_settings_changed(&mut self) {
        self.changed.settings = true;
    }

    /// For GUI preference edits made without a widget response.
    pub fn mark_ui_changed(&mut self) {
        self.changed.ui = true;
    }

    /// Asks the app for the output-folder dialog.
    pub fn request_output_folder(&mut self, why: OutputBrowse) {
        self.changed.browse_output_dir = Some(why);
    }
}

/// Panel state that is not a setting.
pub struct PanelState {
    /// "Save next to the original". Like the 1.x checkbox it is its own state: it starts as
    /// "no output folder set", and unticking it with no folder opens the folder dialog
    /// (the box stays unticked while the dialog is open).
    pub same_dir: bool,
    /// An audio bitrate loaded from settings.json that isn't in the list; the 1.x app added
    /// it to the drop-down once at start-up, so it stays selectable.
    pub extra_audio_bitrate: Option<i64>,
    /// The "Send to" menu entry (checked off the UI thread).
    pub sendto: SendTo,
}

pub struct SettingsView {
    pub tab: usize,
    pub state: PanelState,
}

impl SettingsView {
    pub fn new(settings: &Settings) -> Self {
        let extra_audio_bitrate =
            (!audio::BITRATES.contains(&settings.audio_bitrate)).then_some(settings.audio_bitrate);
        Self {
            tab: 0,
            state: PanelState {
                same_dir: settings.output_dir.is_empty(),
                extra_audio_bitrate,
                sendto: SendTo::default(),
            },
        }
    }

    /// The output-folder dialog closed: `chosen` is the folder, `None` when cancelled.
    /// Returns whether `settings` changed (1.x `_browse_out` / `_same_dir_toggled`).
    pub fn output_dir_picked(
        &mut self,
        settings: &mut Settings,
        why: OutputBrowse,
        chosen: Option<PathBuf>,
    ) -> bool {
        match chosen {
            Some(dir) => {
                self.state.same_dir = false;
                let dir = dir.to_string_lossy().into_owned();
                let changed = settings.output_dir != dir;
                settings.output_dir = dir;
                changed
            }
            None => {
                if why == OutputBrowse::SameDirUnticked && settings.output_dir.is_empty() {
                    self.state.same_dir = true;
                }
                false
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        settings: &mut Settings,
        ui_state: &mut UiState,
        encoders: Option<&[&'static EncoderSpec]>,
        updates: &mut Updates,
    ) -> Changes {
        let tabs = crate::widgets::tab_strip(ui, &mut self.tab, &TABS);
        for (i, r) in tabs.iter().enumerate() {
            crate::probe!(ui.ctx(), r.rect, "tab{i}");
        }
        ui.separator();
        let mut cx = Cx {
            settings,
            ui_state,
            encoders,
            state: &mut self.state,
            updates,
            changed: Changes::default(),
        };
        let area = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt(("settings tab", self.tab))
            .show(ui, |ui| {
                // Room for the floating scroll bar, so it never covers the cards' edge.
                egui::Frame::new()
                    .inner_margin(egui::Margin {
                        left: 0,
                        right: 10,
                        top: 6,
                        bottom: 8,
                    })
                    .show(ui, |ui| match self.tab {
                        0 => target::show(ui, &mut cx),
                        1 => video::show(ui, &mut cx),
                        2 => encoder::show(ui, &mut cx),
                        3 => audio::show(ui, &mut cx),
                        _ => output::show(ui, &mut cx),
                    });
            });
        crate::probe!(ui.ctx(), area.inner_rect, "settings_area");
        cx.changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_folder_dialog_answers_follow_the_1x_rules() {
        let mut s = Settings::default();
        let mut view = SettingsView::new(&s);
        assert!(
            view.state.same_dir,
            "no folder set: save next to the original"
        );

        // Unticking with no folder opened the dialog; cancelling ticks the box again.
        view.state.same_dir = false;
        assert!(!view.output_dir_picked(&mut s, OutputBrowse::SameDirUnticked, None));
        assert!(view.state.same_dir);

        // A chosen folder is stored and unticks the box.
        let dir = PathBuf::from(r"D:\Clips\small");
        assert!(view.output_dir_picked(&mut s, OutputBrowse::Button, Some(dir.clone())));
        assert_eq!(s.output_dir, r"D:\Clips\small");
        assert!(!view.state.same_dir);
        assert!(!view.output_dir_picked(&mut s, OutputBrowse::Button, Some(dir)));

        // "Browse" cancelled: nothing changes, even with the box unticked.
        assert!(!view.output_dir_picked(&mut s, OutputBrowse::Button, None));
        assert_eq!(s.output_dir, r"D:\Clips\small");
        assert!(!view.state.same_dir);
    }

    #[test]
    fn odd_saved_audio_bitrate_stays_selectable() {
        let mut s = Settings::default();
        assert_eq!(SettingsView::new(&s).state.extra_audio_bitrate, None);
        s.audio_bitrate = 112;
        assert_eq!(SettingsView::new(&s).state.extra_audio_bitrate, Some(112));
        s.output_dir = r"C:\out".into();
        assert!(!SettingsView::new(&s).state.same_dir);
    }
}
