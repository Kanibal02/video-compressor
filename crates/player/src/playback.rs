//! Playing through the kept segments: one thread reads pictures, one reads sound, and one
//! puts both out, following the sound card's clock.

use std::io::Read;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use vidcomp_core::process::command;
use vidcomp_core::{MediaInfo, Span};

use crate::audio::{CHUNK_BYTES, Output, RATE};
use crate::cache::Grid;
use crate::ffmpeg::{Group, Job, Proc, lock, run_thread};
use crate::{Frame, Playing, Shared, State};

/// Pictures a second during playback at most.
const MAX_RATE: f64 = 60.0;

/// What is left to play from `start`: the rest of the segment it is in (or the next one) and
/// all later ones. From the top when nothing but a last picture is left.
pub(crate) fn playlist(segments: &[Span], start: f64, frame: f64) -> Vec<Span> {
    let rest = |from: f64| -> Vec<Span> {
        segments
            .iter()
            .filter(|s| s.start >= from || s.end - from > frame * 1.5)
            .map(|s| Span::new(s.start.max(from), s.end))
            .collect()
    };
    let mut parts = rest(start);
    if parts.is_empty() {
        parts = rest(0.0);
    }
    parts
}

/// Source time at `elapsed` seconds into the playlist.
pub(crate) fn source_at(parts: &[Span], mut elapsed: f64) -> f64 {
    for part in parts {
        if elapsed < part.len() {
            return part.start + elapsed.max(0.0);
        }
        elapsed -= part.len();
    }
    parts.last().map_or(0.0, |p| p.end)
}

/// Starts playing the state's segments from its position.
pub(crate) fn start(shared: &Arc<Shared>, state: &mut State, delay: Duration) {
    let parts = playlist(&state.segments, state.position, 1.0 / state.grid.fps);
    if parts.is_empty() {
        return;
    }
    state.position = parts[0].start;
    state.want = None;
    state.epoch += 1;
    let epoch = state.epoch;
    let processes = Arc::new(Group::default());
    state.playing = Some(Playing {
        processes: processes.clone(),
    });
    let shared = shared.clone();
    run_thread("playback", move || {
        // A scrub during playback: don't start processes for every step of the drag.
        thread::sleep(delay);
        if lock(&shared.state).epoch != epoch {
            return;
        }
        run(&shared, epoch, parts, &processes);
        processes.close();
    });
}

/// A picture from the playback decoder.
struct Due {
    /// Seconds since the start of the playlist.
    at: f64,
    /// Its number on the frame grid, when it is exactly the picture a seek there would give.
    index: Option<i64>,
    frame: Arc<Frame>,
}

/// Keeps played and read-ahead pictures, so that stepping after a pause is instant.
fn keep(state: &mut State, pictures: impl IntoIterator<Item = Due>) {
    let playhead = state.grid.index(state.position);
    for due in pictures {
        if let Some(index) = due.index {
            state.cache.insert(index, due.frame, playhead);
        }
    }
}

fn run(shared: &Arc<Shared>, epoch: u64, parts: Vec<Span>, processes: &Arc<Group>) {
    let total: f64 = parts.iter().map(Span::len).sum();
    let grid = lock(&shared.state).grid;
    let rate = grid.fps.min(MAX_RATE);

    let (video_tx, video) = sync_channel::<Due>(8);
    {
        let (shared, processes, parts) = (shared.clone(), processes.clone(), parts.clone());
        run_thread("video", move || {
            read_video(&shared, &processes, &parts, grid, &video_tx)
        });
    }
    let mut output = (!shared.info.audio.is_empty()).then(Output::open).flatten();
    // Half a second of sound in hand.
    let (audio_tx, audio) = sync_channel::<Vec<u8>>(25);
    if output.is_some() {
        let (info, processes, parts) = (shared.info.clone(), processes.clone(), parts.clone());
        run_thread("audio", move || {
            read_audio(&info, &processes, &parts, &audio_tx)
        });
    }

    // Wait for the first picture and the first sound, so both start together.
    let mut next: Option<Due> = None;
    let mut primed = output.is_none();
    // The sound reader has handed over everything it is going to.
    let mut sound_over = false;
    let waiting = Instant::now();
    while next.is_none() || !primed {
        if lock(&shared.state).epoch != epoch {
            return;
        }
        if next.is_none() {
            match video.recv_timeout(Duration::from_millis(5)) {
                Ok(due) => next = Some(due),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        if let Some(out) = &mut output {
            primed = feed(out, &audio, shared, &mut sound_over);
        }
        if waiting.elapsed() > Duration::from_secs(20) {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    if next.is_none() {
        finish(shared, epoch, None, Some("ffmpeg gave no picture to play"));
        return;
    }
    if let Some(out) = &mut output {
        out.start();
    }

    let begun = Instant::now();
    // The monotonic clock, used without a sound device or once the device stops moving.
    let mut base = (0.0, begun);
    let mut last_sound = (0.0, begun);
    let mut video_done = false;
    loop {
        let now = Instant::now();
        let clock = match &mut output {
            Some(out) => {
                feed(out, &audio, shared, &mut sound_over);
                let played = out.played() as f64 / f64::from(RATE);
                if played > last_sound.0 {
                    last_sound = (played, now);
                }
                // Stuck for a second with sound queued: the device is gone. Or no sound is
                // left to move the clock on. Either way carry on without it. (Waiting for a
                // slow disk is neither.)
                let gone = now - last_sound.1 > Duration::from_secs(1) && out.busy();
                if gone || (sound_over && !out.busy()) {
                    base = (played, now);
                    output = None;
                }
                played
            }
            None => base.0 + (now - base.1).as_secs_f64(),
        };

        // The latest picture that is due; earlier ones are skipped.
        let mut show: Option<Due> = None;
        let mut skipped = Vec::new();
        loop {
            if next.is_none() && !video_done {
                match video.try_recv() {
                    Ok(due) => next = Some(due),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => video_done = true,
                }
            }
            match next.take() {
                Some(due) if due.at <= clock + 0.25 / rate => skipped.extend(show.replace(due)),
                later => {
                    next = later;
                    break;
                }
            }
        }

        if clock >= total - 0.001 {
            finish(shared, epoch, show.map(|due| due.frame), None);
            return;
        }
        let changed = show.is_some();
        {
            let mut state = lock(&shared.state);
            if state.epoch != epoch {
                // Paused (or moved): what was read ahead is what a step wants next.
                if state.playing.is_none() && state.grid.offset == grid.offset {
                    let ahead: Vec<Due> = next.into_iter().chain(video.try_iter()).collect();
                    keep(&mut state, skipped.into_iter().chain(show).chain(ahead));
                }
                return;
            }
            state.position = source_at(&parts, clock);
            if let Some(due) = show {
                state.shown = Some(due.frame.clone());
                if state.grid.offset == grid.offset {
                    keep(&mut state, skipped.into_iter().chain([due]));
                }
            }
        }
        if changed {
            (shared.notify)();
        }
        thread::sleep(Duration::from_millis(3));
    }
}

/// Ends playback where it is, unless it was stopped meanwhile.
fn finish(shared: &Shared, epoch: u64, frame: Option<Arc<Frame>>, error: Option<&str>) {
    let mut state = lock(&shared.state);
    if state.epoch != epoch {
        return;
    }
    state.playing = None;
    if let Some(frame) = frame {
        state.shown = Some(frame);
    }
    match error {
        Some(error) => state.error = Some(error.into()),
        // On the last picture, not after it: there no effect would be visible any more, and
        // a new one would start where nothing is left to show it on.
        None => {
            let grid = state.grid;
            state.position = state.segments.last().map_or(0.0, |s| {
                grid.time(grid.index(s.end - 0.5 / grid.fps)).max(s.start)
            });
        }
    }
    drop(state);
    (shared.notify)();
}

/// Moves sound from the reader into free device buffers. True once the device's queue is
/// full or there is nothing more to put in; `over` is set in the latter case.
fn feed(out: &mut Output, audio: &Receiver<Vec<u8>>, shared: &Shared, over: &mut bool) -> bool {
    let volume = f32::from_bits(shared.volume.load(std::sync::atomic::Ordering::Relaxed));
    while out.has_room() {
        match audio.try_recv() {
            Ok(mut chunk) => {
                scale(&mut chunk, volume);
                out.write(&chunk);
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                *over = true;
                return true;
            }
        }
    }
    true
}

/// Applies the volume to 16-bit samples (the device's own volume would be the whole app's).
fn scale(pcm: &mut [u8], volume: f32) {
    if volume >= 1.0 {
        return;
    }
    for sample in pcm.as_chunks_mut::<2>().0 {
        let v = f32::from(i16::from_le_bytes(*sample)) * volume;
        *sample = (v as i16).to_le_bytes();
    }
}

/// Reads each part's pictures in turn. The next part's decoder is started before this one is
/// read, so it has its first pictures ready at the join.
fn read_video(
    shared: &Shared,
    processes: &Group,
    parts: &[Span],
    grid: Grid,
    out: &SyncSender<Due>,
) {
    let (width, height) = shared.size;
    let rate = grid.fps.min(MAX_RATE);
    // Below the cap, playback shows the same pictures a seek does.
    let aligned = grid.fps <= MAX_RATE;
    let spawn = |part: &Span| -> Option<(Proc, u8)> {
        let level = shared.decoder.level();
        let mut job = Job::new(shared.size, level);
        if aligned {
            (job.start, job.shift) = grid.seek_point(grid.index(part.start), rate);
        } else {
            job.start = part.start;
        }
        job.rate = Some(format!("{rate}"));
        job.count = count(part, rate);
        let proc = processes.spawn(&job.command(&shared.info, false))?;
        Some((proc, level))
    };
    let mut ahead = None;
    let mut elapsed = 0.0;
    for (i, part) in parts.iter().enumerate() {
        let Some((mut proc, mut level)) = ahead.take().or_else(|| spawn(part)) else {
            return;
        };
        ahead = parts.get(i + 1).and_then(spawn);
        let mut last = None;
        let mut k = 0;
        let first = grid.index(part.start);
        let base = if aligned {
            grid.time(first)
        } else {
            part.start
        };
        while k < count(part, rate) {
            let rgba = match proc.read_picture(width, height) {
                Some(rgba) => {
                    last = Some(rgba.clone());
                    rgba
                }
                // Nothing at all: the hardware can't, or playback was stopped.
                None if k == 0
                    && !processes.is_closed()
                    && shared.decoder.fall_back_from(level) =>
                {
                    let Some(again) = spawn(part) else {
                        return;
                    };
                    (proc, level) = again;
                    continue;
                }
                // The video ends before the part does: hold its last picture.
                None => match &last {
                    Some(rgba) => rgba.clone(),
                    None => break,
                },
            };
            let offset = k as f64 / rate;
            let frame = Frame {
                time: base + offset,
                width,
                height,
                rgba,
            };
            let due = Due {
                at: elapsed + offset,
                index: aligned.then_some(first + k as i64),
                frame: Arc::new(frame),
            };
            if out.send(due).is_err() {
                return;
            }
            k += 1;
        }
        proc.stop();
        elapsed += part.len();
    }
}

fn count(part: &Span, rate: f64) -> u64 {
    ((part.len() * rate).round() as u64).max(1)
}

/// Reads each part's sound in turn, exactly as long as the part, so that sound and picture
/// stay together across the joins.
fn read_audio(info: &MediaInfo, processes: &Group, parts: &[Span], out: &SyncSender<Vec<u8>>) {
    let spawn = |part: &Span| -> Option<Proc> {
        let mut cmd = command(vidcomp_core::ffmpeg_path(), false);
        cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-ss"]);
        cmd.arg(format!("{:.6}", part.start));
        cmd.arg("-t").arg(format!("{:.6}", part.len()));
        cmd.arg("-i").arg(&info.path);
        cmd.args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "2", "-ar"]);
        cmd.arg(RATE.to_string()).args(["-f", "s16le", "-"]);
        processes.spawn(&cmd)
    };
    let mut ahead = None;
    let mut pending = Vec::with_capacity(CHUNK_BYTES * 2);
    // Sample positions are taken from the running total, so rounding can't add up.
    let (mut elapsed, mut written) = (0.0, 0u64);
    for (i, part) in parts.iter().enumerate() {
        let Some(mut proc) = ahead.take().or_else(|| spawn(part)) else {
            return;
        };
        ahead = parts.get(i + 1).and_then(spawn);
        elapsed += part.len();
        let until = (elapsed * f64::from(RATE)).round() as u64;
        let mut left = (until - written) as usize * 4;
        written = until;
        let mut buffer = [0u8; CHUNK_BYTES];
        while left > 0 {
            let want = left.min(CHUNK_BYTES);
            let got = match proc.stdout.read(&mut buffer[..want]) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            pending.extend_from_slice(&buffer[..got]);
            left -= got;
            while pending.len() >= CHUNK_BYTES {
                if out.send(pending.drain(..CHUNK_BYTES).collect()).is_err() {
                    return;
                }
            }
        }
        proc.stop();
        // A sound track that is shorter than the video: silence.
        while left > 0 {
            let fill = left.min(CHUNK_BYTES - pending.len());
            pending.resize(pending.len() + fill, 0);
            left -= fill;
            if pending.len() == CHUNK_BYTES && out.send(std::mem::take(&mut pending)).is_err() {
                return;
            }
        }
    }
    if !pending.is_empty() {
        let _ = out.send(pending);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_walks_the_segments() {
        let s = |a, b| Span::new(a, b);
        let segments = [s(0.0, 3.0), s(7.0, 10.0), s(13.0, 20.0)];
        let f = 1.0 / 60.0;
        assert_eq!(playlist(&segments, 0.0, f), segments);
        // Inside a segment, inside a gap, after the last one.
        assert_eq!(playlist(&segments, 8.0, f), [s(8.0, 10.0), s(13.0, 20.0)]);
        assert_eq!(playlist(&segments, 5.0, f), segments[1..]);
        assert_eq!(playlist(&segments, 20.0, f), segments);
        // On the last picture, where playback stops: from the top.
        assert_eq!(playlist(&segments, 20.0 - f, f), segments);
        assert_eq!(playlist(&segments, 10.0 - f, f), segments[2..]);
        assert_eq!(playlist(&[s(0.0, f)], 0.0, f), [s(0.0, f)]);
        assert!(playlist(&[], 1.0, f).is_empty());
        assert_eq!(source_at(&segments, 0.0), 0.0);
        assert_eq!(source_at(&segments, 2.5), 2.5);
        assert_eq!(source_at(&segments, 3.0), 7.0);
        assert_eq!(source_at(&segments, 6.5), 13.5);
        assert_eq!(source_at(&segments, 99.0), 20.0);
    }

    #[test]
    fn volume_scales_the_samples() {
        let mut pcm = [1000i16.to_le_bytes(), (-1000i16).to_le_bytes()].concat();
        scale(&mut pcm, 0.5);
        assert_eq!(
            pcm,
            [500i16.to_le_bytes(), (-500i16).to_le_bytes()].concat()
        );
    }
}
