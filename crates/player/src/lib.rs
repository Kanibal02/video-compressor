//! The cut editor's preview player: frames for scrubbing, stepping and playback, sound, and
//! the timeline's thumbnails and keyframes. It knows nothing about any UI toolkit.
//!
//! All times are seconds in the source file. Every call returns at once; results arrive from
//! background threads, which call the `notify` callback so the UI can repaint and ask again.

use std::sync::Arc;

use vidcomp_core::{MediaInfo, Span};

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

/// A player for one file. Dropping it stops its threads and processes without blocking.
pub struct Player {
    info: Arc<MediaInfo>,
    position: f64,
    playing: bool,
    volume: f32,
}

impl Player {
    /// Starts loading. `max_size` is the largest preview size worth decoding (pixels of the
    /// panel); frames keep the video's aspect ratio and are never larger than the source.
    pub fn open(info: Arc<MediaInfo>, _max_size: (u32, u32), _notify: Notify) -> Self {
        Self {
            info,
            position: 0.0,
            playing: false,
            volume: 1.0,
        }
    }

    /// Moves the playhead. While playing, playback goes on from there.
    pub fn seek(&mut self, t: f64, _how: Seek) {
        self.position = t.clamp(0.0, self.info.duration);
    }

    /// Moves by whole frames of the source (negative = back), pausing playback.
    pub fn step(&mut self, frames: i32) {
        self.playing = false;
        self.seek(
            self.position + f64::from(frames) / self.info.fps.max(1.0),
            Seek::Exact,
        );
    }

    /// Plays from the playhead through `segments` (sorted, not overlapping), jumping over the
    /// gaps between them, and stops at the end of the last one. A playhead inside a gap starts
    /// at the next segment, one after the last segment at the first.
    pub fn play(&mut self, _segments: Vec<Span>) {
        self.playing = true;
    }

    pub fn pause(&mut self) {
        self.playing = false;
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Where the playhead is now; moves by itself during playback (follows the sound).
    pub fn position(&self) -> f64 {
        self.position
    }

    /// The picture to show now. The same `Arc` as before when nothing changed.
    pub fn frame(&self) -> Option<Arc<Frame>> {
        // Stub picture: a gradient with a bar at the playhead.
        let (w, h) = (
            640u32,
            640 * self.info.height.max(1) / self.info.width.max(1),
        );
        let bar = (self.position / self.info.duration.max(0.001) * f64::from(w)) as u32;
        let rgba = (0..h)
            .flat_map(|y| {
                (0..w).flat_map(move |x| {
                    if x.abs_diff(bar) < 3 {
                        [255, 255, 255, 255]
                    } else {
                        [(x * 255 / w) as u8, (y * 255 / h.max(1)) as u8, 90, 255]
                    }
                })
            })
            .collect();
        Some(Arc::new(Frame {
            time: self.position,
            width: w,
            height: h,
            rgba,
        }))
    }

    /// 0.0 (silent) to 1.0.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Small pictures spread evenly over the whole file for the timeline, sorted by time. Grows
    /// while loading; compare the length (or the `Arc`) to see whether there are new ones.
    pub fn thumbnails(&self) -> Arc<Vec<Arc<Frame>>> {
        Arc::default()
    }

    /// Times of all keyframes (where a lossless cut can start), once known.
    pub fn keyframes(&self) -> Option<Arc<Vec<f64>>> {
        None
    }

    /// Why the preview can't be shown, when it can't.
    pub fn error(&self) -> Option<String> {
        None
    }
}

/// The start a lossless cut at `t` really gets: the last keyframe at or before `t`.
pub fn keyframe_at_or_before(keyframes: &[f64], t: f64) -> Option<f64> {
    let i = keyframes.partition_point(|&k| k <= t + 0.0005);
    keyframes[..i].last().copied()
}
