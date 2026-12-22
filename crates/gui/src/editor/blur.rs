//! The preview's blur: a gaussian approximated by three box blurs, computed on the CPU for
//! just the blurred box of one preview frame.

use egui::{Color32, ColorImage, Rect, pos2};
use vidcomp_player::Frame;

/// A blurred cut-out of a frame, up to a pixel larger than the box it was made for.
pub struct Blurred {
    pub image: ColorImage,
    /// What it covers, in fractions of the frame.
    pub covers: Rect,
}

/// Blurs the part of `frame` under `area` (fractions of the frame) with `sigma` pixels.
/// `None` when nothing of it is inside the frame.
///
/// Nothing from around the box bleeds into it, as in the export, which cuts the box out before
/// blurring. Large blurs work on a reduced copy: what a reduction by less than sigma loses,
/// the blur would have removed anyway.
pub fn blur(frame: &Frame, area: Rect, sigma: f32) -> Option<Blurred> {
    let (fw, fh) = (frame.width as usize, frame.height as usize);
    if fw == 0 || fh == 0 || frame.rgba.len() < fw * fh * 4 {
        return None;
    }
    let bound = |v: f32, max: usize| v.clamp(0.0, max as f32) as usize;
    let x0 = bound((area.min.x * fw as f32).floor(), fw);
    let x1 = bound((area.max.x * fw as f32).ceil(), fw);
    let y0 = bound((area.min.y * fh as f32).floor(), fh);
    let y1 = bound((area.max.y * fh as f32).ceil(), fh);
    let inside = area.intersect(Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)));
    if !inside.is_positive() || x0 >= x1 || y0 >= y1 {
        return None;
    }
    // Small blurs of large boxes are the slow ones: those are halved as soon as it can't show.
    let step = ((sigma / 3.0).max((sigma / 1.4).min(2.0)) as usize).max(1);
    let (w, h) = ((x1 - x0).div_ceil(step), (y1 - y0).div_ceil(step));
    let mut px = reduce(&frame.rgba, fw, (x0, y0, x1, y1), step, w, h);
    let mut other = vec![[0f32; 3]; px.len()];
    for r in box_radii(sigma / step as f32) {
        // A pass over the rows writes them as columns, so the second one does the columns.
        box_pass(&px, &mut other, w, h, r);
        box_pass(&other, &mut px, h, w, r);
    }
    let pixels = px
        .iter()
        .map(|c| Color32::from_rgb(c[0] as u8, c[1] as u8, c[2] as u8))
        .collect();
    Some(Blurred {
        image: ColorImage::new([w, h], pixels),
        covers: Rect::from_min_max(
            pos2(x0 as f32 / fw as f32, y0 as f32 / fh as f32),
            // The last block may reach over the edge; the texture is stretched over all of it.
            pos2(
                (x0 + w * step) as f32 / fw as f32,
                (y0 + h * step) as f32 / fh as f32,
            ),
        ),
    })
}

/// Averages blocks of `step` x `step` pixels.
fn reduce(
    rgba: &[u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    step: usize,
    w: usize,
    h: usize,
) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(w * h);
    let mut sums = vec![[0u32; 4]; w];
    for by in 0..h {
        sums.fill([0; 4]);
        let top = y0 + by * step;
        for y in top..(top + step).min(y1) {
            let row = &rgba[(y * stride + x0) * 4..(y * stride + x1) * 4];
            for (s, block) in sums.iter_mut().zip(row.chunks(step * 4)) {
                for p in block.as_chunks::<4>().0.iter() {
                    s[0] += u32::from(p[0]);
                    s[1] += u32::from(p[1]);
                    s[2] += u32::from(p[2]);
                    s[3] += 1;
                }
            }
        }
        out.extend(sums.iter().map(|s| {
            let n = s[3].max(1) as f32;
            // Half a step for the rounding at the end.
            [
                s[0] as f32 / n + 0.5,
                s[1] as f32 / n + 0.5,
                s[2] as f32 / n + 0.5,
            ]
        }));
    }
    out
}

/// Radii of three box blurs that together come closest to a gaussian (a box of width `w` has
/// the variance `(w² - 1) / 12`).
pub fn box_radii(sigma: f32) -> [usize; 3] {
    let var = 12.0 * sigma * sigma;
    let ideal = (var / 3.0 + 1.0).sqrt();
    let mut low = ideal.floor() as i32;
    if low % 2 == 0 {
        low -= 1;
    }
    let low = low.max(1);
    let l = low as f32;
    let small = ((var - 3.0 * l * l - 12.0 * l - 9.0) / (-4.0 * l - 4.0)).round() as i32;
    std::array::from_fn(|i| (if (i as i32) < small { low } else { low + 2 }) as usize / 2)
}

/// One box blur along the rows of a `w` x `h` picture, written transposed. Pixels beyond the
/// edge count as the edge pixel.
pub fn box_pass<const N: usize>(
    src: &[[f32; N]],
    dst: &mut [[f32; N]],
    w: usize,
    h: usize,
    r: usize,
) {
    let scale = 1.0 / (2 * r + 1) as f32;
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let at = |x: usize| row[x.min(w - 1)];
        let mut sum = row[0].map(|v| v * (r + 1) as f32);
        for x in 1..=r {
            let p = at(x);
            for c in 0..N {
                sum[c] += p[c];
            }
        }
        for x in 0..w {
            dst[x * h + y] = sum.map(|v| v * scale);
            let (add, sub) = (at(x + r + 1), row[x.saturating_sub(r)]);
            for c in 0..N {
                sum[c] += add[c] - sub[c];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32, px: impl Fn(u32, u32) -> u8) -> Frame {
        Frame {
            time: 0.0,
            width: w,
            height: h,
            rgba: (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .flat_map(|(x, y)| {
                    let v = px(x, y);
                    [v, v, v, 255]
                })
                .collect(),
        }
    }

    fn all() -> Rect {
        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))
    }

    #[test]
    fn a_flat_picture_stays_flat() {
        let f = frame(200, 100, |_, _| 90);
        for sigma in [0.5, 4.0, 30.0] {
            let b = blur(&f, all(), sigma).unwrap();
            assert!(b.image.pixels().iter().all(|p| p.r().abs_diff(90) <= 1));
        }
    }

    #[test]
    fn an_edge_spreads_like_a_gaussian() {
        // Black left, white right: a gaussian gives 84% one sigma into the white.
        let f = frame(400, 40, |x, _| if x < 200 { 0 } else { 255 });
        for sigma in [2.0f32, 10.0, 24.0] {
            let b = blur(&f, all(), sigma).unwrap();
            let step = b.covers.width() * 400.0 / b.image.width() as f32;
            let at = |x: f32| {
                let i = ((x / step) as usize).min(b.image.width() - 1);
                f32::from(b.image.pixels()[i].r()) / 255.0
            };
            assert!((at(200.0 + sigma) - 0.84).abs() < 0.1, "{sigma}");
            assert!((at(200.0 - sigma) - 0.16).abs() < 0.1, "{sigma}");
            assert!(at(200.0 - 4.0 * sigma) < 0.02);
        }
    }

    #[test]
    fn only_the_box_is_worked_on() {
        let f = frame(1000, 500, |_, _| 0);
        let area = Rect::from_min_max(pos2(0.4, 0.4), pos2(0.5, 0.6));
        let b = blur(&f, area, 5.0).unwrap();
        assert!(b.covers.expand(1e-4).contains_rect(area) && b.covers.width() < 0.11);
        // Half outside is fine, completely outside is nothing.
        assert!(blur(&f, area.translate(egui::vec2(0.55, 0.0)), 5.0).is_some());
        assert!(blur(&f, area.translate(egui::vec2(0.7, 0.0)), 5.0).is_none());
    }
}
