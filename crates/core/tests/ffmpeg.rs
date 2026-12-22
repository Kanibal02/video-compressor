//! Tests against a real ffmpeg. Each returns early (with a note) when ffmpeg isn't found.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use vidcomp_core::*;

fn have_ffmpeg() -> bool {
    let ok = ffmpeg_available();
    if !ok {
        eprintln!("ffmpeg/ffprobe not found - skipping");
    }
    ok
}

/// A test clip (testsrc2 video + sine audio) in a folder whose name has a space and a
/// non-ASCII character, to exercise path handling.
fn make_clip(dir: &Path, name: &str, size: &str, seconds: u32) -> PathBuf {
    let folder = dir.join("clip dir ü");
    std::fs::create_dir_all(&folder).expect("create clip folder");
    let out = folder.join(name);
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
    assert!(status.success(), "generating the test clip failed");
    out
}

fn part_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.to_string_lossy().contains(".part."))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn probe_real_clip() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "probe me.mp4", "640x360", 3);
    let info = probe(&clip).unwrap();
    assert_eq!((info.width, info.height), (640, 360));
    assert_eq!(info.fps_frac, "30/1");
    assert_eq!(info.fps, 30.0);
    assert!((info.duration - 3.0).abs() < 0.2, "{}", info.duration);
    assert_eq!(info.vcodec, "h264");
    assert_eq!(info.bit_depth, 8);
    assert_eq!(info.audio.len(), 1);
    assert_eq!(info.audio[0].codec, "aac");
    assert_eq!(info.size, std::fs::metadata(&clip).unwrap().len());
    assert!(
        info.describe().starts_with("360p30 · 0:03 · "),
        "{}",
        info.describe()
    );

    let missing = probe(&tmp.path().join("nope.mp4")).unwrap_err();
    assert!(matches!(missing, Error::Encode(_)), "{missing:?}");

    let cx = analyze_complexity(&info, Trim::NONE);
    println!("complexity: {cx:?} ({})", complexity_label(cx));
    assert!(cx.is_some_and(|c| c > 0.0));
}

#[test]
fn encoder_detection() {
    if !have_ffmpeg() {
        return;
    }
    let list = available_encoders();
    let names: Vec<&str> = list.iter().map(|e| e.name).collect();
    println!("available encoders: {names:?}");
    assert!(names.contains(&"libx264"));
    assert_eq!(
        cached_available_encoders().map(|l| l.len()),
        Some(list.len())
    );
    println!("nvenc load: {:?}", nvenc_load());
}

#[test]
fn x264_two_pass_hits_size_target() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "source clip.mp4", "1280x720", 8);
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_size: 0.6,
        speed: 1,
        output_dir: tmp.path().join("out ü").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let plan = make_plan(&info, &s, None, Trim::NONE);
    println!(
        "plan: {} {} notes={:?}",
        plan.summary(),
        plan.quality,
        plan.notes
    );
    assert_eq!(plan.action, Action::Encode);
    let out = output_path_for(&info, &plan, &s, None);
    assert!(out.ends_with("source clip_0.6MB.mp4"), "{out}");

    let calib = Calibration::new();
    let mut stages = Vec::new();
    let mut last_frac = 0.0;
    let mut cb = |frac: f64, _speed: Option<f64>, stage: &str| {
        assert!((0.0..=1.0).contains(&frac));
        last_frac = frac;
        if stages.last().map(String::as_str) != Some(stage) {
            stages.push(stage.to_string());
        }
    };
    let r = encode(
        &info,
        &plan,
        &s,
        &out,
        Trim::NONE,
        &calib,
        Some(&mut cb),
        None,
    )
    .unwrap();
    println!(
        "result: {r:?} stages={stages:?} calib={:?}",
        calib.snapshot()
    );
    assert_eq!(r.output, out);
    assert!(Path::new(&out).is_file());
    assert_eq!(r.size, std::fs::metadata(&out).unwrap().len());
    assert!(!r.over_target, "{} > 600000", r.size);
    assert!(r.size <= 600_000);
    assert!(r.size > 300_000, "far below target: {}", r.size);
    assert!(stages.iter().any(|s| s.starts_with("Pass 1/2")));
    assert!(stages.iter().any(|s| s.starts_with("Pass 2/2")));
    assert!(last_frac > 0.9);
    assert!(calib.snapshot().contains_key("libx264|vbr"));
    assert!(part_files(Path::new(&out).parent().unwrap()).is_empty());

    let out_info = probe(Path::new(&out)).unwrap();
    assert_eq!(out_info.short_side(), plan.short_side());
}

#[test]
fn trimmed_quality_mode_encode() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "trim.mp4", "640x360", 6);
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_mode: TargetMode::Quality,
        fps_mode: FpsMode::Fixed,
        fixed_fps: 15.0,
        audio_codec: AudioCodec::Opus,
        container: Container::Mkv,
        ..Default::default()
    };
    let trim = Trim::new(parse_time("0:01").unwrap(), parse_time("3.5").unwrap());
    let plan = make_plan(&info, &s, None, trim);
    assert_eq!(plan.fps_filter.as_deref(), Some("15/1"));
    let out = tmp
        .path()
        .join("trimmed.mkv")
        .to_string_lossy()
        .into_owned();
    let r = encode(
        &info,
        &plan,
        &s,
        &out,
        trim,
        &Calibration::new(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(r.attempts, 1);
    let o = probe(Path::new(&out)).unwrap();
    assert!((o.duration - 2.5).abs() < 0.2, "{}", o.duration);
    assert_eq!(o.fps_frac, "15/1");
    assert_eq!(o.audio[0].codec, "opus");
}

#[test]
fn nvenc_encode_when_available() {
    if !have_ffmpeg() {
        return;
    }
    if !available_encoders().iter().any(|e| e.name == "hevc_nvenc") {
        eprintln!("hevc_nvenc not available - skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "gpu.mp4", "1920x1080", 6);
    let info = probe(&clip).unwrap();
    let s = Settings {
        target_size: 1.0,
        ..Default::default()
    };
    let cx = analyze_complexity(&info, Trim::NONE);
    let plan = make_plan(&info, &s, cx, Trim::NONE);
    println!("nvenc plan: {} {} cx={cx:?}", plan.summary(), plan.quality);
    let out = tmp
        .path()
        .join("gpu_out.mp4")
        .to_string_lossy()
        .into_owned();
    let calib = Calibration::new();
    let r = match encode(&info, &plan, &s, &out, Trim::NONE, &calib, None, None) {
        Ok(r) => r,
        // Every NVENC session is held by other processes (12 on this machine while other
        // jobs ran): the encoder is unavailable right now, which isn't what this tests.
        Err(Error::Encode(msg)) if msg.contains("OpenEncodeSessionEx failed") => {
            eprintln!("no free NVENC session - skipping: {msg}");
            return;
        }
        Err(e) => panic!("nvenc encode failed: {e}"),
    };
    println!(
        "nvenc result: {r:?} calib={:?}",
        calib.get("hevc_nvenc|vbr")
    );
    assert!(r.size <= 1_000_000 || r.over_target);
    assert!(r.size > 0);
    assert!(Path::new(&out).is_file());
}

#[test]
fn ffmpeg_failure_reports_stderr_and_cleans_up() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "bad.mp4", "320x240", 1);
    let info = probe(&clip).unwrap();
    // An unknown filter makes ffmpeg fail at startup with a clear message on stderr.
    let cmd: Vec<String> = [
        ffmpeg_path().to_string_lossy().as_ref(),
        "-hide_banner",
        "-nostdin",
        "-y",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
        "-i",
        &info.path,
        "-vf",
        "nosuchfilter",
        "-f",
        "null",
        "-",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let err = run_ffmpeg(&cmd, 1.0, None, None, false, None, "Encoding").unwrap_err();
    println!("error: {err}");
    assert!(
        matches!(&err, Error::Encode(m) if m.contains("nosuchfilter")),
        "{err:?}"
    );
}

#[test]
fn cancel_mid_encode() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "long.mp4", "1280x720", 30);
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        speed: 7,
        target_size: 3.0,
        // Normal priority so the first progress report isn't starved when other processes
        // load the CPU.
        low_priority: false,
        ..Default::default()
    };
    let plan = make_plan(&info, &s, None, Trim::NONE);
    let out = tmp
        .path()
        .join("cancelled.mp4")
        .to_string_lossy()
        .into_owned();
    let token = CancelToken::new();
    let (tx, rx) = mpsc::channel();

    let worker = {
        let token = token.clone();
        let out = out.clone();
        std::thread::spawn(move || {
            let mut sent = false;
            let mut cb = |_f: f64, _s: Option<f64>, _st: &str| {
                if !sent {
                    sent = true;
                    let _ = tx.send(());
                }
            };
            encode(
                &info,
                &plan,
                &s,
                &out,
                Trim::NONE,
                &Calibration::new(),
                Some(&mut cb),
                Some(&token),
            )
        })
    };
    rx.recv_timeout(Duration::from_secs(120))
        .expect("no progress reported");
    let t = Instant::now();
    token.cancel();
    let result = worker.join().expect("encode thread panicked");
    let took = t.elapsed();
    println!("cancel returned after {took:?}");
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert!(took < Duration::from_secs(5));
    assert!(!Path::new(&out).exists());
    assert!(
        part_files(tmp.path()).is_empty(),
        "{:?}",
        part_files(tmp.path())
    );
}

#[test]
fn cancelled_token_kills_new_processes() {
    if !have_ffmpeg() {
        return;
    }
    let token = CancelToken::new();
    token.cancel();
    let cmd: Vec<String> = [
        ffmpeg_path().to_string_lossy().as_ref(),
        "-hide_banner",
        "-nostdin",
        "-progress",
        "pipe:1",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1280x720:rate=30:duration=600",
        "-c:v",
        "libx264",
        "-f",
        "null",
        "-",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let t = Instant::now();
    let err = run_ffmpeg(&cmd, 600.0, None, Some(&token), true, None, "Encoding").unwrap_err();
    assert!(err.is_cancelled());
    assert!(t.elapsed() < Duration::from_secs(5));
}

/// Decoding errors ffmpeg reports for `path` (empty for a clean file).
fn decode_errors(path: &Path) -> String {
    let out = Command::new(ffmpeg_path())
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Two encodes given the same output name at the same time (same-stem sources with
/// "overwrite" on, or the same name spelt in another case) used to write into one `.part`
/// file: one failed, the other reported success with a corrupt file. Each must now get a
/// file of its own.
#[test]
fn parallel_encodes_to_one_name_get_separate_files() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "a.mp4", "640x360", 4);
    let info = probe(&clip).unwrap();
    let out_dir = tmp.path().join("out");
    let s = Settings {
        encoder: "libx264".into(),
        target_size: 0.3,
        speed: 1,
        overwrite: true,
        ..Default::default()
    };
    let plan = make_plan(&info, &s, None, Trim::NONE);
    let upper = out_dir.join("A_0.3MB.mp4").to_string_lossy().into_owned();
    // On Windows "a_..." is the same file as "A_..."; elsewhere use the identical name.
    let lower = if cfg!(windows) {
        out_dir.join("a_0.3MB.mp4").to_string_lossy().into_owned()
    } else {
        upper.clone()
    };
    let calib = Calibration::new();
    let results: Vec<Result<EncodeResult>> = std::thread::scope(|scope| {
        [&upper, &lower]
            .map(|out| {
                let (info, plan, s, calib) = (&info, &plan, &s, &calib);
                scope.spawn(move || encode(info, plan, s, out, Trim::NONE, calib, None, None))
            })
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect()
    });
    let outputs: Vec<String> = results
        .into_iter()
        .map(|r| r.expect("both encodes succeed").output)
        .collect();
    println!("outputs: {outputs:?}");
    assert_ne!(
        outputs[0].to_lowercase(),
        outputs[1].to_lowercase(),
        "same file"
    );
    for out in &outputs {
        let errors = decode_errors(Path::new(out));
        assert!(errors.is_empty(), "{out}: {errors}");
    }
    assert!(part_files(&out_dir).is_empty());
}

/// Two cuts, an effect of each kind and "cut only", on a real file.
#[test]
fn edited_encode_and_cut_only() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "edit me.mp4", "640x360", 9);
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_mode: TargetMode::Quality,
        speed: 1,
        ..Default::default()
    };
    let calib = Calibration::new();
    let run = |edit: &Edit, name: &str| {
        let plan = make_edit_plan(&info, &s, None, Trim::NONE, edit);
        let out = tmp.path().join(name).to_string_lossy().into_owned();
        encode_edit(&info, &plan, &s, &out, Trim::NONE, edit, &calib, None, None)
            .map(|r| (plan, probe(Path::new(&r.output)).unwrap()))
    };
    let overlay = |id, kind| Overlay {
        id,
        kind,
        span: Span::new(0.0, 9.0),
        w: 0.3,
        h: 0.3,
        keys: vec![
            PosKey {
                t: 1.0,
                x: 0.0,
                y: 0.5,
            },
            PosKey {
                t: 5.0,
                x: 0.9,
                y: 0.5,
            },
        ],
        opacity: 1.0,
        fade_in: 0.0,
        fade_out: 0.0,
    };
    let blur = |shape| OverlayKind::Blur {
        shape,
        strength: 0.5,
        feather: 0.0,
    };
    let mut edit = Edit {
        cuts: vec![Span::new(2.0, 4.0), Span::new(5.0, 6.5)],
        overlays: vec![
            overlay(1, blur(BlurShape::Rect)),
            overlay(2, blur(BlurShape::Ellipse)),
            overlay(
                3,
                OverlayKind::Text {
                    text: "it's 100%: [a];\nb".into(),
                    size: 0.1,
                    color: [255, 255, 0],
                    bold: true,
                    background: true,
                    font: None,
                    outline: None,
                    shadow: None,
                },
            ),
        ],
        zoom: vec![
            ZoomKey {
                t: 0.0,
                zoom: 1.0,
                x: 0.5,
                y: 0.5,
            },
            ZoomKey {
                t: 5.0,
                zoom: 2.0,
                x: 0.2,
                y: 0.8,
            },
        ],
        lossless: true,
        ..Default::default()
    };
    // Effects win over "cut only".
    let (plan, out) = run(&edit, "effects.mp4").unwrap();
    assert_eq!(plan.action, Action::Encode);
    assert!((out.duration - 5.5).abs() < 0.04, "{}", out.duration);
    assert_eq!(out.audio.len(), 1);

    edit.overlays.clear();
    edit.zoom.clear();
    let (plan, out) = run(&edit, "cut.mp4").unwrap();
    assert_eq!(plan.action, Action::Cut);
    assert_eq!(out.vcodec, info.vcodec);
    // Every part may start up to one keyframe distance (250 frames here) early.
    assert!(out.duration >= 5.4, "{}", out.duration);

    edit.cuts = vec![Span::new(0.0, 10.0)];
    let err = run(&edit, "nothing.mp4").unwrap_err();
    assert!(err.to_string().contains("Nothing is left"), "{err}");
    assert!(part_files(tmp.path()).is_empty());
}

/// A file that starts at 2 s and whose sound outlasts the picture: "cut only" finds the
/// right keyframe, and both passes of a joined x264 encode have the same frames.
#[test]
fn edits_of_a_late_start_and_longer_sound() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = tmp.path().join("late.mp4");
    let status = Command::new(ffmpeg_path())
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=640x360:rate=30:duration=8")
        .args(["-f", "lavfi", "-i", "sine=duration=8.4"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "30"])
        .args(["-c:a", "aac", "-output_ts_offset", "2"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_size: 0.6,
        speed: 1,
        ..Default::default()
    };
    let calib = Calibration::new();
    let run = |trim: Trim, edit: &Edit, name: &str| {
        let plan = make_edit_plan(&info, &s, None, trim, edit);
        let out = tmp.path().join(name).to_string_lossy().into_owned();
        let r = encode_edit(&info, &plan, &s, &out, trim, edit, &calib, None, None).unwrap();
        probe(Path::new(&r.output)).unwrap().duration
    };
    let mut edit = Edit {
        cuts: vec![Span::new(2.0, 3.0)],
        ..Default::default()
    };
    let d = run(Trim::NONE, &edit, "joined.mp4");
    assert!((d - (info.duration - 1.0)).abs() < 0.1, "{d}");

    edit.cuts.clear();
    edit.lossless = true;
    let d = run(Trim::new(Some(1.5), None), &edit, "cut.mp4");
    // From the keyframe at 1 s.
    assert!((d - (info.duration - 1.0)).abs() < 0.1, "{d}");
}

/// A blur over fine stripes takes away exactly as much contrast as its opacity says, also
/// where a cut removes the middle of a fade.
#[test]
fn a_fade_continues_after_a_cut() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = tmp.path().join("stripes.mp4");
    let status = Command::new(ffmpeg_path())
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("color=black:s=320x240:r=30:d=6,format=yuv420p,geq=lum='if(mod(floor(X/4),2),235,16)':cb=128:cr=128")
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-qp", "4"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_mode: TargetMode::Quality,
        cq: 4,
        speed: 1,
        ..Default::default()
    };
    let blur = Overlay {
        id: 1,
        kind: OverlayKind::Blur {
            shape: BlurShape::Rect,
            strength: 1.0,
            feather: 0.0,
        },
        span: Span::new(1.0, 6.0),
        w: 1.0,
        h: 1.0,
        keys: vec![PosKey {
            t: 0.0,
            x: 0.5,
            y: 0.5,
        }],
        opacity: 0.8,
        fade_in: 4.0,
        fade_out: 0.0,
    };
    let edit = Edit {
        cuts: vec![Span::new(2.0, 4.0)],
        overlays: vec![blur.clone()],
        ..Default::default()
    };
    let plan = make_edit_plan(&info, &s, None, Trim::NONE, &edit);
    let out = tmp.path().join("faded.mp4").to_string_lossy().into_owned();
    let calib = Calibration::new();
    let r = encode_edit(
        &info,
        &plan,
        &s,
        &out,
        Trim::NONE,
        &edit,
        &calib,
        None,
        None,
    )
    .unwrap();
    let luma = Command::new(ffmpeg_path())
        .args(["-v", "error", "-i", &r.output])
        .args(["-vf", "crop=160:2:80:120,extractplanes=y"])
        .args(["-f", "rawvideo", "-"])
        .output()
        .unwrap()
        .stdout;
    let frames = luma.as_chunks::<320>().0;
    assert_eq!(frames.len(), 120);
    for (frame, t) in [
        (15, 0.5),
        (45, 1.5),
        (59, 59.0 / 30.0),
        (60, 4.0),
        (75, 4.5),
        (105, 5.5),
    ] {
        let (lo, hi) = (frames[frame].iter().min(), frames[frame].iter().max());
        let contrast = f64::from(hi.unwrap() - lo.unwrap()) / 219.0;
        let want = blur.opacity_at(t);
        assert!(
            (1.0 - contrast - want).abs() < 0.04,
            "frame {frame}: {contrast}, opacity {want}"
        );
    }
}

/// A text with an outline, a shadow and a fade, a feathered blur and more blurs at once than
/// one filter graph takes, over a cut and at full quality: every frame is there, and the
/// picture is what the opacities say.
#[test]
fn styled_effects_at_full_quality() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = tmp.path().join("grey.mp4");
    let status = Command::new(ffmpeg_path())
        .args(["-v", "error", "-f", "lavfi", "-i"])
        .arg("color=0x808080:s=640x360:r=30:d=4")
        .args(["-f", "lavfi", "-i", "sine=duration=4"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-qp", "4"])
        .args(["-c:a", "aac", "-pix_fmt", "yuv420p"])
        .arg(&clip)
        .status()
        .unwrap();
    assert!(status.success());
    let info = probe(&clip).unwrap();
    let s = Settings {
        encoder: "libx264".into(),
        target_size: 0.1,
        speed: 1,
        turbo: true,
        ..Default::default()
    };
    let overlay = |id, kind, x| Overlay {
        id,
        kind,
        span: Span::new(0.0, 4.0),
        w: 0.2,
        h: 0.2,
        keys: vec![PosKey { t: 0.0, x, y: 0.5 }],
        opacity: 1.0,
        fade_in: 0.0,
        fade_out: 0.0,
    };
    let mut text = overlay(
        1,
        OverlayKind::Text {
            // Wide enough that its middle is all letter.
            text: "\u{2014}".into(),
            size: 0.8,
            color: [255; 3],
            bold: true,
            background: true,
            font: None,
            outline: Some(TextOutline {
                width: 0.05,
                color: [0; 3],
            }),
            shadow: Some(TextShadow {
                dx: 0.02,
                dy: 0.02,
                softness: 0.02,
                color: [0; 3],
                opacity: 1.0,
            }),
        },
        0.5,
    );
    text.fade_in = 4.0;
    let mut overlays = vec![text];
    for i in 0..6 {
        let kind = OverlayKind::Blur {
            shape: BlurShape::Ellipse,
            strength: 0.5,
            feather: 0.5,
        };
        overlays.push(overlay(2 + i, kind, 0.1));
    }
    let edit = Edit {
        cuts: vec![Span::new(1.0, 2.0)],
        overlays,
        lossless: true,
        ..Default::default()
    };
    let plan = make_edit_plan(&info, &s, None, Trim::NONE, &edit);
    assert!(plan.keep_quality && plan.target_bytes.is_none());
    let out = tmp.path().join("styled.mp4").to_string_lossy().into_owned();
    let calib = Calibration::new();
    let r = encode_edit(
        &info,
        &plan,
        &s,
        &out,
        Trim::NONE,
        &edit,
        &calib,
        None,
        None,
    )
    .unwrap();
    assert_eq!(r.attempts, 1);
    let done = probe(Path::new(&r.output)).unwrap();
    assert_eq!((done.width, done.height, done.audio.len()), (640, 360, 1));
    let luma = Command::new(ffmpeg_path())
        .args(["-v", "error", "-i", &r.output])
        .args(["-vf", "extractplanes=y", "-f", "rawvideo", "-"])
        .output()
        .unwrap()
        .stdout;
    let frames = luma.as_chunks::<{ 640 * 360 }>().0;
    assert_eq!(frames.len(), 90);
    // The brightest pixel is letter: white over grey as strong as the fade, although a box,
    // a shadow and an outline, all black, are behind it.
    for (frame, t) in [(15, 0.5), (29, 29.0 / 30.0), (30, 2.0), (60, 3.0)] {
        let got = f64::from(*frames[frame].iter().max().unwrap());
        let grey = 126.0;
        let want = grey + (235.0 - grey) * t / 4.0;
        assert!((got - want).abs() < 5.0, "frame {frame}: {got}, not {want}");
    }

    // With a zoom that begins to move in the middle, no frame is lost at the end. Matroska
    // with a start in the middle and copied sound begins with the picture, not with the sound
    // before it.
    let zoom = [(1.0, 1.0), (3.0, 2.0)].map(|(t, zoom)| ZoomKey {
        t,
        zoom,
        x: 0.5,
        y: 0.5,
    });
    let edit = Edit {
        cuts: Vec::new(),
        zoom: zoom.to_vec(),
        ..edit
    };
    let s = Settings {
        container: Container::Mkv,
        ..s
    };
    let trim = Trim::new(Some(0.5), None);
    let plan = make_edit_plan(&info, &s, None, trim, &edit);
    let out = tmp.path().join("late.mkv").to_string_lossy().into_owned();
    let r = encode_edit(&info, &plan, &s, &out, trim, &edit, &calib, None, None).unwrap();
    let times = Command::new(ffprobe_path())
        .args(["-v", "error", "-select_streams", "v", "-of", "csv=p=0"])
        .args(["-show_entries", "packet=pts_time", &r.output])
        .output()
        .unwrap()
        .stdout;
    let times: Vec<f64> = String::from_utf8_lossy(&times)
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    assert_eq!(times.len(), 105);
    assert!(times.iter().copied().fold(f64::MAX, f64::min) < 0.05);
}
