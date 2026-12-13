//! Self-test scripts for the settings panel.
//!
//! - `settings`: every tab on fake rows. Changes one control of each kind (drop-down,
//!   editable drop-down, spin box by typing and by its buttons, slider, check box, text
//!   field, preset chip, codec buttons, folder dialog) and checks the stored value, the
//!   enable/visibility rules of the 1.x `_update_visibility`, that a change re-plans the
//!   rows, and that settings.json was written.
//! - `sendto`: the Output tab's "Send to" toggle against `VIDCOMP_SENDTO_DIR` (a temp
//!   folder; the real Send to menu is only ever read).
//! - `tabs`: a screenshot of every tab, top and scrolled to the bottom (layout checks at
//!   other sizes and scales).
//! - `fallback`: started with an encoder this PC lacks (seeded settings.json); once detection
//!   finished the first detected encoder must be selected, as in the 1.x app.
//! - `idle_output`: 300 fake rows, the Output tab open, then nothing (idle CPU with the
//!   "Send to" check done).
//! - `probe`: real files (`VIDCOMP_SELFTEST_FILES`) with smart analysis off; switching it on
//!   must start the analyses through the queue and re-plan.

use super::{CTRL, Cmd, Cond, NONE, Step, click, log, shot};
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

fn enabled(name: &'static str, on: bool) -> Step {
    Step::ExpectEnabled(name, on)
}

fn shown(name: &'static str, on: bool) -> Step {
    Step::ExpectShown(name, on)
}

/// Opens a drop-down and picks an item (`<id>=<label>` probes).
fn pick(combo: &'static str, item: &'static str) -> Vec<Step> {
    let mut s = click(combo);
    s.push(wait(0.2));
    s.extend(click(item));
    s.push(wait(0.3));
    s
}

/// Clicks a text field, replaces its text and presses Enter.
fn type_into(field: &'static str, text: &'static str) -> Vec<Step> {
    let mut s = click(field);
    s.extend([
        Step::KeyTap(Key::A, CTRL),
        Step::Text(text),
        wait(0.1),
        Step::KeyTap(Key::Enter, NONE),
        wait(0.3),
    ]);
    s
}

fn click_at(name: &'static str, fx: f32) -> Vec<Step> {
    vec![
        Step::Move(name),
        wait(0.05),
        Step::ButtonAt(name, fx, true),
        wait(0.05),
        Step::ButtonAt(name, fx, false),
        wait(0.3),
    ]
}

fn open_tab(tab: &'static str) -> Vec<Step> {
    let mut s = click(tab);
    s.push(wait(0.4));
    s
}

fn start() -> Vec<Step> {
    vec![
        wait(1.0),
        Step::Do(Cmd::LoadFake(30)),
        Step::Until(Cond::EncodersKnown, 40.0),
        wait(0.6),
        log("loaded"),
    ]
}

fn finish(s: &mut Vec<Step>) {
    s.extend([
        wait(1.2),
        Step::Do(Cmd::CheckSaved),
        log("settings_done"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
}

fn target_tab(s: &mut Vec<Step>) {
    s.extend(shot("tab_target"));
    s.extend([
        shown("target_size", true),
        shown("target_percent", false),
        shown("cq", false),
        enabled("safety_margin", true),
        enabled("priority", true),
    ]);
    // a drop-down: the mode re-plans every row and swaps the visible field
    s.push(Step::Do(Cmd::RememberPlans));
    s.extend(pick("target_mode", "target_mode=% of original size"));
    s.extend([
        wait(0.5),
        expect("target_mode", "\"percent\""),
        Step::Do(Cmd::ExpectPlansChanged),
        shown("target_percent", true),
        shown("target_size", false),
        shown("preset8", false),
        enabled("max_attempts", true),
    ]);
    // a spin box button (Qt default step 1, two decimals)
    s.extend(click("target_percent+"));
    s.push(expect("target_percent", "26.0"));
    // bitrate mode: no margin or attempts
    s.extend(pick("target_mode", "target_mode=Bitrate (total)"));
    s.extend([
        shown("target_bitrate", true),
        enabled("safety_margin", false),
        enabled("max_attempts", false),
        enabled("if_smaller", false),
        enabled("priority", true),
    ]);
    s.extend(click("target_bitrate+"));
    s.push(expect("target_bitrate", "3250"));
    // quality mode: the sliders don't apply
    s.extend(pick(
        "target_mode",
        "target_mode=Constant quality (no size limit)",
    ));
    s.extend([
        shown("cq", true),
        enabled("priority", false),
        enabled("quality_bias", false),
        enabled("smart_probe", true),
    ]);
    s.extend(shot("tab_target_quality"));
    s.extend(pick("target_mode", "target_mode=File size"));
    s.extend([enabled("priority", true), enabled("if_smaller", true)]);
    // a spin box by typing
    s.extend(type_into("target_size", "42"));
    s.push(expect("target_size", "42.0"));
    // a preset chip
    s.extend(click("preset25"));
    s.push(expect("target_size", "25.0"));
    // a drop-down in a row with another control
    s.extend(pick("size_unit", "size_unit=MiB"));
    s.push(expect("size_unit", "\"MiB\""));
    // a slider
    s.extend(click_at("priority", 0.03));
    s.push(expect_not("priority", "50"));
    // a check box
    s.extend(click("smart_probe"));
    s.push(expect("smart_probe", "false"));
    s.extend(click("smart_probe"));
    s.push(expect("smart_probe", "true"));
    s.extend(pick("if_smaller", "if_smaller=Skip it"));
    s.push(expect("if_smaller", "\"skip\""));
    s.extend(click("max_attempts-"));
    s.push(expect("max_attempts", "2"));
}

fn video_tab(s: &mut Vec<Step>) {
    s.extend(open_tab("tab1"));
    s.extend(shot("tab_res_fps"));
    s.extend([
        enabled("fixed_height", false),
        enabled("min_height", true),
        enabled("max_height", true),
        enabled("fixed_fps", false),
        enabled("min_fps", true),
        enabled("fps_ladder", true),
        enabled("prefer_clean_fps", true),
    ]);
    s.extend(pick("res_mode", "res_mode=Fixed"));
    s.extend([
        expect("res_mode", "\"fixed\""),
        enabled("fixed_height", true),
        enabled("min_height", false),
        enabled("max_height", false),
    ]);
    // the editable drop-down: a suggestion, a typed number, then text that isn't one
    s.extend(click("fixed_height:open"));
    s.push(wait(0.3));
    s.extend(shot("fixed_height_list"));
    s.extend(click("fixed_height=720"));
    s.push(expect("fixed_height", "720"));
    s.extend(type_into("fixed_height", "1234"));
    s.push(expect("fixed_height", "1234"));
    s.extend(click("fixed_height"));
    s.extend([
        Step::KeyTap(Key::A, CTRL),
        Step::Text("abc"),
        wait(0.2),
        expect("fixed_height", "1234"),
        Step::KeyTap(Key::Enter, NONE),
        wait(0.2),
    ]);
    s.extend(pick("res_mode", "res_mode=Lock to source"));
    s.extend([enabled("fixed_height", false), enabled("min_height", false)]);
    s.extend(pick("res_mode", "res_mode=Auto (calculated)"));
    s.extend(click("min_height+"));
    s.push(expect("min_height", "368"));
    s.extend(click("max_height-"));
    s.push(expect("max_height", "2152"));
    s.extend(click("snap_standard"));
    s.push(expect("snap_standard", "true"));

    s.extend(pick("fps_mode", "fps_mode=Lock to source"));
    s.extend([
        expect("fps_mode", "\"source\""),
        enabled("fixed_fps", false),
        enabled("min_fps", false),
        enabled("max_fps", false),
        enabled("fps_ladder", false),
        enabled("prefer_clean_fps", false),
    ]);
    s.extend(pick("fps_mode", "fps_mode=Fixed"));
    s.extend([enabled("fixed_fps", true), enabled("min_fps", false)]);
    s.extend(click("fixed_fps+"));
    s.push(expect("fixed_fps", "31.0"));
    s.extend(shot("tab_res_fps_fixed"));
    s.extend(pick("fps_mode", "fps_mode=Auto (calculated)"));
    s.extend(type_into("fps_ladder", "60, 30"));
    s.push(expect("fps_ladder", "\"60, 30\""));
    s.extend(click("prefer_clean_fps"));
    s.push(expect("prefer_clean_fps", "false"));
    s.extend(click("max_fps-"));
    s.push(expect("max_fps", "239.0"));
}

fn encoder_tab(s: &mut Vec<Step>) {
    s.extend(open_tab("tab2"));
    s.extend(shot("tab_encoder"));
    s.extend([
        expect("encoder", "\"hevc_nvenc\""),
        enabled("rate_control", true),
        enabled("multipass", true),
        enabled("lookahead", true),
        enabled("spatial_aq", true),
        enabled("temporal_aq", true),
        enabled("ten_bit", true),
        enabled("decoder", true),
    ]);
    s.extend(click("encoder"));
    s.push(wait(0.4));
    s.push(Step::Do(Cmd::CheckEncoderList));
    s.extend(shot("encoder_list"));
    // a CPU encoder: the NVENC-only and GPU-only controls switch off
    s.extend(click("encoder=libx264"));
    s.extend([
        wait(0.3),
        expect("encoder", "\"libx264\""),
        enabled("rate_control", false),
        enabled("multipass", false),
        enabled("lookahead", false),
        enabled("spatial_aq", false),
        enabled("temporal_aq", false),
        enabled("ten_bit", false),
        enabled("decoder", false),
        enabled("scaler", true),
        enabled("speed", true),
    ]);
    s.extend(shot("tab_encoder_cpu"));
    // the quick codec buttons keep the family (1.x _pick_codec)
    s.extend(click("seg:H.265"));
    s.extend([
        wait(0.3),
        expect("encoder", "\"libx265\""),
        enabled("ten_bit", true),
        enabled("rate_control", false),
    ]);
    s.extend(pick("encoder", "encoder=av1_nvenc"));
    s.extend([
        expect("encoder", "\"av1_nvenc\""),
        enabled("multipass", true),
        enabled("decoder", true),
    ]);
    s.extend(click("seg:H.264"));
    s.push(expect("encoder", "\"h264_nvenc\""));
    s.push(enabled("ten_bit", false));
    s.extend(click("seg:H.265"));
    s.push(expect("encoder", "\"hevc_nvenc\""));
    // slider ends and the middle
    s.extend(click_at("speed", 0.99));
    s.push(expect("speed", "7"));
    s.extend(click_at("speed", 0.01));
    s.push(expect("speed", "1"));
    s.extend(click_at("speed", 0.5));
    s.push(expect("speed", "4"));
    s.extend(pick("multipass", "multipass=Full-res pre-pass"));
    s.push(expect("multipass", "\"fullres\""));
    s.extend(pick("rate_control", "rate_control=CBR (strict size)"));
    s.push(expect("rate_control", "\"cbr\""));
    s.extend(click("lookahead+"));
    s.push(expect("lookahead", "1"));
    s.extend(click("ten_bit"));
    s.push(expect("ten_bit", "true"));
    s.extend(pick("decoder", "decoder=GPU (NVDEC)"));
    s.push(expect("decoder", "\"gpu\""));
    s.extend(pick("scaler", "scaler=Bicubic"));
    s.push(expect("scaler", "\"bicubic\""));
    s.extend(click("tonemap_hdr"));
    s.push(expect("tonemap_hdr", "false"));
}

fn audio_tab(s: &mut Vec<Step>) {
    s.extend(open_tab("tab3"));
    s.extend(shot("tab_audio"));
    s.push(enabled("audio_bitrate", true));
    s.extend(pick("audio_codec", "audio_codec=Copy original"));
    s.extend([
        expect("audio_codec", "\"copy\""),
        enabled("audio_bitrate", false),
    ]);
    s.extend(shot("tab_audio_copy"));
    // mixing re-encodes, so the bitrate applies again
    s.extend(pick("audio_mode", "audio_mode=Mix all tracks into one"));
    s.extend([
        expect("audio_mode", "\"mix\""),
        enabled("audio_bitrate", true),
    ]);
    s.extend(pick("audio_bitrate", "audio_bitrate=96 kbps"));
    s.push(expect("audio_bitrate", "96"));
    s.extend(click("audio_mono"));
    s.push(expect("audio_mono", "true"));
    s.extend(click("audio_auto"));
    s.push(expect("audio_auto", "false"));
}

const OUT_A: &str = "C:\\VidcompSelftest\\out-a";
const OUT_B: &str = "C:\\VidcompSelftest\\out-b";

fn output_tab(s: &mut Vec<Step>) {
    s.extend(open_tab("tab4"));
    s.extend(shot("tab_output"));
    s.extend([
        expect("view.same_dir", "true"),
        enabled("output_dir", false),
        enabled("browse_output", false),
    ]);
    // unticking with no folder asks for one; cancelling ticks the box again
    s.push(Step::Do(Cmd::NextPick(None)));
    s.extend(click("same_dir"));
    s.extend([
        expect("view.same_dir", "true"),
        expect("output_dir", "\"\""),
    ]);
    // ...choosing one stores it
    s.push(Step::Do(Cmd::NextPick(Some(OUT_A))));
    s.extend(click("same_dir"));
    s.extend([
        expect("view.same_dir", "false"),
        expect("output_dir", "\"C:\\\\VidcompSelftest\\\\out-a\""),
        enabled("output_dir", true),
        enabled("browse_output", true),
    ]);
    s.extend(shot("tab_output_folder"));
    // Browse: a cancel changes nothing, a choice replaces the folder
    s.push(Step::Do(Cmd::NextPick(None)));
    s.extend(click("browse_output"));
    s.push(expect("output_dir", "\"C:\\\\VidcompSelftest\\\\out-a\""));
    s.push(Step::Do(Cmd::NextPick(Some(OUT_B))));
    s.extend(click("browse_output"));
    s.push(expect("output_dir", "\"C:\\\\VidcompSelftest\\\\out-b\""));
    // ticking clears it
    s.extend(click("same_dir"));
    s.extend([
        expect("output_dir", "\"\""),
        expect("view.same_dir", "true"),
        enabled("output_dir", false),
    ]);
    s.extend(type_into("name_template", "{name}_small"));
    s.push(expect("name_template", "\"{name}_small\""));
    s.extend(pick("container", "container=MKV"));
    s.push(expect("container", "\"mkv\""));
    s.extend(click("overwrite"));
    s.push(expect("overwrite", "true"));
    s.extend(click("strip_metadata"));
    s.push(expect("strip_metadata", "true"));
    s.extend(click("parallel_jobs+"));
    s.push(expect("parallel_jobs", "3"));
    s.extend(click("low_priority"));
    s.push(expect("low_priority", "false"));
    s.extend(click("play_sound"));
    s.push(expect("ui.play_sound", "false"));
    s.extend(click("open_folder_when_done"));
    s.push(expect("ui.open_folder_when_done", "true"));
    s.extend(shot("tab_output_bottom"));
}

/// Adds one tab's steps to a script.
type Part = fn(&mut Vec<Step>);

pub fn settings_script() -> Vec<Step> {
    // VIDCOMP_SELFTEST_TABS=encoder,audio runs only those parts (quicker reruns).
    let only = std::env::var("VIDCOMP_SELFTEST_TABS").unwrap_or_default();
    let mut s = start();
    let parts: [(&str, Part); 5] = [
        ("target", target_tab),
        ("video", video_tab),
        ("encoder", encoder_tab),
        ("audio", audio_tab),
        ("output", output_tab),
    ];
    for (name, part) in parts {
        if only.is_empty() || only.split(',').any(|o| o.trim() == name) {
            part(&mut s);
        }
    }
    s.push(log("all_tabs"));
    finish(&mut s);
    s
}

pub fn sendto_script() -> Vec<Step> {
    let mut s = start();
    s.extend(open_tab("tab4"));
    s.extend([
        wait(1.5),
        expect("view.sendto", "false"),
        Step::Do(Cmd::CheckSendToFile(false)),
        enabled("sendto", true),
    ]);
    s.extend(click("sendto"));
    s.extend([
        wait(1.5),
        expect("view.sendto", "true"),
        Step::Do(Cmd::CheckSendToFile(true)),
    ]);
    s.extend(shot("sendto_on"));
    s.extend(click("sendto"));
    s.extend([
        wait(1.5),
        expect("view.sendto", "false"),
        Step::Do(Cmd::CheckSendToFile(false)),
    ]);
    finish(&mut s);
    s
}

pub fn tabs_script() -> Vec<Step> {
    let mut s = start();
    for (tab, top, bottom) in [
        ("tab0", "tabs_target", "tabs_target_bottom"),
        ("tab1", "tabs_res_fps", "tabs_res_fps_bottom"),
        ("tab2", "tabs_encoder", "tabs_encoder_bottom"),
        ("tab3", "tabs_audio", "tabs_audio_bottom"),
        ("tab4", "tabs_output", "tabs_output_bottom"),
    ] {
        s.extend(open_tab(tab));
        s.push(log(top));
        s.extend(shot(top));
        for _ in 0..10 {
            s.extend([Step::Wheel("settings_area", -200.0), wait(0.03)]);
        }
        s.push(wait(0.5));
        s.extend(shot(bottom));
    }
    s.extend([
        log("tabs_done"),
        Step::Do(Cmd::RequestClose),
        wait(5.0),
        Step::Do(Cmd::Fail("the window did not close".into())),
    ]);
    s
}

pub fn probe_script() -> Vec<Step> {
    let mut s = vec![
        wait(0.8),
        expect("smart_probe", "false"),
        Step::Do(Cmd::AddFiles),
        Step::Until(Cond::EncodersKnown, 60.0),
        Step::Until(Cond::AllReady, 60.0),
        wait(0.5),
        log("probe_ready"),
        Step::Do(Cmd::RememberPlans),
    ];
    s.extend(click("smart_probe"));
    s.extend([
        expect("smart_probe", "true"),
        Step::Until(Cond::AllAnalysed, 60.0),
        wait(0.5),
        log("probe_analysed"),
        Step::Do(Cmd::ExpectPlansChanged),
    ]);
    finish(&mut s);
    s
}

pub fn fallback_script() -> Vec<Step> {
    let mut s = vec![
        wait(0.5),
        log("fallback_start"),
        Step::Until(Cond::EncodersKnown, 40.0),
        wait(0.6),
        log("fallback_detected"),
    ];
    s.extend(open_tab("tab2"));
    s.extend(shot("fallback_encoder"));
    s.extend([
        // the first encoder of the detected list (this PC: NVENC H.264)
        expect("encoder", "\"h264_nvenc\""),
        enabled("multipass", true),
        Step::Do(Cmd::RememberPlans),
    ]);
    finish(&mut s);
    s
}

pub fn idle_output_script() -> Vec<Step> {
    let mut s = vec![wait(0.5), Step::Do(Cmd::LoadFake(300)), wait(0.5)];
    s.extend(open_tab("tab4"));
    s.push(log("idle_output"));
    s
}
