//! Scripted self-test (cargo feature `selftest`, `VIDCOMP_SELFTEST=<script>`): feeds pointer,
//! key and text events into egui's RawInput through the hosts' raw-input hook, so the real
//! widgets are driven without any OS-level input and without the window having focus.
//! Widget positions come from rects the UI records each frame ([`record`] via `probe!`, and
//! [`record_widget`] via `probe_ui!`, which also keeps the enabled state and the visible
//! part of the widget's scroll area). Pointer steps first wheel a widget into view and wait
//! until it stops moving; `ExpectShown` / `ExpectEnabled` check the 1.x visibility and
//! enable rules, `Cmd::Expect` checks stored values.
//!
//! Scripts log their progress and the app's state to the app log; `SHOT <name>` lines tell
//! an outside harness when to take a PrintWindow screenshot.
//!
//! - `main`: fake rows (no ffmpeg); empty queue, plans, tooltips, selection, context menu,
//!   trim dialog, Delete, a preset change, a full fake run, Stop, and the quit confirmation.
//! - `real`: adds `VIDCOMP_SELFTEST_FILES` (`;`-separated) to the real queue, compresses,
//!   then compresses again and stops it, then closes.
//! - `restart`: logs the loaded settings and closes (to check they survived a restart).
//! - `idle` / `progress` / `scroll`: 300 fake rows and nothing / a long fake run; 5000 rows
//!   scrolled with the wheel for 20 s (CPU measurements).
//! - `settings`, `sendto`, `tabs`, `fallback`, `probe`: the settings panel (see
//!   [`settings`]).
//! - `keys`, `fullpass`: keyboard use, 2000 rows, long names, edits during a run (see
//!   [`fullpass`]).
//! - `update`, `update_portable`: the update checker against a fake GitHub (see
//!   [`updates`]; needs `VIDCOMP_UPDATE_TEST=installed` / `portable`).
//! - `editor_bars`, `editor_bars_real`: its timeline, effect bars and fonts, on the same files.
//! - `editor`, `editor_real`: the cut editor on a fake row, or on the first of
//!   `VIDCOMP_SELFTEST_FILES` (see [`editor`]).
//! - `fixes`, `gpulost`, `panic`, `update_close`: the review fixes (see [`fixes`]).
//!
//! The simulated file/folder dialogs never open a real one: they answer what the script
//! queued with `Cmd::NextPick`.

mod editor;
pub mod fake;
pub mod fake_github;
mod fixes;
mod fullpass;
mod settings;
mod updates;

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2};
use std::time::{Duration, Instant};

/// Where a widget was drawn, the visible part of its scroll area, and whether it was enabled.
#[derive(Debug, Clone, Copy)]
pub struct Probe {
    pub rect: Rect,
    pub clip: Rect,
    pub enabled: bool,
    /// The widget's id and whether it had keyboard focus (widgets recorded by `probe_ui!`).
    pub id: Option<egui::Id>,
    pub focused: bool,
    /// `cumulative_pass_nr` when recorded: rows that are hidden stop being recorded.
    pass: u64,
}

fn probe_id(name: &str) -> egui::Id {
    egui::Id::unique(("probe", name))
}

fn store(ctx: &egui::Context, name: &str, rect: Rect, clip: Rect, enabled: bool) {
    store_probe(
        ctx,
        name,
        Probe {
            rect,
            clip,
            enabled,
            id: None,
            focused: false,
            pass: ctx.cumulative_pass_nr(),
        },
    );
}

fn store_probe(ctx: &egui::Context, name: &str, p: Probe) {
    ctx.data_mut(|d| d.insert_temp(probe_id(name), p));
}

pub fn record(ctx: &egui::Context, name: String, rect: Rect) {
    store(ctx, &name, rect, Rect::EVERYTHING, true);
}

/// Records a widget (see `probe_ui!`); spin boxes also get `<name>-` and `<name>+` for their
/// buttons.
pub fn record_widget(ui: &egui::Ui, r: &egui::Response, name: String) {
    let clip = ui.clip_rect();
    let enabled = r.enabled();
    store_probe(
        ui.ctx(),
        &name,
        Probe {
            rect: r.rect,
            clip,
            enabled,
            id: Some(r.id),
            focused: r.has_focus(),
            pass: ui.ctx().cumulative_pass_nr(),
        },
    );
    let spin = ui.ctx().data(|d| d.get_temp::<[Rect; 2]>(spin_id(r.id)));
    if let Some([minus, plus]) = spin {
        store(ui.ctx(), &format!("{name}-"), minus, clip, enabled);
        store(ui.ctx(), &format!("{name}+"), plus, clip, enabled);
    }
}

fn spin_id(field: egui::Id) -> egui::Id {
    egui::Id::unique(("spin buttons", field))
}

/// Remembers a spin box's -/+ buttons by its field's id, for [`record_widget`].
pub fn record_spin(ctx: &egui::Context, field: egui::Id, minus: Rect, plus: Rect) {
    ctx.data_mut(|d| d.insert_temp(spin_id(field), [minus, plus]));
}

/// The widget as drawn in one of the last frames; `None` if it isn't on screen any more.
pub fn probed(ctx: &egui::Context, name: &str) -> Option<Probe> {
    let now = ctx.cumulative_pass_nr();
    ctx.data(|d| d.get_temp::<Probe>(probe_id(name)))
        .filter(|p| now.saturating_sub(p.pass) <= 2)
}

/// App states a script can wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    AllReady,
    AnyEncoding,
    Running,
    NotRunning,
    /// Encoder detection has finished.
    EncodersKnown,
    /// Every row has its content complexity measured.
    AllAnalysed,
    /// No update check is in flight.
    UpdateIdle,
    /// The update flow is in this stage (`offer`, `downloading`, `ready`, `failed`).
    UpdateStage(&'static str),
    /// A row shows a long stage text ("Pass 2/2 (retry 2/3)").
    LongStage,
}

/// Things only the app can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    LoadFake(usize),
    AddFiles,
    Log(&'static str),
    Shot(&'static str),
    RequestClose,
    /// Failed checks end up in the log as `SELFTEST FAIL`.
    Fail(String),
    /// A value is (`true`) or is not (`false`) the given JSON: a `Settings` field by name,
    /// `ui.<key>` for the "ui" map, or `view.same_dir` / `view.sendto`.
    Expect(&'static str, &'static str, bool),
    /// Remember the plan texts of all rows...
    RememberPlans,
    /// ...and check that a settings change re-planned them.
    ExpectPlansChanged,
    /// The next file/folder dialog answers this folder (`None`: cancelled).
    NextPick(Option<&'static str>),
    /// The encoder list marks exactly the undetected encoders as unavailable.
    CheckEncoderList,
    /// settings.json on disk holds the current settings and "ui" map.
    CheckSaved,
    /// The test "Send to" folder holds (`true`) or lacks a shortcut to this exe.
    CheckSendToFile(bool),
    /// A value (see `Expect`) is a string containing this text.
    ExpectContains(&'static str, &'static str),
    /// What the fake GitHub answers from now on.
    UpdateMode(fake_github::Mode),
    /// Run the automatic (startup) update check again.
    UpdateStartupCheck,
    /// The update download folder holds exactly the finished fake installer (`true`), or
    /// nothing at all, not even a partial file (`false`).
    CheckDownloadDir(bool),
    /// Destroy the GPU device, as a driver reset would (GPU host only).
    LoseGpu,
    /// Panic on the UI thread.
    Panic,
    /// Gives the first row the edit in the file `VIDCOMP_SELFTEST_EDIT` names.
    LoadEdit,
    /// Moves the editor's playhead to this many milliseconds.
    SeekMs(u32),
    /// Logs how long the editor took to draw its frames since the last time.
    LogTimes(&'static str),
    /// Logs where a widget is, in pixels of the window.
    LogRect(&'static str),
}

#[derive(Debug, Clone)]
enum Step {
    Wait(f32),
    Until(Cond, f32),
    Move(&'static str),
    Button(&'static str, PointerButton, Modifiers, bool),
    KeyTap(Key, Modifiers),
    /// Modifier keys held from now on.
    Mods(Modifiers),
    Text(&'static str),
    /// Ctrl+C and Ctrl+V as the window reports them. The real clipboard isn't touched.
    Copy,
    Paste,
    /// Ctrl+V with nothing on the clipboard: only letting go of the key arrives.
    PasteNothing,
    Wheel(&'static str, f32),
    Do(Cmd),
    /// Primary button at a fraction of the widget's width (sliders).
    ButtonAt(&'static str, f32, bool),
    /// The same with modifier keys, at fractions of the width and height.
    ButtonAtWith(&'static str, [f32; 2], Modifiers, bool),
    /// Moves the pointer there (dragging, when a button is down).
    MoveAt(&'static str, [f32; 2]),
    /// The widget is drawn (`true`) or not (hidden row).
    ExpectShown(&'static str, bool),
    /// The widget is enabled (`true`) or disabled.
    ExpectEnabled(&'static str, bool),
    /// Leaves out the next steps unless the widget is drawn.
    Unless(&'static str, usize),
    /// Give the widget keyboard focus (as if tabbed to); `probe_ui!` widgets only.
    Focus(&'static str),
    /// The widget has keyboard focus.
    ExpectFocused(&'static str),
    /// Drop the files of `VIDCOMP_SELFTEST_FILES` on the window (as from Explorer).
    DropFiles,
}

pub struct SelfTest {
    pub script: String,
    steps: Vec<Step>,
    next: usize,
    resume_at: Instant,
    until_deadline: Option<Instant>,
    /// Wheel ticks sent to bring the current step's widget into view.
    scrolls: u32,
    /// Where the current step's widget was last frame (it must stop moving first).
    last_aim: Option<Rect>,
}

const NONE: Modifiers = Modifiers::NONE;
// egui-winit sets both `ctrl` and `command` for Ctrl on Windows.
const CTRL: Modifiers = Modifiers {
    alt: false,
    ctrl: true,
    shift: false,
    mac_cmd: false,
    command: true,
};

fn click_with(name: &'static str, b: PointerButton, m: Modifiers) -> Vec<Step> {
    vec![
        Step::Move(name),
        Step::Wait(0.05),
        Step::Button(name, b, m, true),
        Step::Wait(0.05),
        Step::Button(name, b, m, false),
        // Modifiers are released a frame after the button: egui reads them when the click
        // completes.
        Step::Wait(0.05),
        Step::Mods(NONE),
        Step::Wait(0.2),
    ]
}

fn double_click(name: &'static str) -> Vec<Step> {
    let b = PointerButton::Primary;
    vec![
        Step::Move(name),
        Step::Wait(0.05),
        Step::Button(name, b, NONE, true),
        Step::Wait(0.03),
        Step::Button(name, b, NONE, false),
        Step::Wait(0.06),
        Step::Button(name, b, NONE, true),
        Step::Wait(0.03),
        Step::Button(name, b, NONE, false),
        Step::Wait(0.3),
    ]
}

fn click(name: &'static str) -> Vec<Step> {
    click_with(name, PointerButton::Primary, NONE)
}

fn right_click(name: &'static str) -> Vec<Step> {
    click_with(name, PointerButton::Secondary, NONE)
}

fn shot(name: &'static str) -> Vec<Step> {
    // The harness polls the log, then needs a moment for PrintWindow.
    vec![Step::Wait(0.3), Step::Do(Cmd::Shot(name)), Step::Wait(1.2)]
}

fn log(name: &'static str) -> Step {
    Step::Do(Cmd::Log(name))
}

fn close_menu() -> Vec<Step> {
    vec![Step::KeyTap(Key::Escape, NONE), Step::Wait(0.3)]
}

fn main_script() -> Vec<Step> {
    use Step::*;
    let mut s = vec![Wait(1.0)];
    s.extend(shot("empty"));
    s.extend([Do(Cmd::LoadFake(60)), Wait(1.5), log("loaded")]);
    s.extend(shot("queued"));
    // Plan tooltip (egui shows tooltips after a short delay).
    s.extend([Move("plan0"), Wait(1.2)]);
    s.extend(shot("tooltip_plan"));
    // click row 2, ctrl-click row 5, shift-click row 8 (range from the anchor 5)
    s.extend(click("row2"));
    s.extend(click_with("row5", PointerButton::Primary, CTRL));
    s.extend(click_with("row8", PointerButton::Primary, Modifiers::SHIFT));
    s.push(log("selection"));
    s.extend(shot("selection"));
    // Delete removes rows 5..=8
    s.extend([KeyTap(Key::Delete, NONE), Wait(0.4), log("after_delete")]);
    // context menu on row 6 (not selected: it becomes the selection)
    s.extend(right_click("row6"));
    s.push(Wait(0.4));
    s.extend(shot("context_menu"));
    s.extend(click("menu:Set trim..."));
    s.push(Wait(0.3));
    s.extend([
        Text("0:05"),
        Wait(0.1),
        KeyTap(Key::Tab, NONE),
        Text("abc"),
        KeyTap(Key::Enter, NONE),
    ]);
    s.push(Wait(0.4));
    s.extend(shot("trim_dialog_error"));
    s.extend(click("trim_end"));
    s.extend([
        KeyTap(Key::A, CTRL),
        KeyTap(Key::Backspace, NONE),
        Text("0:20"),
        Wait(0.2),
    ]);
    s.extend(shot("trim_dialog"));
    s.extend(click("trim_ok"));
    s.extend([Wait(0.4), log("after_trim")]);
    // The button in a row opens the editor; Esc closes it.
    s.extend(click("trim1"));
    s.push(Do(Cmd::Expect("view.editor", "true", true)));
    s.extend(shot("trim_double_click"));
    s.extend([
        KeyTap(Key::Escape, NONE),
        Wait(0.3),
        Do(Cmd::Expect("view.editor", "false", true)),
    ]);
    // a preset changes the target, replans (120 ms) and saves (800 ms)
    s.extend(click("preset25"));
    s.extend([Wait(1.3), log("after_preset")]);
    // keyboard: Ctrl+A selects everything, arrow keys move the selection
    s.extend([KeyTap(Key::A, CTRL), Wait(0.2), log("select_all")]);
    s.extend([
        KeyTap(Key::ArrowDown, NONE),
        KeyTap(Key::ArrowDown, NONE),
        Wait(0.2),
        log("arrows"),
    ]);
    // scroll the table
    s.push(Move("table"));
    for _ in 0..10 {
        s.extend([Wheel("table", -120.0), Wait(0.03)]);
    }
    s.extend([Wait(0.5), log("scrolled")]);
    // Back to the very top (more ticks than down: the arrow keys scrolled a little too).
    for _ in 0..16 {
        s.extend([Wheel("table", 120.0), Wait(0.03)]);
    }
    // a full run
    s.extend(click("btn:Compress"));
    s.extend([Until(Cond::AnyEncoding, 10.0), Wait(1.0), log("encoding")]);
    s.extend(shot("encoding"));
    s.extend([Until(Cond::NotRunning, 120.0), Wait(0.5), log("finished")]);
    s.extend(shot("finished"));
    s.extend(right_click("row0"));
    s.push(Wait(0.4));
    s.extend(shot("context_menu_done"));
    s.extend(close_menu());
    // reset everything, run again and stop it
    s.extend([KeyTap(Key::A, CTRL), Wait(0.2)]);
    s.extend(right_click("row0"));
    s.extend(click("menu:Reset to ready (compress again)"));
    s.extend([Wait(0.3), log("after_reset")]);
    s.extend(click("btn:Compress"));
    s.extend([Until(Cond::AnyEncoding, 10.0), Wait(1.2)]);
    s.extend(click("btn:Stop"));
    s.extend([Wait(0.15), log("stopping")]);
    s.extend([Until(Cond::NotRunning, 20.0), Wait(0.4), log("stopped")]);
    s.extend(shot("stopped"));
    // closing while compressing asks first; "No" keeps the window
    s.extend(click("btn:Compress"));
    s.extend([
        Until(Cond::Running, 5.0),
        Wait(0.5),
        Do(Cmd::RequestClose),
        Wait(0.6),
    ]);
    s.extend(shot("confirm_quit"));
    s.extend(click("dialog:No"));
    s.extend([Wait(0.4), log("quit_declined")]);
    s.extend([Do(Cmd::RequestClose), Wait(0.6)]);
    s.extend(click("dialog:Yes"));
    s.push(Wait(5.0));
    s.push(Do(Cmd::Fail("the window did not close after Yes".into())));
    s
}

fn real_script() -> Vec<Step> {
    use Step::*;
    let mut s = vec![Wait(0.8), Do(Cmd::AddFiles), Wait(0.2), log("real_added")];
    s.extend(shot("real_analysing"));
    s.extend([Until(Cond::AllReady, 60.0), Wait(0.5)]);
    s.push(log("real_ready"));
    s.extend(shot("real_ready"));
    s.extend(click("btn:Compress"));
    s.extend([
        Until(Cond::AnyEncoding, 30.0),
        Wait(0.6),
        log("real_encoding"),
    ]);
    s.extend(shot("real_encoding"));
    s.extend([Until(Cond::NotRunning, 300.0), Wait(0.5), log("real_done")]);
    s.extend(shot("real_done"));
    // again, and stop it midway
    s.extend([KeyTap(Key::A, CTRL), Wait(0.2)]);
    s.extend(right_click("row0"));
    s.extend(click("menu:Reset to ready (compress again)"));
    s.extend(click("btn:Compress"));
    s.extend([Until(Cond::AnyEncoding, 30.0), Wait(1.0)]);
    s.extend(click("btn:Stop"));
    s.extend([
        Until(Cond::NotRunning, 30.0),
        Wait(0.5),
        log("real_stopped"),
    ]);
    s.extend(shot("real_stopped"));
    s.extend([Do(Cmd::RequestClose), Wait(5.0)]);
    s.push(Do(Cmd::Fail("the window did not close".into())));
    s
}

fn restart_script() -> Vec<Step> {
    use Step::*;
    vec![
        Wait(1.5),
        log("restart"),
        Do(Cmd::Shot("startup")),
        Wait(1.2),
        Do(Cmd::RequestClose),
        Wait(5.0),
        Do(Cmd::Fail("the window did not close".into())),
    ]
}

/// A file "dropped" by the script (egui-winit's own type is private).
#[derive(Debug)]
struct TestFile(std::path::PathBuf);

impl egui::DroppedFile for TestFile {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn wheel(dy: f32) -> Event {
    Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, dy),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: NONE,
    }
}

fn push_button(
    raw: &mut egui::RawInput,
    pos: Pos2,
    button: PointerButton,
    m: Modifiers,
    pressed: bool,
) {
    raw.events.push(Event::ModifiersChanged(m));
    raw.events.push(Event::PointerMoved(pos));
    raw.events.push(Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: m,
    });
}

fn let_go(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: false,
        repeat: false,
        modifiers: CTRL,
    }
}

impl SelfTest {
    /// The script named by `VIDCOMP_SELFTEST`, if any.
    pub fn from_env() -> Option<Self> {
        let script = std::env::var("VIDCOMP_SELFTEST").ok()?;
        let steps = match script.as_str() {
            "main" => main_script(),
            "real" => real_script(),
            "restart" => restart_script(),
            "settings" => settings::settings_script(),
            "sendto" => settings::sendto_script(),
            "tabs" => settings::tabs_script(),
            "probe" => settings::probe_script(),
            "fallback" => settings::fallback_script(),
            "update" => updates::update_script(),
            "update_portable" => updates::portable_script(),
            "keys" => fullpass::keys_script(),
            "fullpass" => fullpass::fullpass_script(),
            "idle_output" => settings::idle_output_script(),
            "fixes" => fixes::fixes_script(),
            "editor" => editor::editor_script(false),
            "editor_real" => editor::editor_script(true),
            "editor_bars" => editor::bars_script(false),
            "editor_bars_real" => editor::bars_script(true),
            "editor_drags_real" => editor::drags_script(),
            "editor_times_real" => editor::times_script(),
            "editor_compare_real" => editor::compare_script(),
            "gpulost" => fixes::gpu_lost_script(),
            "panic" => fixes::panic_script(),
            "update_close" => fixes::update_close_script(),
            "idle" => vec![Step::Wait(0.5), Step::Do(Cmd::LoadFake(300)), log("loaded")],
            "hover" => {
                // Pointer moves with short pauses only: every step waits on a repaint timer
                // while hover animations run (catches lost delayed repaints).
                let mut s = vec![
                    Step::Wait(0.5),
                    Step::Do(Cmd::LoadFake(60)),
                    Step::Wait(0.5),
                ];
                for i in 0..150 {
                    let w = ["btn:Compress", "preset8", "row2", "btn:Turbo", "tab1"][i % 5];
                    s.extend([Step::Move(w), Step::Wait(0.03 + (i % 4) as f32 * 0.01)]);
                }
                s.extend([
                    log("hover_done"),
                    Step::Do(Cmd::RequestClose),
                    Step::Wait(5.0),
                ]);
                s
            }
            "scroll" => {
                // 5000 rows, then a wheel tick every 50 ms for 20 s (virtualisation check).
                let mut s = vec![
                    Step::Wait(0.5),
                    Step::Do(Cmd::LoadFake(5000)),
                    Step::Wait(1.0),
                ];
                s.push(log("loaded"));
                for i in 0..400 {
                    let dy = if (i / 100) % 2 == 0 { -120.0 } else { 120.0 };
                    s.extend([Step::Wheel("table", dy), Step::Wait(0.05)]);
                }
                s.push(log("scrolled"));
                s
            }
            "progress" => {
                let mut s = vec![
                    Step::Wait(0.5),
                    Step::Do(Cmd::LoadFake(300)),
                    Step::Wait(0.5),
                ];
                s.extend(click("btn:Compress"));
                s.push(log("started"));
                s
            }
            other => {
                log::error!("SELFTEST FAIL unknown script {other:?}");
                return None;
            }
        };
        log::info!("selftest: script {script}, {} steps", steps.len());
        Some(Self {
            script,
            steps,
            next: 0,
            resume_at: Instant::now(),
            until_deadline: None,
            scrolls: 0,
            last_aim: None,
        })
    }

    /// Scripts that run on fake rows instead of the real queue.
    pub fn uses_fake_queue(&self) -> bool {
        matches!(
            self.script.as_str(),
            "main"
                | "idle"
                | "progress"
                | "scroll"
                | "settings"
                | "sendto"
                | "tabs"
                | "fallback"
                | "update"
                | "update_portable"
                | "keys"
                | "fullpass"
                | "fixes"
                | "editor"
                | "editor_bars"
                | "gpulost"
                | "panic"
                | "update_close"
        )
    }

    /// When the next step is due (the app asks for a repaint then).
    pub fn next_due(&self) -> Option<Duration> {
        if self.next >= self.steps.len() {
            return None;
        }
        if self.until_deadline.is_some() {
            // Conditions are re-checked when the app repaints anyway; poll slowly as a backstop.
            return Some(Duration::from_millis(250));
        }
        Some(self.resume_at.saturating_duration_since(Instant::now()))
    }

    /// Runs the steps that are due; returns what the app must do.
    pub fn inject(
        &mut self,
        ctx: &egui::Context,
        raw: &mut egui::RawInput,
        cond: &dyn Fn(Cond) -> bool,
    ) -> Vec<Cmd> {
        let mut cmds = Vec::new();
        // Keyboard input only reaches widgets of a focused window; the test window must not
        // take the real focus, so it pretends to have it.
        raw.focused = true;
        while let Some(step) = self.steps.get(self.next).cloned() {
            let now = Instant::now();
            if now < self.resume_at {
                break;
            }
            // Bring the widget a pointer step aims at into view first (the settings panel
            // scrolls): wheel over its scroll area until its centre is visible.
            let aimed = match &step {
                Step::Move(w)
                | Step::Button(w, ..)
                | Step::ButtonAt(w, ..)
                | Step::ButtonAtWith(w, ..)
                | Step::MoveAt(w, ..) => probed(ctx, w),
                _ => None,
            };
            if let Some(p) = aimed
                && self.scrolls < 80
            {
                let visible = p.clip.shrink2(Vec2::new(0.0, 12.0));
                if !visible.contains(p.rect.center()) {
                    self.scrolls += 1;
                    log::debug!("selftest: scrolling {:?} into view of {:?}", p.rect, p.clip);
                    let dy = if p.rect.center().y > visible.bottom() {
                        -60.0
                    } else {
                        60.0
                    };
                    // Scroll areas often clip only vertically: stay in the widget's column.
                    let x = p.rect.center().x.clamp(p.clip.left(), p.clip.right());
                    raw.events
                        .push(Event::PointerMoved(Pos2::new(x, p.clip.center().y)));
                    raw.events.push(wheel(dy));
                    self.last_aim = None;
                    self.resume_at = now + Duration::from_millis(60);
                    break;
                }
                // Scrolling animates: only aim once the widget stopped moving.
                if self.last_aim != Some(p.rect) {
                    self.scrolls += 1;
                    self.last_aim = Some(p.rect);
                    self.resume_at = now + Duration::from_millis(40);
                    break;
                }
            }
            self.last_aim = None;
            self.scrolls = 0;
            let at = |name: &str| probed(ctx, name).map(|r| r.rect.center());
            let within = |name: &str, [fx, fy]: [f32; 2]| {
                probed(ctx, name).map(|p| p.rect.min + p.rect.size() * Vec2::new(fx, fy))
            };
            let mut missing = |name: &str| {
                cmds.push(Cmd::Fail(format!("no widget '{name}' on screen")));
                Pos2::new(1.0, 1.0)
            };
            match step {
                Step::Wait(s) => self.resume_at = now + Duration::from_secs_f32(s),
                Step::Until(c, timeout) => {
                    let deadline = *self
                        .until_deadline
                        .get_or_insert(now + Duration::from_secs_f32(timeout));
                    if !cond(c) {
                        if now < deadline {
                            break;
                        }
                        cmds.push(Cmd::Fail(format!("timed out waiting for {c:?}")));
                    }
                    self.until_deadline = None;
                }
                Step::Move(w) => {
                    let p = at(w).unwrap_or_else(|| missing(w));
                    raw.events.push(Event::PointerMoved(p));
                }
                Step::Button(w, button, m, pressed) => {
                    let pos = at(w).unwrap_or_else(|| missing(w));
                    log::debug!("selftest: {button:?} {pressed} on '{w}' at {pos:?}");
                    push_button(raw, pos, button, m, pressed);
                }
                Step::ButtonAt(w, fx, pressed) => {
                    let pos = probed(ctx, w).map_or_else(
                        || missing(w),
                        |p| Pos2::new(p.rect.left() + fx * p.rect.width(), p.rect.center().y),
                    );
                    push_button(raw, pos, PointerButton::Primary, NONE, pressed);
                }
                Step::ButtonAtWith(w, f, m, pressed) => {
                    let pos = within(w, f).unwrap_or_else(|| missing(w));
                    push_button(raw, pos, PointerButton::Primary, m, pressed);
                }
                Step::MoveAt(w, f) => {
                    let pos = within(w, f).unwrap_or_else(|| missing(w));
                    raw.events.push(Event::PointerMoved(pos));
                }
                Step::ExpectShown(w, want) => {
                    if probed(ctx, w).is_some() == want {
                        log::info!("CHECK ok: '{w}' shown={want}");
                    } else {
                        cmds.push(Cmd::Fail(format!("'{w}' shown should be {want}")));
                    }
                }
                Step::Unless(w, steps) => {
                    if probed(ctx, w).is_none() {
                        self.next += steps;
                    }
                }
                Step::Focus(w) => match probed(ctx, w).and_then(|p| p.id) {
                    Some(id) => ctx.memory_mut(|m| m.request_focus(id)),
                    None => cmds.push(Cmd::Fail(format!("can't focus '{w}'"))),
                },
                Step::ExpectFocused(w) => match probed(ctx, w) {
                    Some(p) if p.focused => log::info!("CHECK ok: '{w}' has the focus"),
                    Some(_) => cmds.push(Cmd::Fail(format!("'{w}' should have the focus"))),
                    None => cmds.push(Cmd::Fail(format!("no widget '{w}' on screen"))),
                },
                Step::ExpectEnabled(w, want) => match probed(ctx, w) {
                    Some(p) if p.enabled == want => {
                        log::info!("CHECK ok: '{w}' enabled={want}");
                    }
                    Some(_) => cmds.push(Cmd::Fail(format!("'{w}' enabled should be {want}"))),
                    None => cmds.push(Cmd::Fail(format!("no widget '{w}' on screen"))),
                },
                Step::KeyTap(key, m) => {
                    raw.events.push(Event::ModifiersChanged(m));
                    for pressed in [true, false] {
                        raw.events.push(Event::Key {
                            key,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers: m,
                        });
                    }
                    raw.events.push(Event::ModifiersChanged(NONE));
                    // One key per frame, so each one is seen by the widget in focus.
                    self.next += 1;
                    break;
                }
                Step::Mods(m) => raw.events.push(Event::ModifiersChanged(m)),
                Step::Text(t) => raw.events.push(Event::Text(t.to_owned())),
                Step::Copy => raw.events.push(Event::Copy),
                Step::Paste => {
                    raw.events.push(Event::Paste("x".into()));
                    raw.events.push(let_go(Key::V));
                }
                Step::PasteNothing => raw.events.push(let_go(Key::V)),
                Step::DropFiles => {
                    let files = std::env::var("VIDCOMP_SELFTEST_FILES").unwrap_or_default();
                    for f in files.split(';').filter(|f| !f.is_empty()) {
                        raw.dropped_files
                            .push(std::sync::Arc::new(TestFile(f.into())));
                    }
                }
                Step::Wheel(w, dy) => {
                    if let Some(p) = at(w) {
                        raw.events.push(Event::PointerMoved(p));
                    }
                    raw.events.push(wheel(dy));
                }
                Step::Do(c) => cmds.push(c),
            }
            self.next += 1;
            if self.next == self.steps.len() {
                cmds.push(Cmd::Log("selftest_done"));
            }
        }
        cmds
    }
}
