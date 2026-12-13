//! Command-line video compressor: the GUI's engine and defaults for files and folders.
//!
//! Examples:
//!     vidcomp clip.mp4 -s 10
//!     vidcomp a.mp4 b.mkv -s 50 --lock-res --encoder av1_nvenc
//!     vidcomp folder\ -s 25 --priority 80 --fps 30 -o out\
//!
//! Exit codes: 0 success, 1 some file failed (or an input was not found), 2 usage error or
//! nothing to do, 130 cancelled with Ctrl+C.

mod args;
mod collect;

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use vidcomp_core::{
    Calibration, CancelToken, Config, Error, Settings, Trim, analyze_complexity,
    available_encoders, encode, encoder_by_name, ffmpeg_available, fmt_size, hold_running_marker,
    make_plan, output_path_for, prewarm_tools, probe, save_calibration,
};

use crate::args::Cli;

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_CANCELLED: u8 = 130;

// Rust writes to a Windows console with WriteConsoleW, so non-ASCII file names show
// correctly without touching the console code page (the Python CLI could garble them).
// Write errors (closed pipe) are ignored rather than panicking like println!.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn warn(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn usage_exit(msg: &str) -> ExitCode {
    warn(msg);
    ExitCode::from(EXIT_USAGE)
}

/// State shared by the worker threads.
struct Run<'a> {
    settings: &'a Settings,
    trim: Trim,
    calib: &'a Calibration,
    token: &'a CancelToken,
    dry_run: bool,
    /// Output names already handed out, so parallel jobs never pick the same file. Held
    /// while printing too, which keeps each job's lines whole.
    reserved: Mutex<HashSet<String>>,
    /// Set when detection found that the chosen encoder doesn't work on this machine.
    encoder_missing: AtomicBool,
}

enum Outcome {
    Done,
    Failed,
    /// Cancelled, or stopped because the encoder is missing.
    Stopped,
}

impl Run<'_> {
    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        // Only names are stored; a panic elsewhere can't leave the set inconsistent.
        self.reserved.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn process(&self, path: &Path) -> Outcome {
        let name = path.file_name().map_or_else(
            || path.to_string_lossy().into_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        match self.try_process(path, &name) {
            Ok(()) => Outcome::Done,
            Err(e) if e.is_cancelled() => Outcome::Stopped,
            // A missing encoder is the only thing reported, as when it was checked first.
            Err(_) if !self.encoder_usable() => Outcome::Stopped,
            Err(e) => {
                let _guard = self.lock();
                warn(&format!("  {name}: FAILED - {e}"));
                Outcome::Failed
            }
        }
    }

    /// Waits for encoder detection (started when the program did, and usually finished
    /// while the file was being analysed) and says whether the chosen encoder works here.
    /// If not, the whole run is stopped.
    fn encoder_usable(&self) -> bool {
        if self.encoder_missing.load(Ordering::SeqCst) {
            return false;
        }
        let usable = available_encoders()
            .iter()
            .any(|e| e.name == self.settings.encoder);
        if !usable {
            self.encoder_missing.store(true, Ordering::SeqCst);
            self.token.cancel();
        }
        usable
    }

    fn try_process(&self, path: &Path, name: &str) -> vidcomp_core::Result<()> {
        let s = self.settings;
        let info = probe(path)?;
        let start = self.trim.start.filter(|v| *v != 0.0).unwrap_or(0.0);
        if start >= info.duration {
            // ffmpeg would otherwise fail with an internal error (or encode nothing).
            return Err(Error::Encode(format!(
                "--start ({start:.1}s) is past the end of the video ({:.1}s)",
                info.duration
            )));
        }
        let cx = if s.smart_probe && !self.token.is_cancelled() {
            analyze_complexity(&info, self.trim)
        } else {
            None
        };
        if self.token.is_cancelled() || !self.encoder_usable() {
            return Err(Error::Cancelled);
        }
        let plan = make_plan(&info, s, cx, self.trim);
        let out = {
            let mut reserved = self.lock();
            let out = output_path_for(&info, &plan, s, Some(&mut reserved));
            say(&format!(
                "{name}: {}  ->  {} {}",
                info.describe(),
                plan.summary(),
                plan.quality
            ));
            out
        };
        if self.dry_run {
            return Ok(());
        }

        let mut last: Option<Instant> = None;
        let mut progress = |frac: f64, speed: Option<f64>, stage: &str| {
            if last.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                last = Some(Instant::now());
                let _guard = self.lock();
                say(&format!(
                    "  {name}: {stage} {:5.1}%  {:.1}x",
                    frac * 100.0,
                    speed.unwrap_or(0.0)
                ));
            }
        };
        let r = encode(
            &info,
            &plan,
            s,
            &out,
            self.trim,
            self.calib,
            Some(&mut progress),
            Some(self.token),
        )?;
        let out_name = Path::new(&r.output)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let _guard = self.lock();
        say(&format!(
            "  {name}: done -> {out_name}  {}{}  {:.1}s  {:.1}x{}",
            fmt_size(Some(r.size as f64)),
            share_of_target(r.size, plan.target_bytes),
            r.elapsed,
            r.speed,
            result_notes(r.attempts, r.over_target),
        ));
        Ok(())
    }
}

/// ` (97.8% of target)` when the plan had a size target.
fn share_of_target(size: u64, target: Option<i64>) -> String {
    match target.filter(|t| *t > 0) {
        Some(t) => format!(" ({:.1}% of target)", size as f64 * 100.0 / t as f64),
        None => String::new(),
    }
}

/// Re-encodes and a missed target, which the user should notice.
fn result_notes(attempts: u32, over_target: bool) -> String {
    let mut notes = String::new();
    if attempts > 1 {
        notes.push_str(&format!("  ({attempts} attempts)"));
    }
    if over_target {
        notes.push_str("  (OVER TARGET)");
    }
    notes
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let settings = cli.settings();
    let trim = match cli.trim() {
        Ok(t) => t,
        Err(e) => return usage_exit(&e),
    };

    if !ffmpeg_available() {
        return usage_exit("ffmpeg/ffprobe not found on PATH");
    }
    // Lets the uninstaller see that the program is in use.
    hold_running_marker();
    // Later ffmpeg/ffprobe starts are much faster once these exist; made in the background.
    prewarm_tools();
    let collected = collect::collect(&cli.inputs);
    for p in &collected.missing {
        warn(&format!("not found: {}", p.display()));
    }
    let files = collected.files;
    if files.is_empty() {
        return usage_exit("no input files");
    }
    let encoder_missing = || {
        usage_exit(&format!(
            "encoder {} is not available on this machine",
            settings.encoder
        ))
    };
    if encoder_by_name(&settings.encoder).is_none() {
        return encoder_missing();
    }
    // Finding out which encoders work takes a second of test encodes. It runs while the
    // first files are probed and analysed; each file waits for the answer before anything
    // is printed or encoded (see `Run::encoder_usable`).
    let detection = thread::Builder::new()
        .name("vidcomp-detect".into())
        .spawn(|| drop(available_encoders()));
    if detection.is_err()
        && !available_encoders()
            .iter()
            .any(|e| e.name == settings.encoder)
    {
        return encoder_missing();
    }

    // Shared with the GUI: only the learned calibration is read here, never its settings.
    let calib = Calibration::with_saved(&Config::load().calibration);
    let token = CancelToken::new();
    let announced = AtomicBool::new(false);
    let handler_token = token.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        if !announced.swap(true, Ordering::SeqCst) {
            warn("cancelling...");
        }
        handler_token.cancel();
    }) {
        warn(&format!("warning: Ctrl+C handling unavailable: {e}"));
    }

    let run = Run {
        settings: &settings,
        trim,
        calib: &calib,
        token: &token,
        dry_run: cli.dry_run,
        reserved: Mutex::default(),
        encoder_missing: AtomicBool::new(false),
    };
    let t0 = Instant::now();
    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let worker = || {
        while !token.is_cancelled() {
            let Some(path) = files.get(next.fetch_add(1, Ordering::SeqCst)) else {
                break;
            };
            if let Outcome::Failed = run.process(path) {
                failed.fetch_add(1, Ordering::SeqCst);
            }
            // Cancelled files need no counting: the token says it all.
        }
    };
    thread::scope(|scope| {
        let wanted = args::workers(&settings).min(files.len());
        let spawned = (0..wanted)
            .filter(|_| thread::Builder::new().spawn_scoped(scope, worker).is_ok())
            .count();
        if spawned == 0 {
            worker();
        }
    });

    if run.encoder_missing.load(Ordering::SeqCst) {
        return encoder_missing();
    }
    if token.is_cancelled() {
        warn(&format!(
            "cancelled after {:.1}s",
            t0.elapsed().as_secs_f64()
        ));
    } else {
        say(&format!("all done in {:.1}s", t0.elapsed().as_secs_f64()));
    }
    if !cli.dry_run {
        // Remember how much each encoder over/undershoots (even after a cancel: finished
        // files measured real results).
        if let Err(e) = save_calibration(&calib) {
            warn(&format!("warning: could not save calibration: {e}"));
        }
    }

    if token.is_cancelled() {
        ExitCode::from(EXIT_CANCELLED)
    } else if failed.load(Ordering::SeqCst) > 0 || !collected.missing.is_empty() {
        ExitCode::from(EXIT_FAILED)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_line_parts() {
        assert_eq!(
            share_of_target(9_780_000, Some(10_000_000)),
            " (97.8% of target)"
        );
        assert_eq!(share_of_target(5, None), "");
        assert_eq!(share_of_target(5, Some(0)), "");
        assert_eq!(result_notes(1, false), "");
        assert_eq!(result_notes(2, false), "  (2 attempts)");
        assert_eq!(result_notes(3, true), "  (3 attempts)  (OVER TARGET)");
    }
}
