//! Self-test scripts for the fixes after the GUI review.
//!
//! - `fixes` (fake rows; `VIDCOMP_SELFTEST_FILES` for the drop): the empty-queue hint, Tab
//!   order through the toolbar, the bottom bar, the trim dialog and the quit question; Enter
//!   on the trim dialog's focused Cancel; files dropped while a dialog is open; a long stage
//!   text in a progress cell, an over-target result and its tooltip, selected rows, the
//!   check boxes and the encoder drop-down's tooltip.
//! - `gpulost` (GPU host): the GPU device is destroyed, as a driver reset would; the app must
//!   close cleanly and restart itself on the CPU renderer (a dry run under test).
//! - `panic`: a settings edit, then a panic on the UI thread before the 800 ms auto-save; the
//!   edit must still reach settings.json, and the panic the log.
//! - `update_close` (`VIDCOMP_UPDATE_TEST=installed`): old installers in the download folder
//!   are removed at start; closing the app in the middle of a download leaves no partial file
//!   (the harness checks the folder after exit).

use super::fake_github::Mode;
use super::{CTRL, Cmd, Cond, NONE, Step, click, click_with, log, right_click, shot};
use egui::{Key, Modifiers, PointerButton};

fn wait(s: f32) -> Step {
    Step::Wait(s)
}

fn expect(key: &'static str, json: &'static str) -> Step {
    Step::Do(Cmd::Expect(key, json, true))
}

fn key(k: Key, m: Modifiers) -> Vec<Step> {
    vec![Step::KeyTap(k, m), wait(0.25)]
}

/// Tab (or Shift+Tab) moves the focus to `to`.
fn tab_to(to: &'static str, m: Modifiers) -> Vec<Step> {
    let mut s = key(Key::Tab, m);
    s.push(Step::ExpectFocused(to));
    s
}

fn focus(w: &'static str) -> Vec<Step> {
    vec![Step::Focus(w), wait(0.3), Step::ExpectFocused(w)]
}

pub fn fixes_script() -> Vec<Step> {
    let mut s = vec![wait(1.0)];
    s.extend(shot("empty_hint"));
    s.extend([Step::Do(Cmd::LoadFake(60)), wait(1.5)]);
    // No keyboard zoom (it would not survive a restart, and skewed the saved window size).
    s.extend(key(Key::Plus, CTRL));
    s.extend(key(Key::Minus, CTRL));
    s.extend(key(Key::Minus, CTRL));
    s.push(expect("view.zoom", "1.0"));

    // Tab follows reading order: the toolbar left to right...
    s.extend(focus("btn:+ Add files"));
    s.extend(tab_to("btn:+ Add folder", NONE));
    s.extend(tab_to("btn:Clear finished", NONE));
    s.extend(tab_to("btn:Clear all", NONE));
    s.extend(tab_to("btn:Clear finished", Modifiers::SHIFT));
    // ...and the bottom bar (Stop is disabled while idle, so Tab skips it).
    s.extend(focus("seg:H.264"));
    s.extend(tab_to("seg:H.265", NONE));
    s.extend(tab_to("seg:AV1", NONE));
    s.extend(tab_to("btn:Turbo", NONE));
    s.extend(tab_to("btn:Compress", NONE));
    s.extend(tab_to("btn:Turbo", Modifiers::SHIFT));
    s.extend(key(Key::Escape, NONE));

    // Trim dialog: OK then Cancel in Tab order; Enter on the focused Cancel cancels. (One
    // fake row comes with a trim already.)
    s.push(expect("view.trimmed", "1"));
    s.extend(right_click("row6"));
    s.extend(click("menu:Set trim..."));
    s.extend([wait(0.3), Step::Text("0:05"), wait(0.2)]);
    s.extend(focus("trim_ok"));
    s.extend(tab_to("trim_cancel", NONE));
    s.extend(key(Key::Enter, NONE));
    s.extend([
        wait(0.3),
        expect("view.trim_dialog", "false"),
        expect("view.trimmed", "1"),
    ]);
    // Enter in a field still confirms.
    s.extend(right_click("row6"));
    s.extend(click("menu:Set trim..."));
    s.extend([wait(0.3), Step::Text("0:05"), wait(0.2)]);
    s.extend(key(Key::Enter, NONE));
    s.extend([
        wait(0.3),
        expect("view.trim_dialog", "false"),
        expect("view.trimmed", "2"),
    ]);

    // Files dropped while a dialog is open are added (the overlay invited the drop).
    s.extend(right_click("row7"));
    s.extend(click("menu:Set trim..."));
    s.extend([
        wait(0.3),
        expect("view.trim_dialog", "true"),
        Step::DropFiles,
        wait(1.0),
        expect("view.rows", "62"),
        expect("view.trim_dialog", "true"),
    ]);
    s.extend(key(Key::Escape, NONE));

    // A run: a long stage text fits its cell (percentage and speed, the rest in a tooltip).
    s.extend(click("btn:Compress"));
    // (A fake encode lasts 2 s, the long stage most of it: hover right away.)
    s.extend([
        Step::Until(Cond::LongStage, 30.0),
        Step::Move("prog_long"),
        wait(0.5),
    ]);
    s.extend(shot("progress_long_stage_tip"));
    // The quit question: Yes then No in Tab order; Esc answers No.
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(0.6),
        expect("view.dialogs", "1"),
    ]);
    s.push(Step::ExpectFocused("dialog:Yes"));
    s.extend(tab_to("dialog:No", NONE));
    s.extend(shot("quit_question_no_focused"));
    s.extend(key(Key::Escape, NONE));
    s.extend([expect("view.dialogs", "0"), expect("view.running", "true")]);
    s.extend([
        Step::Until(Cond::NotRunning, 200.0),
        wait(0.5),
        log("fixes_finished"),
    ]);

    // An over-target result: orange, with the warning in its tooltip.
    s.extend([Step::Move("result_over"), wait(1.0)]);
    s.extend(shot("result_over_target_tip"));
    // Selected rows: muted and red texts stay readable.
    s.extend(click("row2"));
    for r in ["row3", "row4", "row5", "row6", "row7"] {
        s.extend(click_with(r, PointerButton::Primary, CTRL));
    }
    s.extend([Step::Move("table"), wait(0.3)]);
    s.extend(shot("selected_rows"));

    // Check boxes on the Res / FPS tab; the encoder drop-down's full text as a tooltip.
    s.extend(click("tab1"));
    s.extend([wait(0.4)]);
    s.extend(shot("checkboxes"));
    s.extend(click("tab2"));
    s.extend([Step::Move("encoder"), wait(1.2)]);
    s.extend(shot("encoder_tip"));
    s.extend([
        log("fixes_done"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

pub fn gpu_lost_script() -> Vec<Step> {
    vec![
        wait(1.0),
        Step::Do(Cmd::LoadFake(12)),
        wait(1.0),
        log("before_gpu_loss"),
        Step::Do(Cmd::LoseGpu),
        wait(8.0),
        Step::Do(Cmd::Fail(
            "the window did not close after the GPU was lost".into(),
        )),
    ]
}

pub fn panic_script() -> Vec<Step> {
    let mut s = vec![wait(1.0)];
    // A settings edit; the panic comes before the 800 ms auto-save.
    s.extend(click("preset25"));
    s.extend([
        wait(0.1),
        expect("target_size", "25.0"),
        Step::Do(Cmd::Panic),
        wait(5.0),
        Step::Do(Cmd::Fail("still running after the panic".into())),
    ]);
    s
}

pub fn update_close_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        Step::Until(Cond::UpdateIdle, 40.0),
        // The harness left an old installer and a partial download: removed at start.
        Step::Do(Cmd::CheckDownloadDir(false)),
        Step::Do(Cmd::UpdateMode(Mode::Available)),
        Step::Do(Cmd::UpdateStartupCheck),
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.5),
    ];
    s.extend(click("update:Update now"));
    s.extend([
        Step::Until(Cond::UpdateStage("downloading"), 10.0),
        wait(1.0),
        log("closing_mid_download"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}
