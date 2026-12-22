//! Frame numbers, their times, and the decoded pictures kept around the playhead.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::Frame;

/// Memory the decoded pictures around the playhead may take.
const BUDGET: usize = 256 << 20;

/// The source as a constant-rate grid: picture `i` is the one on screen at `offset + i / fps`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Grid {
    pub fps: f64,
    /// Time of the first picture.
    pub offset: f64,
    pub last: i64,
}

impl Grid {
    pub fn new(fps: f64, duration: f64) -> Self {
        let fps = if fps > 0.0 { fps } else { 30.0 };
        Self {
            fps,
            offset: 0.0,
            last: ((duration * fps - 0.5).ceil() as i64 - 1).max(0),
        }
    }

    pub fn index(&self, t: f64) -> i64 {
        // A hundredth of a frame of slack for times that were computed from an index.
        (((t - self.offset) * self.fps + 0.01).floor() as i64).clamp(0, self.last)
    }

    pub fn time(&self, i: i64) -> f64 {
        self.offset + i as f64 / self.fps
    }

    /// Where to seek, and how far to shift the time stamps back, so that the first picture a
    /// decode at `rate` gives is number `i`: half a picture early, so that picking pictures
    /// gives the same one for the same number wherever a decode starts.
    pub fn seek_point(&self, i: i64, rate: f64) -> (f64, f64) {
        let start = self.time(i) - 0.5 / rate;
        if start > 0.0 {
            (start, 0.5 / rate)
        } else {
            (0.0, 0.0)
        }
    }
}

pub(crate) struct Cache {
    frames: BTreeMap<i64, Arc<Frame>>,
    /// How many pictures each side of the playhead are wanted (about half a second).
    pub half: i64,
    cap: usize,
}

impl Cache {
    pub fn new(fps: f64, size: (u32, u32)) -> Self {
        let bytes = (size.0 as usize * size.1 as usize * 4).max(1);
        let fit = (BUDGET / bytes) as i64;
        let half = ((fps / 2.0).round() as i64).min((fit - 4) / 2).max(2);
        Self {
            frames: BTreeMap::new(),
            half,
            cap: (2 * half + 4) as usize,
        }
    }

    pub fn get(&self, i: i64) -> Option<&Arc<Frame>> {
        self.frames.get(&i)
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    /// Adds a picture, dropping the ones farthest from the playhead when full.
    pub fn insert(&mut self, i: i64, frame: Arc<Frame>, playhead: i64) {
        self.frames.insert(i, frame);
        while self.frames.len() > self.cap {
            let first = self.frames.keys().next().copied();
            let last = self.frames.keys().next_back().copied();
            let (Some(first), Some(last)) = (first, last) else {
                break;
            };
            let far = if (playhead - first).abs() >= (last - playhead).abs() {
                first
            } else {
                last
            };
            self.frames.remove(&far);
        }
    }

    /// Whether stepping from `i` has enough in hand on both sides to need no decoding yet.
    pub fn covered(&self, i: i64, last: i64) -> bool {
        let margin = self.half / 2;
        let (a, b) = ((i - margin).max(0), (i + margin).min(last));
        (a..=b).all(|k| self.frames.contains_key(&k))
    }

    /// The pictures to decode so that the window around `i` is complete: first and last
    /// missing one.
    pub fn missing(&self, i: i64, last: i64) -> Option<(i64, i64)> {
        let (a, b) = ((i - self.half).max(0), (i + self.half).min(last));
        let mut gaps = (a..=b).filter(|k| !self.frames.contains_key(k));
        let first = gaps.next()?;
        Some((first, gaps.next_back().unwrap_or(first)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Arc<Frame> {
        Arc::new(Frame {
            time: 0.0,
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        })
    }

    #[test]
    fn times_and_frame_numbers_agree() {
        let g = Grid::new(60000.0 / 1001.0, 10.0);
        for i in 0..=g.last {
            assert_eq!(g.index(g.time(i)), i);
        }
        assert_eq!(g.index(-1.0), 0);
        assert_eq!(g.index(99.0), g.last);
        let g = Grid::new(60.0, 40.0);
        assert_eq!(g.last, 2399);
        assert_eq!(g.index(1.0 + 0.9 / 60.0), 60);
        assert_eq!(g.seek_point(0, 60.0), (0.0, 0.0));
        assert_eq!(g.seek_point(60, 60.0), (1.0 - 0.5 / 60.0, 0.5 / 60.0));
        let late = Grid { offset: 0.5, ..g };
        assert!(late.seek_point(0, 60.0).0 > 0.49);
        assert_eq!(late.index(0.5), 0);
        assert_eq!(late.time(60), 1.5);
    }

    #[test]
    fn the_window_follows_the_playhead() {
        let mut c = Cache::new(60.0, (1280, 720));
        assert_eq!(c.half, 30);
        assert_eq!(c.missing(0, 1000), Some((0, 30)));
        assert_eq!(c.missing(100, 1000), Some((70, 130)));
        for i in 70..=130 {
            c.insert(i, frame(), 100);
        }
        assert_eq!(c.missing(100, 1000), None);
        assert!(c.covered(115, 1000) && !c.covered(116, 1000));
        assert_eq!(c.missing(116, 1000), Some((131, 146)));
        // Full: the far side goes first.
        for i in 131..=146 {
            c.insert(i, frame(), 116);
        }
        assert!(c.get(70).is_none() && c.get(146).is_some());
        assert!(c.frames.len() <= c.cap);
        // Big pictures get a smaller window.
        assert!(Cache::new(60.0, (3840, 2160)).half < 5);
    }
}
