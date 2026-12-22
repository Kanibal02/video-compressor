//! The cut editor's preview player: frames for scrubbing, stepping and playback, sound, and
//! the timeline's thumbnails and keyframes. It knows nothing about any UI toolkit.
//!
//! All times are seconds in the source file. Every call returns at once; results arrive from
//! background threads, which call the `notify` callback so the UI can repaint and ask again.

mod audio;
mod background;
mod cache;
mod ffmpeg;
mod playback;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use vidcomp_core::{MediaInfo, Span};

use crate::cache::{Cache, Grid};
use crate::ffmpeg::{Decoder, Group, Job, fit, lock, run_thread};

/// One decoded picture, display-oriented (rotation applied).
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// Source time of the picture.
    pub time: f64,
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, alpha always 255.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seek {
    /// While dragging: show the nearest picture that is available right away, then the exact
    /// one if the playhead stays. Newer seeks replace older ones.
    Scrub,
    /// The exact frame at this time.
    Exact,
}

/// Called from background threads when there is something new to show.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// How long a scrub has to rest before the exact frame is decoded.
const SCRUB_REST: Duration = Duration::from_millis(100);

/// What the player and its threads share.
struct Shared {
    info: Arc<MediaInfo>,
    size: (u32, u32),
    notify: Notify,
    decoder: Decoder,
    /// The seek decoder's and the background passes' processes.
    processes: Group,
    volume: AtomicU32,
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    closed: bool,
    grid: Grid,
    position: f64,
    shown: Option<Arc<Frame>>,
    cache: Cache,
    want: Option<Want>,
    run: Option<Run>,
    /// The current decode was killed on purpose, so its silence means nothing.
    cancelled: bool,
    playing: Option<Playing>,
    /// Counts playbacks, so that a stopped one can't write any more.
    epoch: u64,
    segments: Vec<Span>,
    thumbnails: Arc<Vec<Arc<Frame>>>,
    keyframes: Option<Arc<Vec<f64>>>,
    error: Option<String>,
}

/// A picture somebody is waiting for.
#[derive(Clone, Copy)]
struct Want {
    index: i64,
    due: Instant,
}

/// The decode the seek thread is reading right now.
struct Run {
    child: Arc<vidcomp_core::process::Child>,
    from: i64,
    to: i64,
}

struct Playing {
    processes: Arc<Group>,
}

/// A player for one file. Dropping it stops its threads and processes without blocking.
pub struct Player {
    shared: Arc<Shared>,
}

impl Player {
    /// Starts loading. `max_size` is the largest preview size worth decoding (pixels of the
    /// panel); frames keep the video's aspect ratio and are never larger than the source.
    pub fn open(info: Arc<MediaInfo>, max_size: (u32, u32), notify: Notify) -> Self {
        let size = fit(info.width, info.height, max_size);
        let grid = Grid::new(info.fps, info.duration);
        let shared = Arc::new(Shared {
            decoder: Decoder::new(&info),
            processes: Group::default(),
            volume: AtomicU32::new(1.0f32.to_bits()),
            state: Mutex::new(State {
                closed: false,
                grid,
                position: 0.0,
                shown: None,
                cache: Cache::new(grid.fps, size),
                want: Some(Want {
                    index: 0,
                    due: Instant::now(),
                }),
                run: None,
                cancelled: false,
                playing: None,
                epoch: 0,
                segments: Vec::new(),
                thumbnails: Arc::default(),
                keyframes: None,
                error: None,
            }),
            wake: Condvar::new(),
            info,
            size,
            notify,
        });
        let s = shared.clone();
        run_thread("seek", move || seek_thread(&s));
        let s = shared.clone();
        run_thread("keyframes", move || background::keyframes(&s));
        let s = shared.clone();
        run_thread("thumbnails", move || background::thumbnails(&s));
        Self { shared }
    }

    /// Moves the playhead. While playing, playback goes on from there.
    pub fn seek(&mut self, t: f64, how: Seek) {
        let mut state = lock(&self.shared.state);
        let t = if t.is_finite() { t } else { 0.0 };
        let t = t.clamp(0.0, self.shared.info.duration.max(0.0));
        if state.playing.is_some() {
            stop(&mut state);
            state.position = t;
            if how == Seek::Scrub {
                show_nearest(&mut state, t);
            }
            let delay = if how == Seek::Scrub {
                SCRUB_REST
            } else {
                Duration::ZERO
            };
            playback::start(&self.shared, &mut state, delay);
            return;
        }
        state.position = t;
        let index = state.grid.index(t);
        let cached = state.cache.get(index).cloned();
        match &cached {
            Some(frame) => state.shown = Some(frame.clone()),
            None if how == Seek::Scrub => show_nearest(&mut state, t),
            None => {}
        }
        let delay = if how == Seek::Scrub {
            SCRUB_REST
        } else {
            Duration::ZERO
        };
        self.shared.want(&mut state, index, delay);
    }

    /// Moves by whole frames of the source (negative = back), pausing playback.
    pub fn step(&mut self, frames: i32) {
        self.pause_without_decoding();
        let t = {
            let state = lock(&self.shared.state);
            let index = state.grid.index(state.position) + i64::from(frames);
            state.grid.time(index.clamp(0, state.grid.last))
        };
        self.seek(t, Seek::Exact);
    }

    /// Plays from the playhead through `segments` (sorted, not overlapping), jumping over the
    /// gaps between them, and stops at the end of the last one. A playhead inside a gap starts
    /// at the next segment, one after the last segment at the first.
    pub fn play(&mut self, segments: Vec<Span>) {
        let mut state = lock(&self.shared.state);
        stop(&mut state);
        state.segments = segments;
        state.want = None;
        state.error = None;
        cancel_run(&mut state);
        playback::start(&self.shared, &mut state, Duration::ZERO);
    }

    pub fn pause(&mut self) {
        let mut state = lock(&self.shared.state);
        if state.playing.is_none() {
            return;
        }
        stop(&mut state);
        // Settle on the picture on screen and decode around it, so stepping is instant.
        if let Some(frame) = &state.shown
            && (frame.time - state.position).abs() < 0.5
        {
            state.position = frame.time;
        }
        let index = state.grid.index(state.position);
        // A moment for the stopped playback to hand over the pictures it had read ahead.
        self.shared
            .want(&mut state, index, Duration::from_millis(30));
    }

    fn pause_without_decoding(&mut self) {
        stop(&mut lock(&self.shared.state));
    }

    pub fn is_playing(&self) -> bool {
        lock(&self.shared.state).playing.is_some()
    }

    /// Where the playhead is now; moves by itself during playback (follows the sound).
    pub fn position(&self) -> f64 {
        lock(&self.shared.state).position
    }

    /// The picture to show now. The same `Arc` as before when nothing changed.
    pub fn frame(&self) -> Option<Arc<Frame>> {
        lock(&self.shared.state).shown.clone()
    }

    /// 0.0 (silent) to 1.0.
    pub fn set_volume(&mut self, volume: f32) {
        let volume = if volume.is_finite() { volume } else { 0.0 };
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
    }

    /// Small pictures spread evenly over the whole file for the timeline, sorted by time. Grows
    /// while loading; compare the length (or the `Arc`) to see whether there are new ones.
    pub fn thumbnails(&self) -> Arc<Vec<Arc<Frame>>> {
        lock(&self.shared.state).thumbnails.clone()
    }

    /// Times of all keyframes (where a lossless cut can start), once known.
    pub fn keyframes(&self) -> Option<Arc<Vec<f64>>> {
        lock(&self.shared.state).keyframes.clone()
    }

    /// Why the preview can't be shown, when it can't.
    pub fn error(&self) -> Option<String> {
        lock(&self.shared.state).error.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.state);
        state.closed = true;
        stop(&mut state);
        drop(state);
        self.shared.processes.close();
        self.shared.wake.notify_all();
    }
}

impl Shared {
    /// Asks the seek thread for picture `index`, killing a decode that won't get there.
    fn want(&self, state: &mut State, index: i64, delay: Duration) {
        let cached = state.cache.get(index).is_some();
        if cached && state.cache.covered(index, state.grid.last) {
            state.want = None;
            return;
        }
        state.want = Some(Want {
            index,
            due: Instant::now() + delay,
        });
        if !cached
            && state
                .run
                .as_ref()
                .is_some_and(|run| !(run.from..=run.to).contains(&index))
        {
            cancel_run(state);
        }
        self.wake.notify_all();
    }
}

fn stop(state: &mut State) {
    if let Some(playing) = state.playing.take() {
        state.epoch += 1;
        playing.processes.close();
    }
}

fn cancel_run(state: &mut State) {
    if let Some(run) = &state.run {
        let _ = run.child.kill();
        state.cancelled = true;
    }
}

/// Shows whatever picture is closest to `t` without decoding anything.
fn show_nearest(state: &mut State, t: f64) {
    let thumbs = &state.thumbnails;
    let i = thumbs.partition_point(|f| f.time < t);
    let near = [i.checked_sub(1), Some(i)]
        .into_iter()
        .flatten()
        .filter_map(|i| thumbs.get(i))
        .min_by(|a, b| (a.time - t).abs().total_cmp(&(b.time - t).abs()));
    let Some(near) = near else {
        return;
    };
    // The picture already on screen may be closer than any thumbnail.
    let closer = state
        .shown
        .as_ref()
        .is_some_and(|f| (f.time - t).abs() <= (near.time - t).abs());
    if !closer {
        state.shown = Some(near.clone());
    }
}

/// Serves exact seeks: decodes a short run around the playhead into the cache.
fn seek_thread(shared: &Shared) {
    loop {
        // Wait for a request whose time has come.
        let mut state = lock(&shared.state);
        let (want, from, to) = loop {
            if state.closed {
                return;
            }
            let now = Instant::now();
            state = match state.want {
                Some(want) if want.due <= now => {
                    state.want = None;
                    let last = state.grid.last;
                    match state.cache.missing(want.index, last) {
                        Some((from, to)) => break (want, from, to),
                        None => continue,
                    }
                }
                Some(want) => {
                    shared
                        .wake
                        .wait_timeout(state, want.due - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => shared.wake.wait(state).unwrap_or_else(|e| e.into_inner()),
            };
        };
        let grid = state.grid;
        drop(state);
        decode_run(shared, grid, want.index, from, to);
    }
}

fn decode_run(shared: &Shared, grid: Grid, target: i64, from: i64, to: i64) {
    let level = shared.decoder.level();
    let mut job = Job::new(shared.size, level);
    // Start half a frame early and shift back, so that picking pictures on the grid gives
    // the same picture for the same number, wherever a run starts.
    if from > 0 {
        job.shift = 0.5 / grid.fps;
        job.start = grid.time(from) - job.shift;
    }
    job.rate = Some(format!("{}", grid.fps));
    job.count = (to - from + 1) as u64;
    let Some(mut proc) = shared.processes.spawn(&job.command(&shared.info, false)) else {
        return;
    };
    {
        let mut state = lock(&shared.state);
        // A newer request may have come while the process was starting.
        if state.want.is_some_and(|w| !(from..=to).contains(&w.index)) {
            drop(state);
            proc.finish();
            return;
        }
        state.cancelled = false;
        state.run = Some(Run {
            child: proc.child.clone(),
            from,
            to,
        });
    }
    let (width, height) = shared.size;
    let mut got = 0;
    let mut newest = None;
    let mut superseded = false;
    for index in from..=to {
        let Some(rgba) = proc.read_picture(width, height) else {
            break;
        };
        got += 1;
        let frame = Arc::new(Frame {
            time: grid.time(index),
            width,
            height,
            rgba,
        });
        newest = Some(frame.clone());
        let mut state = lock(&shared.state);
        if state.closed || state.grid.offset != grid.offset {
            break;
        }
        let playhead = state.grid.index(state.position);
        state.cache.insert(index, frame.clone(), playhead);
        let show = index == playhead && state.playing.is_none();
        if show {
            state.shown = Some(frame);
            state.error = None;
        }
        if let Some(want) = state.want {
            if (from..=to).contains(&want.index) {
                // This run serves it; anything further is filled in afterwards.
                if state.cache.missing(want.index, grid.last).is_none() {
                    state.want = None;
                }
            } else if state.cache.get(want.index).is_none() {
                superseded = true;
            }
        }
        drop(state);
        if show {
            (shared.notify)();
        }
        if superseded {
            break;
        }
    }
    let complaint = if got == 0 {
        proc.finish()
    } else {
        proc.stop();
        String::new()
    };
    let mut state = lock(&shared.state);
    state.run = None;
    // Killed for a newer request (or by a play or a close): nothing to conclude.
    superseded |= state.closed
        || state.cancelled
        || state.playing.is_some()
        || state.grid.offset != grid.offset;
    superseded |= state.want.is_some_and(|w| !(from..=to).contains(&w.index));
    if superseded {
        if state.grid.offset != grid.offset && state.want.is_none() {
            let index = state.grid.index(state.position);
            shared.want(&mut state, index, Duration::ZERO);
        }
        return;
    }
    if got == 0 {
        // Right at the end a video can simply be shorter than its file.
        let near_end = target as f64 > grid.last as f64 - grid.fps;
        if !near_end && shared.decoder.fall_back_from(level) {
            log::info!("preview decoding falls back: {complaint}");
            shared.want(&mut state, target, Duration::ZERO);
        } else if state.cache.get(target).is_none() && state.shown.is_none() {
            state.error = Some(if complaint.is_empty() {
                "ffmpeg gave no picture".into()
            } else {
                complaint
            });
            drop(state);
            (shared.notify)();
        }
        return;
    }
    // The video can end before the file does: show its last picture there.
    if target >= from + got
        && state.grid.index(state.position) == target
        && let Some(frame) = newest
    {
        state.shown = Some(frame);
        drop(state);
        (shared.notify)();
    }
}

/// The start a lossless cut at `t` really gets: the last keyframe at or before `t`.
pub fn keyframe_at_or_before(keyframes: &[f64], t: f64) -> Option<f64> {
    let i = keyframes.partition_point(|&k| k <= t + 0.0005);
    keyframes[..i].last().copied()
}
