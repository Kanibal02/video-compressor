//! Single-instance behaviour in one process and across processes (using the `instance`
//! example). Each test uses its own app id, so they run in parallel without meeting.
#![cfg(windows)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vidcomp_shell::{Instance, Startup, acquire};

/// Keeps the child processes from creating console windows.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LINE_TIMEOUT: Duration = Duration::from_secs(15);

fn unique_id(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("vidcomp-it-{}-{nanos}-{tag}", std::process::id())
}

fn fake_path(i: usize) -> PathBuf {
    PathBuf::from(format!(r"C:\vidcomp shell test\clip {i} ünï 日本.mp4"))
}

fn primary(app_id: &str) -> Instance {
    match acquire(app_id, &[]).expect("acquire") {
        Startup::Primary(instance) => instance,
        Startup::Forwarded => panic!("expected to become primary"),
    }
}

fn example_exe() -> PathBuf {
    // The test binary sits somewhere under target/<profile>/ (deps/, or build/<pkg>/<hash>/out/
    // with the newer build-dir layout); the example is in target/<profile>/examples/.
    let exe = std::env::current_exe().expect("current exe");
    exe.ancestors()
        .map(|dir| dir.join("examples").join("instance.exe"))
        .find(|candidate| candidate.is_file())
        .expect("examples/instance.exe missing: run `cargo test -p vidcomp-shell`")
}

/// A child running the example, with its stdout lines arriving on a channel.
struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Proc {
    fn spawn(app_id: &str, mode: &str, at: Option<u128>, paths: &[PathBuf]) -> Self {
        let mut cmd = Command::new(example_exe());
        cmd.arg(app_id).arg(mode);
        if let Some(at) = at {
            cmd.arg("--at").arg(at.to_string());
        }
        cmd.args(paths)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn().expect("spawn example");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn line(&self) -> String {
        self.lines
            .recv_timeout(LINE_TIMEOUT)
            .expect("child printed nothing in time")
    }

    /// Closes stdin, which makes a `serve` child exit normally, and waits for it.
    fn finish(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"\n");
        }
        let status = self.child.wait().expect("wait");
        assert!(status.success(), "{status}");
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // Only reached with the child still running when a test failed: do not leak it.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn start_time_in(delay: Duration) -> u128 {
    (SystemTime::now() + delay)
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis()
}

fn batch_paths(line: &str) -> Vec<PathBuf> {
    let mut parts = line.split('\t');
    assert_eq!(parts.next(), Some("batch"), "unexpected line {line:?}");
    parts.map(PathBuf::from).collect()
}

#[test]
fn primary_receives_paths_and_wake_ups_from_one_secondary() {
    let id = unique_id("one");
    let instance = primary(&id);
    let notified = Arc::new(AtomicUsize::new(0));
    instance.set_notify({
        let notified = Arc::clone(&notified);
        move || {
            notified.fetch_add(1, Ordering::SeqCst);
        }
    });

    let paths = vec![
        fake_path(1),
        fake_path(2),
        PathBuf::from("relative clip.mp4"),
    ];
    let sender = {
        let id = id.clone();
        let paths = paths.clone();
        thread::spawn(move || acquire(&id, &paths).expect("forward"))
    };
    assert!(matches!(sender.join().expect("join"), Startup::Forwarded));
    let got = instance.try_recv().expect("paths queued before the ack");
    assert_eq!(got[..2], paths[..2]);
    // Relative paths are resolved by the sender, against its own working directory.
    assert_eq!(
        got[2],
        std::env::current_dir().unwrap().join("relative clip.mp4")
    );
    assert_eq!(notified.load(Ordering::SeqCst), 1);

    // A launch with no files is still a "come to the front" request.
    assert!(matches!(acquire(&id, &[]).unwrap(), Startup::Forwarded));
    assert_eq!(instance.try_recv(), Some(Vec::new()));
    assert_eq!(notified.load(Ordering::SeqCst), 2);
    assert_eq!(instance.drain().count(), 0);
}

#[test]
fn eight_simultaneous_threads_all_get_through() {
    let id = unique_id("threads");
    let instance = primary(&id);
    let barrier = Arc::new(Barrier::new(8));
    let senders: Vec<_> = (0..8)
        .map(|i| {
            let id = id.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                acquire(&id, &[fake_path(i)]).expect("forward")
            })
        })
        .collect();
    for sender in senders {
        assert!(matches!(sender.join().expect("join"), Startup::Forwarded));
    }
    let got: BTreeSet<PathBuf> = instance.drain().flatten().collect();
    let want: BTreeSet<PathBuf> = (0..8).map(fake_path).collect();
    assert_eq!(got, want);
}

#[test]
fn eight_simultaneous_processes_reach_a_running_primary() {
    let id = unique_id("procs");
    let server = Proc::spawn(&id, "serve", None, &[]);
    assert_eq!(server.line(), "primary");

    let at = start_time_in(Duration::from_millis(1500));
    let senders: Vec<_> = (0..8)
        .map(|i| Proc::spawn(&id, "send", Some(at), &[fake_path(i), fake_path(100 + i)]))
        .collect();
    for sender in &senders {
        assert_eq!(sender.line(), "forwarded");
    }
    let mut got = Vec::new();
    let mut notifies = 0;
    while got.len() < 8 || notifies < 8 {
        let line = server.line();
        if line == "notify" {
            notifies += 1;
        } else {
            got.push(batch_paths(&line));
        }
    }
    got.sort();
    let mut want: Vec<_> = (0..8)
        .map(|i| vec![fake_path(i), fake_path(100 + i)])
        .collect();
    want.sort();
    assert_eq!(got, want, "each launch arrives whole, as its own batch");
    for sender in senders {
        sender.finish();
    }
    server.finish();
    // The server exited normally, so the name is free again.
    drop(primary(&id));
}

#[test]
fn simultaneous_launches_without_a_primary_elect_exactly_one() {
    let id = unique_id("race");
    let at = start_time_in(Duration::from_millis(1500));
    let procs: Vec<_> = (0..8)
        .map(|i| Proc::spawn(&id, "serve", Some(at), &[fake_path(i)]))
        .collect();
    let mut primary_index = None;
    for (i, proc) in procs.iter().enumerate() {
        match proc.line().as_str() {
            "primary" => {
                assert!(primary_index.is_none(), "two primaries");
                primary_index = Some(i);
            }
            "forwarded" => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    let primary_index = primary_index.expect("one primary");
    let server = &procs[primary_index];
    let mut got = BTreeSet::new();
    while got.len() < 7 {
        let line = server.line();
        if line != "notify" {
            got.extend(batch_paths(&line));
        }
    }
    let want: BTreeSet<_> = (0..8)
        .filter(|&i| i != primary_index)
        .map(fake_path)
        .collect();
    assert_eq!(got, want);
    for proc in procs {
        proc.finish();
    }
}

#[test]
fn secondary_without_primary_becomes_primary() {
    let id = unique_id("alone");
    let proc = Proc::spawn(&id, "send", None, &[fake_path(1)]);
    assert_eq!(proc.line(), "primary");
    proc.finish();
}

#[test]
fn crashed_primary_does_not_block_new_launches() {
    let id = unique_id("crash");
    let mut server = Proc::spawn(&id, "serve", None, &[]);
    assert_eq!(server.line(), "primary");
    // TerminateProcess: no destructors, the mutex is abandoned and the pipe torn down by the
    // kernel.
    server.child.kill().expect("kill");
    server.child.wait().expect("wait");
    let started = Instant::now();
    let instance = primary(&id);
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(instance);
}

#[test]
fn dropping_the_primary_releases_the_name() {
    let id = unique_id("drop");
    let first = primary(&id);
    // While it lives, another acquire forwards to it.
    assert!(matches!(
        acquire(&id, &[fake_path(1)]).unwrap(),
        Startup::Forwarded
    ));
    assert_eq!(first.try_recv(), Some(vec![fake_path(1)]));
    let started = Instant::now();
    drop(first);
    assert!(started.elapsed() < Duration::from_secs(1), "drop is prompt");
    let second = primary(&id);
    drop(second);

    // Same across processes: a primary that exits normally frees the name.
    let proc = Proc::spawn(&id, "send", None, &[]);
    assert_eq!(proc.line(), "primary");
    proc.finish();
    drop(primary(&id));
}

#[test]
fn invalid_app_ids_are_rejected() {
    assert!(acquire("", &[]).is_err());
    assert!(acquire(r"Global\x", &[]).is_err());
}
