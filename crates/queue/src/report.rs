//! What the queue reports about a run: start errors, live totals and the final summary.

use std::fmt;
use std::io;
use std::time::Duration;

use vidcomp_core::{fmt_dur, fmt_size};

/// Why [`crate::Queue::start`] didn't start. `Display` gives the Python status text.
#[derive(Debug)]
pub enum StartError {
    /// A run is already active.
    AlreadyRunning,
    /// No ready, analysing or cancelled jobs, and none done either.
    NothingToDo,
    /// Every startable job is already done (reset them to compress again).
    AllDone,
    /// The configured output folder doesn't exist and couldn't be created.
    OutputDir { path: String, source: io::Error },
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::AlreadyRunning => f.write_str("Compression is already running."),
            StartError::NothingToDo => f.write_str("Nothing to compress - add some videos first."),
            StartError::AllDone => {
                f.write_str("Everything is done. Right-click → Reset to compress again.")
            }
            StartError::OutputDir { source, .. } => {
                write!(f, "Can't create output folder:\n{source}")
            }
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StartError::OutputDir { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Live totals of the active run (Python `_update_overall`).
#[derive(Debug, Clone, PartialEq)]
pub struct Overall {
    /// 0..1, weighted by each job's output duration.
    pub fraction: f64,
    /// Jobs encoding right now.
    pub active: usize,
    /// Jobs done, failed or cancelled.
    pub finished: usize,
    /// Jobs in the run.
    pub total: usize,
    /// Sum of the encoding jobs' speeds (multiple of realtime), if any reported one.
    pub speed: Option<f64>,
    /// Estimated seconds left, once more than 3% is done.
    pub eta: Option<f64>,
    /// Seconds since the run started.
    pub elapsed: f64,
    /// `(sessions, utilisation %)` of the NVIDIA encoder measured 0.3 s after the start,
    /// before our own encodes begin; `None` until measured or without nvidia-smi.
    pub encoder_busy: Option<(u32, u32)>,
}

impl Overall {
    /// Another app (OBS replay buffer, ShadowPlay...) was already using the GPU encoder
    /// noticeably when the run started.
    pub fn encoder_shared(&self) -> bool {
        self.encoder_busy
            .is_some_and(|(sessions, util)| sessions > 0 && util >= 10)
    }

    /// The Python status-bar text, e.g. `Compressing 2/5  ·  7.3x realtime  ·  ~1:20 left`.
    pub fn message(&self) -> String {
        let mut msg = format!("Compressing {}/{}", self.finished + self.active, self.total);
        if let Some(speed) = self.speed {
            msg.push_str(&format!("  ·  {speed:.1}x realtime"));
        }
        if let Some(eta) = self.eta {
            msg.push_str(&format!("  ·  ~{} left", fmt_dur(eta)));
        }
        if let (true, Some((_, util))) = (self.encoder_shared(), self.encoder_busy) {
            msg.push_str(&format!(
                "  ·  ⚠ another app (OBS replay buffer?) is using {util}% of the GPU encoder \
                 - stop it for faster compression"
            ));
        }
        msg
    }
}

/// Outcome of a finished run (Python `_on_run_finished`), delivered once through
/// [`crate::Queue::take_run_summary`].
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    /// Jobs in the run.
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    pub cancelled: usize,
    /// Source size of the done jobs.
    pub source_bytes: u64,
    /// Output size of the done jobs that wrote a file (skipped files don't count).
    pub output_bytes: u64,
    pub elapsed: Duration,
    /// Output of the first done job, for "open folder when done".
    pub first_output: Option<String>,
}

impl RunSummary {
    /// Everything finished fine: fill the overall progress bar.
    pub fn all_succeeded(&self) -> bool {
        self.done > 0 && self.failed == 0 && self.cancelled == 0
    }

    /// Something was compressed and the user didn't stop it: play the sound and/or open
    /// the output folder (failures don't prevent this, as in the Python app).
    pub fn should_announce(&self) -> bool {
        self.done > 0 && self.cancelled == 0
    }

    /// The Python status-bar text, e.g. `Finished 3 files in 0:42  ·  120 MB → 28.1 MB`.
    pub fn message(&self) -> String {
        let plural = if self.done == 1 { "" } else { "s" };
        let mut msg = format!(
            "Finished {} file{plural} in {}",
            self.done,
            fmt_dur(self.elapsed.as_secs_f64())
        );
        if self.done > 0 {
            msg.push_str(&format!(
                "  ·  {} → {}",
                fmt_size(Some(self.source_bytes as f64)),
                fmt_size(Some(self.output_bytes as f64))
            ));
        }
        if self.failed > 0 {
            msg.push_str(&format!(
                "  ·  {} failed (hover the row for details)",
                self.failed
            ));
        }
        if self.cancelled > 0 {
            msg.push_str(&format!("  ·  {} cancelled", self.cancelled));
        }
        msg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages() {
        let o = Overall {
            fraction: 0.5,
            active: 1,
            finished: 1,
            total: 4,
            speed: Some(7.25),
            eta: Some(80.0),
            elapsed: 80.0,
            encoder_busy: Some((1, 37)),
        };
        assert!(o.encoder_shared());
        assert_eq!(
            o.message(),
            "Compressing 2/4  ·  7.2x realtime  ·  ~1:20 left  ·  ⚠ another app (OBS replay \
             buffer?) is using 37% of the GPU encoder - stop it for faster compression"
        );
        let quiet = Overall {
            speed: None,
            eta: None,
            encoder_busy: Some((0, 50)),
            ..o
        };
        assert_eq!(quiet.message(), "Compressing 2/4");

        let s = RunSummary {
            total: 3,
            done: 1,
            failed: 1,
            cancelled: 1,
            source_bytes: 10_000_000,
            output_bytes: 1_000_000,
            elapsed: Duration::from_secs(65),
            first_output: None,
        };
        assert!(!s.all_succeeded() && !s.should_announce());
        assert!(s.message().starts_with("Finished 1 file in 1:05  ·  "));
        assert!(
            s.message()
                .ends_with("  ·  1 failed (hover the row for details)  ·  1 cancelled")
        );
        assert_eq!(
            StartError::AllDone.to_string(),
            "Everything is done. Right-click → Reset to compress again."
        );
    }
}
