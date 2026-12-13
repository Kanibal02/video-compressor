//! Self-test scripts for the update checker, against the fake GitHub in [`super::fake_github`]
//! (nothing goes to the network, no installer is ever started: the launch is a dry run that
//! logs the installer path and arguments).
//!
//! - `update` (`VIDCOMP_UPDATE_TEST=installed`): the startup check (up to date), the Updates
//!   card's "Check now" with a rate limit, offline, no releases and an update; the banner,
//!   the release notes, "Skip this version" (the automatic check then stays quiet, a manual
//!   one shows it again), the close button, a download cancelled half-way, a digest
//!   mismatch, a verified download with "Install now?" declined, then "Install now" during a
//!   run (refused, offered for afterwards), Stop, and the install with a clean quit.
//! - `update_portable` (`VIDCOMP_UPDATE_TEST=portable`): a copy that isn't installed offers
//!   "Download" (the release page) instead of "Update now".

use super::fake_github::Mode;
use super::{Cmd, Cond, NONE, Step, click, log, shot};
use egui::Key;

fn wait(s: f32) -> Step {
    Step::Wait(s)
}

fn expect(key: &'static str, json: &'static str) -> Step {
    Step::Do(Cmd::Expect(key, json, true))
}

fn expect_not(key: &'static str, json: &'static str) -> Step {
    Step::Do(Cmd::Expect(key, json, false))
}

fn contains(key: &'static str, part: &'static str) -> Step {
    Step::Do(Cmd::ExpectContains(key, part))
}

fn mode(m: Mode) -> Step {
    Step::Do(Cmd::UpdateMode(m))
}

/// "Check now" on the Updates card, then wait for the answer.
fn check_now() -> Vec<Step> {
    let mut s = click("update_check_now");
    s.extend([Step::Until(Cond::UpdateIdle, 40.0), wait(0.4)]);
    s
}

fn stage(name: &'static str, timeout: f32) -> Step {
    Step::Until(Cond::UpdateStage(name), timeout)
}

pub fn update_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        // The automatic check at startup (fresh settings: never checked, so it is due).
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.3),
        log("update_startup"),
        expect("update.banner", "null"),
        expect_not("ui.update.last_check", "0"),
        expect("ui.update.check_on_startup", "true"),
        contains(
            "update.note",
            concat!("You're up to date (", env!("CARGO_PKG_VERSION"), ")"),
        ),
        expect("update.installed_build", "true"),
        Step::Do(Cmd::LoadFake(20)),
        wait(1.0),
    ];
    s.extend(click("tab4"));
    s.extend([Step::Move("update_check_now"), wait(0.6)]);
    s.extend(shot("updates_card_uptodate"));
    // the startup preference
    s.extend(click("update_on_startup"));
    s.push(expect("ui.update.check_on_startup", "false"));
    s.extend(click("update_on_startup"));
    s.push(expect("ui.update.check_on_startup", "true"));

    // friendly errors on the card
    s.push(mode(Mode::RateLimited));
    s.extend(check_now());
    s.extend([
        contains(
            "update.note",
            "update-check limit was reached; try again in",
        ),
        expect("update.banner", "null"),
    ]);
    s.extend(shot("updates_card_ratelimit"));
    s.push(mode(Mode::Offline));
    s.extend(check_now());
    s.push(contains("update.note", "Couldn't reach GitHub"));
    s.extend(shot("updates_card_offline"));
    s.push(mode(Mode::NoReleases));
    s.extend(check_now());
    s.push(contains(
        "update.note",
        "No releases have been published yet",
    ));
    s.extend(shot("updates_card_noreleases"));

    // an update: the banner
    s.push(mode(Mode::Available));
    s.extend(check_now());
    s.extend([
        contains("update.note", "Update available: 9.9.9"),
        contains(
            "update.banner",
            concat!(
                "Video Compressor 9.9.9 is available (you have ",
                env!("CARGO_PKG_VERSION"),
                ")"
            ),
        ),
        Step::ExpectShown("update:Update now", true),
        Step::ExpectShown("update:Download", false),
        Step::ExpectShown("update:What's new", true),
        Step::ExpectShown("update:Skip this version", true),
        Step::ExpectShown("update:close", true),
    ]);
    s.extend(shot("banner_available"));

    // release notes: scrollable, a link to the page, Esc closes
    s.extend(click("update:What's new"));
    s.extend([wait(0.5), expect("update.notes_open", "true")]);
    s.extend(shot("release_notes"));
    for _ in 0..6 {
        s.extend([Step::Wheel("update:notes", -120.0), wait(0.05)]);
    }
    s.push(wait(0.5));
    s.extend(shot("release_notes_scrolled"));
    s.extend(click("update:notes_page"));
    s.extend([
        Step::KeyTap(Key::Escape, NONE),
        wait(0.4),
        expect("update.notes_open", "false"),
    ]);

    // skip: the automatic check stays quiet about this version, a manual one shows it
    s.extend(click("update:Skip this version"));
    s.extend([
        expect("update.banner", "null"),
        expect("ui.update.skipped_version", "\"v9.9.9\""),
        Step::Do(Cmd::UpdateStartupCheck),
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.4),
        expect("update.banner", "null"),
        log("update_skipped"),
        wait(1.0),
        Step::Do(Cmd::CheckSaved),
    ]);
    s.extend(check_now());
    s.push(contains("update.banner", "9.9.9 is available"));
    // the close button hides it until the next check
    s.extend(click("update:close"));
    s.push(expect("update.banner", "null"));
    s.extend(check_now());
    s.push(contains("update.banner", "9.9.9 is available"));

    // a download, cancelled half-way: no partial file is left
    s.extend(click("update:Update now"));
    s.extend([stage("downloading", 10.0), wait(1.0)]);
    s.push(contains(
        "update.banner",
        "Downloading Video Compressor 9.9.9...",
    ));
    s.extend(shot("banner_downloading"));
    s.extend(click("update:Cancel"));
    s.extend([
        stage("offer", 20.0),
        wait(0.8),
        Step::Do(Cmd::CheckDownloadDir(false)),
        contains("update.banner", "9.9.9 is available"),
    ]);

    // the published digest doesn't match: refused, nothing kept
    s.push(mode(Mode::BadDigest));
    s.extend(check_now());
    s.extend(click("update:Update now"));
    s.extend([stage("failed", 30.0), wait(0.5)]);
    s.extend([
        contains("update.banner", "The download was damaged"),
        Step::ExpectShown("update:Try again", true),
        Step::Do(Cmd::CheckDownloadDir(false)),
    ]);
    s.extend(shot("banner_digest_error"));

    // a good download: "Install now?" -> No keeps it ready
    s.push(mode(Mode::Available));
    s.extend(check_now());
    s.push(expect("update.stage", "\"offer\""));
    s.extend(click("update:Update now"));
    s.extend([stage("ready", 30.0), wait(0.6)]);
    s.push(Step::Do(Cmd::CheckDownloadDir(true)));
    s.extend(shot("confirm_install"));
    s.extend(click("dialog:No"));
    s.extend([
        wait(0.3),
        contains("update.banner", "9.9.9 is downloaded and ready to install"),
    ]);
    s.extend(shot("banner_ready"));

    // never while compressing: offered for after the run
    s.extend(click("btn:Compress"));
    s.extend([Step::Until(Cond::Running, 10.0), wait(0.5)]);
    s.extend(click("update:Install now"));
    s.push(wait(0.4));
    s.extend(shot("update_refused_running"));
    s.extend(click("dialog:Yes"));
    s.extend([
        wait(0.4),
        expect("update.after_run", "true"),
        contains(
            "update.banner",
            "9.9.9 will be installed when compression finishes",
        ),
    ]);
    s.extend(shot("banner_after_run"));
    s.push(log("update_before_stop"));
    // Stop ends the run; the installer (dry run) starts and the app quits by itself.
    s.extend(click("btn:Stop"));
    s.extend([
        wait(8.0),
        Step::Do(Cmd::Fail("the app did not quit for the update".into())),
    ]);
    s
}

pub fn portable_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        Step::Until(Cond::UpdateIdle, 40.0),
        expect("update.installed_build", "false"),
        mode(Mode::Available),
        // The automatic start-up check, this time finding the update.
        Step::Do(Cmd::UpdateStartupCheck),
        Step::Until(Cond::UpdateIdle, 40.0),
        wait(0.5),
        contains("update.banner", "9.9.9 is available"),
        Step::ExpectShown("update:Update now", false),
        Step::ExpectShown("update:Download", true),
    ];
    s.extend(shot("banner_portable"));
    s.extend(click("update:Download"));
    s.extend([
        log("update_portable_done"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}
