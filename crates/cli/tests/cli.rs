//! End-to-end tests of the `vidcomp` binary on a tiny generated clip. They need ffmpeg on
//! PATH (skipped otherwise) and never touch the real config: VIDCOMP_CONFIG_DIR always
//! points into the test's temp folder.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

fn ffmpeg_ok() -> bool {
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("ffmpeg not on PATH; skipping");
    }
    ok
}

/// A temp folder (whose name has a space and a non-ASCII letter) holding a 4 s, 640x360,
/// ~2 MB clip, plus an empty config folder.
struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    clip: PathBuf,
    config: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("vidcomp-cli-")
        .tempdir()
        .unwrap();
    let dir = tmp.path().join("in dir ü");
    let config = tmp.path().join("config");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    let clip = dir.join("clip ü.mp4");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=640x360:rate=30")
        .args(["-f", "lavfi", "-i", "sine=frequency=440", "-t", "4"])
        .args(["-c:v", "libx264", "-b:v", "4M", "-pix_fmt", "yuv420p"])
        .args(["-c:a", "aac", "-shortest"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    Fixture {
        _tmp: tmp,
        dir,
        clip,
        config,
    }
}

fn vidcomp(config: &Path, args: &[&std::ffi::OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_vidcomp"))
        .args(args)
        .env("VIDCOMP_CONFIG_DIR", config)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

const SMALL_X264: [&str; 6] = ["-s", "1", "--encoder", "libx264", "--speed", "1"];

fn args<'a>(clip: &'a Path, extra: &'a [&'a str]) -> Vec<&'a std::ffi::OsStr> {
    let mut v = vec![clip.as_os_str()];
    v.extend(extra.iter().map(std::ffi::OsStr::new));
    v
}

#[test]
fn dry_run_prints_plan_and_writes_nothing() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let before = listing(&f.dir);
    let mut extra = SMALL_X264.to_vec();
    extra.extend(["--no-probe", "--dry-run"]);
    let out = vidcomp(&f.config, &args(&f.clip, &extra));
    let stdout = text(&out.stdout);
    println!("{stdout}");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let plan = stdout.lines().next().unwrap_or_default();
    assert!(plan.starts_with("clip ü.mp4: 360p30 · 0:04 · "), "{plan}");
    assert!(plan.contains("  ->  "), "{plan}");
    assert!(
        stdout
            .lines()
            .last()
            .unwrap_or_default()
            .starts_with("all done in ")
    );
    assert_eq!(listing(&f.dir), before);
    assert!(
        listing(&f.config).is_empty(),
        "dry run must not save calibration"
    );
}

#[test]
fn real_run_hits_target_and_keeps_gui_settings() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let cfg = f.config.join("settings.json");
    let gui = json!({
        "version": 5,
        "settings": {"speed": 7, "encoder": "av1_nvenc"},
        "ui": {"geometry": "abc"},
        "calibration": {"libx264|vbr": 1.1},
    });
    std::fs::write(&cfg, serde_json::to_string(&gui).unwrap()).unwrap();

    let out = vidcomp(&f.config, &args(&f.clip, &SMALL_X264));
    let stdout = text(&out.stdout);
    println!("{stdout}");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        stdout.contains("clip ü.mp4: done -> clip ü_1MB.mp4  "),
        "{stdout}"
    );

    let result = f.dir.join("clip ü_1MB.mp4");
    let size = std::fs::metadata(&result).unwrap().len();
    println!("output size {size} bytes");
    assert!(size > 0 && size <= 1_000_000, "{size}");
    assert!(listing(&f.dir).iter().all(|n| !n.contains(".part")));

    // Only the calibration changed; the GUI's settings and UI state are untouched.
    let saved: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    assert_eq!(saved["settings"], gui["settings"]);
    assert_eq!(saved["ui"], gui["ui"]);
    assert_eq!(saved["version"], json!(5));
    assert!(saved["calibration"]["libx264|vbr"].is_number());
    assert!(
        saved["calibration"].get("hevc_nvenc|vbr").is_none(),
        "no seeded keys: unknown encoders read 1.0"
    );
    assert!(stdout.contains("% of target)"), "{stdout}");
}

#[test]
fn missing_inputs() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let missing = f.dir.join("nope.mp4");

    let out = vidcomp(&f.config, &[missing.as_os_str()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not found: "), "{stderr}");
    assert!(stderr.contains("no input files"), "{stderr}");

    // One good, one missing: the good one is still processed, but the run reports failure.
    let out = vidcomp(
        &f.config,
        &[
            f.clip.as_os_str(),
            missing.as_os_str(),
            "--encoder".as_ref(),
            "libx264".as_ref(),
            "--no-probe".as_ref(),
            "--dry-run".as_ref(),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stdout).starts_with("clip ü.mp4: "));
}

#[test]
fn folder_input_and_usage_errors() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    std::fs::write(f.dir.join("readme.txt"), "x").unwrap();
    let out = vidcomp(
        &f.config,
        &[
            f.dir.as_os_str(),
            // libx264 everywhere: NVENC detection can fail when other processes hold
            // every encoder session, which isn't what these tests are about.
            "--encoder".as_ref(),
            "libx264".as_ref(),
            "--no-probe".as_ref(),
            "--dry-run".as_ref(),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert_eq!(stdout.lines().count(), 2, "{stdout}");

    let out = vidcomp(&f.config, &args(&f.clip, &["--start", "x:1"]));
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("Bad time: 'x:1'"));

    let out = vidcomp(&f.config, &args(&f.clip, &["--encoder", "nope"]));
    assert_eq!(out.status.code(), Some(2));

    let out = vidcomp(&f.config, &["--version".as_ref()]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        text(&out.stdout).trim(),
        concat!("vidcomp ", env!("CARGO_PKG_VERSION"))
    );
    assert!(listing(&f.config).is_empty());
}

/// ffmpeg runs inside a temp work folder, so relative inputs and a relative `-o` used to
/// fail ("Error opening input file clip.mp4") although the dry run looked fine.
#[test]
fn relative_input_and_output_folder() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let name = f.clip.file_name().unwrap();
    let mut argv: Vec<&std::ffi::OsStr> = vec![name];
    argv.extend(
        [
            "-o",
            "rel out",
            "-s",
            "1",
            "--encoder",
            "libx264",
            "--speed",
            "1",
            "--no-probe",
        ]
        .map(std::ffi::OsStr::new),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_vidcomp"))
        .args(&argv)
        .current_dir(&f.dir)
        .env("VIDCOMP_CONFIG_DIR", &f.config)
        .output()
        .unwrap();
    let stdout = text(&out.stdout);
    println!("{stdout}");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(stdout.contains("done -> clip ü_1MB.mp4"), "{stdout}");
    let result = f.dir.join("rel out").join("clip ü_1MB.mp4");
    assert!(std::fs::metadata(&result).unwrap().len() > 0);
}

#[test]
fn trim_checks() {
    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let out = vidcomp(&f.config, &args(&f.clip, &["--start", "5", "--end", "4"]));
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out.stderr).contains("--end (4) must be after --start (5)"),
        "{}",
        text(&out.stderr)
    );

    // The clip is 4 s long.
    let mut extra = SMALL_X264.to_vec();
    extra.extend(["--no-probe", "--start", "9"]);
    let out = vidcomp(&f.config, &args(&f.clip, &extra));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("clip ü.mp4: FAILED - --start (9.0s) is past the end of the video (4.0s)"),
        "{stderr}"
    );
    assert!(listing(&f.dir).iter().all(|n| n == "clip ü.mp4"));
}

/// Process ids of the ffmpeg/ffprobe processes started by process `parent` (PowerShell;
/// `None` if it can't be asked). That includes the suspended ones the engine keeps to make
/// later starts fast, which must die with the program like every other child.
#[cfg(windows)]
fn tool_children(parent: u32) -> Option<Vec<u32>> {
    use std::os::windows::process::CommandExt;
    let script = format!(
        "Get-CimInstance Win32_Process -Filter 'ParentProcessId={parent}' | \
         Where-Object {{ $_.Name -like 'ff*.exe' }} | ForEach-Object {{ $_.ProcessId }}; 'ok'"
    );
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    let stdout = text(&out.stdout);
    let (ids, ok) = stdout
        .trim()
        .rsplit_once('\n')
        .unwrap_or(("", stdout.trim()));
    (ok.trim() == "ok").then(|| ids.lines().filter_map(|l| l.trim().parse().ok()).collect())
}

/// Killing the program at any moment must not leave ffmpeg or ffprobe behind. Children used
/// to join the kill-on-close job only after they had been created; a kill while Windows was
/// still creating one (which takes most of a second for a large ffmpeg.exe) left it behind
/// with its only thread suspended, for good: 13 of 40 kills in the first 3.5 s of a run.
#[cfg(windows)]
#[test]
fn killed_program_leaves_no_ffmpeg_behind() {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    use std::time::Duration;

    if !ffmpeg_ok() {
        return;
    }
    let f = fixture();
    let out_dir = f.dir.join("out");
    let mut survivors = Vec::new();
    for round in 0..10u64 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_vidcomp"))
            .arg(&f.clip)
            .args(["-s", "1", "-o"])
            .arg(&out_dir)
            .env("VIDCOMP_CONFIG_DIR", &f.config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        // Spread over encoder detection, ffprobe and the complexity samples.
        std::thread::sleep(Duration::from_millis(60 + round * 170));
        let _ = child.kill();
        let _ = child.wait();
        // The job kills its members when the last handle to it closes with the process.
        std::thread::sleep(Duration::from_millis(700));
        let Some(left) = tool_children(child.id()) else {
            eprintln!("PowerShell not usable; skipping");
            return;
        };
        for pid in left {
            survivors.push((round, pid));
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .creation_flags(0x0800_0000)
                .output();
        }
    }
    assert!(
        survivors.is_empty(),
        "ffmpeg/ffprobe processes outlived the killed program (round, pid): {survivors:?}"
    );
}
