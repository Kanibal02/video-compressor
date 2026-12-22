//! Running ffmpeg: progress parsing, cancellation and the full encode with retries.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::calibration::Calibration;
use crate::command::{build_commands, use_gpu_decode};
use crate::cutonly;
use crate::edit::{Edit, Span, segments};
use crate::editcmd;
use crate::encoders::Family;
use crate::error::{Error, Result};
use crate::partfile::{self, PartFile};
use crate::plan::{Action, Plan, Trim};
use crate::probe::MediaInfo;
use crate::pyfmt::{last_chars, py_int, py_min, py_strip};
use crate::rate::{self, SizeModel};
use crate::settings::{Multipass, Settings};
use crate::tools;

/// Progress callback: `(fraction 0..1, speed as a multiple of realtime if known, stage)`.
/// Stage is e.g. `"Encoding"`, `"Pass 1/2"`, `"Encoding (retry 2/3)"`.
pub type ProgressFn<'a> = dyn FnMut(f64, Option<f64>, &str) + 'a;

#[derive(Default)]
struct TokenInner {
    cancelled: AtomicBool,
    next_id: AtomicU64,
    procs: Mutex<Vec<(u64, Arc<tools::Child>)>>,
}

/// Cancels running work from another thread: [`CancelToken::cancel`] kills every ffmpeg
/// started with this token and makes [`encode`] / [`run_ffmpeg`] return
/// [`Error::Cancelled`]. Clones share the same state.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<TokenInner>,
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Sets the flag and kills the processes currently running under this token.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        for (_, child) in self.procs().iter() {
            let _ = child.kill();
        }
    }

    fn procs(&self) -> std::sync::MutexGuard<'_, Vec<(u64, Arc<tools::Child>)>> {
        self.inner.procs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Tracks `child` until the returned guard drops. Kills it at once if already cancelled
    /// (the flag is set before `cancel` takes the lock, so no process slips through).
    fn register(&self, child: Arc<tools::Child>) -> Registration<'_> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.procs().push((id, Arc::clone(&child)));
        if self.is_cancelled() {
            let _ = child.kill();
        }
        Registration { token: self, id }
    }
}

struct Registration<'a> {
    token: &'a CancelToken,
    id: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.token.procs().retain(|(id, _)| *id != self.id);
    }
}

/// ffmpeg's `-progress` output: `out_time_us`/`out_time_ms` (both microseconds) set the
/// position, `progress=` ends a block.
enum ProgressLine {
    OutTime(f64),
    Report,
    Other,
}

fn parse_progress_line(raw: &[u8]) -> ProgressLine {
    let text = String::from_utf8_lossy(raw);
    let line = py_strip(&text);
    let (key, val) = line.split_once('=').unwrap_or((line, ""));
    match key {
        "out_time_us" | "out_time_ms" => match py_int(val) {
            Some(us) => ProgressLine::OutTime(us as f64 / 1_000_000.0),
            None => ProgressLine::Other,
        },
        "progress" => ProgressLine::Report,
        _ => ProgressLine::Other,
    }
}

/// Runs one ffmpeg command (`cmd[0]` is the executable) that writes `-progress pipe:1`,
/// reporting progress through `cb`. On failure the error holds the tail of ffmpeg's error
/// output. `duration` is the expected output length in seconds; `cwd` the working
/// directory (2-pass log files go there).
pub fn run_ffmpeg(
    cmd: &[String],
    duration: f64,
    mut cb: Option<&mut ProgressFn<'_>>,
    token: Option<&CancelToken>,
    low_priority: bool,
    cwd: Option<&Path>,
    stage: &str,
) -> Result<()> {
    let (program, args) = cmd
        .split_first()
        .ok_or_else(|| Error::Encode("empty ffmpeg command".into()))?;
    let mut command = tools::command(program, low_priority);
    command.args(args);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let child = Arc::new(command.spawn()?);
    let _registration = token.map(|t| t.register(Arc::clone(&child)));

    // Drain stderr on its own thread (keeping the last 40 lines) so neither pipe can fill
    // up and block ffmpeg.
    let err_lines: Arc<Mutex<VecDeque<String>>> = Arc::default();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    if let Some(stderr) = child.take_stderr() {
        let lines = Arc::clone(&err_lines);
        thread::spawn(move || {
            for raw in BufReader::new(stderr).split(b'\n') {
                let Ok(raw) = raw else { break };
                let line = String::from_utf8_lossy(&raw)
                    .trim_end_matches(crate::pyfmt::py_isspace)
                    .to_string();
                let mut l = lines.lock().unwrap_or_else(|e| e.into_inner());
                l.push_back(line);
                while l.len() > 40 {
                    l.pop_front();
                }
            }
            let _ = done_tx.send(());
        });
    } else {
        drop(done_tx);
    }

    let t0 = Instant::now();
    let mut out_t = 0.0;
    if let Some(stdout) = child.take_stdout() {
        for raw in BufReader::new(stdout).split(b'\n') {
            let Ok(raw) = raw else { break };
            match parse_progress_line(&raw) {
                ProgressLine::OutTime(t) => out_t = t,
                ProgressLine::Report => {
                    if let Some(cb) = cb.as_deref_mut() {
                        let wall = t0.elapsed().as_secs_f64();
                        let speed = (wall > 0.5 && out_t > 0.0).then(|| out_t / wall);
                        let frac = if duration != 0.0 {
                            py_min(1.0, out_t / duration)
                        } else {
                            0.0
                        };
                        cb(frac, speed, stage);
                    }
                }
                ProgressLine::Other => {}
            }
        }
    }
    let status = child.wait()?;
    // Python waits up to 2 s for the stderr reader; something else holding the pipe open
    // must not hang us.
    let _ = done_rx.recv_timeout(Duration::from_secs(2));

    if token.is_some_and(CancelToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    if !status.success() {
        let lines = err_lines.lock().unwrap_or_else(|e| e.into_inner());
        let joined = lines
            .iter()
            .filter(|l| !py_strip(l).is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let msg = last_chars(&joined, 1500);
        return Err(Error::Encode(if msg.is_empty() {
            format!("ffmpeg exited with code {}", tools::exit_code(status))
        } else {
            msg.to_string()
        }));
    }
    Ok(())
}

/// Outcome of [`encode`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EncodeResult {
    /// Final output path; empty for a skipped file.
    pub output: String,
    /// Output size in bytes (the source size for copy/skip).
    pub size: u64,
    /// Encode attempts made (0 for copy/skip).
    pub attempts: u32,
    /// Seconds.
    pub elapsed: f64,
    /// Seconds of video encoded per wall-clock second.
    pub speed: f64,
    /// Still bigger than the target after all attempts.
    pub over_target: bool,
    /// NVDEC couldn't decode the file and it was redone with CPU decoding.
    pub gpu_fallback: bool,
    /// Video kbps asked of the encoder on the last attempt (the plan's `video_kbps` is the
    /// nominal rate; this is what the size model and calibration made of it). `None` for
    /// copy/skip and quality mode.
    pub requested_kbps: Option<f64>,
}

/// `path` made absolute against the current directory. ffmpeg runs inside a temp folder
/// (for the 2-pass logs), where a relative path would point somewhere else entirely.
fn absolute(path: &str) -> Result<String> {
    if Path::new(path).is_absolute() {
        return Ok(path.to_string());
    }
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// Encodes (or copies/skips, per `plan.action`) `info` to `out_path`. Writes to a `.part`
/// file next to the output and renames it into place at the end.
///
/// With a size target the video bitrate requested is not `plan.video_kbps` (the nominal
/// rate shown to the user) but what a byte model of the output leaves for video at
/// `target x (1 - safety_margin)`: audio, measured container overhead and NVENC's start-up
/// overshoot are subtracted, and the result is divided by the encoder's learned factor in
/// `calib` (see [`Calibration`]). The result is checked and, if it overshot, re-encoded
/// with a lower bitrate (up to `max_attempts`); an undershoot is never re-encoded.
///
/// When every NVENC session is taken (other apps, parallel jobs) the same command is
/// retried for about 30 s before failing. NVDEC decode failures fall back to CPU decoding,
/// and NVENC features a GPU rejects are turned off, instead of failing the file.
///
/// Relative paths are resolved against the current directory. The `.part` file is claimed
/// exclusively: if another encode (in this process or another) is already writing to
/// `out_path`, or `out_path` exists and `s.overwrite` is off, the first free
/// `stem (N).ext` is used instead. [`EncodeResult::output`] is the absolute path actually
/// written.
#[allow(clippy::too_many_arguments)]
pub fn encode(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    out_path: &str,
    trim: Trim,
    calib: &Calibration,
    cb: Option<&mut ProgressFn<'_>>,
    token: Option<&CancelToken>,
) -> Result<EncodeResult> {
    let edit = Edit::default();
    encode_edit(info, plan, s, out_path, trim, &edit, calib, cb, token)
}

/// Like [`encode`] for a job with an [`Edit`]: cuts, effects and "Cut only". `plan` must
/// come from [`crate::make_edit_plan`] with the same `trim` and `edit`. With an empty edit
/// this is exactly [`encode`]. Fails when nothing of the video is kept.
#[allow(clippy::too_many_arguments)]
pub fn encode_edit(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    out_path: &str,
    trim: Trim,
    edit: &Edit,
    calib: &Calibration,
    mut cb: Option<&mut ProgressFn<'_>>,
    token: Option<&CancelToken>,
) -> Result<EncodeResult> {
    let t0 = Instant::now();
    let src = absolute(&info.path)?;
    let out_path = absolute(out_path)?;
    let abs_info;
    let info = if src == info.path {
        info
    } else {
        abs_info = MediaInfo {
            path: src,
            ..info.clone()
        };
        &abs_info
    };
    let segs = if edit.is_empty() {
        Vec::new()
    } else {
        segments(info, trim, edit)
    };
    if !edit.is_empty() && segs.is_empty() {
        return Err(Error::Encode(
            "Nothing is left of this video: the cuts remove all of it. Bring a part back in \
             the editor."
                .into(),
        ));
    }
    // One part and no effects is a plain trim, which the normal commands handle.
    let (trim, build_edit) = match segs.as_slice() {
        [] => (trim, false),
        [one] if !edit.has_effects() => (part_trim(info, *one), false),
        _ => (trim, true),
    };
    if let Some(dir) = Path::new(&out_path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    if plan.action == Action::Skip {
        return Ok(EncodeResult {
            output: String::new(),
            size: info.size,
            attempts: 0,
            elapsed: 0.0,
            speed: 0.0,
            over_target: false,
            gpu_fallback: false,
            requested_kbps: None,
        });
    }
    let (out_path, mut part) = partfile::claim(&out_path, s.overwrite)?;

    if plan.action == Action::Copy {
        copy_into(Path::new(&info.path), &mut part)?;
        part.finish(Path::new(&out_path))?;
        return Ok(EncodeResult {
            output: out_path,
            size: info.size,
            attempts: 0,
            elapsed: 0.0,
            speed: 0.0,
            over_target: false,
            gpu_fallback: false,
            requested_kbps: None,
        });
    }

    if plan.action == Action::Cut {
        let mut dir = tempfile::Builder::new();
        dir.prefix("vidcomp_");
        // Next to the output: the parts are as big as it, too much for a small system drive.
        let work = match Path::new(&out_path).parent() {
            Some(parent) => dir.tempdir_in(parent)?,
            None => dir.tempdir()?,
        };
        let tmp_out = part.path().to_string_lossy().into_owned();
        cutonly::cut(info, s, &segs, &tmp_out, work.path(), cb, token)?;
        let size = std::fs::metadata(&tmp_out)?.len();
        part.finish(Path::new(&out_path))?;
        let elapsed = t0.elapsed().as_secs_f64();
        return Ok(EncodeResult {
            output: out_path,
            size,
            attempts: 1,
            elapsed,
            speed: if elapsed > 0.0 {
                plan.duration / elapsed
            } else {
                0.0
            },
            over_target: false,
            gpu_fallback: false,
            requested_kbps: None,
        });
    }

    let mut s = crate::apply_turbo(&editcmd::effective_settings(info, s, segs.len(), edit));
    let enc = s.encoder_spec();
    let tmp_out = part.path().to_string_lossy().into_owned();
    // Removed when dropped, on success and on every error path.
    let work = tempfile::Builder::new().prefix("vidcomp_").tempdir()?;
    let mut gpu = use_gpu_decode(info, &s, enc);
    let mut gpu_fallback = false;
    let mut vulkan = build_edit;
    let pics = if build_edit {
        editcmd::draw_texts(info, plan, &s, &segs, edit, work.path())?
    } else {
        Vec::new()
    };
    let target = plan.target_bytes.filter(|t| *t != 0);
    let model = SizeModel::new(plan, &s, enc);
    let mut vk = plan.video_kbps;
    if let (Some(tb), Some(v)) = (target, vk) {
        let factor = calib.get(&Calibration::key(&s));
        vk = Some(rate::first_request(&model, tb, s.safety_margin, v, factor));
    }
    let attempts: u32 = if target.is_some() {
        u32::try_from(s.max_attempts.max(1)).unwrap_or(u32::MAX)
    } else {
        1
    };
    let mut size: u64 = 0;
    let mut attempt: u32 = 0;

    for a in 1..=attempts {
        attempt = a;
        let mut busy_waits = BUSY_WAITS.iter();
        loop {
            let cmds = if build_edit {
                let built = editcmd::build_edit_commands(
                    info,
                    plan,
                    &s,
                    &tmp_out,
                    &segs,
                    edit,
                    &pics,
                    vk,
                    Some(gpu),
                    vulkan && !NO_VULKAN.load(Ordering::Relaxed),
                );
                vulkan = built.vulkan;
                for (name, bytes) in &built.files {
                    std::fs::write(work.path().join(name), bytes)?;
                }
                built.cmds
            } else {
                build_commands(info, plan, &s, &tmp_out, trim, vk, Some(gpu))
            };
            let msg = match run_commands(
                &cmds,
                plan.duration,
                cb.as_deref_mut(),
                token,
                &s,
                work.path(),
                a,
                attempts,
            ) {
                Ok(()) => break,
                Err(Error::Encode(msg)) => msg,
                Err(e) => return Err(e),
            };
            // No usable Vulkan here (no driver, an ffmpeg without libplacebo): not again in
            // this session either. The CPU draws the same, only slower.
            if vulkan && (msg.contains("libplacebo") || msg.to_lowercase().contains("vulkan")) {
                NO_VULKAN.store(true, Ordering::Relaxed);
                continue;
            }
            let failure = if enc.family == Family::Nvenc {
                classify_nvenc_failure(&msg)
            } else {
                NvencFailure::Other
            };
            match failure {
                NvencFailure::Busy => match busy_waits.next() {
                    Some(&wait) => {
                        if let Some(cb) = cb.as_deref_mut() {
                            cb(0.0, None, "Waiting for a free GPU encoder");
                        }
                        sleep_unless_cancelled(wait, token)?;
                    }
                    None => return Err(Error::Encode(busy_message(msg))),
                },
                // Stripping features first: decoding on the CPU can't fix the encoder.
                NvencFailure::Unsupported if strip_nvenc_feature(&mut s) => {}
                NvencFailure::Unsupported | NvencFailure::Other if gpu => {
                    // NVDEC can't handle this file - redo on CPU decode
                    gpu = false;
                    gpu_fallback = true;
                }
                // Last resort for unrecognised errors, as before: older GPUs reject some
                // features (e.g. temporal AQ on HEVC) with messages that vary by driver.
                NvencFailure::Other if strip_nvenc_feature(&mut s) => {}
                // The GPU's memory ran out, say, which not every message puts down to Vulkan.
                NvencFailure::Unsupported | NvencFailure::Other if vulkan => vulkan = false,
                NvencFailure::Unsupported | NvencFailure::Other => {
                    return Err(Error::Encode(msg));
                }
            }
        }
        size = std::fs::metadata(&tmp_out)?.len();
        // Learned from the first attempt only: a retry re-measures the same content and
        // would count it twice.
        if a == 1
            && let Some(v) = vk.filter(|_| plan.duration > 3.0)
        {
            calib.learn(&s, model.measured_video(size) / model.expected_video(v));
        }
        let (Some(tb), Some(v)) = (target, vk) else {
            break;
        };
        if i128::from(size) <= i128::from(tb) || a == attempts {
            break;
        }
        vk = Some(rate::retry_request(&model, v, tb, s.safety_margin, size));
    }
    part.finish(Path::new(&out_path))?;
    drop(work);

    let elapsed = t0.elapsed().as_secs_f64();
    Ok(EncodeResult {
        output: out_path,
        size,
        attempts: attempt,
        elapsed,
        speed: if elapsed > 0.0 {
            plan.duration / elapsed
        } else {
            0.0
        },
        over_target: target.is_some_and(|tb| i128::from(size) > i128::from(tb)),
        gpu_fallback,
        requested_kbps: vk,
    })
}

/// The trim that keeps one part. A hair early (see [`editcmd::LEAD`]) where an edge isn't
/// the source's own: the commands round to milliseconds, which could lose the first frame.
fn part_trim(info: &MediaInfo, part: Span) -> Trim {
    let start = (part.start - editcmd::LEAD).max(0.0);
    let end = if part.end < info.duration - 0.01 {
        part.end - editcmd::LEAD
    } else {
        part.end
    };
    Trim::new(Some(start), Some(end))
}

/// Set once Vulkan turned out not to work.
static NO_VULKAN: AtomicBool = AtomicBool::new(false);

/// Waits between retries when no NVENC session could be opened (about 30 s in all).
/// Sessions free up as other encodes finish; the GPU allows a fixed number at once
/// (12 on an RTX 4070 SUPER with driver 617, fewer on older drivers).
const BUSY_WAITS: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// What an NVENC encode failure was, from ffmpeg's error output at `-loglevel error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NvencFailure {
    /// No encoder session could be opened. The driver reports its session limit as
    /// "OpenEncodeSessionEx failed: incompatible client key (21)"; other apps (OBS,
    /// ShadowPlay) or parallel jobs hold the sessions. The same command works later.
    Busy,
    /// The GPU rejected a feature or parameter.
    Unsupported,
    /// Anything else, e.g. a decode error.
    Other,
}

/// Classifies ffmpeg's error text. Messages provoked on ffmpeg N-126386 / driver 617:
/// a 13th simultaneous session prints `OpenEncodeSessionEx failed: incompatible client key
/// (21): (no details)` (followed by `No capable devices found` when no CUDA device was
/// passed); an unsupported feature (nvenc.c logs which one only as a warning, hidden at
/// `-loglevel error`) prints `Provided device doesn't support required NVENC features`
/// with a CUDA device, else `No capable devices found` alone. `InitializeEncoder failed`
/// is the driver refusing a parameter combination.
fn classify_nvenc_failure(stderr: &str) -> NvencFailure {
    const UNSUPPORTED: [&str; 4] = [
        "Provided device doesn't support required NVENC features",
        "No capable devices found",
        "InitializeEncoder failed",
        " not supported",
    ];
    if nvenc_busy(stderr) {
        NvencFailure::Busy
    } else if UNSUPPORTED.iter().any(|m| stderr.contains(m)) {
        NvencFailure::Unsupported
    } else {
        NvencFailure::Other
    }
}

/// True when ffmpeg's error output says no NVENC session could be opened (see
/// [`classify_nvenc_failure`]).
pub(crate) fn nvenc_busy(stderr: &str) -> bool {
    stderr.contains("OpenEncodeSessionEx failed")
}

/// The error for a session that never became free: ffmpeg's text says nothing useful.
fn busy_message(stderr: String) -> String {
    if stderr.contains("incompatible client key") {
        format!(
            "All of the GPU's video encoder sessions are in use by other programs or encodes. \
             Close some, or run fewer jobs at once, and try again.\n{stderr}"
        )
    } else {
        stderr
    }
}

/// Turns off the next optional NVENC feature (temporal AQ first, then the rest), so a GPU
/// that rejects one still encodes the file. False when nothing is left to turn off.
fn strip_nvenc_feature(s: &mut Settings) -> bool {
    if s.encoder_spec().family != Family::Nvenc {
        return false;
    }
    if s.temporal_aq {
        s.temporal_aq = false;
        return true;
    }
    if s.spatial_aq || s.lookahead != 0 || s.multipass != Multipass::Disabled {
        s.spatial_aq = false;
        s.lookahead = 0;
        s.multipass = Multipass::Disabled;
        return true;
    }
    false
}

/// Sleeps `total`, returning early with [`Error::Cancelled`] once `token` is cancelled.
fn sleep_unless_cancelled(total: Duration, token: Option<&CancelToken>) -> Result<()> {
    let step = Duration::from_millis(100);
    let t0 = Instant::now();
    while t0.elapsed() < total {
        if token.is_some_and(CancelToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        thread::sleep(step.min(total.saturating_sub(t0.elapsed())));
    }
    if token.is_some_and(CancelToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// Copies `src` into the claimed `.part` file, keeping the modification time like Python's
/// `shutil.copy2`.
fn copy_into(src: &Path, part: &mut PartFile) -> Result<()> {
    let file = part
        .file()
        .ok_or_else(|| Error::Encode("output file is already closed".into()))?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(src)?);
    std::io::copy(&mut reader, file)?;
    if let Ok(modified) = std::fs::metadata(src).and_then(|m| m.modified()) {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

/// Runs the pass(es) of one attempt, mapping each pass's progress into its share of 0..1.
#[allow(clippy::too_many_arguments)]
fn run_commands(
    cmds: &[Vec<String>],
    duration: f64,
    mut cb: Option<&mut ProgressFn<'_>>,
    token: Option<&CancelToken>,
    s: &Settings,
    work: &Path,
    attempt: u32,
    attempts: u32,
) -> Result<()> {
    let n = cmds.len();
    for (i, cmd) in cmds.iter().enumerate() {
        let mut stage = if n > 1 {
            format!("Pass {}/{n}", i + 1)
        } else {
            "Encoding".to_string()
        };
        if attempt > 1 {
            stage.push_str(&format!(" (retry {attempt}/{attempts})"));
        }
        match cb.as_deref_mut() {
            Some(outer) => {
                let mut sub =
                    |f: f64, sp: Option<f64>, st: &str| outer((i as f64 + f) / n as f64, sp, st);
                run_ffmpeg(
                    cmd,
                    duration,
                    Some(&mut sub),
                    token,
                    s.low_priority,
                    Some(work),
                    &stage,
                )?;
            }
            None => run_ffmpeg(
                cmd,
                duration,
                None,
                token,
                s.low_priority,
                Some(work),
                &stage,
            )?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines() {
        assert!(
            matches!(parse_progress_line(b"out_time_us=1500000\r"), ProgressLine::OutTime(t) if t == 1.5)
        );
        assert!(
            matches!(parse_progress_line(b"out_time_ms=2000000"), ProgressLine::OutTime(t) if t == 2.0)
        );
        assert!(matches!(
            parse_progress_line(b"out_time_us=N/A"),
            ProgressLine::Other
        ));
        assert!(matches!(
            parse_progress_line(b"progress=continue"),
            ProgressLine::Report
        ));
        assert!(matches!(
            parse_progress_line(b"progress=end\n"),
            ProgressLine::Report
        ));
        assert!(matches!(
            parse_progress_line(b"out_time=00:00:01.500000"),
            ProgressLine::Other
        ));
        assert!(matches!(
            parse_progress_line(b"\xff\xfe"),
            ProgressLine::Other
        ));
    }

    /// Real error output (ffmpeg N-126386, driver 617.14, RTX 4070 SUPER), provoked by
    /// holding 12 sessions / asking for a 9000 px wide frame.
    #[test]
    fn nvenc_failures_are_classified() {
        let busy = "[hevc_nvenc @ 0000016ad7c8b900] OpenEncodeSessionEx failed: incompatible client key (21): (no details)\n\
            [vost#0:0/hevc_nvenc @ 0000016ad7cf06c0] [enc:hevc_nvenc @ 0000016ad7cf23c0] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.\n\
            [vost#0:0/hevc_nvenc @ 0000016ad7cf06c0] [enc:hevc_nvenc @ 0000016ad7cf23c0] Could not open encoder before EOF";
        let busy_no_device = "[av1_nvenc @ 000001bd7be87180] OpenEncodeSessionEx failed: incompatible client key (21): (no details)\n\
            [av1_nvenc @ 000001bd7be87180] No capable devices found\n\
            [vost#0:0/av1_nvenc @ 000001bd7be86f00] [enc:av1_nvenc @ 000001bd7bdd9ac0] Could not open encoder before EOF";
        let unsupported = "[hevc_nvenc @ 000001c93c75ec00] Provided device doesn't support required NVENC features\n\
            [vost#0:0/hevc_nvenc @ 000001c9336f1f00] [enc:hevc_nvenc @ 000001c93c7632c0] Could not open encoder before EOF";
        let unsupported_no_device = "[h264_nvenc @ 000001a58399ccc0] No capable devices found\n\
            [vost#0:0/h264_nvenc @ 000001a58399c9c0] [enc:h264_nvenc @ 000001a581888400] Could not open encoder before EOF";
        let decode = "[hevc @ 0000020] Error parsing NAL unit #3.\nError while decoding stream #0:0: Invalid data found when processing input";
        assert_eq!(classify_nvenc_failure(busy), NvencFailure::Busy);
        assert_eq!(classify_nvenc_failure(busy_no_device), NvencFailure::Busy);
        assert_eq!(
            classify_nvenc_failure(unsupported),
            NvencFailure::Unsupported
        );
        assert_eq!(
            classify_nvenc_failure(unsupported_no_device),
            NvencFailure::Unsupported
        );
        assert_eq!(
            classify_nvenc_failure("[hevc_nvenc @ 0] Temporal AQ not supported"),
            NvencFailure::Unsupported
        );
        assert_eq!(classify_nvenc_failure(decode), NvencFailure::Other);
        // An ffmpeg older than the bundled one, without `transpose_cuda` (rotated sources'
        // GPU path) or `-display_rotation`, rejects the command at once. Anything but
        // Busy with NVDEC on is redone on the CPU path, as 2.0.0 encoded those files.
        // The bundled ffmpeg's wording, with the names misspelt to provoke it:
        let no_filter = "[AVFilterGraph @ 0000026a27050600] No such filter: 'transpose_cuda'\n\
            Error opening output file -.\nError opening output files: Filter not found";
        let no_option = "Unrecognized option 'display_rotation:v:0'.\n\
            Error splitting the argument list: Option not found";
        assert_eq!(classify_nvenc_failure(no_filter), NvencFailure::Other);
        assert_eq!(classify_nvenc_failure(no_option), NvencFailure::Other);
        assert!(busy_message(busy.into()).starts_with("All of the GPU's video encoder sessions"));
        assert_eq!(busy_message("other".into()), "other");
    }

    #[test]
    fn features_are_stripped_one_step_at_a_time() {
        let mut s = Settings {
            multipass: Multipass::Qres,
            lookahead: 8,
            ..Default::default()
        };
        assert!(strip_nvenc_feature(&mut s));
        assert!(!s.temporal_aq && s.spatial_aq);
        assert!(strip_nvenc_feature(&mut s));
        assert!(!s.spatial_aq && s.lookahead == 0 && s.multipass == Multipass::Disabled);
        assert!(!strip_nvenc_feature(&mut s));
        let mut cpu = Settings {
            encoder: "libx264".into(),
            ..Default::default()
        };
        assert!(!strip_nvenc_feature(&mut cpu));
        assert!(cpu.temporal_aq, "not an NVENC setting to touch");
    }

    /// Turbo's hevc_nvenc settings already have every optional feature off, so a failure
    /// goes straight to the CPU-decode fallback; Turbo H.264 still has spatial AQ to drop.
    #[test]
    fn turbo_leaves_nothing_to_strip_on_hevc() {
        let turbo = |encoder: &str| {
            crate::apply_turbo(&Settings {
                encoder: encoder.into(),
                turbo: true,
                lookahead: 8,
                ..Default::default()
            })
        };
        let mut hevc = turbo("hevc_nvenc");
        assert!(!strip_nvenc_feature(&mut hevc));
        let mut h264 = turbo("h264_nvenc");
        assert!(strip_nvenc_feature(&mut h264));
        assert!(!h264.spatial_aq);
        assert!(!strip_nvenc_feature(&mut h264));
    }

    #[test]
    fn busy_wait_stops_on_cancel() {
        let t = CancelToken::new();
        let t0 = Instant::now();
        assert!(sleep_unless_cancelled(Duration::from_millis(150), Some(&t)).is_ok());
        assert!(t0.elapsed() >= Duration::from_millis(150));
        let canceller = t.clone();
        let h = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            canceller.cancel();
        });
        let t0 = Instant::now();
        let r = sleep_unless_cancelled(Duration::from_secs(10), Some(&t));
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert!(t0.elapsed() < Duration::from_secs(2));
        h.join().unwrap();
    }

    #[test]
    fn token_state() {
        let t = CancelToken::new();
        let clone = t.clone();
        assert!(!clone.is_cancelled());
        t.cancel();
        assert!(clone.is_cancelled());
    }

    #[test]
    fn copy_and_skip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp4");
        std::fs::write(&src, b"hello").unwrap();
        let info = MediaInfo {
            path: src.to_string_lossy().into_owned(),
            size: 5,
            duration: 1.0,
            width: 2,
            height: 2,
            fps: 30.0,
            fps_frac: "30/1".into(),
            vcodec: "h264".into(),
            pix_fmt: String::new(),
            bit_depth: 8,
            rotation: 0,
            gpu_rotatable: false,
            hdr: false,
            color_trc: String::new(),
            color_primaries: String::new(),
            color_space: String::new(),
            variable_fps: false,
            vbitrate: None,
            audio: Vec::new(),
        };
        let out = dir.path().join("sub").join("out.mp4");
        let out_s = out.to_string_lossy().into_owned();
        let calib = Calibration::new();
        let plan = Plan {
            action: Action::Copy,
            ..Default::default()
        };
        let r = encode(
            &info,
            &plan,
            &Settings::default(),
            &out_s,
            Trim::NONE,
            &calib,
            None,
            None,
        )
        .unwrap();
        assert_eq!(r.output, out_s);
        assert_eq!(std::fs::read(&out).unwrap(), b"hello");
        let plan = Plan {
            action: Action::Skip,
            ..Default::default()
        };
        let r = encode(
            &info,
            &plan,
            &Settings::default(),
            &out_s,
            Trim::NONE,
            &calib,
            None,
            None,
        )
        .unwrap();
        assert_eq!((r.output.as_str(), r.size, r.attempts), ("", 5, 0));
    }
}
