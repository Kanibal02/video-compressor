//! The update checker's UI: the startup check, the banner above the queue, the release-notes
//! window, the "Updates" card on the Output tab, and the download / install flow.
//!
//! All network work runs on worker threads (vidcomp-update blocks) that hand their result
//! over a channel and wake the UI with `request_repaint`; nothing here waits. A check cannot
//! be interrupted mid-request (it gives up after 30 s on a dead network), but its thread is
//! detached, so it never holds up exit. A download polls a cancel flag between reads; the
//! flag is raised by "Cancel" and when the app closes, which then waits up to a second for
//! the download to remove its partial file. Installers and partial files left in the
//! download folder by earlier runs (installed, declined, or a download cut off by a crash)
//! are deleted at the next start.
//!
//! A silent update shows no messages, so one that fails would just leave the app closed.
//! Before the installer is started the version it installs is written to a small file next
//! to it ([`PENDING_NAME`]); a start that finds that file while still being another version
//! knows the update didn't finish, checks for the release again whatever the settings say,
//! and says so in the banner, with the path of setup's log (also when that check finds
//! another release, none, or fails). A copy started while setup still runs leaves the file.
//!
//! Preferences live in the settings.json "ui" map (`ui.update`, see [`crate::persist::UpdatePrefs`]); every
//! change to them is reported through [`Request::SavePrefs`]. Anything that needs the app
//! (dialogs, opening the browser, starting the installer and quitting) is handed out as a
//! [`Request`] from [`Updates::take_requests`].

use crate::persist::UiState;
use crate::platform;
use crate::theme;
use crate::widgets::{check, hint, tip, trailing_row};
use egui::{Button, Margin, RichText, Stroke, Vec2};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vidcomp_core::fmt_size;
use vidcomp_update::{CHECK_INTERVAL_SECS, ReleaseInfo, UpdateError, UpdateStatus, Updater};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Download progress wakes the UI at most this often (a fast line reports every 256 KiB).
const PROGRESS_REPAINT: Duration = Duration::from_millis(100);
/// How long closing the app waits for a cancelled download to clean up.
const EXIT_WAIT: Duration = Duration::from_secs(1);

/// The file in the download folder that names the version a started installer installs.
const PENDING_NAME: &str = "pending-update.txt";
/// The installer that relaunched the app is still running for a moment and can't be deleted
/// yet; the clean-up tries once more after this long.
const CLEANUP_RETRY: Duration = Duration::from_secs(60);

/// Orders the start-up clean-up of the download folder against a download: `true` once a
/// download has begun, after which the clean-up must not touch the folder.
static DOWNLOAD_BEGUN: Mutex<bool> = Mutex::new(false);

/// What the app has to do for the update flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `ui.update` changed: save settings.json.
    SavePrefs,
    /// The installer is downloaded and verified: ask "Install now?" (then [`Request::Install`]
    /// through [`Updates::install_confirmed`], or [`Updates::install_declined`]).
    ConfirmInstall { version: String },
    /// "Update now" while compressing: offer to update after the run
    /// ([`Updates::install_after_run`] on yes).
    ConfirmAfterRun,
    /// Start the installer (silently) and quit, unless a run is active.
    Install(PathBuf),
    /// Open a release page in the browser.
    OpenUrl(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The check at startup (at most once an hour): silent on errors, honours "Skip this version".
    Startup,
    /// "Check now": always reports, and shows a skipped version again.
    Manual,
}

struct Check {
    origin: Origin,
    rx: Receiver<Result<UpdateStatus, UpdateError>>,
}

/// The inline result next to "Check now".
#[derive(Debug, Clone)]
enum Note {
    UpToDate,
    Available(String),
    Failed { text: String, detail: String },
}

struct Download {
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<PathBuf, UpdateError>>,
    thread: Option<JoinHandle<()>>,
}

enum Stage {
    /// The release is offered: "Update now" / "Download", "What's new", "Skip".
    Offer,
    Downloading(Download),
    /// Downloaded and verified, waiting for the user's go (or the end of the run).
    Ready(PathBuf),
    /// The download or the installer start failed: the banner's text, and the technical
    /// details for its tooltip.
    Failed {
        text: String,
        detail: String,
    },
}

pub struct Updates {
    ctx: egui::Context,
    check: Option<Check>,
    note: Option<Note>,
    /// The newer release a check found; kept while the banner is closed.
    release: Option<ReleaseInfo>,
    banner_open: bool,
    stage: Stage,
    notes_open: bool,
    /// The user agreed to update once the current compression run has finished.
    after_run: bool,
    /// An installed (Inno Setup) copy, which can replace itself; otherwise "Download" opens
    /// the release page.
    installed_build: bool,
    /// The version of an update that was started before this start and didn't happen.
    unfinished: Option<String>,
    requests: Vec<Request>,
}

impl Updates {
    pub fn new(ctx: &egui::Context) -> Self {
        let dir = download_dir();
        let unfinished =
            take_unfinished_update(&dir, CURRENT_VERSION, vidcomp_core::setup_running());
        if let Some(v) = &unfinished {
            log::warn!(
                "the update to {v} did not finish (this is {CURRENT_VERSION}); setup's log: {}",
                dir.join(vidcomp_update::SETUP_LOG_NAME).display()
            );
        }
        let spawned = std::thread::Builder::new()
            .name("update-cleanup".into())
            .spawn(move || {
                if clean_download_dir(&dir) > 0 {
                    std::thread::sleep(CLEANUP_RETRY);
                    clean_download_dir(&dir);
                }
            });
        if let Err(e) = spawned {
            log::warn!("update clean-up thread: {e}");
        }
        Self {
            ctx: ctx.clone(),
            check: None,
            note: None,
            release: None,
            banner_open: false,
            stage: Stage::Offer,
            notes_open: false,
            after_run: false,
            installed_build: installed_build(),
            unfinished,
            requests: Vec::new(),
        }
    }

    /// The automatic check: at most once an hour, when the user hasn't switched it off.
    pub fn startup(&mut self, ui_state: &UiState) {
        let prefs = ui_state.update_prefs();
        let now = vidcomp_update::unix_now();
        if self.unfinished.is_some() {
            // The user asked for this update: find it again to say what happened.
            self.start_check(Origin::Startup);
        } else if !prefs.check_on_startup {
            log::info!("update check on startup is off");
        } else if vidcomp_update::should_check(prefs.last_check, now, CHECK_INTERVAL_SECS) {
            self.start_check(Origin::Startup);
        } else {
            log::info!("update check skipped: the last one was less than an hour ago");
        }
    }

    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// A release-notes window is open (keyboard shortcuts of the main window pause).
    pub fn modal_open(&self) -> bool {
        self.notes_open
    }

    fn start_check(&mut self, origin: Origin) {
        if let Some(c) = &mut self.check {
            // A click on "Check now" during the startup check makes it report like a manual one.
            if origin == Origin::Manual {
                c.origin = Origin::Manual;
            }
            return;
        }
        let Some(updater) = updater() else {
            if origin == Origin::Manual {
                self.note = Some(Note::Failed {
                    text: "Update checks are switched off in the self-test.".into(),
                    detail: String::new(),
                });
            }
            return;
        };
        log::info!("update check ({origin:?}) started");
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let _ = tx.send(updater.check(CURRENT_VERSION));
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.check = Some(Check { origin, rx }),
            Err(e) => {
                log::warn!("update check thread: {e}");
                if origin == Origin::Manual {
                    self.note = Some(Note::Failed {
                        text: "Couldn't start the update check.".into(),
                        detail: e.to_string(),
                    });
                }
            }
        }
    }

    /// Picks up finished checks and downloads; starts a promised install once the run ended.
    pub fn poll(&mut self, ui_state: &mut UiState, running: bool) {
        if let Some(c) = &self.check {
            let origin = c.origin;
            match c.rx.try_recv() {
                Ok(result) => {
                    self.check = None;
                    self.check_finished(origin, result, ui_state);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.check = None;
                    let e = UpdateError::InvalidResponse("the update check stopped".into());
                    self.check_finished(origin, Err(e), ui_state);
                }
            }
        }
        if let Stage::Downloading(d) = &self.stage {
            match d.rx.try_recv() {
                Ok(Ok(path)) => self.downloaded(path, running),
                Ok(Err(UpdateError::Cancelled)) => {
                    log::info!("update download cancelled");
                    self.stage = Stage::Offer;
                }
                Ok(Err(e)) => {
                    log::warn!("update download failed: {e}");
                    self.after_run = false;
                    let text = match &e {
                        UpdateError::ChecksumMismatch { .. } | UpdateError::SizeMismatch { .. } => {
                            "The download was damaged (it doesn't match what GitHub published), \
                             so it was deleted."
                                .to_owned()
                        }
                        UpdateError::Network(_) => {
                            "The download failed: couldn't reach GitHub.".to_owned()
                        }
                        _ => format!("The download failed: {}", sentence(&e)),
                    };
                    self.stage = failed(text, e.to_string());
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.after_run = false;
                    self.stage = failed("The download stopped unexpectedly.", "");
                }
            }
        }
        if self.after_run
            && !running
            && let Stage::Ready(path) = &self.stage
        {
            log::info!("compression finished; installing the update as promised");
            self.after_run = false;
            self.requests.push(Request::Install(path.clone()));
        }
    }

    fn check_finished(
        &mut self,
        origin: Origin,
        result: Result<UpdateStatus, UpdateError>,
        ui_state: &mut UiState,
    ) {
        // Stored even after a failure, so a rate limit or an offline PC isn't asked again
        // at every start.
        let mut prefs = ui_state.update_prefs();
        prefs.last_check = vidcomp_update::unix_now();
        ui_state.set_update_prefs(&prefs);
        self.requests.push(Request::SavePrefs);
        match result {
            Ok(UpdateStatus::UpToDate { latest }) => {
                log::info!("update check ({origin:?}): up to date, latest release {latest}");
                self.note = Some(Note::UpToDate);
                self.unfinished_without_release();
            }
            Ok(UpdateStatus::Available(release)) => {
                log::info!(
                    "update check ({origin:?}): {} available (installer: {})",
                    release.tag,
                    release
                        .installer
                        .as_ref()
                        .map_or("none", |a| a.name.as_str())
                );
                self.note = Some(Note::Available(release.version.to_string()));
                let skipped = !prefs.skipped_version.is_empty()
                    && prefs.skipped_version.eq_ignore_ascii_case(&release.tag);
                let unfinished = self.unfinished.take();
                if origin == Origin::Startup && skipped && unfinished.is_none() {
                    log::info!("{} was skipped by the user; no banner", release.tag);
                } else {
                    let found = release.version.to_string();
                    self.offer(release);
                    if let Some(v) = unfinished {
                        // Another version than the one that failed is now the latest: say
                        // both, and "Try again" installs the newer one.
                        let now = if v == found {
                            String::new()
                        } else {
                            format!(" {found} is available.")
                        };
                        self.stage = unfinished_stage(&v, &now);
                    }
                }
            }
            Err(e) => {
                log::warn!("update check ({origin:?}) failed: {e}");
                self.unfinished_without_release();
                // Automatic checks stay silent on errors.
                if origin == Origin::Manual {
                    self.note = Some(Note::Failed {
                        text: friendly(&e),
                        detail: e.to_string(),
                    });
                }
            }
        }
    }

    /// The check found no release to offer (up to date, or it failed): the update that didn't
    /// finish is still reported, in a banner without a release (only "Download", which opens
    /// the releases page, and close).
    fn unfinished_without_release(&mut self) {
        if let Some(v) = self.unfinished.take()
            && self.release.is_none()
        {
            self.stage = unfinished_stage(&v, "");
            self.banner_open = true;
        }
    }

    fn offer(&mut self, release: ReleaseInfo) {
        let same = self
            .release
            .as_ref()
            .is_some_and(|r| r.version == release.version);
        // A repeated check must not throw away a download in progress or a finished one.
        if !same || matches!(self.stage, Stage::Failed { .. }) {
            self.cancel_download();
            self.stage = Stage::Offer;
        }
        self.release = Some(release);
        self.banner_open = true;
    }

    fn can_update_in_app(&self) -> bool {
        self.installed_build && self.release.as_ref().is_some_and(|r| r.installer.is_some())
    }

    fn update_now(&mut self, running: bool) {
        if running {
            self.requests.push(Request::ConfirmAfterRun);
        } else {
            self.start_download();
        }
    }

    fn start_download(&mut self) {
        if matches!(self.stage, Stage::Downloading(_)) {
            return;
        }
        if let Stage::Ready(path) = &self.stage {
            // Already here: straight to the question (or the install after the run).
            if !self.after_run {
                let version = self.version_text();
                log::info!("update {version} already downloaded: {}", path.display());
                self.requests.push(Request::ConfirmInstall { version });
            }
            return;
        }
        let Some(asset) = self.release.as_ref().and_then(|r| r.installer.clone()) else {
            return;
        };
        let Some(updater) = updater() else { return };
        let dir = download_dir();
        log::info!(
            "downloading {} ({} bytes) to {}",
            asset.name,
            asset.size,
            dir.display()
        );
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(asset.size));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let (d, t, c) = (done.clone(), total.clone(), cancel.clone());
        let spawned = std::thread::Builder::new()
            .name("update-download".into())
            .spawn(move || {
                if let Ok(mut begun) = DOWNLOAD_BEGUN.lock() {
                    *begun = true;
                }
                let mut last = Instant::now();
                let progress = |bytes: u64, of: u64| {
                    d.store(bytes, Ordering::Relaxed);
                    t.store(of, Ordering::Relaxed);
                    if last.elapsed() >= PROGRESS_REPAINT {
                        last = Instant::now();
                        ctx.request_repaint();
                    }
                };
                let result = updater.download_installer(&asset, &dir, progress, &c);
                let _ = tx.send(result);
                ctx.request_repaint();
            });
        match spawned {
            Ok(thread) => {
                self.stage = Stage::Downloading(Download {
                    done,
                    total,
                    cancel,
                    rx,
                    thread: Some(thread),
                });
            }
            Err(e) => self.stage = failed("Couldn't start the download.", e.to_string()),
        }
    }

    fn cancel_download(&mut self) {
        if let Stage::Downloading(d) = &self.stage {
            d.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn downloaded(&mut self, path: PathBuf, running: bool) {
        log::info!("update downloaded and verified: {}", path.display());
        self.stage = Stage::Ready(path.clone());
        if self.after_run {
            // `poll` starts it as soon as the run is over.
            if !running {
                self.after_run = false;
                self.requests.push(Request::Install(path));
            }
        } else {
            self.requests.push(Request::ConfirmInstall {
                version: self.version_text(),
            });
        }
    }

    /// "Install now?" was answered with yes: the app starts the installer (or, if a run is
    /// active meanwhile, asks about installing afterwards).
    pub fn install_confirmed(&mut self) {
        if let Stage::Ready(path) = &self.stage {
            self.requests.push(Request::Install(path.clone()));
        }
    }

    /// "Install now?" was answered with no: the banner keeps an "Install now" button.
    pub fn install_declined(&mut self) {
        log::info!("update install postponed");
        self.banner_open = true;
    }

    /// The user agreed to update when the run has finished: download now if needed.
    pub fn install_after_run(&mut self) {
        log::info!("update will be installed when compression finishes");
        self.after_run = true;
        self.banner_open = true;
        // A download already running just carries on (and installs when the run is over).
        if matches!(self.stage, Stage::Offer | Stage::Failed { .. }) {
            self.stage = Stage::Offer;
            self.start_download();
        }
    }

    /// Starts the downloaded installer as a silent update, after noting which version it
    /// installs so that the next start can tell whether it worked.
    pub fn start_installer(&self, path: &Path) -> Result<(), String> {
        let version = self.version_text();
        let pending = path.with_file_name(PENDING_NAME);
        let real = !platform::is_dry_run();
        if real
            && !version.is_empty()
            && let Err(e) = std::fs::write(&pending, &version)
        {
            log::warn!("could not write {}: {e}", pending.display());
        }
        let started = launch_installer(path);
        if started.is_err() && real {
            let _ = std::fs::remove_file(&pending);
        }
        started
    }

    /// Starting the installer failed.
    pub fn launch_failed(&mut self, error: String) {
        log::warn!("could not start the installer: {error}");
        self.after_run = false;
        self.banner_open = true;
        self.stage = failed(format!("Couldn't start the installer: {error}"), "");
    }

    fn version_text(&self) -> String {
        self.release
            .as_ref()
            .map_or_else(String::new, |r| r.version.to_string())
    }

    fn release_page(&self) -> String {
        self.release.as_ref().map_or_else(
            || vidcomp_update::RELEASES_PAGE.to_owned(),
            |r| r.html_url.clone(),
        )
    }

    /// The banner's text and colour, `None` while it is hidden.
    fn banner_text(&self, running: bool) -> Option<(String, egui::Color32)> {
        if !self.banner_open {
            return None;
        }
        if self.release.is_none() && !matches!(self.stage, Stage::Failed { .. }) {
            return None;
        }
        let v = self.version_text();
        Some(match &self.stage {
            Stage::Offer => (
                format!("Video Compressor {v} is available (you have {CURRENT_VERSION})"),
                theme::TEXT_BRIGHT,
            ),
            Stage::Downloading(d) => {
                let done = d.done.load(Ordering::Relaxed);
                let total = d.total.load(Ordering::Relaxed).max(1);
                let pct = (done as f64 / total as f64 * 100.0).floor();
                let mut t = format!(
                    "Downloading Video Compressor {v}...  {pct:.0}%  ({} of {})",
                    fmt_size(Some(done as f64)),
                    fmt_size(Some(total as f64))
                );
                if self.after_run {
                    t.push_str("  ·  installs when compression finishes");
                }
                (t, theme::TEXT_BRIGHT)
            }
            Stage::Ready(_) if self.after_run && running => (
                format!("Video Compressor {v} will be installed when compression finishes"),
                theme::TEXT_BRIGHT,
            ),
            Stage::Ready(_) => (
                format!("Video Compressor {v} is downloaded and ready to install"),
                theme::TEXT_BRIGHT,
            ),
            Stage::Failed { text, .. } => (text.clone(), theme::ERROR),
        })
    }

    /// The slim banner above the queue.
    pub fn banner(&mut self, ui: &mut egui::Ui, ui_state: &mut UiState, running: bool) {
        let Some((text, color)) = self.banner_text(running) else {
            return;
        };
        let downloading = match &self.stage {
            Stage::Downloading(d) => {
                let total = d.total.load(Ordering::Relaxed).max(1);
                Some(d.done.load(Ordering::Relaxed) as f32 / total as f32)
            }
            _ => None,
        };
        let detail = match &self.stage {
            Stage::Failed { detail, .. } if !detail.is_empty() => format!("{text}\n\n{detail}"),
            _ => text.clone(),
        };
        egui::Frame::new()
            .fill(theme::BANNER)
            .stroke(Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.6)))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let lead = |ui: &mut egui::Ui| {
                    let r = ui.add(
                        egui::Label::new(RichText::new(&text).color(color).strong()).truncate(),
                    );
                    crate::probe!(ui.ctx(), r.rect, "update:banner");
                    r.on_hover_text(&detail);
                };
                trailing_row(ui, "update banner", lead, |ui| {
                    ui.add_space(4.0);
                    if let Some(f) = downloading {
                        // On the same row, so the banner keeps its height.
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(160.0, 6.0), egui::Sense::hover());
                        crate::widgets::bar(ui, rect, f);
                        ui.add_space(4.0);
                    }
                    self.banner_buttons(ui, ui_state, running);
                });
            });
        ui.add_space(8.0);
    }

    fn banner_buttons(&mut self, ui: &mut egui::Ui, ui_state: &mut UiState, running: bool) {
        let button = |ui: &mut egui::Ui, label: &str, tooltip: &str| {
            // The step that updates is the accent button.
            let main = matches!(label, "Update now" | "Install now" | "Try again");
            let b = if main {
                Button::new(RichText::new(label).color(egui::Color32::WHITE).strong())
                    .fill(theme::ACCENT)
                    .stroke(Stroke::NONE)
            } else {
                Button::new(label)
            };
            let r = ui.add(b.min_size(Vec2::new(0.0, 28.0)));
            crate::probe_ui!(ui, r, "update:{label}");
            if tooltip.is_empty() {
                r.clicked()
            } else {
                r.on_hover_text(tooltip).clicked()
            }
        };
        let close = |ui: &mut egui::Ui| {
            let r = ui.add(
                Button::new(RichText::new("✕").color(theme::MUTED))
                    .frame(false)
                    .min_size(Vec2::new(26.0, 26.0)),
            );
            crate::probe_ui!(ui, r, "update:close");
            r.on_hover_text("Hide until the next check").clicked()
        };
        match &self.stage {
            Stage::Downloading(_) => {
                if button(ui, "Cancel", "Stop the download") {
                    self.after_run = false;
                    self.cancel_download();
                }
            }
            Stage::Ready(_) if self.after_run && running => {
                if button(ui, "Cancel", "Don't install it after this run") {
                    log::info!("update after the run cancelled");
                    self.after_run = false;
                }
            }
            // Buttons in reading order (Tab follows it): [Install now] [What's new] [x].
            Stage::Ready(_) => {
                if button(
                    ui,
                    "Install now",
                    "Close the app, install the update and start again",
                ) {
                    if running {
                        self.requests.push(Request::ConfirmAfterRun);
                    } else {
                        self.install_confirmed();
                    }
                }
                if button(ui, "What's new", "") {
                    self.notes_open = true;
                }
                if close(ui) {
                    self.banner_open = false;
                }
            }
            // [What's new] [Update now | Download] [Skip this version] [x]
            Stage::Offer | Stage::Failed { .. } => {
                let known = self.release.is_some();
                if known && button(ui, "What's new", "") {
                    self.notes_open = true;
                }
                if self.can_update_in_app() {
                    let label = if matches!(self.stage, Stage::Failed { .. }) {
                        "Try again"
                    } else {
                        "Update now"
                    };
                    if button(
                        ui,
                        label,
                        "Download the installer, then close the app and update it",
                    ) {
                        self.stage = Stage::Offer;
                        self.update_now(running);
                    }
                } else if button(ui, "Download", "Open the release page in your browser") {
                    self.requests.push(Request::OpenUrl(self.release_page()));
                }
                if known
                    && button(
                        ui,
                        "Skip this version",
                        "Don't tell me about this version again",
                    )
                {
                    self.skip_version(ui_state);
                }
                if close(ui) {
                    self.banner_open = false;
                }
            }
        }
    }

    fn skip_version(&mut self, ui_state: &mut UiState) {
        let Some(tag) = self.release.as_ref().map(|r| r.tag.clone()) else {
            return;
        };
        log::info!("skipping {tag}");
        let mut prefs = ui_state.update_prefs();
        prefs.skipped_version = tag;
        ui_state.set_update_prefs(&prefs);
        self.requests.push(Request::SavePrefs);
        self.cancel_download();
        self.stage = Stage::Offer;
        self.banner_open = false;
    }

    /// The "What's new" window.
    pub fn notes_window(&mut self, ctx: &egui::Context) {
        if !self.notes_open {
            return;
        }
        let Some(r) = &self.release else {
            self.notes_open = false;
            return;
        };
        let mut close = false;
        let mut open_page = false;
        let modal = egui::Modal::new(egui::Id::unique("release notes"))
            .frame(crate::widgets::dialog_frame(ctx))
            .show(ctx, |ui| {
                let width = (ctx.content_rect().width() - 120.0).clamp(320.0, 640.0);
                ui.set_width(width);
                ui.label(
                    RichText::new(format!("What's new in {}", r.name))
                        .size(theme::TITLE)
                        .strong()
                        .color(theme::TEXT_BRIGHT),
                );
                let mut sub = format!("Version {}", r.version);
                if let Some(date) = r.published_at.as_deref().and_then(|d| d.get(..10)) {
                    sub.push_str(&format!(" · released {date}"));
                }
                sub.push_str(&format!(" · you have {CURRENT_VERSION}"));
                ui.label(RichText::new(sub).color(theme::MUTED).size(theme::SMALL));
                ui.add_space(8.0);
                let max_h = (ctx.content_rect().height() - 220.0).clamp(120.0, 460.0);
                let area = egui::Frame::new()
                    .fill(theme::BG)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(8)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| notes_ui(ui, &r.notes));
                    });
                crate::probe!(ui.ctx(), area.response.rect, "update:notes");
                ui.add_space(12.0);
                trailing_row(
                    ui,
                    "notes buttons",
                    |_| {},
                    |ui| {
                        let p = ui.add(
                            Button::new(
                                RichText::new("Open the release page ↗").color(theme::ACCENT),
                            )
                            .frame(false)
                            .min_size(Vec2::new(0.0, 30.0)),
                        );
                        crate::probe!(ui.ctx(), p.rect, "update:notes_page");
                        open_page |= p.on_hover_text(&r.html_url).clicked();
                        let c = ui.add(Button::new("Close").min_size(Vec2::new(84.0, 30.0)));
                        crate::probe!(ui.ctx(), c.rect, "update:notes_close");
                        if !ui.memory(|m| m.focused().is_some()) {
                            c.request_focus();
                        }
                        close |= c.clicked();
                    },
                );
            });
        if open_page {
            self.requests.push(Request::OpenUrl(r.html_url.clone()));
        }
        if close || modal.should_close() {
            self.notes_open = false;
        }
    }

    /// The "Updates" card on the Output tab. Returns true when a preference changed.
    pub fn card(&mut self, ui: &mut egui::Ui, ui_state: &mut UiState) -> bool {
        let mut prefs = ui_state.update_prefs();
        let mut changed = false;
        let r = check(
            ui,
            &mut prefs.check_on_startup,
            "Check for updates on startup",
        );
        crate::probe_ui!(ui, r, "update_on_startup");
        let r = tip(
            r,
            "At most once an hour. Only asks GitHub which version is the newest;\n\
             nothing about you or your PC is sent.",
        );
        if r.changed() {
            ui_state.set_update_prefs(&prefs);
            changed = true;
        }
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let checking = self.check.is_some();
            let r = ui.add_enabled(
                !checking,
                Button::new("Check now").min_size(Vec2::new(96.0, 28.0)),
            );
            crate::probe_ui!(ui, r, "update_check_now");
            if r.on_hover_text("Ask GitHub for the newest version now")
                .clicked()
            {
                self.start_check(Origin::Manual);
            }
            if checking {
                ui.add(egui::Spinner::new().size(16.0));
                ui.label(RichText::new("Checking...").color(theme::MUTED));
            } else if let Some(note) = &self.note {
                let (text, color, detail) = match note {
                    Note::UpToDate => (
                        format!("You're up to date ({CURRENT_VERSION})"),
                        theme::DONE_TEXT,
                        "",
                    ),
                    Note::Available(v) => {
                        (format!("Update available: {v}"), theme::ACCENT_TEXT, "")
                    }
                    Note::Failed { text, detail } => (text.clone(), theme::ERROR, detail.as_str()),
                };
                let r = ui.add(egui::Label::new(RichText::new(&text).color(color)).wrap());
                crate::probe!(ui.ctx(), r.rect, "update:note");
                if !detail.is_empty() {
                    r.on_hover_text(detail);
                }
            }
        });
        hint(ui, &format!("You have Video Compressor {CURRENT_VERSION}."));
        changed
    }
}

impl Updates {
    /// The app is closing: stop a download and give it a moment to remove its partial file
    /// (the process ends right after, taking a detached thread with it mid-cleanup).
    pub fn shutdown(&mut self) {
        self.cancel_download();
        let Stage::Downloading(d) = &mut self.stage else {
            return;
        };
        let Some(thread) = d.thread.take() else {
            return;
        };
        let deadline = Instant::now() + EXIT_WAIT;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.is_finished() {
            let _ = thread.join();
            log::info!("update download stopped for exit");
        } else {
            log::warn!("the update download did not stop in time; the next start removes it");
        }
    }
}

impl Drop for Updates {
    fn drop(&mut self) {
        // Never keep a download going after the window closed.
        self.cancel_download();
    }
}

/// Reads and removes the note [`Updates::start_installer`] left in `dir`. Returns the
/// version it names if that isn't `current`: the update that was started didn't happen.
/// While `setup_running` the update is still under way (this is an old copy started during
/// it): the note is left for the start after it, and nothing is reported.
fn take_unfinished_update(dir: &Path, current: &str, setup_running: bool) -> Option<String> {
    if setup_running {
        return None;
    }
    let pending = dir.join(PENDING_NAME);
    let text = std::fs::read_to_string(&pending).ok()?;
    let _ = std::fs::remove_file(&pending);
    let version = text.trim();
    let plausible = !version.is_empty()
        && version.len() <= 64
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    (plausible && version != current).then(|| version.to_owned())
}

/// The banner state for an update to `version` that didn't finish; `extra` follows the text.
fn unfinished_stage(version: &str, extra: &str) -> Stage {
    failed(
        format!("The update to {version} did not finish. This is still {CURRENT_VERSION}.{extra}"),
        format!(
            "Setup wrote what happened to {}",
            download_dir()
                .join(vidcomp_update::SETUP_LOG_NAME)
                .display()
        ),
    )
}

/// Removes installers and partial downloads that earlier runs left in our download folder.
/// An installer that is still running can't be deleted (its file is in use) and stays;
/// returns how many files stayed for that reason.
fn clean_download_dir(dir: &Path) -> usize {
    let Ok(begun) = DOWNLOAD_BEGUN.lock() else {
        return 0;
    };
    if *begun {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0; // no folder: nothing was ever downloaded
    };
    let mut kept = 0;
    for e in entries.filter_map(Result::ok) {
        let path = e.path();
        let ours = path
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x.eq_ignore_ascii_case("part") || x.eq_ignore_ascii_case("exe"));
        if ours && path.is_file() {
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("removed old update file {}", path.display()),
                Err(e) => {
                    kept += 1;
                    log::info!("old update file {} kept: {e}", path.display());
                }
            }
        }
    }
    drop(begun);
    kept
}

fn failed(text: impl Into<String>, detail: impl Into<String>) -> Stage {
    Stage::Failed {
        text: text.into(),
        detail: detail.into(),
    }
}

/// Plain-text rendering of the release notes' markdown: headings, bullets and paragraphs,
/// with emphasis markers and link targets dropped.
fn notes_ui(ui: &mut egui::Ui, notes: &str) {
    let notes = notes.trim();
    if notes.is_empty() {
        ui.label(RichText::new("This release has no notes.").color(theme::MUTED));
        return;
    }
    let mut blank = false;
    for line in notes.lines() {
        let t = line.trim_end();
        if t.trim().is_empty() {
            blank = true;
            continue;
        }
        if blank {
            ui.add_space(6.0);
            blank = false;
        }
        let trimmed = t.trim_start();
        let indent = (t.len() - trimmed.len()) as f32 * 7.0;
        if let Some(h) = heading(trimmed) {
            ui.add_space(4.0);
            ui.label(
                RichText::new(inline(h))
                    .strong()
                    .size(theme::BODY + 1.5)
                    .color(theme::TEXT_BRIGHT),
            );
        } else if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            ui.horizontal_top(|ui| {
                ui.add_space(indent + 4.0);
                ui.label(RichText::new("•").color(theme::ACCENT));
                ui.add(egui::Label::new(inline(item)).wrap());
            });
        } else if trimmed.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
            ui.separator();
        } else {
            ui.add(egui::Label::new(inline(trimmed)).wrap());
        }
    }
}

fn heading(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches('#');
    (rest.len() < line.len() && line.len() - rest.len() <= 6 && rest.starts_with(' '))
        .then(|| rest.trim())
}

/// `**bold**`, `` `code` `` and `[text](url)` become plain text.
fn inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let link = after.find("](").and_then(|close| {
            let target = &after[close + 2..];
            target.find(')').map(|end| (close, close + 2 + end + 1))
        });
        match link {
            Some((close, consumed)) => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[consumed..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    let out = out.replace("**", "").replace("__", "").replace('`', "");
    // A single `*` is emphasis unless it stands alone between spaces ("2 * 3").
    let chars: Vec<char> = out.chars().collect();
    chars
        .iter()
        .enumerate()
        .filter(|&(i, &c)| {
            let spaced = |j: Option<usize>| {
                j.and_then(|j| chars.get(j))
                    .is_none_or(|c| c.is_whitespace())
            };
            c != '*' || (spaced(i.checked_sub(1)) && spaced(Some(i + 1)))
        })
        .map(|(_, c)| *c)
        .collect()
}

/// The error as a sentence for the UI ("could not ..." -> "Could not ....").
fn sentence(e: &UpdateError) -> String {
    let s = e.to_string();
    let mut c = s.chars();
    let mut out = match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect::<String>(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// What "Check now" says when the check failed.
fn friendly(e: &UpdateError) -> String {
    match e {
        UpdateError::Network(_) => "Couldn't reach GitHub. Check your internet connection.".into(),
        _ => sentence(e),
    }
}

/// Starts the downloaded installer as a silent in-place update. In the self-test this only
/// logs what it would start (and checks the file is there): tests never run an installer.
pub fn launch_installer(path: &Path) -> Result<(), String> {
    if platform::dry(
        "launch installer",
        &(path, vidcomp_update::silent_update_args(path)),
    ) {
        return match std::fs::metadata(path) {
            Ok(m) if m.is_file() => {
                log::info!("dry run: the installer has {} bytes", m.len());
                Ok(())
            }
            _ => Err(format!("{} does not exist", path.display())),
        };
    }
    vidcomp_update::launch_installer(path, true).map_err(|e| sentence(&e))
}

#[cfg(feature = "selftest")]
static TEST_SERVER: std::sync::OnceLock<(u16, bool)> = std::sync::OnceLock::new();

/// Self-test: talk to the fake GitHub on `127.0.0.1:port` instead of GitHub, and behave like
/// an installed copy (`installed`) or a portable one. Call before [`Updates::new`].
#[cfg(feature = "selftest")]
pub fn use_test_server(port: u16, installed: bool) {
    let _ = TEST_SERVER.set((port, installed));
}

fn installed_build() -> bool {
    #[cfg(feature = "selftest")]
    if let Some((_, installed)) = TEST_SERVER.get() {
        return *installed;
    }
    vidcomp_update::is_installed_build()
}

fn updater() -> Option<Updater> {
    #[cfg(feature = "selftest")]
    if let Some((port, _)) = TEST_SERVER.get() {
        return Some(Updater::loopback_for_tests(*port, "/api"));
    }
    if platform::is_dry_run() {
        // The self-test never asks the real GitHub (rate limits, and no network in tests).
        log::info!("self-test: the update check against GitHub is skipped");
        return None;
    }
    Some(Updater::github())
}

fn download_dir() -> PathBuf {
    #[cfg(feature = "selftest")]
    if TEST_SERVER.get().is_some()
        && let Some(dir) = vidcomp_core::config_path().parent()
    {
        return dir.join("update-download");
    }
    vidcomp_update::default_download_dir()
}

/// What the self-test reads and does.
#[cfg(feature = "selftest")]
impl Updates {
    pub fn checking(&self) -> bool {
        self.check.is_some()
    }

    pub fn stage_name(&self) -> &'static str {
        match self.stage {
            Stage::Offer => "offer",
            Stage::Downloading(_) => "downloading",
            Stage::Ready(_) => "ready",
            Stage::Failed { .. } => "failed",
        }
    }

    /// Runs the check the app does at startup (honours "Skip this version", silent errors).
    pub fn test_startup_check(&mut self) {
        self.start_check(Origin::Startup);
    }

    /// `update.banner` (text or null when hidden), `update.note`, `update.stage`,
    /// `update.after_run`, `update.notes_open`, `update.checking`, `update.installed_build`.
    pub fn test_value(&self, key: &str, running: bool) -> serde_json::Value {
        use serde_json::Value;
        match key {
            "update.banner" => self
                .banner_text(running)
                .map_or(Value::Null, |(t, _)| Value::String(t)),
            "update.note" => match &self.note {
                None => Value::Null,
                Some(Note::UpToDate) => format!("You're up to date ({CURRENT_VERSION})").into(),
                Some(Note::Available(v)) => format!("Update available: {v}").into(),
                Some(Note::Failed { text, .. }) => text.clone().into(),
            },
            "update.stage" => self.stage_name().into(),
            "update.after_run" => self.after_run.into(),
            "update.notes_open" => self.notes_open.into(),
            "update.checking" => self.checking().into(),
            "update.installed_build" => self.installed_build.into(),
            _ => Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_installers_and_partial_downloads_are_removed_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("vc-update-clean-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub.exe")).expect("temp folder");
        for f in ["VideoCompressor-Setup-1.0.0.exe", "a.exe.part", "notes.txt"] {
            std::fs::write(dir.join(f), b"x").expect("temp file");
        }
        assert_eq!(clean_download_dir(&dir), 0);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("temp folder")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, ["notes.txt", "sub.exe"]);
        // A folder that doesn't exist is fine.
        clean_download_dir(&dir.join("missing"));
    }

    #[test]
    fn an_update_that_did_not_happen_is_noticed_once() {
        let dir = std::env::temp_dir().join(format!("vc-update-pending-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp folder");
        let pending = dir.join(PENDING_NAME);
        // No note: nothing was started.
        assert_eq!(take_unfinished_update(&dir, "2.0.0", false), None);
        // The note names another version than the one running: the update failed.
        std::fs::write(&pending, "2.0.1\r\n").expect("temp file");
        assert_eq!(
            take_unfinished_update(&dir, "2.0.0", false),
            Some("2.0.1".into())
        );
        assert!(!pending.exists(), "the note is read once");
        assert_eq!(take_unfinished_update(&dir, "2.0.0", false), None);
        // The note names the running version: the update worked.
        std::fs::write(&pending, "2.0.1").expect("temp file");
        assert_eq!(take_unfinished_update(&dir, "2.0.1", false), None);
        assert!(!pending.exists());
        // An old copy started while setup still runs leaves the note for the next start.
        std::fs::write(&pending, "2.0.1").expect("temp file");
        assert_eq!(take_unfinished_update(&dir, "2.0.0", true), None);
        assert!(pending.exists(), "the note stays while setup runs");
        assert_eq!(
            take_unfinished_update(&dir, "2.0.0", false),
            Some("2.0.1".into())
        );
        // Anything that isn't a version is ignored.
        std::fs::write(&pending, "<html>not a version</html>").expect("temp file");
        assert_eq!(take_unfinished_update(&dir, "2.0.0", false), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `Updates` that remembers an unfinished update to `pending` (built directly: `new`
    /// would clean the real download folder).
    fn with_pending(pending: &str) -> Updates {
        Updates {
            ctx: egui::Context::default(),
            check: None,
            note: None,
            release: None,
            banner_open: false,
            stage: Stage::Offer,
            notes_open: false,
            after_run: false,
            installed_build: true,
            unfinished: Some(pending.to_owned()),
            requests: Vec::new(),
        }
    }

    fn release(version: &str) -> ReleaseInfo {
        ReleaseInfo {
            version: vidcomp_update::Version::parse(version).unwrap(),
            tag: format!("v{version}"),
            name: format!("v{version}"),
            notes: String::new(),
            html_url: String::new(),
            published_at: None,
            installer: None,
        }
    }

    /// The unfinished update is reported whatever the check finds: the same release, another
    /// one, none (up to date), or nothing at all (offline).
    #[test]
    fn an_unfinished_update_is_reported_whatever_the_check_finds() {
        let banner = |u: &Updates| u.banner_text(false).map(|(t, _)| t);
        let mut ui = UiState::default();
        let fails = format!("The update to 2.0.1 did not finish. This is still {CURRENT_VERSION}.");

        let mut u = with_pending("2.0.1");
        u.check_finished(
            Origin::Startup,
            Ok(UpdateStatus::Available(release("2.0.1"))),
            &mut ui,
        );
        assert_eq!(banner(&u), Some(fails.clone()));

        let mut u = with_pending("2.0.1");
        u.check_finished(
            Origin::Startup,
            Ok(UpdateStatus::Available(release("2.0.2"))),
            &mut ui,
        );
        assert_eq!(banner(&u), Some(format!("{fails} 2.0.2 is available.")));
        assert_eq!(u.version_text(), "2.0.2");

        let mut u = with_pending("2.0.1");
        let latest = vidcomp_update::Version::parse(CURRENT_VERSION).unwrap();
        u.check_finished(
            Origin::Startup,
            Ok(UpdateStatus::UpToDate { latest }),
            &mut ui,
        );
        assert_eq!(banner(&u), Some(fails.clone()));

        let mut u = with_pending("2.0.1");
        let offline = UpdateError::Network(Box::new(std::io::Error::other("offline")));
        u.check_finished(Origin::Startup, Err(offline), &mut ui);
        assert_eq!(banner(&u), Some(fails.clone()));
        assert!(u.unfinished.is_none(), "reported once");
        // Closing it hides it; a later check that finds a release offers it as usual.
        u.banner_open = false;
        u.check_finished(
            Origin::Manual,
            Ok(UpdateStatus::Available(release("2.0.2"))),
            &mut ui,
        );
        assert_eq!(
            banner(&u),
            Some(format!(
                "Video Compressor 2.0.2 is available (you have {CURRENT_VERSION})"
            ))
        );

        // Without an unfinished update, an up-to-date check shows nothing.
        let mut u = with_pending("2.0.1");
        u.unfinished = None;
        let latest = vidcomp_update::Version::parse(CURRENT_VERSION).unwrap();
        u.check_finished(
            Origin::Startup,
            Ok(UpdateStatus::UpToDate { latest }),
            &mut ui,
        );
        assert_eq!(banner(&u), None);
    }

    #[test]
    fn inline_markdown_becomes_plain_text() {
        assert_eq!(inline("**Faster** `turbo` mode"), "Faster turbo mode");
        assert_eq!(
            inline("New *Updates* card, 2 * 3"),
            "New Updates card, 2 * 3"
        );
        assert_eq!(
            inline("see [the docs](https://x.y/a) and [b](c)"),
            "see the docs and b"
        );
        assert_eq!(inline("a [bracket without link"), "a [bracket without link");
        assert_eq!(inline("x](y) [z]"), "x](y) [z]");
        assert_eq!(heading("## Changes"), Some("Changes"));
        assert_eq!(heading("#hashtag"), None);
        assert_eq!(heading("plain"), None);
    }

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(
            sentence(&UpdateError::NoReleases),
            "No releases have been published yet."
        );
        let e = UpdateError::RateLimited {
            reset_at_unix: None,
        };
        assert_eq!(
            friendly(&e),
            "GitHub's update-check limit was reached; try again later."
        );
        let e = UpdateError::Network(Box::new(std::io::Error::other("dns")));
        assert!(friendly(&e).starts_with("Couldn't reach GitHub"));
    }
}
