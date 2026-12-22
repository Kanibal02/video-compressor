//! What the UI drives: the real job queue, or (self-test builds) a fake one that produces
//! every row state without running ffmpeg. Both have the same quick, non-blocking methods.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use vidcomp_core::{Calibration, Edit, EncoderSpec, Settings, Trim};
use vidcomp_queue::{JobId, JobView, Overall, Queue, RunSummary, StartError};

#[cfg(feature = "selftest")]
use crate::selftest::fake::FakeQueue;

#[derive(Clone)]
pub enum Backend {
    Real(Queue),
    #[cfg(feature = "selftest")]
    Fake(Arc<FakeQueue>),
}

/// The real queue, waking the UI on every change. The callback holds only a weak handle
/// to the queue, so dropping the app drops the queue.
pub fn real(settings: Settings, calibration: Calibration, ctx: &egui::Context) -> Backend {
    let ctx = ctx.clone();
    let notify: vidcomp_queue::Notify = Arc::new(move || ctx.request_repaint());
    Backend::Real(Queue::new(settings, calibration, Some(notify)))
}

macro_rules! each {
    ($self:ident, $q:ident => $e:expr) => {
        match $self {
            Backend::Real($q) => $e,
            #[cfg(feature = "selftest")]
            Backend::Fake($q) => $e,
        }
    };
}

impl Backend {
    pub fn revision(&self) -> u64 {
        each!(self, q => q.revision())
    }

    pub fn snapshot(&self) -> Vec<JobView> {
        each!(self, q => q.snapshot())
    }

    pub fn overall(&self) -> Option<Overall> {
        each!(self, q => q.overall())
    }

    pub fn take_run_summary(&self) -> Option<RunSummary> {
        each!(self, q => q.take_run_summary())
    }

    pub fn encoders(&self) -> Option<Vec<&'static EncoderSpec>> {
        each!(self, q => q.encoders())
    }

    pub fn is_running(&self) -> bool {
        each!(self, q => q.is_running())
    }

    /// Walks folders and stats files, so call it off the UI thread.
    pub fn add_paths(&self, paths: &[PathBuf], settings: &Settings) -> usize {
        each!(self, q => q.add_paths(paths, settings))
    }

    pub fn set_settings(&self, settings: &Settings) {
        each!(self, q => q.set_settings(settings))
    }

    pub fn set_edit(&self, id: JobId, trim: Trim, edit: Arc<Edit>) -> bool {
        each!(self, q => q.set_edit(id, trim, Some(edit)))
    }

    pub fn set_trim(&self, id: JobId, trim: Trim) -> bool {
        each!(self, q => q.set_trim(id, trim))
    }

    pub fn reset(&self, ids: &[JobId]) -> usize {
        each!(self, q => q.reset(ids))
    }

    pub fn remove(&self, ids: &[JobId]) -> usize {
        each!(self, q => q.remove(ids))
    }

    pub fn clear_finished(&self) -> usize {
        each!(self, q => q.clear_finished())
    }

    pub fn clear_all(&self) -> usize {
        each!(self, q => q.clear_all())
    }

    pub fn start(&self, settings: &Settings) -> Result<usize, StartError> {
        each!(self, q => q.start(settings))
    }

    pub fn stop(&self) {
        each!(self, q => q.stop())
    }

    /// Learned rate-control factors, for settings.json.
    pub fn calibration(&self) -> BTreeMap<String, f64> {
        match self {
            Backend::Real(q) => q.calibration().snapshot(),
            #[cfg(feature = "selftest")]
            Backend::Fake(_) => BTreeMap::new(),
        }
    }
}

/// Queue calls that can take long run here, in order, on one worker thread: applying
/// settings re-plans every job (tens of ms for thousands of rows), and starting a run checks
/// and creates the output folder (seconds on an unreachable network share).
enum Command {
    Settings(Settings),
    Start(Settings),
}

/// The commands of a batch that still matter, in order: settings followed by anything else
/// are dropped (newer settings replace them, and a start applies its own).
fn coalesce(batch: Vec<Command>) -> Vec<Command> {
    let n = batch.len();
    batch
        .into_iter()
        .enumerate()
        .filter(|(i, c)| !(matches!(c, Command::Settings(_)) && i + 1 < n))
        .map(|(_, c)| c)
        .collect()
}

/// How a [`Worker::start`] went.
pub enum Started {
    Ok(usize),
    Refused(StartError),
    /// The worker thread is gone (it panicked); nothing was started.
    WorkerGone,
}

pub struct Worker {
    tx: Option<Sender<Command>>,
    started: Receiver<Result<usize, StartError>>,
}

impl Worker {
    pub fn new(backend: Backend, ctx: &egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<Command>();
        let (started_tx, started) = mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("queue-commands".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    batch.extend(rx.try_iter());
                    for cmd in coalesce(batch) {
                        match cmd {
                            Command::Settings(s) => backend.set_settings(&s),
                            Command::Start(s) => {
                                let _ = started_tx.send(backend.start(&s));
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            });
        let tx = match spawned {
            Ok(_) => Some(tx),
            Err(e) => {
                log::error!("queue worker thread: {e}");
                None
            }
        };
        Self { tx, started }
    }

    fn send(&self, cmd: Command) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(cmd).is_ok())
    }

    /// Re-plans the queue with these settings, soon.
    pub fn set_settings(&self, settings: &Settings) {
        if !self.send(Command::Settings(settings.clone())) {
            log::error!("the queue worker is gone; settings not applied");
        }
    }

    /// Starts a run; the result comes from [`Worker::start_result`]. False if the worker is
    /// gone (the start then never happens).
    pub fn start(&self, settings: &Settings) -> bool {
        self.send(Command::Start(settings.clone()))
    }

    /// The answer to the last [`Worker::start`], once there is one.
    pub fn start_result(&self) -> Option<Started> {
        match self.started.try_recv() {
            Ok(Ok(n)) => Some(Started::Ok(n)),
            Ok(Err(e)) => Some(Started::Refused(e)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Started::WorkerGone),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_target(mb: f64) -> Settings {
        Settings {
            target_size: mb,
            ..Settings::default()
        }
    }

    fn describe(cmds: &[Command]) -> Vec<String> {
        cmds.iter()
            .map(|c| match c {
                Command::Settings(s) => format!("set {}", s.target_size),
                Command::Start(s) => format!("start {}", s.target_size),
            })
            .collect()
    }

    #[test]
    fn only_the_newest_settings_are_applied_and_starts_keep_their_order() {
        let batch = vec![
            Command::Settings(with_target(8.0)),
            Command::Settings(with_target(10.0)),
            Command::Start(with_target(10.0)),
            Command::Settings(with_target(25.0)),
            Command::Settings(with_target(50.0)),
        ];
        assert_eq!(describe(&coalesce(batch)), ["start 10", "set 50"]);
        assert_eq!(
            describe(&coalesce(vec![Command::Settings(with_target(8.0))])),
            ["set 8"]
        );
        assert!(coalesce(Vec::new()).is_empty());
    }
}
