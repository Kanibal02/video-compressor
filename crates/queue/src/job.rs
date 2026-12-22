//! One row of the queue: the internal job record and the cheap read-only view the UI gets.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use vidcomp_core::{
    Action, CancelToken, Edit, EncodeResult, MediaInfo, Plan, Settings, Trim, fmt_dur, fmt_size,
    make_edit_plan,
};

/// Identifies a job for the lifetime of a [`crate::Queue`]; never reused.
pub type JobId = u64;

/// Where a job is in its life. Same states as the Python GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobStatus {
    /// Waiting for ffprobe.
    Analysing,
    Ready,
    /// Part of the active run, waiting for a worker.
    Queued,
    Encoding,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    /// The Python status string (`"analysing"`, `"ready"`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Analysing => "analysing",
            JobStatus::Ready => "ready",
            JobStatus::Queued => "queued",
            JobStatus::Encoding => "encoding",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }

    /// Picked up by [`crate::Queue::start`]. Failed jobs need a reset first.
    pub fn can_start(self) -> bool {
        matches!(
            self,
            JobStatus::Ready | JobStatus::Analysing | JobStatus::Cancelled
        )
    }

    /// Owned by the active run: can't be removed, trimmed or reset.
    pub fn is_busy(self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::Encoding)
    }

    /// Done, failed or cancelled: can be reset, and is removed by "clear finished".
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            JobStatus::Done | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Internal, mutable job record (lives inside the queue's lock).
pub(crate) struct Job {
    pub id: JobId,
    pub path: Arc<Path>,
    /// Lower-cased normalised path, for spotting duplicates.
    pub key: String,
    pub name: Arc<str>,
    pub info: Option<Arc<MediaInfo>>,
    pub complexity: Option<f64>,
    /// ffprobe finished (successfully or not).
    pub analysed: bool,
    /// Complexity probes queued or running. Above zero is Python's `probing_complexity`.
    pub probes_pending: u32,
    /// Bumped whenever the trim changes, so a probe of the old range can't overwrite
    /// the complexity of the new one.
    pub probe_gen: u64,
    pub trim: Trim,
    /// What the cut editor changed besides the trim.
    pub edit: Arc<Edit>,
    pub status: JobStatus,
    pub progress: f64,
    pub speed: Option<f64>,
    pub stage: Arc<str>,
    pub plan: Option<Arc<Plan>>,
    pub result: Option<Arc<EncodeResult>>,
    pub error: Arc<str>,
    pub output: Arc<str>,
    pub token: Option<CancelToken>,
    pub started: Option<Instant>,
    /// Belongs to the active run, so it shows the plan made with the run's settings.
    pub in_run: bool,
}

impl Job {
    pub fn new(id: JobId, path: Arc<Path>, key: String) -> Self {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            id,
            path,
            key,
            name: name.into(),
            info: None,
            complexity: None,
            analysed: false,
            probes_pending: 0,
            probe_gen: 0,
            trim: Trim::NONE,
            edit: Arc::default(),
            status: JobStatus::Analysing,
            progress: 0.0,
            speed: None,
            stage: "".into(),
            plan: None,
            result: None,
            error: "".into(),
            output: "".into(),
            token: None,
            started: None,
            in_run: false,
        }
    }

    /// The planning part of Python's `_refresh_job`: waiting jobs (and jobs without a plan)
    /// are replanned with `s`, using the complexity only when smart probing is on. Finished
    /// and encoding jobs keep the plan they ran with.
    pub fn refresh_plan(&mut self, s: &Settings) {
        if !self.wants_plan() {
            return;
        }
        let Some(info) = &self.info else { return };
        let cx = if s.smart_probe { self.complexity } else { None };
        self.plan = Some(Arc::new(make_edit_plan(info, s, cx, self.trim, &self.edit)));
    }

    /// Whether [`refresh_plan`](Self::refresh_plan) would make a new plan for this job.
    pub fn wants_plan(&self) -> bool {
        if self.info.is_none() || (self.status == JobStatus::Failed && self.result.is_none()) {
            return false;
        }
        let waiting = matches!(
            self.status,
            JobStatus::Ready | JobStatus::Queued | JobStatus::Analysing
        );
        waiting || self.plan.is_none()
    }

    /// How hard the content is to compress doesn't matter to a job that keeps the quality:
    /// "Cut only" copies the streams, and with effects there is no size to aim for.
    pub fn uses_complexity(&self) -> bool {
        !self.edit.lossless
    }

    /// Seconds this job contributes to the overall progress bar.
    pub fn weight(&self) -> f64 {
        match (&self.plan, &self.info) {
            (Some(p), _) => p.duration,
            (None, Some(i)) => i.duration,
            (None, None) => 1.0,
        }
    }

    pub fn view(&self) -> JobView {
        JobView {
            id: self.id,
            path: Arc::clone(&self.path),
            name: Arc::clone(&self.name),
            status: self.status,
            info: self.info.clone(),
            complexity: self.complexity,
            probing_complexity: self.probes_pending > 0,
            trim: self.trim,
            edit: Arc::clone(&self.edit),
            plan: self.plan.clone(),
            progress: self.progress,
            speed: self.speed,
            stage: Arc::clone(&self.stage),
            result: self.result.clone(),
            error: Arc::clone(&self.error),
            output: Arc::clone(&self.output),
            in_run: self.in_run,
            started: self.started,
        }
    }
}

/// A read-only copy of one row. Cloning is cheap: the big parts are behind `Arc`.
#[derive(Debug, Clone)]
pub struct JobView {
    pub id: JobId,
    pub path: Arc<Path>,
    /// File name shown in the row.
    pub name: Arc<str>,
    pub status: JobStatus,
    /// ffprobe result, once analysed.
    pub info: Option<Arc<MediaInfo>>,
    /// Content complexity (bits/pixel/frame) once measured.
    pub complexity: Option<f64>,
    pub probing_complexity: bool,
    pub trim: Trim,
    /// What the cut editor changed besides the trim.
    pub edit: Arc<Edit>,
    /// What will happen (idle jobs: current settings; jobs in the active run: the run's
    /// settings; finished jobs: the plan they ran with).
    pub plan: Option<Arc<Plan>>,
    /// 0..1 while encoding.
    pub progress: f64,
    /// Encoding speed as a multiple of realtime.
    pub speed: Option<f64>,
    /// Encode stage, e.g. `Encoding`, `Pass 1/2`, `Analysing`.
    pub stage: Arc<str>,
    pub result: Option<Arc<EncodeResult>>,
    /// Why the job failed (ffmpeg's message), empty otherwise.
    pub error: Arc<str>,
    /// Output path chosen when encoding started.
    pub output: Arc<str>,
    /// Part of the active run.
    pub in_run: bool,
    /// When encoding started.
    pub started: Option<Instant>,
}

impl JobView {
    /// "Set trim" is offered for analysed jobs that the run doesn't own.
    pub fn can_trim(&self) -> bool {
        self.info.is_some() && !self.status.is_busy()
    }

    /// "Reset to ready (compress again)" applies.
    pub fn can_reset(&self) -> bool {
        self.status.is_finished()
    }

    pub fn can_remove(&self) -> bool {
        !self.status.is_busy()
    }

    /// Text of the progress cell, as in the Python GUI.
    pub fn progress_label(&self) -> String {
        match self.status {
            JobStatus::Encoding => {
                let speed = match self.speed {
                    Some(sp) if sp != 0.0 => format!(" · {sp:.1}x"),
                    _ => String::new(),
                };
                format!("{} {:.0}%{speed}", self.stage, self.progress * 100.0)
            }
            JobStatus::Done => "Done".into(),
            JobStatus::Failed => "Failed".into(),
            JobStatus::Cancelled => "Cancelled".into(),
            JobStatus::Analysing => "Analysing...".into(),
            _ if self.probing_complexity => "Analysing...".into(),
            JobStatus::Queued => "Queued".into(),
            JobStatus::Ready => "Ready".into(),
        }
    }

    /// Text of the plan cell, e.g. `720p30 · 1.8 Mbps · Good`.
    pub fn plan_label(&self) -> String {
        match &self.plan {
            Some(p) => {
                let mut txt = p.summary();
                if !p.quality.is_empty() && p.action == Action::Encode {
                    txt.push_str(" · ");
                    txt.push_str(&p.quality);
                }
                if self.probing_complexity {
                    txt.push_str("  (analysing...)");
                }
                txt
            }
            None if self.status == JobStatus::Failed => "-".into(),
            None => String::new(),
        }
    }

    /// Text of the trim cell: `-`, or e.g. `0:05-1:20` / `0:05-end`.
    pub fn trim_label(&self) -> String {
        if self.trim == Trim::NONE {
            return "-".into();
        }
        let a = fmt_dur(self.trim.start.unwrap_or(0.0));
        let b = match self.trim.end.filter(|e| *e != 0.0) {
            Some(e) => fmt_dur(e),
            None => "end".into(),
        };
        format!("{a}-{b}")
    }

    /// Text of the result cell: size and speed, `skipped`, `... (copied)`, `... (cut)` or
    /// `error`.
    pub fn result_label(&self) -> String {
        match (self.status, &self.result) {
            (JobStatus::Done, Some(r)) => {
                let size = fmt_size(Some(r.size as f64));
                match self.plan.as_ref().map(|p| p.action) {
                    Some(Action::Skip) => "skipped".into(),
                    Some(Action::Copy) => format!("{size} (copied)"),
                    Some(Action::Cut) => format!("{size} (cut)"),
                    _ => format!("{size} · {:.1}x", r.speed),
                }
            }
            (JobStatus::Failed, _) => "error".into(),
            _ => String::new(),
        }
    }
}
