//! Pictures of texts with an outline, a shadow or a box that fades.
//!
//! `drawtext` lays the parts of a text over the video one after the other, so a half
//! transparent text would let its own shadow and box shine through the letters. Such a text
//! is made into one picture with transparency before the encode, and that is laid over the
//! video. ffmpeg still draws the letters, with the very filter that draws all other texts,
//! so they have the same shape, size and place; everything around them is made from them here.

use std::io::Read;
use std::path::Path;

use crate::edit::{TextOutline, TextShadow};
use crate::error::{Error, Result};
use crate::tools;

/// A text to draw, on a canvas twice as wide and high as the frame.
pub(crate) struct TextJob {
    /// Overlay index.
    pub index: usize,
    /// `drawtext` options for white letters on that canvas.
    pub letters: String,
    /// What draws the dark box as well, when there is one.
    pub boxed: Option<String>,
    /// Where the frame's top left corner is on the canvas, negated; even numbers.
    pub offset: (i64, i64),
    /// Font size in pixels.
    pub px: f64,
    pub color: [u8; 3],
    pub outline: Option<TextOutline>,
    pub shadow: Option<TextShadow>,
    /// Opacity of the whole.
    pub opacity: f64,
}

/// A finished picture, in the work folder under [`pic_name`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TextPic {
    pub index: usize,
    /// Its top left corner in the frame while the text is at its first key; even numbers.
    pub x: i64,
    pub y: i64,
}

pub(crate) fn pic_name(index: usize) -> String {
    format!("text{index}.pam")
}

/// Draws the texts into the work folder, where their text and font files already are.
pub(crate) fn render(
    jobs: &[TextJob],
    frame: (u32, u32),
    work: &Path,
    low_priority: bool,
) -> Result<Vec<TextPic>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let (cw, ch) = (frame.0 as usize * 2, frame.1 as usize * 2);
    // One picture after the other as the frames of one stream.
    let masks: Vec<&String> = jobs
        .iter()
        .flat_map(|j| std::iter::once(&j.letters).chain(&j.boxed))
        .collect();
    let mut graph = String::from("[0:v]format=gbrp");
    for (n, m) in masks.iter().enumerate() {
        graph.push_str(&format!(",drawtext={m}:enable='eq(n,{n})'"));
    }
    graph.push_str(",extractplanes=g[o]");
    std::fs::write(work.join("textpics.txt"), graph)?;
    let mut cmd = tools::command(tools::ffmpeg_path(), low_priority);
    let source = format!("color=black:s={cw}x{ch}:r=1:d={}", masks.len());
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .args(["-f", "lavfi", "-i", &source])
        .args(["-/filter_complex", "textpics.txt", "-map", "[o]"])
        .args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
        .current_dir(work);
    let child = cmd.spawn()?;
    let errors = tools::read_all(child.take_stderr());
    let mut pics = Vec::with_capacity(jobs.len());
    let mut read = || -> std::io::Result<()> {
        let mut out = child
            .take_stdout()
            .ok_or_else(|| std::io::Error::other("no output"))?;
        let mut canvas = vec![0u8; cw * ch];
        for job in jobs {
            out.read_exact(&mut canvas)?;
            let letters = Area::new(&canvas, cw, job.margin(), 1.0);
            let dark = if job.boxed.is_some() {
                out.read_exact(&mut canvas)?;
                Some(Area::new(&canvas, cw, 2, 1.0))
            } else {
                None
            };
            let area = match &dark {
                Some(d) => letters.around(d),
                None => (letters.x, letters.y, letters.w, letters.h),
            };
            let (l, d) = (letters.moved(area), dark.map(|d| d.moved(area)));
            let rgba = job.compose(&l, d.as_ref());
            let mut pam = format!(
                "P7\nWIDTH {}\nHEIGHT {}\nDEPTH 4\nMAXVAL 255\nTUPLTYPE RGB_ALPHA\nENDHDR\n",
                l.w, l.h
            )
            .into_bytes();
            pam.extend(rgba);
            std::fs::write(work.join(pic_name(job.index)), pam)?;
            pics.push(TextPic {
                index: job.index,
                x: l.x as i64 - job.offset.0,
                y: l.y as i64 - job.offset.1,
            });
        }
        Ok(())
    };
    let done = read();
    if done.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    match done {
        Ok(()) if status.success() => Ok(pics),
        done => {
            let text = String::from_utf8_lossy(&errors).trim().to_string();
            Err(Error::Encode(match done {
                Err(e) if text.is_empty() => format!("Could not draw the text: {e}"),
                _ => format!("Could not draw the text: {text}"),
            }))
        }
    }
}

/// How much of each pixel something covers, 0.0 to 1.0, on a part of the canvas.
#[derive(Debug, Clone, PartialEq)]
struct Area {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    a: Vec<f32>,
}

impl Area {
    /// The part of the canvas that holds everything drawn on it and `margin` pixels around,
    /// with even corners.
    fn new(canvas: &[u8], cw: usize, margin: usize, scale: f32) -> Self {
        let ch = canvas.len() / cw;
        let (mut x0, mut x1, mut y0, mut y1) = (cw, 0, ch, 0);
        for (y, row) in canvas.chunks_exact(cw).enumerate() {
            if let Some(first) = row.iter().position(|v| *v > 0) {
                let last = row.iter().rposition(|v| *v > 0).unwrap_or(first);
                (x0, x1) = (x0.min(first), x1.max(last + 1));
                (y0, y1) = (y0.min(y), y + 1);
            }
        }
        if x1 <= x0 {
            // Nothing visible (only spaces, or a font without these letters).
            (x0, x1, y0, y1) = (0, 2, 0, 2);
        }
        let grow = |lo: usize, hi: usize, full: usize| {
            let lo = lo.saturating_sub(margin) / 2 * 2;
            (lo, (hi + margin).div_ceil(2) * 2 - lo).min((lo, full - lo))
        };
        let ((x, w), (y, h)) = (grow(x0, x1, cw), grow(y0, y1, ch));
        let mut a = Vec::with_capacity(w * h);
        for row in canvas.chunks_exact(cw).skip(y).take(h) {
            a.extend(row[x..x + w].iter().map(|v| f32::from(*v) / 255.0 * scale));
        }
        Self { x, y, w, h, a }
    }

    /// The smallest box around both.
    fn around(&self, o: &Area) -> (usize, usize, usize, usize) {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        let (r, b) = (
            (self.x + self.w).max(o.x + o.w),
            (self.y + self.h).max(o.y + o.h),
        );
        (x, y, r - x, b - y)
    }

    /// The same on a box that holds this one.
    fn moved(&self, (x, y, w, h): (usize, usize, usize, usize)) -> Self {
        let mut a = vec![0.0; w * h];
        for (i, row) in self.a.chunks_exact(self.w).enumerate() {
            let at = (self.y - y + i) * w + self.x - x;
            a[at..at + self.w].copy_from_slice(row);
        }
        Self { x, y, w, h, a }
    }

    /// Everything within `radius` pixels, with a soft edge one pixel wide.
    fn widened(&self, radius: f64) -> Vec<f32> {
        let (w, h) = (self.w, self.h);
        let near = self.nearest();
        let mut out = vec![0.0; w * h];
        for y in 0..h {
            for x in 0..w {
                let from = near[y * w + x];
                if from == usize::MAX {
                    continue;
                }
                let (nx, ny) = (from % w, from / w);
                let dist =
                    |qx: usize, qy: usize| (qx as f64 - x as f64).hypot(qy as f64 - y as f64);
                if dist(nx, ny) > radius + 3.0 {
                    continue;
                }
                // A pixel covered by `a` has its edge `a - 0.5` from its middle. One a
                // little farther away may reach closer than the nearest.
                let mut best = f64::MAX;
                for qy in ny.saturating_sub(2)..(ny + 3).min(h) {
                    for qx in nx.saturating_sub(2)..(nx + 3).min(w) {
                        let a = f64::from(self.a[qy * w + qx]);
                        if a > 0.0 {
                            best = best.min(dist(qx, qy) + 0.5 - a);
                        }
                    }
                }
                out[y * w + x] = (radius + 0.5 - best).clamp(0.0, 1.0) as f32;
            }
        }
        out
    }

    /// For every pixel the index of the nearest one that is covered at all; `usize::MAX`
    /// when none is. Columns first, then along the rows with the lower envelope of the
    /// parabolas the columns give (Felzenszwalb and Huttenlocher).
    fn nearest(&self) -> Vec<usize> {
        let (w, h) = (self.w, self.h);
        let mut col = vec![usize::MAX; w * h];
        for x in 0..w {
            let mut last = None;
            for y in 0..h {
                if self.a[y * w + x] > 0.0 {
                    last = Some(y);
                }
                col[y * w + x] = last.unwrap_or(usize::MAX);
            }
            let mut next: Option<usize> = None;
            for y in (0..h).rev() {
                let here = &mut col[y * w + x];
                if *here == y {
                    next = Some(y);
                } else if let Some(n) = next
                    && (*here == usize::MAX || n - y < y - *here)
                {
                    *here = n;
                }
            }
        }
        let mut out = vec![usize::MAX; w * h];
        // Columns of the envelope, and from where on each is the lowest.
        let mut hull: Vec<(usize, f64)> = Vec::with_capacity(w);
        for y in 0..h {
            let row = &col[y * w..(y + 1) * w];
            let height = |x: usize| (row[x] as f64 - y as f64).powi(2);
            hull.clear();
            for x in (0..w).filter(|x| row[*x] != usize::MAX) {
                let mut from = f64::MIN;
                while let Some(&(p, start)) = hull.last() {
                    let (xf, pf) = (x as f64, p as f64);
                    from = (height(x) + xf * xf - height(p) - pf * pf) / (2.0 * (xf - pf));
                    if from > start {
                        break;
                    }
                    hull.pop();
                    from = f64::MIN;
                }
                hull.push((x, from));
            }
            let mut k = 0;
            for x in 0..w {
                while hull.get(k + 1).is_some_and(|n| n.1 <= x as f64) {
                    k += 1;
                }
                if let Some(&(p, _)) = hull.get(k) {
                    out[y * w + x] = row[p] * w + p;
                }
            }
        }
        out
    }
}

/// Gaussian blur of a picture `w` wide; nothing is outside it.
fn blurred(a: &[f32], w: usize, sigma: f64) -> Vec<f32> {
    if sigma < 0.05 {
        return a.to_vec();
    }
    let reach = (sigma * 3.0).ceil() as usize;
    let mut kernel: Vec<f32> = (0..=2 * reach)
        .map(|i| (-(i as f64 - reach as f64).powi(2) / (2.0 * sigma * sigma)).exp() as f32)
        .collect();
    let sum: f32 = kernel.iter().sum();
    kernel.iter_mut().for_each(|k| *k /= sum);
    let h = a.len() / w;
    // Adds up whole rows, which the compiler turns into vector code.
    let columns = |src: &[f32], w: usize, h: usize| {
        let mut out = vec![0.0f32; w * h];
        for (y, to) in out.chunks_exact_mut(w).enumerate() {
            for (i, k) in kernel.iter().enumerate() {
                let Some(from) = (y + i).checked_sub(reach).filter(|r| *r < h) else {
                    continue;
                };
                for (t, s) in to.iter_mut().zip(&src[from * w..(from + 1) * w]) {
                    *t += s * k;
                }
            }
        }
        out
    };
    let turned = |src: &[f32], w: usize, h: usize| {
        let mut out = vec![0.0f32; w * h];
        for (y, row) in src.chunks_exact(w).enumerate() {
            for (x, v) in row.iter().enumerate() {
                out[x * h + y] = *v;
            }
        }
        out
    };
    let down = turned(&columns(a, w, h), w, h);
    turned(&columns(&down, h, w), h, w)
}

impl TextJob {
    /// Pixels the outline and the shadow need around the letters.
    fn margin(&self) -> usize {
        let line = self.outline.map_or(0.0, |o| o.width.max(0.0));
        let shade = self.shadow.map_or(0.0, |s| {
            s.dx.abs().max(s.dy.abs()) + 3.0 * s.softness.max(0.0)
        });
        ((line + shade) * self.px).ceil() as usize + 4
    }

    /// Lays the parts over each other: box, shadow, outline, letters. Straight (not
    /// premultiplied) RGBA.
    fn compose(&self, letters: &Area, dark: Option<&Area>) -> Vec<u8> {
        let (w, h) = (letters.w, letters.h);
        let mut layers: Vec<([u8; 3], f32, Vec<f32>)> = Vec::new();
        if let Some(d) = dark {
            layers.push(([0; 3], 0.5, d.a.clone()));
        }
        let line = self
            .outline
            .filter(|o| o.width > 0.0)
            .map(|o| (o.color, letters.widened(o.width * self.px)));
        if let Some(s) = self.shadow.filter(|s| s.opacity > 0.0) {
            let shape = line.as_ref().map_or(&letters.a, |l| &l.1);
            let soft = blurred(shape, w, s.softness.max(0.0) * self.px);
            let by = |v: f64| (v * self.px).round() as i64;
            let (dx, dy) = (by(s.dx), by(s.dy));
            let mut a = vec![0.0; w * h];
            for (y, row) in a.chunks_exact_mut(w).enumerate() {
                let Some(from) = usize::try_from(y as i64 - dy).ok().filter(|r| *r < h) else {
                    continue;
                };
                for (x, v) in row.iter_mut().enumerate() {
                    if let Some(x) = usize::try_from(x as i64 - dx).ok().filter(|x| *x < w) {
                        *v = soft[from * w + x];
                    }
                }
            }
            layers.push((s.color, s.opacity.min(1.0) as f32, a));
        }
        if let Some((color, a)) = line {
            layers.push((color, 1.0, a));
        }
        layers.push((self.color, 1.0, letters.a.clone()));

        // Where nothing covers a pixel it still has the colour of the lowest layer: colours
        // are stored for four pixels at once, and a wrong one would tint the edge.
        let ground = layers[0].0.map(f32::from);
        let mut out = Vec::with_capacity(w * h * 4);
        for i in 0..w * h {
            let (mut c, mut alpha) = ([0.0f32; 3], 0.0f32);
            for (color, opacity, a) in &layers {
                let a = a[i] * opacity;
                for (c, l) in c.iter_mut().zip(color) {
                    *c = f32::from(*l) * a + *c * (1.0 - a);
                }
                alpha = a + alpha * (1.0 - a);
            }
            let rgb = if alpha > 1.0 / 512.0 {
                c.map(|c| c / alpha)
            } else {
                ground
            };
            out.extend(rgb.map(|v| v.round().clamp(0.0, 255.0) as u8));
            out.push(
                (alpha * self.opacity as f32 * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8,
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square() -> Area {
        // A 10 x 10 square in the middle of 40 x 40.
        let mut a = vec![0.0; 1600];
        for y in 15..25 {
            a[y * 40 + 15..y * 40 + 25].fill(1.0);
        }
        Area {
            x: 0,
            y: 0,
            w: 40,
            h: 40,
            a,
        }
    }

    fn job() -> TextJob {
        TextJob {
            index: 0,
            letters: String::new(),
            boxed: None,
            offset: (0, 0),
            px: 100.0,
            color: [255, 255, 255],
            outline: None,
            shadow: None,
            opacity: 1.0,
        }
    }

    #[test]
    fn an_outline_reaches_equally_far() {
        let m = square().widened(4.5);
        let row: Vec<f32> = (8..16).map(|x| m[20 * 40 + x]).collect();
        assert_eq!(row, [0.0, 0.0, 0.5, 1.0, 1.0, 1.0, 1.0, 1.0]);
        // Round at the corners: (4, 4) away is 5.7 pixels, (3, 3) is 4.2.
        assert!(
            m[11 * 40 + 11] < 0.3 && m[12 * 40 + 12] > 0.9,
            "{}",
            m[11 * 40 + 11]
        );
        // Never thinner than the letters, and nothing from nothing.
        assert!(square().a.iter().zip(&m).all(|(a, b)| a <= b));
        let empty = Area {
            a: vec![0.0; 1600],
            ..square()
        };
        assert!(empty.widened(5.0).iter().all(|v| *v == 0.0));
    }

    #[test]
    fn a_soft_shadow_keeps_its_weight() {
        let soft = blurred(&square().a, 40, 3.0);
        assert!((soft.iter().sum::<f32>() - 100.0).abs() < 0.5);
        assert!((soft[20 * 40 + 12] - soft[12 * 40 + 20]).abs() < 1e-5);
        assert_eq!(blurred(&square().a, 40, 0.0), square().a);
    }

    #[test]
    fn layers_cover_each_other() {
        let mut j = job();
        j.outline = Some(TextOutline {
            width: 0.03,
            color: [255, 0, 0],
        });
        j.shadow = Some(TextShadow {
            dx: 0.06,
            dy: 0.0,
            softness: 0.0,
            color: [0, 0, 255],
            opacity: 0.5,
        });
        j.opacity = 0.5;
        let px = j.compose(&square(), None);
        let at = |x: usize| &px[(20 * 40 + x) * 4..][..4];
        assert_eq!(at(20), [255, 255, 255, 128]);
        assert_eq!(at(13), [255, 0, 0, 128]);
        assert_eq!(at(31), [0, 0, 255, 64]);
        assert_eq!(at(5)[3], 0);
    }

    #[test]
    fn the_drawn_part_is_cut_out() {
        let mut canvas = vec![0u8; 100 * 60];
        canvas[20 * 100 + 31] = 255;
        canvas[25 * 100 + 98] = 51;
        let a = Area::new(&canvas, 100, 4, 1.0);
        assert_eq!((a.x, a.y, a.w, a.h), (26, 16, 74, 14));
        assert_eq!(a.a[4 * 74 + 5], 1.0);
        let m = a.moved((20, 10, 80, 30));
        assert_eq!(m.a[10 * 80 + 11], 1.0);
        // Nothing drawn: still a picture.
        let a = Area::new(&vec![0; 6000], 100, 4, 1.0);
        assert!(a.w >= 2 && a.h >= 2);
    }
}
