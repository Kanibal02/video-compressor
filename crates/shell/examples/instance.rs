//! Single-instance demo, also driven by the cross-process tests.
//!
//! ```text
//! instance <app-id> <send|serve> [--at <unix-ms>] [paths...]
//! ```
//!
//! Both modes call `acquire`. When the paths were forwarded the program prints `forwarded`
//! and exits. When it became primary it prints `primary`; `send` then exits at once (releasing
//! the name), while `serve` prints one `batch` line per forwarded launch (paths separated by
//! tabs) and a `notify` line per wake-up callback, until its stdin closes or a minute passes.
//! `--at` waits until the given wall-clock time first, so several processes can race.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vidcomp_shell::{Startup, acquire};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(app_id), Some(mode)) = (args.next(), args.next()) else {
        eprintln!("usage: instance <app-id> <send|serve> [--at <unix-ms>] [paths...]");
        return ExitCode::from(2);
    };
    let app_id = app_id.to_string_lossy().into_owned();
    let serve = match mode.to_str() {
        Some("send") => false,
        Some("serve") => true,
        _ => {
            eprintln!("mode must be send or serve");
            return ExitCode::from(2);
        }
    };
    let mut rest: Vec<_> = args.collect();
    if rest.first().is_some_and(|a| a == "--at") {
        let Some(at) = rest.get(1).and_then(|s| s.to_str()?.parse::<u64>().ok()) else {
            eprintln!("--at needs a unix time in milliseconds");
            return ExitCode::from(2);
        };
        wait_until(at);
        rest.drain(..2);
    }
    let paths: Vec<PathBuf> = rest.into_iter().map(PathBuf::from).collect();

    let instance = match acquire(&app_id, &paths) {
        Ok(Startup::Forwarded) => {
            say("forwarded");
            return ExitCode::SUCCESS;
        }
        Ok(Startup::Primary(instance)) => instance,
        Err(err) => {
            say(&format!("error\t{err}"));
            return ExitCode::FAILURE;
        }
    };
    say("primary");
    if !serve {
        return ExitCode::SUCCESS;
    }

    instance.set_notify(|| say("notify"));
    let stdin_closed = Arc::new(AtomicBool::new(false));
    std::thread::spawn({
        let stdin_closed = Arc::clone(&stdin_closed);
        move || {
            // Any line or EOF ends the demo; a read error counts as EOF.
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            stdin_closed.store(true, Ordering::SeqCst);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    while !stdin_closed.load(Ordering::SeqCst) && Instant::now() < deadline {
        if let Some(batch) = instance.recv_timeout(Duration::from_millis(50)) {
            let mut line = String::from("batch");
            for path in batch {
                line.push('\t');
                line.push_str(&path.to_string_lossy());
            }
            say(&line);
        }
    }
    ExitCode::SUCCESS
}

/// Prints one line and flushes, so a parent reading the pipe sees it immediately.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn wait_until(unix_ms: u64) {
    let target = UNIX_EPOCH + Duration::from_millis(unix_ms);
    // Sleep most of the way, then spin the last moment so racing processes start together.
    while let Ok(left) = target.duration_since(SystemTime::now()) {
        if left > Duration::from_millis(5) {
            std::thread::sleep(left - Duration::from_millis(3));
        } else {
            std::hint::spin_loop();
        }
    }
}
