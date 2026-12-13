//! Helpers shared by the real-ffmpeg tests.
#![allow(dead_code)] // each test binary uses a different subset

use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use vidcomp_core::{Settings, ffmpeg_available, ffmpeg_path};
use vidcomp_queue::{JobStatus, JobView, Queue};

pub fn have_ffmpeg() -> bool {
    let ok = ffmpeg_available();
    if !ok {
        eprintln!("ffmpeg/ffprobe not found - skipping");
    }
    ok
}

/// A testsrc2 + sine clip encoded with x264 ultrafast.
pub fn make_clip(dir: &Path, name: &str, size: &str, seconds: u32) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create clip folder");
    let out = dir.join(name);
    let status = Command::new(ffmpeg_path())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("testsrc2=size={size}:rate=30:duration={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={seconds}"))
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&out)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "generating {name} failed");
    out
}

/// Fast, CPU-only settings writing into `out_dir`: libx264 at its fastest preset, no
/// complexity probe, 0.25 MB target.
pub fn test_settings(out_dir: &Path) -> Settings {
    Settings {
        encoder: "libx264".into(),
        speed: 1,
        smart_probe: false,
        target_size: 0.25,
        output_dir: out_dir.to_string_lossy().into_owned(),
        parallel_jobs: 2,
        // Other processes may load the CPU; below-normal priority could starve the tests.
        low_priority: false,
        ..Settings::default()
    }
}

/// Polls the queue until `pred` holds, panicking with the row statuses after `timeout`.
pub fn wait_for(q: &Queue, timeout: Duration, pred: impl Fn(&[JobView]) -> bool) -> Vec<JobView> {
    let t0 = Instant::now();
    loop {
        let rows = q.snapshot();
        if pred(&rows) {
            return rows;
        }
        assert!(
            t0.elapsed() < timeout,
            "timed out; rows: {:?}",
            rows.iter()
                .map(|r| (r.name.to_string(), r.status, r.error.to_string()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn all_analysed(rows: &[JobView]) -> bool {
    rows.iter()
        .all(|r| r.status != JobStatus::Analysing && !r.probing_complexity)
}

/// Files in `dir` (not recursive) whose name contains `.part.`.
pub fn part_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.to_string_lossy().contains(".part."))
                .collect()
        })
        .unwrap_or_default()
}

/// Working ffmpeg processes whose parent is this test process (Windows only; `None`
/// elsewhere or if PowerShell isn't usable). The suspended `ffmpeg -version` that the engine
/// keeps to make later starts fast is not counted: it lives as long as this process.
pub fn ffmpeg_children() -> Option<usize> {
    if !cfg!(windows) {
        return None;
    }
    let script = format!(
        "Get-CimInstance Win32_Process -Filter 'ParentProcessId={}' | \
         Where-Object {{ $_.Name -eq 'ffmpeg.exe' -and $_.CommandLine -notlike '* -version' }} | \
         Measure-Object | \
         Select-Object -ExpandProperty Count",
        std::process::id()
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}
