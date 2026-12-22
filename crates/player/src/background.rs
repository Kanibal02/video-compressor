//! The two passes over the whole file: where the keyframes are, and the small pictures for
//! scrubbing and the timeline.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use vidcomp_core::process::command;

use crate::cache::Grid;
use crate::ffmpeg::{Decoder, Job, fit, lock};
use crate::{Frame, Shared};

/// Longest side of a thumbnail.
const THUMB: u32 = 320;
/// Most thumbnails kept.
const MAX_THUMBS: usize = 300;
/// Above this length, pictures are fetched one seek at a time instead of reading through.
const LONG: f64 = 900.0;

/// Lists the keyframes by letting ffmpeg's demuxer skip everything else, which for mp4 and
/// mkv reads only the keyframes (well under a second where reading every packet took ten).
pub(crate) fn keyframes(shared: &Shared) {
    let mut cmd = command(vidcomp_core::ffmpeg_path(), true);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-discard:v",
        "nokey",
        "-i",
    ]);
    cmd.arg(&shared.info.path);
    cmd.args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "-"]);
    let Some(mut proc) = shared.processes.spawn(&cmd) else {
        return;
    };
    let mut text = Vec::new();
    let read = proc.stdout.read_to_end(&mut text).is_ok();
    let ok = read && proc.child.wait().is_ok_and(|s| s.success());
    let complaint = proc.finish();
    let keys = parse_framecrc(&String::from_utf8_lossy(&text));
    if !ok || keys.is_empty() {
        log::info!("could not list the keyframes: {complaint}");
        return;
    }
    let mut state = lock(&shared.state);
    // A video stream that starts after the sound moves the whole frame grid.
    let first = keys[0];
    if first.abs() > 0.5 / state.grid.fps {
        state.grid = Grid {
            offset: first,
            ..Grid::new(state.grid.fps, shared.info.duration - first)
        };
        state.cache.clear();
        let index = state.grid.index(state.position);
        shared.want(&mut state, index, Duration::ZERO);
    }
    state.keyframes = Some(Arc::new(keys));
    drop(state);
    (shared.notify)();
}

/// Times of the keyframe packets in a `framecrc` listing.
pub(crate) fn parse_framecrc(text: &str) -> Vec<f64> {
    let mut tick = None;
    let mut keys = Vec::new();
    for line in text.lines() {
        if let Some(tb) = line.strip_prefix("#tb 0:") {
            tick = tb.trim().split_once('/').and_then(|(n, d)| {
                let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
                (d > 0.0).then_some(n / d)
            });
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        // Flags are only printed when they aren't exactly "keyframe".
        let key = fields
            .iter()
            .find_map(|f| f.strip_prefix("F=0x"))
            .is_none_or(|f| u32::from_str_radix(f, 16).is_ok_and(|f| f & 1 != 0));
        let pts = fields.get(2).and_then(|f| f.parse::<f64>().ok());
        if let (Some(tick), Some(pts), true) = (tick, pts, key) {
            keys.push((pts * tick).max(0.0));
        }
    }
    keys.sort_by(f64::total_cmp);
    keys.dedup();
    keys
}

pub(crate) fn thumbnails(shared: &Shared) {
    let info = &shared.info;
    let size = fit(info.width, info.height, (THUMB, THUMB));
    let duration = info.duration.max(0.0);
    if duration > LONG {
        by_seeking(shared, size);
        return;
    }
    // Decoding only the keyframes covers a 40 s 4K clip in about a second.
    let spacing = duration / MAX_THUMBS as f64;
    let mut job = Job::new(size, 0);
    job.keyframes_only = true;
    job.select = Some(format!(
        "select=isnan(prev_selected_t)+gte(t-prev_selected_t\\,{spacing:.3})"
    ));
    read_through(shared, job);
    // Recordings with few keyframes leave long holes: read every picture for those.
    let widest = {
        let thumbs = lock(&shared.state).thumbnails.clone();
        let times = std::iter::once(0.0)
            .chain(thumbs.iter().map(|f| f.time))
            .chain(std::iter::once(duration));
        times
            .clone()
            .zip(times.skip(1))
            .map(|(a, b)| b - a)
            .fold(0.0, f64::max)
    };
    if widest > (duration / 40.0).max(2.0) {
        let mut job = Job::new(size, 0);
        job.rate = Some(format!("{}", 120.0 / duration.max(1.0)));
        read_through(shared, job);
    }
}

/// One pass of `job` over the file, adding each picture as it comes.
fn read_through(shared: &Shared, mut job: Job) {
    let decoder = Decoder::new(&shared.info);
    job.times = true;
    loop {
        job.level = decoder.level();
        let Some(mut proc) = shared.processes.spawn(&job.command(&shared.info, true)) else {
            return;
        };
        let mut got = 0;
        while let Some(rgba) = proc.read_picture(job.size.0, job.size.1) {
            let Ok(time) = proc.times.recv_timeout(Duration::from_secs(5)) else {
                break;
            };
            got += 1;
            add(shared, time, job.size, rgba);
        }
        let complaint = proc.finish();
        if got > 0 || lock(&shared.state).closed || !decoder.fall_back_from(job.level) {
            if got == 0 {
                log::info!("no thumbnails: {complaint}");
            }
            return;
        }
    }
}

/// Long files: one seek per picture, coarse first so the whole timeline fills early.
fn by_seeking(shared: &Shared, size: (u32, u32)) {
    let decoder = Decoder::new(&shared.info);
    let count = 256u32;
    for i in 0..count {
        // Bit reversal visits 0, 1/2, 1/4, 3/4, ...
        let place = i.reverse_bits() >> (32 - count.trailing_zeros());
        let time = shared.info.duration * f64::from(place) / f64::from(count);
        loop {
            let mut job = Job::new(size, decoder.level());
            job.start = time;
            job.keyframes_only = true;
            job.count = 1;
            let Some(mut proc) = shared.processes.spawn(&job.command(&shared.info, true)) else {
                return;
            };
            let rgba = proc.read_picture(size.0, size.1);
            proc.finish();
            match rgba {
                Some(rgba) => add(shared, time, size, rgba),
                None if i == 0 && decoder.fall_back_from(job.level) => continue,
                None => {}
            }
            break;
        }
        if lock(&shared.state).closed {
            return;
        }
    }
}

fn add(shared: &Shared, time: f64, size: (u32, u32), rgba: Vec<u8>) {
    let frame = Arc::new(Frame {
        time: time.max(0.0),
        width: size.0,
        height: size.1,
        rgba,
    });
    let mut state = lock(&shared.state);
    if state.closed {
        return;
    }
    let thumbs = Arc::make_mut(&mut state.thumbnails);
    let at = thumbs.partition_point(|f| f.time < frame.time);
    let taken = thumbs.get(at).is_some_and(|f| f.time - frame.time < 0.001);
    if taken || thumbs.len() >= MAX_THUMBS {
        return;
    }
    thumbs.insert(at, frame);
    drop(state);
    (shared.notify)();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_come_from_the_listing() {
        let text = "#software: x\n#tb 0: 1/15360\n\
                    0,      -1280,          0,      256,    55258, 0x9ce6654a\n\
                    0,      -1024,        256,      256,     8873, 0x96b73c83, F=0x0\n\
                    0,      14080,      15360,      256,    32978, 0x889b02fc\n\
                    0,      29440,      30720,      256,    23056, 0xec72b812, F=0x3\n";
        assert_eq!(parse_framecrc(text), [0.0, 1.0, 2.0]);
    }
}
