//! UI-independent job queue: adds files, analyses them, plans and runs encodes in parallel.
//!
//! This is the non-widget logic of the app (it was part of the GUI in the 1.x Python
//! version): the job list and its
//! lifecycle (`analysing → ready → queued → encoding → done | failed | cancelled`), the
//! background analysis (ffprobe + content-complexity probe, two at a time), planning with the
//! current settings, runs with settings frozen at start, parallel encoding, cancellation
//! and the end-of-run summary.
//!
//! Threads and channels only, no async runtime and no UI types. The UI talks to a
//! [`Queue`] handle:
//! - mutations ([`Queue::add_paths`], [`Queue::set_settings`], [`Queue::set_trim`],
//!   [`Queue::start`], [`Queue::stop`], ...) are quick, non-blocking calls;
//! - state is read through [`Queue::snapshot`] (rows as [`JobView`]s, big parts behind
//!   `Arc`), [`Queue::overall`] and [`Queue::take_run_summary`];
//! - [`Queue::revision`] changes whenever anything changed, and the optional [`Notify`]
//!   callback fires (from a background thread, immediately for status changes and at most
//!   ~10 times a second for progress) so the UI can schedule a repaint.
//!
//! # Wiring it into a UI
//!
//! Immediate-mode (egui-style): pass `notify = Arc::new(move || ctx.request_repaint())`.
//! Each frame, `let rev = queue.revision(); if rev != self.rev { self.rows = queue.snapshot();
//! self.rev = rev; }`, draw from `self.rows` (labels via [`JobView::progress_label`] etc.),
//! show `queue.overall().map(|o| o.message())` in the status bar, and
//! `if let Some(s) = queue.take_run_summary() { ... }` to show the final message, play the
//! sound and save `queue.calibration()`. Button handlers call the mutation methods directly.
//!
//! Message-driven (Elm/iced-style): make `notify` send a `Message::QueueChanged` through the
//! toolkit's channel/proxy (coalescing duplicates is fine: the queue already coalesces).
//! In `update(Message::QueueChanged)`, refresh the snapshot/overall the same way and handle
//! the summary; user actions map to the mutation methods.
//!
//! In both cases: the callback must not hold a strong [`Queue`] (use [`Queue::downgrade`]),
//! settings changes go through [`Queue::set_settings`] (debouncing is the UI's choice), and
//! saving settings/calibration is the UI's job. Encoder detection runs in the background;
//! [`Queue::encoders`] is `None` until it is done, then use [`fallback_encoder`] and
//! [`preferred_encoder`] for the settings UI.

mod helpers;
mod job;
mod notify;
mod paths;
mod queue;
mod report;

pub use helpers::{fallback_encoder, preferred_encoder, trim_from_text};
pub use job::{JobId, JobStatus, JobView};
pub use notify::Notify;
pub use paths::collect_video_files;
pub use queue::{Queue, WeakQueue};
pub use report::{Overall, RunSummary, StartError};
