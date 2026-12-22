//! Prints how fast the player answers on real files, without any audible sound.
//!
//! `cargo run --release -p vidcomp-player --example latency -- <png dir> <video>...`

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use vidcomp_core::Span;
use vidcomp_player::{Frame, Player, Seek};

fn wait(what: &str, mut done: impl FnMut() -> bool) -> f64 {
    let t = Instant::now();
    while !done() {
        if t.elapsed() > Duration::from_secs(40) {
            println!("  TIMEOUT waiting for {what}");
            break;
        }
        sleep(Duration::from_millis(1));
    }
    t.elapsed().as_secs_f64() * 1000.0
}

fn save(dir: &Path, name: &str, frame: &Frame) {
    let size = format!("{}x{}", frame.width, frame.height);
    let child = Command::new(vidcomp_core::ffmpeg_path())
        .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgba"])
        .args(["-s", &size, "-i", "-"])
        .arg(dir.join(name))
        .stdin(Stdio::piped())
        .spawn();
    if let Ok(mut child) = child {
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(&frame.rgba);
        }
        let _ = child.wait();
    }
}

/// The full-size picture of time `t` (not a small scrub picture) is up.
fn shows(player: &Player, t: f64) -> bool {
    player
        .frame()
        .is_some_and(|f| (f.time - t).abs() < 0.009 && f.width.max(f.height) > 320)
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let Some(dir) = args.next() else {
        println!("usage: latency <png dir> <video>...");
        return;
    };
    let dir = Path::new(&dir);
    let _ = std::fs::create_dir_all(dir);
    vidcomp_core::prewarm_tools();
    for (n, path) in args.enumerate() {
        let info = match vidcomp_core::probe(Path::new(&path)) {
            Ok(info) => Arc::new(info),
            Err(e) => {
                println!("{e}");
                continue;
            }
        };
        println!(
            "== clip {n}: {} {}x{} {:.3} fps, {:.1} s, rotation {}",
            info.vcodec, info.width, info.height, info.fps, info.duration, info.rotation
        );
        let at = |t: f64| (t * info.fps + 0.01).floor() / info.fps;

        let opened = Instant::now();
        let ms = |i: Instant| i.elapsed().as_secs_f64() * 1000.0;
        let mut player = Player::open(info.clone(), (1280, 720), Arc::new(|| {}));
        player.set_volume(0.0);
        wait("first frame", || player.frame().is_some());
        println!("  open to first frame      {:6.0} ms", ms(opened));
        wait("first thumbnail", || !player.thumbnails().is_empty());
        println!("  first scrub picture      {:6.0} ms", ms(opened));
        wait("keyframes", || player.keyframes().is_some());
        let keys = player.keyframes().unwrap_or_default();
        println!(
            "  keyframes                {:6.0} ms, {}",
            ms(opened),
            keys.len()
        );
        let (mut count, mut since) = (0, Instant::now());
        wait("all thumbnails", || {
            let now = player.thumbnails().len();
            if now != count {
                (count, since) = (now, Instant::now());
            }
            since.elapsed() > Duration::from_millis(900)
        });
        println!(
            "  all scrub pictures       {:6.0} ms, {count}",
            ms(opened) - ms(since)
        );
        if let Some(f) = player.frame() {
            save(dir, &format!("{n}-first.png"), &f);
        }
        let thumbs = player.thumbnails();
        if let Some(f) = thumbs.get(thumbs.len() / 2) {
            println!(
                "  thumbnail                {}x{} at {:.2} s",
                f.width, f.height, f.time
            );
            save(dir, &format!("{n}-thumb.png"), f);
        }

        for t in [17.3, 30.0] {
            player.seek(t, Seek::Exact);
            let ms = wait("exact seek", || shows(&player, at(t)));
            println!("  exact seek to {t:4}       {ms:6.0} ms");
        }
        if let Some(f) = player.frame() {
            save(dir, &format!("{n}-seek30.png"), &f);
        }
        sleep(Duration::from_millis(1500));
        let mut worst = 0.0f64;
        for step in [1, 1, 1, -1, -1, -1, -1, -1, 10, -10] {
            player.step(step);
            let want = player.position();
            worst = worst.max(wait("step", || shows(&player, want)));
        }
        println!("  step (worst of 10)       {worst:6.0} ms");
        let same = player.frame().zip(player.frame());
        println!(
            "  same Arc when unchanged  {}",
            same.is_some_and(|(a, b)| Arc::ptr_eq(&a, &b))
        );

        let t = Instant::now();
        player.seek(25.0, Seek::Scrub);
        let near = player.frame().map_or(-1.0, |f| f.time);
        println!(
            "  scrub to 25: at once     {:6.2} ms, picture of {near:.2} s",
            ms(t)
        );
        let exact = wait("scrub rest", || shows(&player, at(25.0)));
        println!("  scrub to 25: exact after {exact:6.0} ms");
        let mut longest = 0.0f64;
        for i in 0..60 {
            let t = Instant::now();
            player.seek(3.0 + f64::from(i) * 0.5, Seek::Scrub);
            let _ = player.frame();
            longest = longest.max(ms(t));
            sleep(Duration::from_millis(16));
        }
        println!("  60 drag scrubs, slowest call {longest:.2} ms");

        // 2 s, a gap, then 3.5 s.
        let segments = vec![Span::new(5.0, 7.0), Span::new(12.0, 15.5)];
        player.seek(5.0, Seek::Exact);
        wait("seek", || shows(&player, at(5.0)));
        let t = Instant::now();
        player.play(segments);
        wait("playback", || player.position() > 5.0);
        println!("  play: starts after       {:6.0} ms", ms(t));
        let started = Instant::now();
        let (mut pictures, mut last) = (0, 0usize);
        let (mut sum, mut max, mut samples, mut stall) = (0.0, 0.0f64, 0, 0.0f64);
        let mut changed = Instant::now();
        // Saved after the loop: writing a PNG takes long enough to spoil the figures.
        let mut shot = None;
        while player.is_playing() && started.elapsed() < Duration::from_secs(12) {
            let position = player.position();
            if let Some(f) = player.frame() {
                let ptr = Arc::as_ptr(&f) as usize;
                if ptr != last {
                    (last, pictures) = (ptr, pictures + 1);
                    stall = stall.max(ms(changed));
                    changed = Instant::now();
                }
                // Not across the gap, where one of the two has already jumped.
                if (position - f.time).abs() < 2.0 && started.elapsed().as_secs_f64() > 0.1 {
                    let off = position - f.time;
                    sum += off;
                    max = max.max(off.abs());
                    samples += 1;
                }
                if shot.is_none() && position > 13.0 {
                    shot = Some(f);
                }
            }
            sleep(Duration::from_millis(2));
        }
        let secs = started.elapsed().as_secs_f64();
        println!(
            "  played 5.5 s in {secs:.2} s: {pictures} pictures = {:.1} fps",
            f64::from(pictures) / secs
        );
        println!(
            "  sound clock minus picture time: mean {:.1} ms, worst {:.1} ms; longest wait for a picture {stall:.0} ms",
            sum / f64::from(samples.max(1)) * 1000.0,
            max * 1000.0
        );
        println!("  ends at {:.2} s", player.position());
        if let Some(f) = shot {
            save(dir, &format!("{n}-playing.png"), &f);
        }

        player.play(vec![Span::new(0.0, info.duration)]);
        sleep(Duration::from_millis(1200));
        let t = Instant::now();
        player.pause();
        println!("  pause returns in         {:6.2} ms", ms(t));
        let paused = player.position();
        let settle = wait("paused frame", || shows(&player, at(paused)));
        sleep(Duration::from_millis(100));
        player.step(1);
        let want = player.position();
        let step = wait("step", || shows(&player, want));
        sleep(Duration::from_millis(700));
        player.step(-5);
        let want = player.position();
        let back = wait("step back", || shows(&player, want));
        println!("  5 frames back after the pause {back:.0} ms");
        println!("  paused at {paused:.3}: exact frame {settle:.0} ms, next step {step:.0} ms");
        if let Some(e) = player.error() {
            println!("  ERROR {e}");
        }
        player.play(vec![Span::new(0.0, info.duration)]);
        sleep(Duration::from_millis(500));
        let t = Instant::now();
        drop(player);
        println!("  drop while playing       {:6.2} ms", ms(t));
    }
    sleep(Duration::from_millis(800));
    // Only the two suspended keepers of vidcomp_core should be left.
    let query = format!(
        "Get-CimInstance Win32_Process -Filter \"ParentProcessId={}\" | ForEach-Object {{ $_.Name }}",
        std::process::id()
    );
    if let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-Command", &query])
        .output()
    {
        let names = String::from_utf8_lossy(&out.stdout);
        println!(
            "children left: {}",
            names.split_whitespace().collect::<Vec<_>>().join(" ")
        );
    }
}
