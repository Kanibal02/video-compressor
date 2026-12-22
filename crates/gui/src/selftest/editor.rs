//! Self-test scripts for the cut editor: `editor` works on a fake row (20 s; its file doesn't
//! exist, so the picture may be missing), `editor_real` on the first file of
//! `VIDCOMP_SELFTEST_FILES`, which must be 20 s long for the checked times to hold.
//!
//! IN and OUT, a cut with X, one with Shift+drag, undo and redo, blur, text, zoom, keyframes,
//! playing, the question before discarding, and what "Done" stored. `editor_real` then
//! compresses it.
//!
//! `editor_bars` and `editor_bars_real`: the ways into the editor, the timeline's height,
//! scrubbing on the ruler, dragging bars, their ends and fades, snapping, opacity, fonts, and
//! splitting, duplicating and copying effects.

use super::{CTRL, Cmd, Cond, NONE, Step, click, double_click, right_click, shot};
use egui::{Key, Modifiers};

fn wait(s: f32) -> Step {
    Step::Wait(s)
}

fn expect(key: &'static str, json: &'static str) -> Step {
    Step::Do(Cmd::Expect(key, json, true))
}

fn key(k: Key) -> Vec<Step> {
    vec![Step::KeyTap(k, NONE), wait(0.2)]
}

/// Presses at `from`, moves in three steps and releases at `to` (fractions of the widget).
fn drag(w: &'static str, from: [f32; 2], to: [f32; 2], m: Modifiers) -> Vec<Step> {
    let mid = |f: f32| {
        [
            from[0] + (to[0] - from[0]) * f,
            from[1] + (to[1] - from[1]) * f,
        ]
    };
    vec![
        Step::MoveAt(w, from),
        wait(0.05),
        Step::ButtonAtWith(w, from, m, true),
        wait(0.05),
        Step::MoveAt(w, mid(0.4)),
        wait(0.05),
        Step::MoveAt(w, mid(0.8)),
        wait(0.05),
        Step::MoveAt(w, to),
        wait(0.05),
        Step::ButtonAtWith(w, to, m, false),
        wait(0.05),
        Step::Mods(NONE),
        wait(0.25),
    ]
}

/// Goes to a page of the effect's properties, in a window so low that there are two.
fn page(name: &'static str) -> Vec<Step> {
    let mut s = vec![wait(0.2)];
    let steps = click(name);
    s.push(Step::Unless(name, steps.len()));
    s.extend(steps);
    s
}

/// Clicks the strip at this time of the 20 s.
fn playhead(t: f32) -> Vec<Step> {
    let at = [t / 20.0, 0.4];
    drag("ed_strip", at, at, NONE)
}

/// Types into a time field.
fn type_time(field: &'static str, text: &'static str) -> Vec<Step> {
    let mut s = click(field);
    s.extend([Step::KeyTap(Key::A, CTRL), wait(0.1), Step::Text(text)]);
    s.extend(key(Key::Enter));
    s
}

pub fn editor_script(real: bool) -> Vec<Step> {
    let mut s = vec![wait(1.0)];
    if real {
        s.extend([
            Step::Do(Cmd::AddFiles),
            Step::Until(Cond::AllReady, 60.0),
            wait(0.5),
        ]);
    } else {
        s.extend([Step::Do(Cmd::LoadFake(12)), wait(1.0)]);
    }
    s.extend(double_click("row0"));
    s.extend([wait(1.5), expect("view.editor", "true")]);
    if real {
        s.push(expect("editor.preview", "true"));
    }
    s.extend(shot("ed_open"));
    // The volume the player was given (test runs never open the sound device).
    s.push(expect("editor.volume", "0.5"));
    s.extend(click("ed:Sound"));
    s.push(expect("editor.volume", "0.0"));
    s.extend(click("ed:Muted"));
    s.push(expect("editor.volume", "0.5"));
    s.extend([
        Step::ButtonAt("ed_volume", 0.0, true),
        wait(0.1),
        Step::ButtonAt("ed_volume", 0.0, false),
        wait(0.1),
        expect("editor.volume", "0.0"),
        expect("ui.preview_volume", "0.0"),
        expect("ui.preview_muted", "false"),
    ]);

    // The queue's keys are off: Ctrl+A and Delete must not touch the rows.
    s.extend([Step::KeyTap(Key::A, CTRL), wait(0.1)]);
    s.extend(key(Key::Delete));

    // IN and OUT, then 3-7 s with the keys, and 10-13 s by Shift+drag.
    s.extend(type_time("ed_field:in", "1"));
    s.extend(key(Key::I));
    s.extend(type_time("ed_field:out", "0:18"));
    s.extend(playhead(3.0));
    s.extend(key(Key::X));
    s.extend([expect("editor.pending", "true")]);
    s.extend(playhead(5.5));
    s.extend(shot("ed_pending"));
    s.extend(playhead(7.0));
    s.extend(key(Key::X));
    s.extend([
        expect("editor.pending", "false"),
        expect("editor.cuts", "1"),
    ]);
    s.extend(type_time("ed_field:cut start", "3"));
    s.extend(type_time("ed_field:cut end", "7"));
    s.extend(drag("ed_strip", [0.5, 0.4], [0.65, 0.4], Modifiers::SHIFT));
    s.push(expect("editor.cuts", "2"));
    s.extend(type_time("ed_field:cut start", "10"));
    s.extend(type_time("ed_field:cut end", "13"));
    s.push(expect("editor.summary", "\"10.0 s of 20.0 s · 3 parts\""));
    s.extend(shot("ed_cuts"));

    // Delete restores the selected cut, undo takes that back.
    s.extend(key(Key::Delete));
    s.push(expect("editor.cuts", "1"));
    s.extend([Step::KeyTap(Key::Z, CTRL), wait(0.2)]);
    s.push(expect("editor.cuts", "2"));
    s.extend([Step::KeyTap(Key::Y, CTRL), wait(0.2)]);
    s.push(expect("editor.cuts", "1"));
    s.extend(click("ed:Undo"));
    s.push(expect("editor.cuts", "2"));

    // Cut only, and where its parts really start.
    s.extend(click("seg:Cut only"));
    s.extend([wait(if real { 2.0 } else { 0.2 })]);
    s.extend(shot("ed_cut_only"));
    s.extend(click("seg:Cut + compress"));

    // Effects at 8 s: a blur moved with keyframes, a text.
    s.extend(playhead(8.0));
    s.extend(click("ed:+ Blur circle"));
    // With an effect the second choice becomes "Keep quality", and stays chosen without one.
    s.extend(click("seg:Keep quality"));
    s.push(expect("editor./lossless", "true"));
    s.extend(shot("ed_keep_quality"));
    s.extend([Step::KeyTap(Key::Delete, NONE), wait(0.3)]);
    s.extend([
        expect("editor.overlays", "0"),
        expect("editor./lossless", "true"),
        Step::ExpectEnabled("seg:Cut only", true),
        Step::KeyTap(Key::Z, CTRL),
        wait(0.3),
        expect("editor.overlays", "1"),
    ]);
    s.extend(click("seg:Cut + compress"));
    s.extend([
        expect("editor./lossless", "false"),
        expect("editor./overlays/0/feather", "0.3"),
    ]);
    s.extend(click("ed_video"));
    s.extend(drag("ed_blur", [1.0, 1.0], [1.15, 1.15], NONE));
    s.extend(page("seg:Time"));
    s.extend(click("ed_keyframes"));
    s.extend(playhead(15.0));
    s.extend(drag("ed_video", [0.5, 0.5], [0.62, 0.42], NONE));
    s.extend(shot("ed_blur"));
    s.extend(click("ed:+ Text"));
    s.extend([
        wait(0.2),
        Step::Text("Hello there"),
        wait(0.2),
        expect("editor.overlays", "2"),
    ]);
    s.extend(drag("ed_video", [0.5, 0.5], [0.5, 0.85], NONE));
    s.extend(shot("ed_text"));

    // Zoom, and panning it.
    s.extend(click("ed:+ Zoom"));
    s.extend(drag("ed_video", [0.5, 0.4], [0.6, 0.5], NONE));
    s.extend(shot("ed_zoom"));

    // Playing stops by itself or with Space.
    s.extend(playhead(14.0));
    s.extend(key(Key::Space));
    s.push(wait(1.0));
    s.extend(shot("ed_playing"));
    s.extend(key(Key::Space));
    s.push(expect("editor.playing", "false"));

    if real {
        // Reaching OUT stops on the last picture kept (18 s is the first one gone).
        s.extend(playhead(17.6));
        s.extend(key(Key::Space));
        s.extend([wait(3.0), expect("editor.playing", "false")]);
        s.push(expect("editor.at_out", "true"));
    }

    // Esc asks before throwing the changes away; "No" goes on.
    s.extend(key(Key::Escape));
    s.push(expect("editor.question", "true"));
    s.extend(shot("ed_question"));
    s.extend(click("dialog:No"));
    s.extend([
        expect("editor.question", "false"),
        expect("view.editor", "true"),
    ]);

    // So does closing the window.
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(0.5),
        expect("editor.question", "true"),
    ]);
    s.extend(click("dialog:No"));
    s.push(expect("view.editor", "true"));

    s.extend(click("ed:Done"));
    s.extend([
        wait(0.5),
        expect("view.editor", "false"),
        expect("view.rows", if real { "1" } else { "12" }),
        expect("trim:/0", "1.0"),
        expect("trim:/1", "18.0"),
        expect("edit:/cuts/0/start", "3.0"),
        expect("edit:/cuts/0/end", "7.0"),
        expect("edit:/cuts/1/start", "10.0"),
        expect("edit:/cuts/1/end", "13.0"),
        expect("edit:/cuts/2", "null"),
        expect("edit:/overlays/0/type", "\"blur\""),
        expect("edit:/overlays/0/shape", "\"ellipse\""),
        Step::Do(Cmd::Expect("edit:/overlays/0/keys/1", "null", false)),
        expect("edit:/overlays/0/keys/2", "null"),
        expect("edit:/overlays/1/type", "\"text\""),
        expect("edit:/overlays/1/text", "\"Hello there\""),
        expect("edit:/overlays/1/keys/1", "null"),
        expect("edit:/zoom/0/zoom", "2.0"),
        expect("edit:/lossless", "false"),
    ]);
    s.extend(shot("ed_queue"));
    // Opening it again from the menu and leaving without a change asks nothing.
    s.extend(right_click("row0"));
    s.extend(click("menu:Edit (cut, blur, text, zoom)..."));
    s.extend([
        wait(0.5),
        expect("editor.cuts", "2"),
        expect("editor.overlays", "2"),
        // Remembered from before.
        expect("editor.volume", "0.0"),
    ]);
    s.extend(key(Key::Escape));
    s.push(expect("view.editor", "false"));
    if !real {
        // Closing with changes, answered with Yes, closes the window.
        s.extend(double_click("row0"));
        s.extend(click("ed:Reset all"));
        s.extend([Step::Do(Cmd::RequestClose), wait(0.5)]);
        s.extend(click("dialog:Yes"));
        s.extend([
            wait(5.0),
            Step::Do(Cmd::Fail("the window did not close".into())),
        ]);
        return s;
    }
    if real {
        s.extend(click("btn:Compress"));
        s.extend([
            Step::Until(Cond::Running, 10.0),
            Step::Until(Cond::NotRunning, 120.0),
            wait(0.5),
            super::log("ed_compressed"),
        ]);
        s.extend(shot("ed_compressed"));
    }
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

/// Heights of the first and second effect's row as fractions of the default strip.
const ROW0: f32 = 1.13;
const ROW1: f32 = 1.43;

/// Drags on the timeline from one second to another, at this height of the strip.
fn drag_time(from: f32, to: f32, y: f32) -> Vec<Step> {
    drag("ed_strip", [from / 20.0, y], [to / 20.0, y], NONE)
}

pub fn bars_script(real: bool) -> Vec<Step> {
    let mut s = vec![wait(1.0)];
    s.extend(shot("eb_empty"));
    if real {
        s.extend([
            Step::Do(Cmd::AddFiles),
            Step::Until(Cond::AllReady, 60.0),
            wait(0.5),
        ]);
    } else {
        s.extend([Step::Do(Cmd::LoadFake(12)), wait(1.0)]);
    }
    // Two visible ways in: the toolbar's button for the selected row, the row's own button.
    s.push(Step::ExpectEnabled("btn:Edit video", false));
    s.extend(click("row0"));
    s.push(Step::ExpectEnabled("btn:Edit video", true));
    s.extend(shot("eb_queue"));
    s.extend(click("btn:Edit video"));
    s.extend([wait(0.3), expect("view.editor", "true")]);
    s.extend(key(Key::Escape));
    s.push(expect("view.editor", "false"));
    s.extend(click("trim0"));
    s.extend([wait(1.5), expect("view.editor", "true")]);

    // The divider: up makes the timeline larger, a double-click brings the default back.
    s.push(expect("editor.strip", "90.0"));
    s.extend(drag("ed_divider", [0.5, 0.5], [0.5, -1.5], NONE));
    s.push(Step::Do(Cmd::Expect("editor.strip", "90.0", false)));
    s.push(Step::Do(Cmd::Expect("ui.editor_timeline", "90.0", false)));
    s.extend(shot("eb_tall"));
    s.extend(double_click("ed_divider"));
    s.extend([
        expect("editor.strip", "90.0"),
        expect("ui.editor_timeline", "90.0"),
    ]);

    // Dragging on the ruler scrubs.
    s.extend(drag("ed_ruler", [0.1, 0.4], [0.6, 0.4], NONE));
    s.push(expect("editor.time", "\"0:12.000\""));

    // A blur from 4 s on: its left end to 6 s, its right end to 14 s, all of it by a second.
    s.extend(playhead(4.0));
    s.extend(click("ed:+ Blur box"));
    s.push(expect("editor./overlays/0/span/start", "4.0"));
    s.extend(drag_time(4.0, 6.0, ROW0));
    s.push(expect("editor./overlays/0/span/start", "6.0"));
    s.extend(drag_time(20.0, 14.0, ROW0));
    s.push(expect("editor./overlays/0/span/end", "14.0"));
    s.extend(drag_time(10.0, 11.0, ROW0));
    s.extend([
        expect("editor./overlays/0/span/start", "7.0"),
        expect("editor./overlays/0/span/end", "15.0"),
        expect("editor./overlays/0/keys/0/t", "5.0"),
        // The playhead stood still.
        expect("editor.time", "\"0:04.000\""),
    ]);
    // Near the playhead an end snaps to it.
    s.extend(playhead(9.0));
    s.extend(drag_time(7.0, 8.95, ROW0));
    s.push(expect("editor./overlays/0/span/start", "9.0"));
    s.extend([Step::KeyTap(Key::Z, CTRL), wait(0.2)]);
    s.push(expect("editor./overlays/0/span/start", "7.0"));

    // Fades by their handles, opacity in the panel.
    for (handle, to) in [("ed_fade_in", 9.0), ("ed_fade_out", 13.0)] {
        s.extend([
            Step::MoveAt(handle, [0.5, 0.5]),
            wait(0.1),
            Step::ButtonAtWith(handle, [0.5, 0.5], NONE, true),
            wait(0.05),
            Step::MoveAt("ed_strip", [to / 20.0, ROW0]),
            wait(0.1),
            Step::ButtonAtWith("ed_strip", [to / 20.0, ROW0], NONE, false),
            wait(0.2),
        ]);
    }
    s.extend([
        Step::Do(Cmd::Expect("editor./overlays/0/fade_in", "0.0", false)),
        Step::Do(Cmd::Expect("editor./overlays/0/fade_out", "0.0", false)),
        Step::ButtonAt("ed_opacity", 0.5, true),
        wait(0.1),
        Step::ButtonAt("ed_opacity", 0.5, false),
        wait(0.2),
        expect("editor./overlays/0/opacity", "0.5"),
    ]);
    s.extend(playhead(10.0));
    s.extend(shot("eb_fades"));

    // A zoom from the very start: its left end is still easy to take.
    s.extend(key(Key::Home));
    s.extend(click("ed:+ Zoom"));
    s.extend([
        expect("editor./zoom_span/start", "0.0"),
        expect("editor./zoom_ease_in", "0.5"),
        expect("editor.time", "\"0:00.500\""),
    ]);
    s.extend(drag("ed_strip", [-0.004, ROW1], [0.246, ROW1], NONE));
    s.push(expect("editor./zoom_span/start", "5.0"));
    s.extend(playhead(10.0));
    s.extend(shot("eb_zoom"));

    // A text in another font.
    s.extend(click("ed:+ Text"));
    s.extend([wait(0.2), Step::Text("Hamburg fonts"), wait(0.2)]);
    s.extend(click("ed_font"));
    s.push(wait(2.5));
    s.extend(shot("eb_fonts"));
    s.extend([Step::Text("impact"), wait(0.8)]);
    s.extend(key(Key::Enter));
    s.extend([
        wait(0.5),
        expect("editor.font", "\"Impact\""),
        expect("ui.recent_fonts", "[\"Impact\"]"),
        expect("view.editor", "true"),
    ]);
    s.extend(shot("eb_impact"));

    // It has an outline from the start; a click adds a shadow, turned with its dial.
    s.push(Step::Do(Cmd::Expect(
        "editor./overlays/1/outline",
        "null",
        false,
    )));
    s.extend([expect("editor./overlays/1/shadow", "null")]);
    s.extend(click("ed_text:Shadow"));
    s.extend([
        wait(0.2),
        expect("editor./overlays/1/shadow/dx", "0.06"),
        expect("editor./overlays/1/shadow/opacity", "0.7"),
    ]);
    s.extend(shot("eb_shadow"));
    s.extend(drag("ed_shadow:direction", [0.8, 0.8], [0.0, 0.5], NONE));
    s.push(Step::Do(Cmd::Expect(
        "editor./overlays/1/shadow/dx",
        "0.06",
        false,
    )));
    s.extend(click("ed_shadow:softness"));
    s.push(expect("editor./overlays/1/shadow/softness", "0.15"));
    s.extend(click("ed_text:Outline"));
    s.push(expect("editor./overlays/1/outline", "null"));
    s.extend(click("ed_text:Outline"));
    s.push(expect("editor./overlays/1/outline/width", "0.06"));
    s.extend(shot("eb_styled"));

    // Copies: Ctrl+D, S at the playhead, Ctrl+C and Ctrl+V.
    s.extend(click("ed_video"));
    s.extend([Step::KeyTap(Key::D, CTRL), wait(0.2)]);
    s.push(expect("editor.overlays", "3"));
    s.extend(playhead(16.0));
    s.extend(key(Key::S));
    s.extend([
        expect("editor.overlays", "4"),
        expect("editor./overlays/2/span/end", "16.0"),
        expect("editor./overlays/3/span/start", "16.0"),
        Step::Copy,
        wait(0.2),
    ]);
    s.extend(playhead(2.0));
    s.extend([
        Step::Paste,
        wait(0.2),
        expect("editor.overlays", "5"),
        expect("editor./overlays/4/span/start", "2.0"),
        expect("editor./overlays/4/span/end", "6.0"),
    ]);
    s.extend(page("seg:Time"));
    s.extend(click("ed_keyframes"));
    s.extend(playhead(4.0));
    s.extend(drag("ed_video", [0.54, 0.54], [0.3, 0.3], NONE));
    s.extend(playhead(10.0));
    s.extend(shot("eb_many"));
    // The zoom's row is out of sight; the hint says so and leads there.
    s.push(Step::ExpectShown("ed_row5", false));
    s.extend(click("ed_more:down"));
    s.push(Step::ExpectShown("ed_row5", true));
    s.extend(click("ed:?"));
    s.extend(shot("eb_shortcuts"));
    s.extend(key(Key::Escape));
    s.push(expect("view.editor", "true"));
    // The tooltip stays off the timeline.
    s.extend([Step::Move("ed:cut"), wait(1.5)]);
    s.extend(shot("eb_tip"));

    s.extend(click("ed:Done"));
    s.extend([
        wait(0.5),
        expect("view.editor", "false"),
        expect("edit:/overlays/0/opacity", "0.5"),
        expect("edit:/overlays/1/font/family", "\"Impact\""),
        expect("edit:/zoom_span/start", "5.0"),
    ]);
    s.extend(shot("eb_done"));
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

/// Drags at `y` of the first row, from one second to another, with Alt or without.
fn drag_row(from: f32, to: f32, y: f32, m: Modifiers) -> Vec<Step> {
    drag("ed_strip", [from / 20.0, y], [to / 20.0, y], m)
}

fn undo(times: usize) -> Vec<Step> {
    (0..times)
        .flat_map(|_| [Step::KeyTap(Key::Z, CTRL), wait(0.2)])
        .collect()
}

/// Less common ways to work on the bars: keys dragged in time, Alt, bars pushed over the ends
/// of the video, split with fades and keys, copies in a second editor, and undo after each.
/// `VIDCOMP_SELFTEST_FILES`: a 20 s video, and a second one of another shape and length.
pub fn drags_script() -> Vec<Step> {
    /// Height of the keys' lane of the first row.
    const KEYS: f32 = 1.27;
    let mut s = vec![
        wait(1.0),
        Step::Do(Cmd::AddFiles),
        Step::Until(Cond::AllReady, 60.0),
        wait(0.5),
    ];
    s.extend(click("trim0"));
    s.extend([wait(1.5), expect("view.editor", "true")]);

    // A blur from 4 to 14 s that moves from 6 to 10 s.
    s.extend(playhead(4.0));
    s.extend(click("ed:+ Blur box"));
    s.extend(drag_time(20.0, 14.0, ROW0));
    s.extend(playhead(6.0));
    s.extend(page("seg:Time"));
    s.extend(click("ed_keyframes"));
    s.extend(playhead(10.0));
    s.extend(drag("ed_video", [0.5, 0.5], [0.7, 0.6], NONE));
    s.extend([
        expect("editor./overlays/0/keys/0/t", "6.0"),
        expect("editor./overlays/0/keys/1/t", "10.0"),
    ]);
    s.extend(shot("dr_keys"));

    // A key dragged in time, and back with Undo.
    s.extend(playhead(2.0));
    s.extend(drag_row(10.0, 12.0, KEYS, NONE));
    s.push(expect("editor./overlays/0/keys/1/t", "12.0"));
    s.extend(undo(1));
    s.push(expect("editor./overlays/0/keys/1/t", "10.0"));
    // It can't pass its neighbour.
    s.extend(drag_row(10.0, 3.0, KEYS, NONE));
    s.push(Step::Do(Cmd::Expect(
        "editor./overlays/0/keys/0/t",
        "6.0",
        true,
    )));
    s.extend(undo(1));
    s.push(expect("editor./overlays/0/keys/1/t", "10.0"));
    // A click on it goes there.
    s.extend(drag_row(10.0, 10.0, KEYS, NONE));
    s.push(expect("editor.time", "\"0:10.000\""));

    // Next to the playhead the bar's end snaps, with Alt it doesn't.
    s.extend(playhead(12.0));
    s.extend(drag_row(14.0, 12.1, ROW0, Modifiers::ALT));
    s.push(Step::Do(Cmd::Expect(
        "editor./overlays/0/span/end",
        "12.0",
        false,
    )));
    s.extend(undo(1));
    s.extend(drag_row(14.0, 12.1, ROW0, NONE));
    s.push(expect("editor./overlays/0/span/end", "12.0"));
    s.extend(undo(1));
    s.push(expect("editor./overlays/0/span/end", "14.0"));

    // Pushed over the start and the end it keeps its length.
    s.extend(drag_row(8.0, -0.5, ROW0, NONE));
    s.extend([
        expect("editor./overlays/0/span/start", "0.0"),
        expect("editor./overlays/0/span/end", "10.0"),
        expect("editor./overlays/0/keys/1/t", "6.0"),
    ]);
    s.extend(undo(1));
    s.extend(drag_row(8.0, 20.4, ROW0, NONE));
    s.extend([
        expect("editor./overlays/0/span/start", "10.0"),
        expect("editor./overlays/0/span/end", "20.0"),
    ]);
    s.extend(undo(1));
    s.push(expect("editor./overlays/0/span/start", "4.0"));

    // Fades of about 2 s; a bar made shorter than them shortens them.
    for (handle, to) in [("ed_fade_in", 6.0), ("ed_fade_out", 12.0)] {
        s.extend([
            Step::MoveAt(handle, [0.5, 0.5]),
            wait(0.1),
            Step::ButtonAtWith(handle, [0.5, 0.5], NONE, true),
            wait(0.05),
            Step::MoveAt("ed_strip", [to / 20.0, ROW0]),
            wait(0.1),
            Step::ButtonAtWith("ed_strip", [to / 20.0, ROW0], NONE, false),
            wait(0.2),
        ]);
    }
    s.extend(drag_row(14.0, 5.0, ROW0, NONE));
    s.push(expect("editor./overlays/0/span/end", "5.0"));
    s.extend(shot("dr_short"));
    s.extend(undo(1));
    s.push(expect("editor./overlays/0/span/end", "14.0"));

    // Splitting inside a fade is refused; between the fades both halves keep their share.
    s.extend(playhead(4.5));
    s.extend(key(Key::S));
    s.push(expect("editor.overlays", "1"));
    s.extend(shot("dr_no_split"));
    s.extend(playhead(8.0));
    s.extend(shot("dr_whole"));
    s.extend(key(Key::S));
    s.extend([
        expect("editor.overlays", "2"),
        expect("editor./overlays/0/fade_out", "0.0"),
        expect("editor./overlays/1/fade_in", "0.0"),
        expect("editor./overlays/1/span/start", "8.0"),
    ]);
    s.extend(shot("dr_halves"));
    s.extend(undo(1));
    s.push(expect("editor.overlays", "1"));

    // Copied, and pasted where the clipboard is empty; undone, a new effect starts afresh.
    s.extend(drag_row(9.0, 9.0, ROW0, NONE));
    s.extend([Step::Copy, wait(0.2)]);
    s.extend(playhead(16.0));
    s.extend([
        Step::PasteNothing,
        wait(0.2),
        expect("editor.overlays", "2"),
        expect("editor./overlays/1/span/end", "20.0"),
        expect("editor./overlays/1/keys/1/t", "22.0"),
    ]);
    s.extend(undo(1));
    s.push(expect("editor.overlays", "1"));
    s.extend(click("ed:+ Blur circle"));
    s.extend(playhead(18.0));
    s.extend(drag("ed_video", [0.5, 0.5], [0.6, 0.6], NONE));
    // Without keyframes it has only been moved.
    s.push(expect("editor./overlays/1/keys/1", "null"));
    s.extend(undo(2));
    s.push(expect("editor.overlays", "1"));

    // Zoomed in: the middle button moves the view, and it follows the playhead.
    s.extend(playhead(10.0));
    for _ in 0..3 {
        s.extend(click("ed_timeline:+"));
    }
    s.extend(shot("dr_zoomed"));
    s.extend([
        Step::MoveAt("ed_strip", [0.5, 0.4]),
        wait(0.1),
        Step::Button("ed_strip", egui::PointerButton::Middle, NONE, true),
        wait(0.1),
        Step::MoveAt("ed_strip", [0.9, 0.4]),
        wait(0.1),
        Step::Button("ed_strip", egui::PointerButton::Middle, NONE, false),
        wait(0.2),
        expect("editor.time", "\"0:10.000\""),
        Step::Do(Cmd::LogRect("ed_strip")),
    ]);
    s.extend(shot("dr_panned"));
    s.extend(key(Key::End));
    s.extend(shot("dr_followed"));

    // Into the second video.
    s.extend(click("ed:Done"));
    s.extend([wait(0.5), expect("view.editor", "false")]);
    s.extend(click("trim1"));
    s.extend([wait(1.5), expect("view.editor", "true")]);
    s.extend([
        Step::PasteNothing,
        wait(0.3),
        expect("editor.overlays", "1"),
    ]);
    s.extend(shot("dr_second"));
    s.extend(click("ed:Done"));
    s.push(wait(0.5));
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

/// Shows the edit of `VIDCOMP_SELFTEST_EDIT` at the times `VIDCOMP_SELFTEST_TIMES` (ms), then
/// compresses the video, so both can be laid side by side.
pub fn compare_script() -> Vec<Step> {
    let mut s = vec![
        wait(1.0),
        Step::Do(Cmd::AddFiles),
        Step::Until(Cond::AllReady, 60.0),
        wait(0.3),
        Step::Do(Cmd::LoadEdit),
        wait(0.3),
    ];
    s.extend(click("trim0"));
    s.extend([wait(1.5), Step::Do(Cmd::LogRect("ed_video"))]);
    let times = std::env::var("VIDCOMP_SELFTEST_TIMES").unwrap_or_default();
    for ms in times.split(',').filter_map(|t| t.parse::<u32>().ok()) {
        s.extend([Step::Do(Cmd::SeekMs(ms)), wait(0.8)]);
        s.extend(shot(Box::leak(format!("cmp_{ms}").into_boxed_str())));
    }
    s.extend(key(Key::Escape));
    s.extend([wait(0.3), expect("view.editor", "false")]);
    s.extend(shot("cmp_queue"));
    s.extend(click("btn:Compress"));
    s.extend([
        Step::Until(Cond::Running, 10.0),
        Step::Until(Cond::NotRunning, 120.0),
        wait(0.5),
        super::log("cmp_compressed"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

/// How long the editor takes to draw a frame with the edit of `VIDCOMP_SELFTEST_EDIT`: paused,
/// playing, and while the effect in the middle of the picture is dragged.
pub fn times_script() -> Vec<Step> {
    let times = |name| Step::Do(Cmd::LogTimes(name));
    let mut s = vec![
        wait(1.0),
        Step::Do(Cmd::AddFiles),
        Step::Until(Cond::AllReady, 60.0),
        wait(0.3),
        Step::Do(Cmd::LoadEdit),
        wait(0.3),
    ];
    s.extend(click("trim0"));
    s.extend([wait(2.0), Step::Do(Cmd::SeekMs(2000)), wait(1.0)]);
    s.extend(shot("times_paused"));
    s.push(times("before"));
    s.extend(key(Key::Space));
    s.extend([wait(5.0), times("playing")]);
    s.extend(shot("times_playing"));
    s.extend(key(Key::Space));
    s.extend([wait(0.5), times("stopped")]);
    s.extend([
        Step::MoveAt("ed_video", [0.45, 0.4]),
        wait(0.1),
        Step::ButtonAtWith("ed_video", [0.45, 0.4], NONE, true),
    ]);
    for i in 0..60 {
        let x = 0.45 + 0.2 * (i as f32 / 60.0);
        s.extend([Step::MoveAt("ed_video", [x, 0.5]), wait(0.016)]);
    }
    s.extend([
        Step::ButtonAtWith("ed_video", [0.65, 0.5], NONE, false),
        times("dragging"),
        wait(0.2),
    ]);
    s.extend(key(Key::Escape));
    s.extend(click("dialog:Yes"));
    s.extend([
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}
