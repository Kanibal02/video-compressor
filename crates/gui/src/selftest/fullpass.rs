//! Self-test scripts of the final pass over the 1.x behaviour.
//!
//! - `keys` (`VIDCOMP_UPDATE_TEST=installed`): everything from the keyboard: the table's
//!   context menu with Shift+F10 and the Menu key, Esc, Delete, Ctrl+A, Ctrl+O, Tab /
//!   Shift+Tab with Enter and Space on a button and a check box, the update banner and its
//!   release notes, and the quit question answered with Esc and Enter.
//! - `fullpass`: 2000 rows, very long file names (table and trim dialog), removing rows and
//!   "Clear all" during a run, a settings change mid-run, Stop, "Clear all" afterwards.

use super::fake_github::Mode;
use super::{CTRL, Cmd, Cond, NONE, Step, click, log, right_click, shot};
use egui::{Key, Modifiers};

fn wait(s: f32) -> Step {
    Step::Wait(s)
}

fn expect(key: &'static str, json: &'static str) -> Step {
    Step::Do(Cmd::Expect(key, json, true))
}

fn contains(key: &'static str, part: &'static str) -> Step {
    Step::Do(Cmd::ExpectContains(key, part))
}

fn key(k: Key, m: Modifiers) -> Vec<Step> {
    vec![Step::KeyTap(k, m), wait(0.3)]
}

pub fn keys_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        Step::Until(Cond::UpdateIdle, 40.0),
        Step::Do(Cmd::LoadFake(30)),
        wait(1.0),
    ];
    // the table's context menu from the keyboard, at the selected row
    s.extend(key(Key::ArrowDown, NONE));
    s.extend(key(Key::ArrowDown, NONE));
    s.push(expect("view.selected", "1"));
    s.extend(key(Key::F10, Modifiers::SHIFT));
    s.extend([
        wait(0.3),
        Step::ExpectShown("menu:Remove", true),
        Step::ExpectShown("menu:Play original", true),
    ]);
    s.extend(shot("keyboard_menu"));
    s.extend(key(Key::Escape, NONE));
    s.push(Step::ExpectShown("menu:Remove", false));
    s.extend(key(Key::Menu, NONE));
    s.extend([wait(0.3), Step::ExpectShown("menu:Set trim...", true)]);
    s.extend(click("menu:Set trim..."));
    s.extend([wait(0.3), expect("view.trim_dialog", "true")]);
    s.extend(key(Key::Escape, NONE));
    s.push(expect("view.trim_dialog", "false"));
    // Delete, Ctrl+A, Ctrl+O
    s.extend(key(Key::Delete, NONE));
    s.push(expect("view.rows", "29"));
    s.extend(key(Key::A, CTRL));
    s.push(expect("view.selected", "29"));
    s.push(Step::Do(Cmd::NextPick(None)));
    s.extend(key(Key::O, CTRL));
    s.push(expect("view.picks", "1"));
    // Tab and Enter on a button, Shift+Tab and Space on a check box
    s.extend(click("tab4"));
    s.extend([Step::Move("update_check_now"), wait(0.5)]);
    s.extend([Step::Focus("update_on_startup"), wait(0.3)]);
    s.push(Step::ExpectFocused("update_on_startup"));
    s.extend(key(Key::Tab, NONE));
    s.push(Step::ExpectFocused("update_check_now"));
    s.push(Step::Do(Cmd::UpdateMode(Mode::NoReleases)));
    s.extend(key(Key::Enter, NONE));
    s.extend([
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.3),
        contains("update.note", "No releases"),
    ]);
    s.extend(key(Key::Tab, Modifiers::SHIFT));
    s.push(Step::ExpectFocused("update_on_startup"));
    s.extend(key(Key::Space, NONE));
    s.push(expect("ui.update.check_on_startup", "false"));
    // the banner and the release notes from the keyboard
    s.push(Step::Do(Cmd::UpdateMode(Mode::Available)));
    s.extend([Step::Focus("update_check_now"), wait(0.3)]);
    s.extend(key(Key::Space, NONE));
    s.extend([
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.4),
        contains("update.banner", "9.9.9 is available"),
    ]);
    s.extend([Step::Focus("update:What's new"), wait(0.3)]);
    s.extend(key(Key::Enter, NONE));
    s.push(expect("update.notes_open", "true"));
    s.extend(key(Key::Escape, NONE));
    s.push(expect("update.notes_open", "false"));
    // the quit question: Esc answers No, Enter answers Yes
    s.extend(click("btn:Compress"));
    s.extend([
        Step::Until(Cond::Running, 10.0),
        wait(0.4),
        Step::Do(Cmd::RequestClose),
        wait(0.6),
        expect("view.dialogs", "1"),
    ]);
    s.extend(key(Key::Escape, NONE));
    s.extend([expect("view.dialogs", "0"), expect("view.running", "true")]);
    s.extend([Step::Do(Cmd::RequestClose), wait(0.6)]);
    s.extend(shot("keyboard_quit"));
    s.push(log("keys_before_quit"));
    s.extend(key(Key::Enter, NONE));
    s.extend([
        wait(5.0),
        Step::Do(Cmd::Fail("Enter did not answer Yes".into())),
    ]);
    s
}

pub fn fullpass_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        Step::Do(Cmd::LoadFake(2000)),
        wait(1.5),
        expect("view.rows", "2000"),
    ];
    s.extend(shot("rows_2000"));
    // a very long name: elided in the middle in the table, one line in the trim dialog
    s.extend(right_click("row11"));
    s.extend(click("menu:Set trim..."));
    s.push(wait(0.4));
    s.extend(shot("trim_long_name"));
    s.extend(key(Key::Escape, NONE));
    // 2000 rows: select all, scroll to the end and back
    s.extend(key(Key::A, CTRL));
    s.push(expect("view.selected", "2000"));
    s.push(Step::Move("table"));
    for _ in 0..40 {
        s.extend([Step::Wheel("table", -2000.0), wait(0.02)]);
    }
    s.push(wait(0.5));
    s.extend(shot("rows_2000_end"));
    for _ in 0..45 {
        s.extend([Step::Wheel("table", 2000.0), wait(0.02)]);
    }
    s.push(wait(0.5));
    // a run: rows in it can't be removed, others can
    s.extend(click("btn:Compress"));
    s.extend([Step::Until(Cond::AnyEncoding, 10.0), wait(0.5)]);
    s.extend(click("row3"));
    s.extend(key(Key::Delete, NONE));
    s.push(expect("view.rows", "1999"));
    // row 15 waits in the run (queued)
    s.extend(click("row15"));
    s.extend(key(Key::Delete, NONE));
    s.push(expect("view.rows", "1999"));
    s.extend(right_click("row15"));
    s.extend([
        wait(0.3),
        Step::ExpectShown("menu:Remove", false),
        Step::ExpectShown("menu:Set trim...", false),
    ]);
    s.extend(shot("menu_during_run"));
    s.extend(key(Key::Escape, NONE));
    // "Clear all" while running only takes finished rows; the status keeps the progress
    s.extend(click("btn:Clear all"));
    s.extend([
        wait(0.3),
        contains("view.status", "Compressing"),
        expect("view.running", "true"),
    ]);
    // a settings change mid-run re-plans the rows outside the run and is saved
    s.extend(click("preset25"));
    s.extend([
        wait(1.2),
        expect("target_size", "25.0"),
        Step::Do(Cmd::CheckSaved),
    ]);
    s.extend(shot("settings_mid_run"));
    s.extend(click("btn:Stop"));
    s.extend([Step::Until(Cond::NotRunning, 30.0), wait(0.5)]);
    s.push(contains("view.status", "cancelled"));
    s.extend(click("btn:Clear all"));
    s.extend([
        wait(0.4),
        expect("view.rows", "0"),
        expect("view.status", "\"Queue cleared.\""),
        log("fullpass_done"),
    ]);
    s.extend(shot("cleared"));
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}
