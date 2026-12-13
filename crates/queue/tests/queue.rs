//! Queue behaviour against a real ffmpeg. Each test returns early when ffmpeg is missing.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use common::*;
use vidcomp_core::{Action, Calibration, Settings, Trim};
use vidcomp_queue::{JobStatus, Queue, StartError, WeakQueue};

const LONG: Duration = Duration::from_secs(180);

#[test]
fn adding_files_and_folders() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("in folder ü");
    make_clip(&dir, "b clip.mp4", "640x360", 3);
    make_clip(&dir, "A clip.mkv", "640x360", 3);
    make_clip(&dir.join("sub"), "c.mov", "320x240", 2);
    std::fs::write(dir.join("notes.txt"), b"not a video").unwrap();
    std::fs::write(dir.join("old.part.mp4"), b"unfinished").unwrap();
    let loose = make_clip(tmp.path(), "loose.mp4", "320x240", 2);

    let mut s = test_settings(&tmp.path().join("out"));
    s.smart_probe = true;
    let q = Queue::new(s.clone(), Calibration::new(), None);
    assert_eq!(q.add_paths([&dir, &loose], &s), 4);
    let names: Vec<String> = q.snapshot().iter().map(|r| r.name.to_string()).collect();
    assert_eq!(names, ["A clip.mkv", "b clip.mp4", "c.mov", "loose.mp4"]);

    // Same files again, spelled differently: ignored.
    let respelled = loose.to_string_lossy().to_uppercase().replace('\\', "/");
    let dotted = dir.join("sub").join("..").join("b clip.mp4");
    let again = if cfg!(windows) {
        q.add_paths([respelled.as_str()], &s)
    } else {
        0
    };
    assert_eq!(again + q.add_paths([dotted, dir.clone()], &s), 0);

    // Detection queues the waiting complexity probes under the same lock that publishes the
    // encoder list, so once the list is visible a snapshot shows those probes as running.
    // (Waiting for `complexity.is_some()` instead turned a failed probe into a timeout.)
    let t0 = Instant::now();
    while q.encoders().is_none() {
        assert!(t0.elapsed() < LONG, "encoder detection did not finish");
        thread::sleep(Duration::from_millis(20));
    }
    let rows = wait_for(&q, LONG, all_analysed);
    for r in &rows {
        assert_eq!(r.status, JobStatus::Ready, "{}", r.name);
        // The engine redoes the samples on the CPU when NVENC has no free session, so the
        // probe succeeds even while other processes hold every encoder session.
        assert!(
            r.complexity.is_some(),
            "{}: complexity probe failed",
            r.name
        );
        let info = r.info.as_ref().unwrap();
        let plan = r.plan.as_ref().unwrap();
        assert_eq!(
            plan.complexity, r.complexity,
            "plan uses the measured complexity"
        );
        assert!(plan.target_bytes.is_some() && plan.duration > 1.0);
        assert!(info.width > 0 && !r.plan_label().is_empty());
        assert_eq!(r.progress_label(), "Ready");
    }
    assert!(q.encoders().is_some(), "detection finished by now");

    // Turning smart probing off replans without the complexity.
    s.smart_probe = false;
    q.set_settings(&s);
    for r in q.snapshot() {
        assert_eq!(r.plan.as_ref().unwrap().complexity, None);
    }
}

#[test]
fn unreadable_file_fails_with_message() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let bad = tmp.path().join("broken.mp4");
    std::fs::write(&bad, b"this is not a video file at all").unwrap();
    let s = test_settings(tmp.path());
    let q = Queue::new(s.clone(), Calibration::new(), None);
    assert_eq!(q.add_paths([&bad], &s), 1);
    let rows = wait_for(&q, LONG, all_analysed);
    assert_eq!(rows[0].status, JobStatus::Failed);
    assert!(
        rows[0].error.starts_with("Can't read file: "),
        "{}",
        rows[0].error
    );
    assert!(rows[0].info.is_none() && rows[0].plan.is_none());
    assert_eq!(rows[0].plan_label(), "-");
    // Failed jobs aren't started without a reset, and a never-read file can't be reset.
    assert!(matches!(q.start(&s), Err(StartError::NothingToDo)));
    assert_eq!(q.reset(&[rows[0].id]), 0);
}

#[test]
fn run_to_done_under_target_and_summary_once() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let a = make_clip(&tmp.path().join("in"), "a.mp4", "640x360", 3);
    let b = make_clip(&tmp.path().join("in"), "b.mp4", "640x360", 3);
    let out = tmp.path().join("new out folder");
    let s = test_settings(&out);
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let notify = Arc::new(move || {
        c.fetch_add(1, Ordering::SeqCst);
    });
    let q = Queue::new(s.clone(), Calibration::new(), Some(notify));
    q.add_paths([&a, &b], &s);
    wait_for(&q, LONG, all_analysed);
    assert!(
        calls.load(Ordering::SeqCst) > 0,
        "notify fired for analysis"
    );

    let rev = q.revision();
    assert_eq!(q.start(&s).unwrap(), 2);
    assert!(q.is_running() && q.revision() > rev);
    assert!(matches!(q.start(&s), Err(StartError::AlreadyRunning)));
    assert!(out.is_dir(), "output folder created");
    assert!(q.wait_idle(Some(LONG)));

    let rows = q.snapshot();
    for r in &rows {
        assert_eq!(r.status, JobStatus::Done, "{}: {}", r.name, r.error);
        let plan = r.plan.as_ref().unwrap();
        let res = r.result.as_ref().unwrap();
        assert_eq!(plan.action, Action::Encode);
        let target = plan.target_bytes.unwrap();
        assert!(res.size as i64 <= target, "{} > {target}", res.size);
        assert_eq!(std::fs::metadata(&res.output).unwrap().len(), res.size);
        assert!(res.output.starts_with(&*out.to_string_lossy()));
        assert!(!r.in_run && r.progress == 1.0);
        eprintln!(
            "{}: {} bytes (target {target}), {} attempt(s), {:.1}x",
            r.name, res.size, res.attempts, res.speed
        );
    }
    assert_ne!(rows[0].output, rows[1].output);
    assert!(part_files(&out).is_empty());

    let summary = q.take_run_summary().expect("summary after the run");
    assert!(q.take_run_summary().is_none(), "delivered once");
    assert_eq!(
        (
            summary.total,
            summary.done,
            summary.failed,
            summary.cancelled
        ),
        (2, 2, 0, 0)
    );
    assert!(summary.all_succeeded() && summary.should_announce());
    let out_total: u64 = rows.iter().map(|r| r.result.as_ref().unwrap().size).sum();
    assert_eq!(summary.output_bytes, out_total);
    assert_eq!(
        summary.source_bytes,
        rows.iter()
            .map(|r| r.info.as_ref().unwrap().size)
            .sum::<u64>()
    );
    assert_eq!(summary.first_output.as_deref(), Some(&*rows[0].output));
    assert!(summary.message().starts_with("Finished 2 files in "));
    assert!(q.overall().is_none());

    // Everything done -> nothing to start.
    let err = q.start(&s).unwrap_err();
    assert!(matches!(err, StartError::AllDone));
    assert_eq!(
        err.to_string(),
        "Everything is done. Right-click → Reset to compress again."
    );

    // A trim change resets a done job; unknown ids are refused.
    assert!(q.set_trim(rows[0].id, Trim::new(Some(1.0), None)));
    let r0 = q.job(rows[0].id).unwrap();
    assert_eq!(r0.status, JobStatus::Ready);
    assert!(r0.result.is_none() && r0.error.is_empty() && r0.progress == 0.0);
    assert!(r0.plan.as_ref().unwrap().duration < rows[0].plan.as_ref().unwrap().duration);
    assert_eq!(r0.trim_label(), "0:01-end");
    assert!(!q.set_trim(9999, Trim::NONE));

    // Reset applies to finished jobs only.
    assert_eq!(q.reset(&[rows[0].id]), 0);
    assert_eq!(q.reset(&[rows[0].id, rows[1].id]), 1);
    assert_eq!(q.job(rows[1].id).unwrap().status, JobStatus::Ready);
    assert!(calls.load(Ordering::SeqCst) >= 6);
}

#[test]
fn parallel_jobs_limit_is_respected() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clips: Vec<_> = (0..4)
        .map(|i| make_clip(&tmp.path().join("in"), &format!("p{i}.mp4"), "640x360", 4))
        .collect();
    let s = test_settings(&tmp.path().join("out"));
    assert_eq!(s.parallel_jobs, 2);

    // The callback looks at every change it is woken for.
    let weak: Arc<OnceLock<WeakQueue>> = Arc::new(OnceLock::new());
    let max_seen = Arc::new(AtomicUsize::new(0));
    let (w, m) = (Arc::clone(&weak), Arc::clone(&max_seen));
    let notify = Arc::new(move || {
        if let Some(q) = w.get().and_then(WeakQueue::upgrade) {
            let n = q
                .snapshot()
                .iter()
                .filter(|r| r.status == JobStatus::Encoding)
                .count();
            m.fetch_max(n, Ordering::SeqCst);
            if let Some(o) = q.overall() {
                m.fetch_max(o.active, Ordering::SeqCst);
            }
        }
    });
    let q = Queue::new(s.clone(), Calibration::new(), Some(notify));
    let _ = weak.set(q.downgrade());
    assert_eq!(q.add_paths(&clips, &s), 4);
    wait_for(&q, LONG, all_analysed);
    q.start(&s).unwrap();
    let mut polled_max = 0;
    while q.is_running() {
        let n = q
            .snapshot()
            .iter()
            .filter(|r| r.status == JobStatus::Encoding)
            .count();
        polled_max = polled_max.max(n);
        std::thread::sleep(Duration::from_millis(5));
    }
    let seen = max_seen.load(Ordering::SeqCst);
    eprintln!("max encoding at once: callback {seen}, polled {polled_max}");
    assert!(seen <= 2 && polled_max <= 2);
    assert_eq!(polled_max.max(seen), 2, "two encodes did overlap");
    assert!(q.snapshot().iter().all(|r| r.status == JobStatus::Done));
    let summary = q.take_run_summary().unwrap();
    assert_eq!(summary.done, 4);
}

#[test]
fn settings_change_during_run_and_removal_rules() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let long = make_clip(&tmp.path().join("in"), "long.mp4", "1280x720", 12);
    let short = make_clip(&tmp.path().join("in"), "short.mp4", "320x240", 2);
    let later = make_clip(&tmp.path().join("in"), "later.mp4", "640x360", 3);
    let mut s = test_settings(&tmp.path().join("out"));
    s.parallel_jobs = 1;
    s.target_size = 1.0;
    // A slow preset: the long clip must still be encoding when `later` has been analysed
    // (at the fastest one its two passes took 0.7 s, less than one ffprobe start).
    s.speed = 7;
    let q = Queue::new(s.clone(), Calibration::new(), None);
    q.add_paths([&long, &short], &s);
    wait_for(&q, LONG, all_analysed);
    assert_eq!(q.start(&s).unwrap(), 2);

    // Added after the start: not part of the run.
    assert_eq!(q.add_paths([&later], &s), 1);
    let rows = wait_for(&q, LONG, |rows| {
        rows.len() == 3 && rows[2].status == JobStatus::Ready
    });
    let run_target = rows[0].plan.as_ref().unwrap().target_bytes;
    assert!(
        rows[0].in_run && rows[1].in_run && !rows[2].in_run,
        "{:?}",
        rows.iter()
            .map(|r| (r.status, r.in_run))
            .collect::<Vec<_>>()
    );

    let mut changed = s.clone();
    changed.target_size = 0.5;
    q.set_settings(&changed);
    let rows = q.snapshot();
    assert!(q.is_running(), "run still active (long clip)");
    assert_eq!(q.run_settings().unwrap().target_size, 1.0);
    assert_eq!(rows[1].status, JobStatus::Queued);
    assert_eq!(
        rows[1].plan.as_ref().unwrap().target_bytes,
        run_target,
        "queued job keeps run settings"
    );
    assert_eq!(
        rows[2].plan.as_ref().unwrap().target_bytes,
        Some(500_000),
        "idle job replanned"
    );
    assert_ne!(run_target, Some(500_000));

    // Queued/encoding jobs can't be removed, trimmed or reset; clear_all only clears
    // finished ones while running.
    let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(q.remove(&ids[..2]), 0);
    assert!(!q.set_trim(ids[1], Trim::new(Some(0.5), None)));
    assert_eq!(q.reset(&ids[..2]), 0);
    assert_eq!(q.clear_all(), 0);
    assert_eq!(q.len(), 3);

    assert!(q.wait_idle(Some(LONG)));
    let rows = q.snapshot();
    assert!(
        rows[..2].iter().all(|r| r.status == JobStatus::Done),
        "{:?}",
        rows.iter()
            .map(|r| (r.status, r.error.to_string()))
            .collect::<Vec<_>>()
    );
    // After the run the finished jobs keep the plan they ran with.
    assert_eq!(rows[0].plan.as_ref().unwrap().target_bytes, run_target);
    assert!(rows[0].result.as_ref().unwrap().size as i64 <= run_target.unwrap());

    assert_eq!(q.remove(&[ids[2]]), 1);
    assert_eq!(q.clear_finished(), 2);
    assert!(q.is_empty());
    assert!(matches!(q.start(&s), Err(StartError::NothingToDo)));

    // clear_all when idle removes everything, analysing jobs included.
    q.add_paths([&long, &short], &s);
    assert_eq!(q.clear_all(), 2);
    assert!(q.is_empty());
}

#[test]
fn output_folder_error() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip = make_clip(tmp.path(), "x.mp4", "320x240", 1);
    let blocker = tmp.path().join("a file");
    std::fs::write(&blocker, b"x").unwrap();
    let mut s: Settings = test_settings(&blocker.join("out"));
    let q = Queue::new(s.clone(), Calibration::new(), None);
    q.add_paths([&clip], &s);
    let err = q.start(&s).unwrap_err();
    assert!(matches!(err, StartError::OutputDir { .. }), "{err:?}");
    assert!(err.to_string().starts_with("Can't create output folder:\n"));
    assert!(!q.is_running());

    // Starting while the file is still being analysed works: the run waits for it.
    s.output_dir = String::new();
    assert_eq!(q.start(&s).unwrap(), 1);
    assert!(q.wait_idle(Some(LONG)));
    let r = &q.snapshot()[0];
    assert_eq!(r.status, JobStatus::Done, "{}", r.error);
    // Same folder as the source, named by the template.
    assert_eq!(std::path::Path::new(&*r.output).parent(), clip.parent());
}
