//! Reusable pieces in the app's style. Value widgets return an `egui::Response` whose
//! `changed()` is true exactly when the bound value changed, so settings code can write
//! `changed |= spin_f64(...).changed()`.

mod buttons;
mod card;
mod dialog;
mod inputs;
mod progress;
mod row;

pub use buttons::{
    Segment, check, check_enabled, chip, primary_button, segmented, tab_strip, toggle_button,
};
pub use card::{card, form_row, hint, label_width, tip};
pub use dialog::{DialogButton, MessageDialog, dialog_frame, message_dialog};
pub use inputs::{
    FIELD_MAX, captioned_slider, combo, combo_sized, combo_tip, editable_combo, spin_f64, spin_i64,
    text_field,
};
pub use progress::{bar, progress_cell, thin_bar};
pub use row::trailing_row;
