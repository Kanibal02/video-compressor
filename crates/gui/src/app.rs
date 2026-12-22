//! App state, the top-level layout and the run flow. Everything slow (queue work, folder
//! walks, file dialogs, saving, shell calls) happens elsewhere; this thread only draws and
//! reacts. Repaints are reactive: the queue's wake-up callback, input, and the debounce
//! timers are the only reasons a frame is drawn.

use crate::backend::{self, Backend, Started, Worker};
use crate::bottom_bar::{self, BottomAction, BottomBar};
use crate::editor::{Editor, Outcome};
use crate::host::{self, HostFrame, Renderer, UiApp};
use crate::persist::{Saver, UiState, WindowState, keys};
use crate::platform;
use crate::queue_view::{QueueAction, QueueView};
use crate::settings_view::{OutputBrowse, SettingsView};
use crate::theme;
use crate::updates::{self, Updates};
use crate::widgets::{DialogButton, MessageDialog, message_dialog};
use egui::{Id, Key, Margin, Modifiers, ViewportCommand};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::task::{Context as TaskContext, Poll, Wake, Waker};
use std::time::{Duration, Instant};
use vidcomp_core::{Calibration, Config, EncoderSpec, Settings, VIDEO_EXTS};
use vidcomp_queue::{
    JobStatus, JobView, RunSummary, StartError, fallback_encoder, preferred_encoder,
};

pub const APP_NAME: &str = "Video Compressor";
/// Replanning waits for this pause in settings edits (1.x: 120 ms).
const REPLAN_DELAY: Duration = Duration::from_millis(120);
/// Saving waits for this pause in edits (1.x: 800 ms).
const SAVE_DELAY: Duration = Duration::from_millis(800);
const DEFAULT_SETTINGS_WIDTH: f32 = 440.0;
/// The settings panel never squeezes the queue below this (a narrow window, a wide saved
/// panel): at the minimum window size the panel is at its own minimum of 400.
const MIN_QUEUE_WIDTH: f32 = 560.0;
/// The bottom bar's height before it was first measured.
const BOTTOM_BAR_HEIGHT: f32 = 64.0;

/// What `main` hands the app.
pub struct AppInit {
    pub config: Config,
    /// Files from the command line ("Send to", drag onto the exe).
    pub files: Vec<PathBuf>,
    pub instance: Option<vidcomp_shell::Instance>,
}

enum Dialog {
    Message(MessageDialog),
    ConfirmQuit(MessageDialog),
    /// The update is downloaded: "Install now?".
    InstallNow(MessageDialog),
    /// "Update now" while compressing: install after the run?
    InstallAfterRun(MessageDialog),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickKind {
    Files,
    Folder,
    OutputDir(OutputBrowse),
}

/// A native file dialog running on rfd's own thread; polled when its waker repaints us.
struct Pick {
    kind: PickKind,
    /// The chosen paths; empty when cancelled.
    future: Pin<Box<dyn Future<Output = Vec<PathBuf>>>>,
}

struct RepaintWaker(egui::Context);

impl Wake for RepaintWaker {
    fn wake(self: Arc<Self>) {
        self.0.request_repaint();
    }
}

pub struct App {
    ctx: egui::Context,
    backend: Backend,
    /// Re-planning and starting runs, off the UI thread and in order.
    worker: Worker,
    rows: Vec<JobView>,
    rev: Option<u64>,
    running: bool,
    /// Stop was pressed; the status keeps saying so until the run has ended.
    stopping: bool,
    /// Compress was pressed and the worker is starting the run.
    starting: bool,
    overall: f32,
    status: String,
    settings: Settings,
    ui_state: UiState,
    encoders: Option<Vec<&'static EncoderSpec>>,
    queue_view: QueueView,
    settings_view: SettingsView,
    /// The cut editor, over everything else while open.
    editor: Option<Editor>,
    updates: Updates,
    replan_at: Option<Instant>,
    save_at: Option<Instant>,
    saver: Saver,
    dialogs: Vec<Dialog>,
    pick: Option<Pick>,
    added_tx: Sender<usize>,
    added_rx: Receiver<usize>,
    ffmpeg_rx: Option<Receiver<bool>>,
    instance: Option<vidcomp_shell::Instance>,
    /// Which host draws the window (logged; shown by the self-test).
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    renderer: Renderer,
    window: Option<WindowState>,
    settings_width: f32,
    quit_confirmed: bool,
    close_requested: bool,
    /// The GPU stopped working (driver update, reset): the window closes and the app starts
    /// again on the CPU renderer with these files.
    relaunch: Option<Vec<PathBuf>>,
    /// `on_exit` ran (the config is saved); otherwise dropping the app saves it.
    exited: bool,
    /// Test placement: keep the window from ever being activated. Checked every frame:
    /// winit rewrites the extended style whenever its own window flags change (eframe
    /// showing the window after the first frame, maximizing, ...), dropping ours.
    keep_no_activate: bool,
    #[cfg(feature = "selftest")]
    selftest: Option<crate::selftest::SelfTest>,
    /// The answer the next (simulated) file/folder dialog gives; `None` = cancelled.
    #[cfg(feature = "selftest")]
    selftest_pick: Option<PathBuf>,
    /// Plan texts remembered by the self-test, to check that a settings change re-planned.
    #[cfg(feature = "selftest")]
    selftest_plans: Vec<String>,
    /// File/folder dialogs the self-test answered.
    #[cfg(feature = "selftest")]
    selftest_picks: usize,
    /// The fake GitHub the update self-test talks to (`VIDCOMP_UPDATE_TEST`).
    #[cfg(feature = "selftest")]
    selftest_github: Option<crate::selftest::fake_github::FakeGitHub>,
}

impl App {
    pub fn new(ctx: &egui::Context, renderer: Renderer, init: AppInit) -> Self {
        log::info!("renderer in use: {}", renderer.label());
        if !theme::install_fonts(ctx) {
            log::error!("no system font found; text will be missing");
        }
        theme::apply(ctx);
        // No Ctrl+Plus/Minus zoom (1.x had none): it wouldn't be kept across restarts.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        // Self-test: render at another scale than the monitor's (0.8 on a 125% monitor
        // draws exactly what a 100% monitor shows).
        #[cfg(feature = "selftest")]
        if let Some(z) = std::env::var("VIDCOMP_SELFTEST_ZOOM")
            .ok()
            .and_then(|z| z.parse::<f32>().ok())
            .filter(|z| (0.25..=4.0).contains(z))
        {
            ctx.set_zoom_factor(z);
        }

        let AppInit {
            config,
            files,
            instance,
        } = init;
        let settings = config.settings;
        let ui_state = UiState { map: config.ui };
        let calibration = Calibration::with_saved(&config.calibration);

        #[cfg(feature = "selftest")]
        let selftest = crate::selftest::SelfTest::from_env();
        #[cfg(feature = "selftest")]
        if selftest.is_some() {
            platform::set_dry_run(true);
        }
        #[cfg(feature = "selftest")]
        let backend = match &selftest {
            Some(st) if st.uses_fake_queue() => {
                let c = ctx.clone();
                Backend::Fake(crate::selftest::fake::FakeQueue::new(
                    settings.clone(),
                    Box::new(move || c.request_repaint()),
                ))
            }
            _ => backend::real(settings.clone(), calibration, ctx),
        };
        #[cfg(not(feature = "selftest"))]
        let backend = backend::real(settings.clone(), calibration, ctx);

        #[cfg(feature = "selftest")]
        let selftest_github = selftest
            .as_ref()
            .and_then(|_| crate::selftest::fake_github::from_env());
        let updates = Updates::new(ctx);
        let worker = Worker::new(backend.clone(), ctx);

        if let Some(i) = &instance {
            let c = ctx.clone();
            i.set_notify(move || c.request_repaint());
        }

        let (ffmpeg_tx, ffmpeg_rx) = mpsc::channel();
        let c = ctx.clone();
        // PATH can contain slow (network) folders.
        let spawned = std::thread::Builder::new()
            .name("ffmpeg-check".into())
            .spawn(move || {
                let _ = ffmpeg_tx.send(vidcomp_core::ffmpeg_available());
                c.request_repaint();
            });
        if let Err(e) = spawned {
            log::warn!("ffmpeg check thread: {e}");
        }

        let (added_tx, added_rx) = mpsc::channel();
        let settings_width = ui_state
            .settings_width()
            .unwrap_or(DEFAULT_SETTINGS_WIDTH)
            .clamp(400.0, 900.0);
        let settings_view = SettingsView::new(&settings);
        let mut app = Self {
            ctx: ctx.clone(),
            backend,
            worker,
            rows: Vec::new(),
            rev: None,
            running: false,
            stopping: false,
            starting: false,
            overall: 0.0,
            status: "Add some videos to get started.".into(),
            settings,
            ui_state,
            encoders: None,
            queue_view: QueueView::default(),
            settings_view,
            editor: None,
            updates,
            replan_at: None,
            save_at: None,
            saver: Saver::new(),
            dialogs: Vec::new(),
            pick: None,
            added_tx,
            added_rx,
            ffmpeg_rx: Some(ffmpeg_rx),
            instance,
            renderer,
            window: None,
            settings_width,
            quit_confirmed: false,
            close_requested: false,
            relaunch: None,
            exited: false,
            keep_no_activate: std::env::var_os("VIDCOMP_GUI_POS").is_some(),
            #[cfg(feature = "selftest")]
            selftest,
            #[cfg(feature = "selftest")]
            selftest_pick: None,
            #[cfg(feature = "selftest")]
            selftest_plans: Vec::new(),
            #[cfg(feature = "selftest")]
            selftest_picks: 0,
            #[cfg(feature = "selftest")]
            selftest_github,
        };
        app.updates.startup(&app.ui_state);
        if !files.is_empty() {
            app.add_paths(files);
        }
        app
    }

    // ------------------------------------------------------------------ state from outside

    /// Picks up everything that changed outside the UI thread since the last frame.
    fn poll(&mut self, frame: &HostFrame<'_>) {
        if self.keep_no_activate
            && let Some(hwnd) = frame.hwnd()
        {
            platform::never_activate(hwnd);
        }
        let rev = self.backend.revision();
        if self.rev != Some(rev) {
            self.rev = Some(rev);
            self.refresh();
        }
        while let Ok(n) = self.added_rx.try_recv() {
            // The worker passed the settings of when it started; make sure the queue has
            // the current ones.
            self.worker.set_settings(&self.settings);
            if n > 0 {
                let s = if n == 1 { "" } else { "s" };
                self.status = format!("Added {n} file{s}. Analysing...");
            }
        }
        if let Some(rx) = &self.ffmpeg_rx
            && let Ok(found) = rx.try_recv()
        {
            self.ffmpeg_rx = None;
            if !found {
                self.dialogs.push(Dialog::Message(MessageDialog::warning(
                    APP_NAME,
                    "ffmpeg / ffprobe were not found on PATH.\n\n\
                     Install ffmpeg (e.g. `winget install Gyan.FFmpeg`) and restart.",
                )));
            }
        }
        if let Some(instance) = &self.instance {
            let launches: Vec<Vec<PathBuf>> = instance.drain().collect();
            for paths in launches {
                log::info!("another launch handed over {} path(s)", paths.len());
                if !paths.is_empty() {
                    self.add_paths(paths);
                }
                self.show_window(frame, true);
            }
        }
        if let Some(started) = self.worker.start_result() {
            self.started(started);
        }
        self.poll_pick();
        let busy = self.busy();
        self.updates.poll(&mut self.ui_state, busy);
        if self.renderer == Renderer::Gpu && self.relaunch.is_none() && host::gpu_lost() {
            self.gpu_lost();
        }
    }

    fn minimized(&self) -> bool {
        self.ctx.input(|i| i.viewport().minimized == Some(true))
    }

    /// Shows the window again: another launch handed over files (`to_front`: also raise it,
    /// as 1.x did), or a close question must be seen.
    fn show_window(&self, frame: &HostFrame<'_>, to_front: bool) {
        let minimized = self.minimized();
        let Some(hwnd) = frame.hwnd() else {
            if minimized {
                self.ctx
                    .send_viewport_cmd(ViewportCommand::Minimized(false));
            }
            return;
        };
        if self.keep_no_activate {
            // Test placement: never take the foreground from whoever uses the PC; only
            // un-minimise, without activating.
            log::info!("test placement: showing the window without activating it");
            if minimized {
                platform::show_no_activate(hwnd);
            }
        } else if to_front || minimized {
            platform::bring_to_front(hwnd);
        }
    }

    /// The GPU device was lost or reported an error (a driver update or reset): nothing can
    /// be drawn any more, and the GPU encoders were reset with it. Close and start again on
    /// the CPU renderer with the files that are not done.
    fn unfinished(&self) -> Vec<PathBuf> {
        self.rows
            .iter()
            .filter(|j| j.status != JobStatus::Done)
            .map(|j| j.path.to_path_buf())
            .collect()
    }

    fn gpu_lost(&mut self) {
        let files = self.unfinished();
        log::error!(
            "the GPU stopped working; restarting on the CPU renderer with {} file(s)",
            files.len()
        );
        self.relaunch = Some(files);
        self.quit_confirmed = true;
        self.ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    /// The queue changed: new rows, totals, maybe the end of a run or encoder detection.
    fn refresh(&mut self) {
        self.rows = self.backend.snapshot();
        self.queue_view.rows_changed(&self.rows);
        self.running = self.backend.is_running();
        if self.running
            && let Some(o) = self.backend.overall()
        {
            self.overall = o.fraction as f32;
            if !self.stopping {
                self.status = o.message();
            }
        }
        if let Some(summary) = self.backend.take_run_summary() {
            self.run_finished(&summary);
        }
        if self.encoders.is_none()
            && let Some(list) = self.backend.encoders()
        {
            log::info!(
                "encoders available: {}",
                list.iter().map(|e| e.name).collect::<Vec<_>>().join(", ")
            );
            if let Some(e) = fallback_encoder(&self.settings.encoder, &list) {
                log::info!(
                    "{} is not available here, using {}",
                    self.settings.encoder,
                    e.name
                );
                self.settings.encoder = e.name.into();
                self.settings_changed();
            }
            self.encoders = Some(list);
        }
    }

    fn run_finished(&mut self, s: &RunSummary) {
        log::info!("run finished: {}", s.message());
        self.stopping = false;
        self.status = s.message();
        if s.all_succeeded() {
            self.overall = 1.0;
        }
        // Persists the rate-control calibration learned during the run.
        self.save_now();
        if s.should_announce() {
            if self.ui_state.play_sound() {
                platform::beep();
            }
            if self.ui_state.open_folder_when_done()
                && let Some(out) = s.first_output.as_deref().filter(|o| !o.is_empty())
            {
                platform::reveal(Path::new(out));
            }
        }
    }

    // ------------------------------------------------------------------ actions

    /// Adds files/folders on a worker thread (folders can be huge or on slow drives).
    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let backend = self.backend.clone();
        let settings = self.settings.clone();
        let tx = self.added_tx.clone();
        let ctx = self.ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("add-files".into())
            .spawn(move || {
                let n = backend.add_paths(&paths, &settings);
                let _ = tx.send(n);
                ctx.request_repaint();
            });
        if let Err(e) = spawned {
            log::error!("could not start adding files: {e}");
        }
    }

    fn open_pick(&mut self, kind: PickKind, frame: &HostFrame<'_>) {
        if self.pick.is_some() {
            return;
        }
        let start = match kind {
            // 1.x: the current folder, else the home folder.
            PickKind::OutputDir(_) => Some(self.settings.output_dir.clone())
                .filter(|d| !d.is_empty())
                .or_else(|| std::env::var("USERPROFILE").ok())
                .unwrap_or_default(),
            PickKind::Files | PickKind::Folder => self.ui_state.str(keys::LAST_DIR).to_owned(),
        };
        #[cfg(feature = "selftest")]
        if self.selftest.is_some() {
            // Never a real dialog under test: answer with what the script queued.
            let answer = self.selftest_pick.take();
            self.selftest_picks += 1;
            log::info!("dry run: {kind:?} dialog at {start:?} answered {answer:?}");
            let paths: Vec<PathBuf> = answer.into_iter().collect();
            self.pick = Some(Pick {
                kind,
                future: Box::pin(std::future::ready(paths)),
            });
            self.poll_pick();
            return;
        }
        let mut d = rfd::AsyncFileDialog::new().set_parent(frame.parent);
        if !start.is_empty() {
            // Not checked here (an offline network folder takes seconds to answer): the
            // dialog runs on its own thread and ignores a folder that doesn't exist.
            d = d.set_directory(&start);
        }
        let one = |h: Option<rfd::FileHandle>| {
            h.map(|h| vec![h.path().to_path_buf()]).unwrap_or_default()
        };
        let future: Pin<Box<dyn Future<Output = Vec<PathBuf>>>> = match kind {
            PickKind::Folder => {
                let f = d.set_title("Add folder").pick_folder();
                Box::pin(async move { one(f.await) })
            }
            PickKind::OutputDir(_) => {
                let f = d.set_title("Output folder").pick_folder();
                Box::pin(async move { one(f.await) })
            }
            PickKind::Files => {
                let exts: Vec<&str> = VIDEO_EXTS
                    .iter()
                    .map(|e| e.trim_start_matches('.'))
                    .collect();
                let f = d
                    .set_title("Add videos")
                    .add_filter("Videos", &exts)
                    .add_filter("All files", &["*"])
                    .pick_files();
                Box::pin(async move {
                    f.await
                        .map(|v| v.iter().map(|h| h.path().to_path_buf()).collect())
                        .unwrap_or_default()
                })
            }
        };
        self.pick = Some(Pick { kind, future });
        self.poll_pick();
    }

    fn poll_pick(&mut self) {
        let Some(pick) = &mut self.pick else { return };
        let waker = Waker::from(Arc::new(RepaintWaker(self.ctx.clone())));
        let mut cx = TaskContext::from_waker(&waker);
        let paths = match pick.future.as_mut().poll(&mut cx) {
            Poll::Pending => return,
            Poll::Ready(p) => p,
        };
        let kind = pick.kind;
        self.pick = None;
        if let PickKind::OutputDir(why) = kind {
            let chosen = paths.into_iter().next();
            if self
                .settings_view
                .output_dir_picked(&mut self.settings, why, chosen)
            {
                self.settings_changed();
            }
            return;
        }
        if paths.is_empty() {
            return; // cancelled
        }
        let last_dir = if kind == PickKind::Folder {
            paths.first().cloned()
        } else {
            paths
                .first()
                .and_then(|p| p.parent().map(Path::to_path_buf))
        };
        if let Some(dir) = last_dir {
            self.ui_state
                .set_str(keys::LAST_DIR, &dir.to_string_lossy());
            self.ui_changed();
        }
        self.add_paths(paths);
    }

    fn compress(&mut self) {
        if self.starting || self.running {
            return;
        }
        // Checking and creating the output folder can take seconds (a network share).
        if self.worker.start(&self.settings) {
            self.starting = true;
            self.replan_at = None;
        } else {
            self.status = "Couldn't start: the queue stopped working. Restart the app.".into();
        }
    }

    fn started(&mut self, started: Started) {
        self.starting = false;
        match started {
            Started::Ok(n) => {
                log::info!("run started with {n} file(s)");
                self.replan_at = None;
                self.stopping = false;
                self.overall = 0.0;
                self.running = true;
                self.save_now();
            }
            Started::Refused(e @ StartError::OutputDir { .. }) => {
                self.dialogs.push(Dialog::Message(MessageDialog::warning(
                    APP_NAME,
                    e.to_string(),
                )));
            }
            Started::Refused(e) => self.status = e.to_string(),
            Started::WorkerGone => {
                log::error!("the queue worker stopped");
                self.status = "Couldn't start: the queue stopped working. Restart the app.".into();
            }
        }
    }

    fn stop(&mut self) {
        self.backend.stop();
        self.stopping = true;
        self.status = "Stopping...".into();
    }

    fn apply_queue_action(&mut self, a: QueueAction, frame: &HostFrame<'_>) {
        match a {
            QueueAction::AddFiles => self.open_pick(PickKind::Files, frame),
            QueueAction::AddFolder => self.open_pick(PickKind::Folder, frame),
            QueueAction::ClearFinished => {
                self.backend.clear_finished();
            }
            QueueAction::ClearAll => {
                // While running only the finished rows go, and the status keeps the totals.
                let running = self.backend.is_running();
                self.backend.clear_all();
                if !running {
                    self.status = "Queue cleared.".into();
                }
            }
            QueueAction::Remove(ids) => {
                self.backend.remove(&ids);
            }
            QueueAction::Reset(ids) => {
                self.backend.reset(&ids);
            }
            QueueAction::SetTrim(id, trim) => {
                self.backend.set_trim(id, trim);
            }
            QueueAction::CopyOutputs(paths) => {
                let n = paths.len();
                platform::copy_files(paths);
                let s = if n > 1 { "s" } else { "" };
                self.status =
                    format!("Copied {n} file{s} to the clipboard - paste with Ctrl+V in Discord.");
            }
            QueueAction::Reveal(p) => platform::reveal(&p),
            QueueAction::Open(p) => platform::open(&p),
            QueueAction::Edit(id) => {
                let (volume, muted) = (
                    self.ui_state.preview_volume(),
                    self.ui_state.preview_muted(),
                );
                self.editor = self
                    .rows
                    .iter()
                    .find(|j| j.id == id)
                    .and_then(|j| Editor::open(&self.ctx, j, volume, muted));
            }
        }
    }

    fn apply_bottom_action(&mut self, a: BottomAction) {
        match a {
            BottomAction::Compress => self.compress(),
            BottomAction::Stop => self.stop(),
            BottomAction::ToggleTurbo => {
                self.settings.turbo = !self.settings.turbo;
                self.settings_changed();
            }
            BottomAction::PickCodec(codec) => {
                if let Some(e) =
                    preferred_encoder(codec, &self.settings.encoder, self.encoders.as_deref())
                    && e.name != self.settings.encoder
                {
                    self.settings.encoder = e.name.into();
                    self.settings_changed();
                }
            }
        }
    }

    // ------------------------------------------------------------------ settings & saving

    /// A setting changed: replan after a short pause, save after a longer one.
    fn settings_changed(&mut self) {
        let now = Instant::now();
        self.replan_at = Some(now + REPLAN_DELAY);
        self.save_at = Some(now + SAVE_DELAY);
        // The timers run in `logic`, at the start of a frame.
        self.ctx.request_repaint_after(REPLAN_DELAY);
    }

    /// A GUI preference changed: save after a pause.
    fn ui_changed(&mut self) {
        self.save_at = Some(Instant::now() + SAVE_DELAY);
        self.ctx.request_repaint_after(SAVE_DELAY);
    }

    fn config(&mut self) -> Config {
        if let Some(w) = &self.window {
            self.ui_state.set_window(w);
        }
        Config {
            settings: self.settings.clone(),
            ui: self.ui_state.map.clone(),
            calibration: self.backend.calibration(),
        }
    }

    fn save_now(&mut self) {
        self.save_at = None;
        let c = self.config();
        self.saver.save(c);
    }

    fn run_timers(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if self.replan_at.is_some_and(|t| t <= now) {
            self.replan_at = None;
            self.worker.set_settings(&self.settings);
        }
        if self.save_at.is_some_and(|t| t <= now) {
            self.save_now();
        }
        for t in [self.replan_at, self.save_at].into_iter().flatten() {
            ctx.request_repaint_after(t.saturating_duration_since(now));
        }
    }

    /// Remembers where the window is, for the next start.
    fn track_window(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        // Points shrink with the zoom factor; the window is restored in unzoomed (winit
        // logical) units.
        let zoom = ctx.zoom_factor();
        let (outer, inner, maximized, minimized) = ctx.input(|i| {
            let v = i.viewport();
            (v.outer_rect, v.inner_rect, v.maximized, v.minimized)
        });
        if minimized == Some(true) {
            return;
        }
        let mut w = self.window.unwrap_or(WindowState {
            position: None,
            width: 0.0,
            height: 0.0,
            maximized: false,
        });
        if maximized == Some(true) {
            w.maximized = true;
        } else if let (Some(o), Some(i)) = (outer, inner) {
            w = WindowState {
                position: Some((
                    (o.min.x * ppp).round() as i32,
                    (o.min.y * ppp).round() as i32,
                )),
                width: i.width() * zoom,
                height: i.height() * zoom,
                maximized: false,
            };
        }
        if w.width > 0.0 && self.window != Some(w) {
            self.window = Some(w);
        }
    }

    // ------------------------------------------------------------------ layout

    fn modal_open(&self) -> bool {
        !self.dialogs.is_empty()
            || self.queue_view.dialog_open()
            || self.pick.is_some()
            || self.updates.modal_open()
    }

    fn shortcuts(&mut self, ctx: &egui::Context, frame: &HostFrame<'_>) {
        // The editor has its own keys.
        if self.modal_open() || self.editor.is_some() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
            self.open_pick(PickKind::Files, frame);
        }
        let popup_open = egui::Popup::is_any_open(ctx);
        if !ctx.egui_wants_keyboard_input() && !popup_open {
            for a in self.queue_view.handle_keys(ctx, &self.rows) {
                self.apply_queue_action(a, frame);
            }
        }
    }

    fn drops(&mut self, ctx: &egui::Context) {
        let (dropped, hovering) = ctx.input(|i| {
            let d: Vec<PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect();
            (d, !i.raw.hovered_files.is_empty())
        });
        // Added even while a dialog is open (as files handed over by "Send to" are): the
        // overlay invited the drop, and adding doesn't touch what any dialog shows.
        if !dropped.is_empty() {
            self.add_paths(dropped);
        }
        if hovering {
            let rect = ctx.content_rect().shrink(6.0);
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                Id::unique("drop"),
            ));
            painter.rect(
                rect,
                10.0,
                theme::ACCENT.gamma_multiply(0.12),
                egui::Stroke::new(2.0, theme::ACCENT),
                egui::StrokeKind::Inside,
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to add to the queue",
                egui::FontId::proportional(20.0),
                theme::TEXT_BRIGHT,
            );
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(d) = self.dialogs.first() else {
            return;
        };
        let msg = match d {
            Dialog::Message(m)
            | Dialog::ConfirmQuit(m)
            | Dialog::InstallNow(m)
            | Dialog::InstallAfterRun(m) => m,
        };
        let Some(answer) = message_dialog(ctx, Id::unique("message dialog"), msg) else {
            return;
        };
        let yes = answer == DialogButton::Yes;
        match self.dialogs.remove(0) {
            Dialog::Message(_) => {}
            Dialog::ConfirmQuit(_) => {
                if yes {
                    log::info!("quit confirmed while compressing");
                    self.quit_confirmed = true;
                    self.backend.stop();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
            Dialog::InstallNow(_) if yes => self.updates.install_confirmed(),
            Dialog::InstallNow(_) => self.updates.install_declined(),
            Dialog::InstallAfterRun(_) => {
                if yes {
                    self.updates.install_after_run();
                }
            }
        }
    }

    // ------------------------------------------------------------------ updates

    fn update_requests(&mut self) {
        for r in self.updates.take_requests() {
            match r {
                updates::Request::SavePrefs => self.ui_changed(),
                updates::Request::ConfirmInstall { version } => {
                    self.dialogs
                        .push(Dialog::InstallNow(MessageDialog::question(
                            APP_NAME,
                            format!(
                                "Video Compressor {version} has been downloaded and verified.\n\n\
                             Install now? The app will close and restart."
                            ),
                        )));
                }
                updates::Request::ConfirmAfterRun => self.ask_install_after_run(),
                updates::Request::Install(path) => self.install_update(&path),
                updates::Request::OpenUrl(url) => platform::open_url(&url),
            }
        }
    }

    fn ask_install_after_run(&mut self) {
        if self
            .dialogs
            .iter()
            .any(|d| matches!(d, Dialog::InstallAfterRun(_)))
        {
            return;
        }
        self.dialogs
            .push(Dialog::InstallAfterRun(MessageDialog::question(
                APP_NAME,
                "Compression is running, so the update can't be installed right now.\n\n\
                 Install it automatically when compression has finished?",
            )));
    }

    /// A run is active or being started (Compress was pressed and the worker is preparing
    /// the run, which can take seconds): no time to close the app for an update.
    fn busy(&self) -> bool {
        self.running || self.starting
    }

    /// Starts the installer and quits; never while compressing (the installer would close
    /// the app in the middle of an encode).
    fn install_update(&mut self, path: &Path) {
        if self.busy() {
            self.ask_install_after_run();
            return;
        }
        match self.updates.start_installer(path) {
            Ok(()) => {
                log::info!("installer started ({}); quitting", path.display());
                self.save_now();
                self.quit_confirmed = true;
                self.ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Err(e) => self.updates.launch_failed(e),
        }
    }

    fn close_request(&mut self, ctx: &egui::Context, frame: &HostFrame<'_>) {
        if self.close_requested {
            self.close_requested = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if (self.running || self.starting) && !self.quit_confirmed {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            // Closed from the taskbar while minimised: the question has to be seen.
            self.show_window(frame, false);
            if !self
                .dialogs
                .iter()
                .any(|d| matches!(d, Dialog::ConfirmQuit(_)))
            {
                self.dialogs
                    .push(Dialog::ConfirmQuit(MessageDialog::question(
                        APP_NAME,
                        "Compression is running. Stop and quit?",
                    )));
            }
        } else if !self.quit_confirmed && self.editor.as_mut().is_some_and(|e| e.asks_before_quit())
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.show_window(frame, false);
        }
    }

    // ------------------------------------------------------------------ views

    fn show_editor(&mut self, ui: &mut egui::Ui) {
        let blocked = self.modal_open();
        let Some(editor) = &mut self.editor else {
            return;
        };
        let before = editor.sound();
        let outcome = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG))
            .show(ui, |ui| editor.show(ui, blocked))
            .inner;
        let quitting = editor.quitting();
        let (volume, muted) = editor.sound();
        if before != (volume, muted) {
            self.ui_state.set_preview_sound(volume, muted);
            self.ui_changed();
        }
        match outcome {
            None => return,
            Some(Outcome::Close) => self.close_requested |= quitting,
            Some(Outcome::Store(id, trim, edit)) => {
                if !self.backend.set_edit(id, trim, edit) {
                    // The editor stays open: what was done in it isn't lost.
                    self.dialogs.push(Dialog::Message(MessageDialog::warning(
                        APP_NAME,
                        "The changes can't be stored now: the file is being compressed, or it \
                         is no longer in the queue.",
                    )));
                    return;
                }
            }
        }
        self.editor = None;
        self.ctx.request_repaint();
    }

    /// The normal view: the queue, the settings beside it and the bar below.
    fn show_queue(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, frame: &HostFrame<'_>) {
        // The bottom bar's space is reserved first (panels claim space in the order they are
        // added), but its widgets are added last, so Tab goes toolbar, table, settings, then
        // the bar, the order they read in. Its height comes from the previous pass.
        let bar_height_id = Id::unique("bottom bar height");
        let bar_height = ctx
            .data(|d| d.get_temp::<f32>(bar_height_id))
            .unwrap_or(BOTTOM_BAR_HEIGHT);
        let bar_rect = egui::Panel::bottom("bottom")
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .inner_margin(Margin::symmetric(14, 2)),
            )
            .show(ui, |ui| {
                ui.allocate_space(egui::vec2(ui.available_width(), bar_height))
                    .1
            })
            .inner;

        let max_panel = (ctx.content_rect().width() - MIN_QUEUE_WIDTH).clamp(400.0, 900.0);
        let panel = egui::Panel::right("settings")
            .resizable(true)
            .default_size(self.settings_width.min(max_panel))
            .min_size(400.0)
            .max_size(max_panel)
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL)
                    .inner_margin(Margin::same(12)),
            )
            .show(ui, |ui| {
                self.settings_view.show(
                    ui,
                    &mut self.settings,
                    &mut self.ui_state,
                    self.encoders.as_deref(),
                    &mut self.updates,
                )
            });
        let changes = panel.inner;
        if changes.settings {
            self.settings_changed();
        }
        if changes.ui {
            self.ui_changed();
        }
        if let Some(why) = changes.browse_output_dir {
            self.open_pick(PickKind::OutputDir(why), frame);
        }
        let width = panel.response.rect.width();
        // Squeezed by a narrow window: keep the user's width for when there is room again.
        let squeezed = width >= max_panel - 0.5 && self.settings_width > width;
        if (width - self.settings_width).abs() > 0.5 && !squeezed {
            self.settings_width = width;
            self.ui_state.set_settings_width(width);
            self.ui_changed();
        }

        let actions = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin {
                left: 14,
                right: 10,
                top: 12,
                bottom: 8,
            }))
            .show(ui, |ui| {
                let busy = self.busy();
                self.updates.banner(ui, &mut self.ui_state, busy);
                self.queue_view.show(ui, &self.rows)
            })
            .inner;
        for a in actions {
            self.apply_queue_action(a, frame);
        }

        let bar = BottomBar {
            status: &self.status,
            overall: self.overall,
            running: self.running,
            starting: self.starting,
            encoder: &self.settings.encoder,
            turbo: self.settings.turbo,
            encoders: self.encoders.as_deref(),
        };
        let bottom = ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("bottom bar")
                .max_rect(bar_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| bottom_bar::show(ui, &bar),
        );
        let used = bottom.response.rect.height();
        if (used - bar_height).abs() > 0.5 {
            ctx.data_mut(|d| d.insert_temp(bar_height_id, used));
            ctx.request_discard("the bottom bar changed height");
        }
        if let Some(a) = bottom.inner {
            self.apply_bottom_action(a);
        }
    }
}

impl UiApp for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &HostFrame<'_>) {
        self.poll(frame);
        self.update_requests();
        self.close_request(ctx, frame);
        self.run_timers(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &HostFrame<'_>) {
        let ctx = ui.ctx().clone();
        self.shortcuts(&ctx, frame);
        self.drops(&ctx);
        if self.editor.is_some() {
            self.show_editor(ui);
        } else {
            self.show_queue(ui, &ctx, frame);
        }

        self.dialogs(&ctx);
        self.updates.notes_window(&ctx);
        // Requests from this frame's clicks (the rest are picked up in `logic`).
        self.update_requests();
        self.track_window(&ctx);
        #[cfg(feature = "selftest")]
        if let Some(d) = self.selftest.as_ref().and_then(|s| s.next_due()) {
            ctx.request_repaint_after(d);
        }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        #[cfg(feature = "selftest")]
        self.selftest_step(ctx, raw);
        #[cfg(not(feature = "selftest"))]
        let _ = (ctx, raw);
    }

    fn clear_color(&self) -> egui::Color32 {
        theme::BG
    }

    fn on_exit(&mut self) {
        log::info!("exiting");
        // First: a launch from now on must become the primary instance itself, instead of
        // handing its files to a window that is going away.
        if let Some(instance) = self.instance.take() {
            let late: usize = instance.drain().map(|p| p.len()).sum();
            if late > 0 {
                log::warn!("{late} path(s) handed over while closing were not added");
            }
        }
        if self.running {
            self.backend.stop();
        }
        self.updates.shutdown();
        let c = self.config();
        self.saver.save_and_wait(c);
        self.exited = true;
        if let Some(files) = self.relaunch.take() {
            platform::relaunch_on_cpu(&files);
        }
    }
}

/// The files that were not done when the window ended without a clean exit (a panic), for
/// `main` to hand to a restarted app.
static UNFINISHED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// See [`UNFINISHED`].
pub fn take_unfinished() -> Vec<PathBuf> {
    UNFINISHED
        .lock()
        .map(|mut f| std::mem::take(&mut *f))
        .unwrap_or_default()
}

impl Drop for App {
    /// A panic unwinding out of the window (the hosts drop the app then) would lose edits
    /// still waiting for the 800 ms auto-save, and the queue.
    fn drop(&mut self) {
        if !self.exited {
            log::warn!("the window ended without a clean exit; saving the settings");
            let c = self.config();
            self.saver.save_and_wait(c);
            if let Ok(mut f) = UNFINISHED.lock() {
                *f = self.unfinished();
            }
        }
    }
}

// The self-test's hooks into the app (a child module, so it can see the app's state).
#[cfg(feature = "selftest")]
#[path = "selftest/app_hooks.rs"]
mod selftest_hooks;
