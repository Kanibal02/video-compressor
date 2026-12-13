//! Stopping a run and dropping a busy queue. Its own test binary, so the ffmpeg processes
//! counted as children of this process can only come from this test.

mod common;

use std::time::{Duration, Instant};

use common::*;
use vidcomp_core::Calibration;
use vidcomp_queue::{JobStatus, Queue};

const LONG: Duration = Duration::from_secs(180);

#[test]
fn stop_and_drop_leave_nothing_behind() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let clip_dir = tmp.path().join("in");
    let clips: Vec<_> = (0..3)
        .map(|i| make_clip(&clip_dir, &format!("long{i}.mp4"), "1280x720", 20))
        .collect();
    let out = tmp.path().join("out");
    let mut s = test_settings(&out);
    s.parallel_jobs = 1;
    s.target_size = 2.0;
    // Slowest x264 preset: the first encode must still be running after the child-process
    // check below (which takes a second or two).
    s.speed = 7;
    let q = Queue::new(s.clone(), Calibration::new(), None);
    q.add_paths(&clips, &s);
    wait_for(&q, LONG, all_analysed);

    // --- stop() mid-run
    assert_eq!(q.start(&s).unwrap(), 3);
    wait_for(&q, LONG, |rows| {
        rows[0].status == JobStatus::Encoding && rows[0].progress > 0.0
    });
    let before = ffmpeg_children();
    if let Some(n) = before {
        assert!(n >= 1, "the child-process check sees the running encode");
    }
    let t0 = Instant::now();
    q.stop();
    assert!(q.wait_idle(Some(Duration::from_secs(30))));
    let stop_time = t0.elapsed();
    let rows = q.snapshot();
    assert!(
        rows.iter().all(|r| r.status == JobStatus::Cancelled),
        "{:?}",
        rows.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
    let outputs = std::fs::read_dir(&out).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(outputs, 0, "no outputs written");
    let after = ffmpeg_children();
    eprintln!("stop: idle after {stop_time:?}; ffmpeg children before {before:?}, after {after:?}");
    if let Some(n) = after {
        assert_eq!(n, 0);
    }
    let summary = q.take_run_summary().unwrap();
    assert_eq!((summary.done, summary.cancelled), (0, 3));
    assert!(!summary.should_announce());
    assert!(
        summary.message().ends_with("  ·  3 cancelled"),
        "{}",
        summary.message()
    );

    // Cancelled jobs can be started again directly.
    assert_eq!(q.start(&s).unwrap(), 3);
    wait_for(&q, LONG, |rows| {
        rows[0].status == JobStatus::Encoding && rows[0].progress > 0.0
    });

    // --- dropping the last handle mid-run
    let t0 = Instant::now();
    drop(q);
    let drop_time = t0.elapsed();
    let after_drop = ffmpeg_children();
    eprintln!("drop: returned after {drop_time:?}; ffmpeg children {after_drop:?}");
    if let Some(n) = after_drop {
        assert_eq!(n, 0);
    }
    assert!(part_files(&out).is_empty(), "{:?}", part_files(&out));
}
