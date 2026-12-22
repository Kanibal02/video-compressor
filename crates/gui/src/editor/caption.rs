//! The preview's text with something behind it: dark box, shadow, outline and letters put
//! together into one picture on the CPU. Drawn as one, an opacity or fade applies to all of it
//! at once, so nothing behind shines through the letters.
//!
//! The letters are the ones egui drew into its font atlas, on the same pixels, so a text looks
//! the same with and without an outline.

use super::blur::{box_pass, box_radii};
use egui::{Color32, ColorImage, Galley};
use vidcomp_core::{TextOutline, TextShadow};

/// Margin of a text's background box, as a fraction of the font size.
pub const BOX_PAD: f32 = 0.25;

/// How a text is drawn besides its letters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub background: bool,
    pub outline: Option<TextOutline>,
    pub shadow: Option<TextShadow>,
}

impl Look {
    /// Only letters: egui can draw those itself.
    pub fn plain(&self) -> bool {
        !self.background && self.outline.is_none() && self.shadow.is_none()
    }
}

/// A rectangle of whole pixels, `max` excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Area {
    min: [i32; 2],
    max: [i32; 2],
}

impl Area {
    fn size(self) -> [usize; 2] {
        std::array::from_fn(|i| (self.max[i] - self.min[i]).max(0) as usize)
    }

    fn grown(self, by: i32) -> Self {
        Self {
            min: self.min.map(|v| v - by),
            max: self.max.map(|v| v + by),
        }
    }

    fn moved(self, by: [i32; 2]) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i] + by[i]),
            max: std::array::from_fn(|i| self.max[i] + by[i]),
        }
    }

    fn union(self, o: Self) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i].min(o.min[i])),
            max: std::array::from_fn(|i| self.max[i].max(o.max[i])),
        }
    }

    fn intersect(self, o: Self) -> Self {
        Self {
            min: std::array::from_fn(|i| self.min[i].max(o.min[i])),
            max: std::array::from_fn(|i| self.max[i].min(o.max[i])),
        }
    }
}

/// A finished text.
pub struct Caption {
    pub image: ColorImage,
    /// Its top left corner from the galley's position, in pixels.
    pub at: [i32; 2],
}

/// Draws the laid out text with font size `size` (pixels). `atlas` is the font atlas the
/// galley's glyphs are in. Nothing further than `reach` pixels from the galley's middle is
/// drawn. `None` when there is nothing to see.
pub fn draw(
    galley: &Galley,
    atlas: &ColorImage,
    size: f32,
    look: Look,
    reach: [i32; 2],
) -> Option<Caption> {
    let ppp = galley.pixels_per_point;
    let mut glyphs = Vec::new();
    for row in &galley.rows {
        for g in row.glyphs.iter().filter(|g| !g.uv_rect.is_nothing()) {
            let at = (row.pos + g.pos.to_vec2() + g.uv_rect.offset) * ppp;
            let at = [at.x.round() as i32, at.y.round() as i32];
            let (a, b) = (g.uv_rect.min, g.uv_rect.max);
            let area = Area {
                min: at,
                max: std::array::from_fn(|i| at[i] + i32::from(b[i]) - i32::from(a[i])),
            };
            glyphs.push((area, a.map(usize::from), g.is_color));
        }
    }
    let ink = glyphs.iter().map(|g| g.0).reduce(Area::union)?;
    let color = galley
        .job
        .sections
        .first()
        .map_or(Color32::WHITE, |s| s.format.color);

    // How far everything reaches.
    let round = |v: f64| (v * f64::from(size)).round() as i32;
    let radius = look
        .outline
        .map_or(0.0, |o| (o.width.max(0.0) * f64::from(size)) as f32);
    let edge = if look.outline.is_some() {
        radius.ceil() as i32 + 1
    } else {
        0
    };
    let shadow = look.shadow.filter(|s| s.opacity > 0.0).map(|s| {
        let sigma = (s.softness.max(0.0) * f64::from(size)) as f32;
        (s, sigma, [round(s.dx), round(s.dy)])
    });
    let mut all = ink.grown(edge);
    let mut spread = edge;
    if let Some((_, sigma, by)) = shadow {
        let soft = soft_reach(sigma);
        all = all.union(all.grown(soft).moved(by));
        spread += soft + by[0].abs().max(by[1].abs());
    }
    let boxed = look.background.then(|| {
        let r = galley.rect.expand(size * BOX_PAD / ppp) * ppp;
        Area {
            min: [r.left().round() as i32, r.top().round() as i32],
            max: [r.right().round() as i32, r.bottom().round() as i32],
        }
    });
    if let Some(b) = boxed {
        all = all.union(b);
    }
    // What is cut off here is outside the picture, with enough around it that nothing inside
    // misses it.
    let middle = galley.rect.center() * ppp;
    let middle = [middle.x as i32, middle.y as i32];
    let all = all.intersect(Area {
        min: std::array::from_fn(|i| middle[i] - reach[i] - spread),
        max: std::array::from_fn(|i| middle[i] + reach[i] + spread),
    });
    let [w, h] = all.size();
    if w == 0 || h == 0 {
        return None;
    }

    let mut letters = vec![Color32::TRANSPARENT; w * h];
    for (area, uv, own_color) in glyphs {
        let end: [usize; 2] = std::array::from_fn(|i| uv[i] + area.size()[i]);
        if end[0] > atlas.width() || end[1] > atlas.height() {
            // Not the atlas this text was laid out with.
            continue;
        }
        let seen = area.intersect(all);
        for y in seen.min[1]..seen.max[1] {
            for x in seen.min[0]..seen.max[0] {
                let from = [x - area.min[0], y - area.min[1]].map(|v| v as usize);
                let px = atlas[(uv[0] + from[0], uv[1] + from[1])];
                if px.a() == 0 {
                    continue;
                }
                let px = if own_color {
                    px
                } else {
                    color.gamma_multiply_u8(px.a())
                };
                let i = (y - all.min[1]) as usize * w + (x - all.min[0]) as usize;
                letters[i] = letters[i].blend(px);
            }
        }
    }

    let mut out = vec![Color32::TRANSPARENT; w * h];
    if let Some(b) = boxed {
        let b = b.intersect(all).moved(all.min.map(|v| -v));
        for y in b.min[1]..b.max[1] {
            let row = y as usize * w;
            out[row + b.min[0] as usize..row + b.max[0].max(b.min[0]) as usize]
                .fill(Color32::from_black_alpha(128));
        }
    }
    if look.outline.is_some() || shadow.is_some() {
        let cover: Vec<f32> = letters.iter().map(|c| f32::from(c.a()) / 255.0).collect();
        let shape = if look.outline.is_some() {
            // Large letters can do with fewer distances: they change evenly from place to place.
            let step = ((size / 100.0) as usize).clamp(1, 3);
            grow(&cover, w, h, radius, step)
        } else {
            cover
        };
        if let Some((s, sigma, by)) = shadow {
            let soft = soften(&shape, w, h, sigma);
            let [r, g, b] = s.color;
            let tint = Color32::from_rgb(r, g, b);
            let strength = s.opacity.min(1.0) as f32;
            for y in 0..h {
                let from = y as i32 - by[1];
                if from < 0 || from >= h as i32 {
                    continue;
                }
                let row = &soft[from as usize * w..][..w];
                for x in 0..w {
                    let from = x as i32 - by[0];
                    if let Some(a) = usize::try_from(from).ok().and_then(|x| row.get(x))
                        && *a > 0.002
                    {
                        let o = &mut out[y * w + x];
                        *o = o.blend(tint.gamma_multiply(a.min(1.0) * strength));
                    }
                }
            }
        }
        if let Some(o) = look.outline {
            let tint = Color32::from_rgb(o.color[0], o.color[1], o.color[2]);
            for (o, a) in out.iter_mut().zip(&shape) {
                if *a > 0.0 {
                    *o = o.blend(tint.gamma_multiply(*a));
                }
            }
        }
    }
    for (o, l) in out.iter_mut().zip(&letters) {
        if l.a() > 0 {
            *o = o.blend(*l);
        }
    }
    Some(Caption {
        image: ColorImage::new([w, h], out),
        at: all.min,
    })
}

fn soft_step(sigma: f32) -> usize {
    ((sigma / 3.0).max((sigma / 1.4).min(2.0)) as usize).max(1)
}

/// How far [`soften`] spreads something, in pixels.
fn soft_reach(sigma: f32) -> i32 {
    if sigma < SHARP {
        return 0;
    }
    let step = soft_step(sigma);
    let radii = box_radii(sigma / step as f32);
    ((radii.iter().sum::<usize>() + 1) * step) as i32
}

/// Blurs with a gaussian of `sigma` pixels; a wide one on a reduced copy, where it can't show.
fn soften(shape: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if sigma < SHARP {
        return shape.to_vec();
    }
    let step = soft_step(sigma);
    let (small, sw, sh) = reduce(shape, w, h, step);
    let mut px: Vec<[f32; 1]> = small.into_iter().map(|v| [v]).collect();
    let mut other = vec![[0f32]; px.len()];
    for r in box_radii(sigma / step as f32) {
        box_pass(&px, &mut other, sw, sh, r);
        box_pass(&other, &mut px, sh, sw, r);
    }
    let small: Vec<f32> = px.into_iter().map(|[v]| v).collect();
    enlarge(&small, (sw, sh), (w, h), step)
}

/// Averages blocks of `step` x `step`; what a block has beyond the edge counts as nothing.
fn reduce(px: &[f32], w: usize, h: usize, step: usize) -> (Vec<f32>, usize, usize) {
    if step <= 1 {
        return (px.to_vec(), w, h);
    }
    let (sw, sh) = (w.div_ceil(step), h.div_ceil(step));
    let mut out = vec![0.0; sw * sh];
    let share = 1.0 / (step * step) as f32;
    for (y, row) in px.chunks_exact(w).enumerate() {
        let out = &mut out[y / step * sw..][..sw];
        for (o, block) in out.iter_mut().zip(row.chunks(step)) {
            *o += block.iter().sum::<f32>() * share;
        }
    }
    (out, sw, sh)
}

/// Back to `w` x `h` from what [`reduce`] made of it, linear between the blocks' middles.
fn enlarge(px: &[f32], (sw, sh): (usize, usize), (w, h): (usize, usize), step: usize) -> Vec<f32> {
    if step <= 1 {
        return px.to_vec();
    }
    let place = |i: usize, n: usize| {
        let at = ((i as f32 + 0.5) / step as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let low = at as usize;
        (low, (low + 1).min(n - 1), at - low as f32)
    };
    let xs: Vec<_> = (0..w).map(|x| place(x, sw)).collect();
    let mut line = vec![0.0; sw];
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let (a, b, f) = place(y, sh);
        let (a, b) = (&px[a * sw..][..sw], &px[b * sw..][..sw]);
        for ((l, a), b) in line.iter_mut().zip(a).zip(b) {
            *l = a + (b - a) * f;
        }
        out.extend(
            xs.iter()
                .map(|(i, j, f)| line[*i] + (line[*j] - line[*i]) * f),
        );
    }
    out
}

/// Everything within `radius` pixels of a shape given as coverage (0 to 1), with smooth edges.
/// Distances are measured on a copy reduced by `step`.
///
/// The distance to the shape comes from the lower envelope of parabolas (Felzenszwalb and
/// Huttenlocher), so a thick outline takes no longer than a thin one.
fn grow(cover: &[f32], w: usize, h: usize, radius: f32, step: usize) -> Vec<f32> {
    let (small, sw, sh) = reduce(cover, w, h, step);
    let scale = step as f32;
    // `far` is from a pixel's middle to the middle of the last fully covered one, half a
    // (reduced) pixel behind the edge.
    let far = distances(&small, sw, sh);
    let mut out = enlarge(&far, (sw, sh), (w, h), step);
    for (d, c) in out.iter_mut().zip(cover) {
        // The letters themselves are always part of it.
        *d = (radius + 0.5 - (*d - 0.5) * scale).clamp(0.0, 1.0).max(*c);
    }
    out
}

/// How far each pixel is from the shape, plus half a pixel; 0 on it.
fn distances(cover: &[f32], w: usize, h: usize) -> Vec<f32> {
    // A pixel that is only half covered has its edge half a pixel further in.
    let short = |a: f32| if a > 0.0 { (1.0 - a) * (1.0 - a) } else { FAR };
    // Transposed: columns first, so both passes go along the memory.
    let mut turned = vec![0.0; w * h];
    for (y, row) in cover.chunks_exact(w).enumerate() {
        for (x, c) in row.iter().enumerate() {
            turned[x * h + y] = short(*c);
        }
    }
    let mut near = vec![(FAR, 0u32); w * h];
    let mut env = Envelope::default();
    for (x, line) in turned.chunks_exact(h).enumerate() {
        if line.iter().any(|v| *v < FAR) {
            env.run(line, |y, d, from| near[y * w + x] = (d, from as u32));
        }
    }
    let mut out = vec![FAR; w * h];
    let mut line = vec![FAR; w];
    for (y, (row, out)) in near
        .chunks_exact(w)
        .zip(out.chunks_exact_mut(w))
        .enumerate()
    {
        for (l, n) in line.iter_mut().zip(row) {
            *l = n.0;
        }
        env.run(&line, |x, _, from| {
            let from_y = row[from].1 as usize;
            let (dx, dy) = (x.abs_diff(from) as f32, y.abs_diff(from_y) as f32);
            out[x] = dx.hypot(dy) + 1.0 - cover[from_y * w + from];
        });
    }
    out
}

/// Shadows softer than this (pixels) are blurred at all.
const SHARP: f32 = 0.3;
const FAR: f32 = 1e12;

/// For each place on a line, which place `q` has the smallest `f[q] + distance²`.
#[derive(Default)]
struct Envelope {
    /// The parabolas of the envelope, and where each one begins.
    at: Vec<usize>,
    from: Vec<f32>,
}

impl Envelope {
    fn run(&mut self, f: &[f32], mut put: impl FnMut(usize, f32, usize)) {
        self.at.clear();
        self.from.clear();
        for (q, fq) in f.iter().enumerate().filter(|(_, v)| **v < FAR) {
            let mut begin = f32::NEG_INFINITY;
            while let (Some(&p), Some(&start)) = (self.at.last(), self.from.last()) {
                let (a, b) = (q as f32, p as f32);
                begin = ((fq + a * a) - (f[p] + b * b)) / (2.0 * (a - b));
                if begin > start {
                    break;
                }
                self.at.pop();
                self.from.pop();
                begin = f32::NEG_INFINITY;
            }
            self.at.push(q);
            self.from.push(begin);
        }
        let mut k = 0;
        for x in 0..f.len() {
            while self.from.get(k + 1).is_some_and(|b| *b < x as f32) {
                k += 1;
            }
            let Some(&q) = self.at.get(k) else { return };
            let d = x.abs_diff(q) as f32;
            put(x, f[q] + d * d, q);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::text::{Fonts, TextOptions};
    use egui::{FontData, FontDefinitions, FontFamily, FontId};

    #[test]
    fn growing_reaches_as_far_as_asked() {
        // One pixel, half of another.
        let (w, h) = (41, 41);
        let mut c = vec![0.0; w * h];
        c[20 * w + 20] = 1.0;
        for radius in [0.0f32, 3.0, 9.5] {
            let g = grow(&c, w, h, radius, 1);
            for y in 0..h {
                for x in 0..w {
                    let d = (x as f32 - 20.0).hypot(y as f32 - 20.0);
                    let want = (radius + 1.0 - d).clamp(0.0, 1.0);
                    assert!((g[y * w + x] - want).abs() < 1e-3, "{radius}: {x},{y}");
                }
            }
        }
        // Without a radius the shape stays as it is, soft edges too.
        c[20 * w + 21] = 0.4;
        let g = grow(&c, w, h, 0.0, 1);
        assert!((g[20 * w + 21] - 0.4).abs() < 1e-3);
        assert_eq!(grow(&[0.0; 12], 4, 3, 5.0, 1), [0.0; 12]);
    }

    #[cfg(windows)]
    fn layout(text: &str, size: f32) -> (std::sync::Arc<Galley>, ColorImage) {
        let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from);
        let file = dir.unwrap().join("Fonts").join("arial.ttf");
        let mut defs = FontDefinitions::empty();
        let data = FontData::from_owned(std::fs::read(file).unwrap());
        defs.font_data.insert("a".into(), data.into());
        for f in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families.insert(f, vec!["a".into()]);
        }
        let mut fonts = Fonts::new(TextOptions::default(), defs);
        let font = FontId::proportional(size);
        let g = fonts
            .with_pixels_per_point(1.0)
            .layout_no_wrap(text.into(), font, Color32::WHITE);
        let image = fonts.image();
        (g, image)
    }

    #[cfg(windows)]
    #[test]
    fn box_shadow_outline_and_letters_lie_behind_each_other() {
        let (g, atlas) = layout("I", 100.0);
        let reach = [500, 500];
        let look = Look {
            background: false,
            outline: None,
            shadow: None,
        };
        let plain = draw(&g, &atlas, 100.0, look, reach).unwrap();
        let outlined = Look {
            outline: Some(TextOutline {
                width: 0.06,
                color: [255, 0, 0],
            }),
            ..look
        };
        let o = draw(&g, &atlas, 100.0, outlined, reach).unwrap();
        // Six pixels wider on each side (and one of room), letters where they were.
        assert_eq!(o.at, plain.at.map(|v| v - 7));
        assert_eq!(o.image.width(), plain.image.width() + 14);
        let mid = [plain.image.width() / 2, plain.image.height() / 2];
        assert_eq!(plain.image[(mid[0], mid[1])], Color32::WHITE);
        assert_eq!(o.image[(mid[0] + 7, mid[1] + 7)], Color32::WHITE);
        assert_eq!(o.image[(4, mid[1] + 7)], Color32::RED);
        // A sharp shadow to the right, half visible, behind the outline.
        let shadow = Look {
            shadow: Some(TextShadow {
                dx: 0.2,
                dy: 0.0,
                softness: 0.0,
                color: [0, 0, 255],
                opacity: 0.5,
            }),
            ..outlined
        };
        let s = draw(&g, &atlas, 100.0, shadow, reach).unwrap();
        assert_eq!(s.at, o.at);
        assert_eq!(s.image.width(), o.image.width() + 20);
        assert_eq!(s.image[(4, mid[1] + 7)], Color32::RED);
        let end = s.image[(s.image.width() - 5, mid[1] + 7)];
        assert!(end.r() == 0 && end.b().abs_diff(128) <= 1 && end.a().abs_diff(128) <= 1);
        // The box is half black, and the letters on it are not see-through.
        let boxed = Look {
            background: true,
            ..look
        };
        let b = draw(&g, &atlas, 100.0, boxed, reach).unwrap();
        assert_eq!(b.image[(2, 2)], Color32::from_black_alpha(128));
        let at: [usize; 2] = std::array::from_fn(|i| (plain.at[i] - b.at[i]) as usize + mid[i]);
        assert_eq!(b.image[(at[0], at[1])], Color32::WHITE);
        // Far larger than the picture: only what can be seen.
        let small = draw(&g, &atlas, 100.0, boxed, [20, 20]).unwrap();
        assert!(small.image.width() <= 40 && small.image.height() <= 40);
    }

    #[cfg(windows)]
    #[test]
    fn a_large_outline_is_measured_coarsely_but_looks_the_same() {
        let (g, atlas) = layout("Rg8", 400.0);
        let look = Look {
            background: false,
            outline: Some(TextOutline {
                width: 0.06,
                color: [0, 0, 0],
            }),
            shadow: None,
        };
        let c = draw(&g, &atlas, 400.0, look, [2000, 2000]).unwrap();
        let [w, h] = c.image.resolution();
        let letters: Vec<f32> = c
            .image
            .pixels()
            .iter()
            .map(|p| f32::from(p.r()) / 255.0)
            .collect();
        let (fine, coarse) = (grow(&letters, w, h, 24.0, 1), grow(&letters, w, h, 24.0, 3));
        // A third of a pixel at most, on average along the edge.
        let edge = fine.iter().filter(|a| **a > 0.0 && **a < 1.0).count() as f32;
        let apart: f32 = fine.iter().zip(&coarse).map(|(a, b)| (a - b).abs()).sum();
        assert!(edge > 1000.0 && apart / edge < 0.33, "{apart} {edge}");
    }

    #[cfg(windows)]
    #[test]
    fn a_soft_shadow_keeps_its_weight() {
        let (g, atlas) = layout("Shadow", 60.0);
        let sum = |softness| {
            let look = Look {
                background: false,
                outline: None,
                shadow: Some(TextShadow {
                    // Far enough down to be clear of the letters.
                    dx: 0.0,
                    dy: 3.0,
                    softness,
                    color: [0, 0, 0],
                    opacity: 1.0,
                }),
            };
            let c = draw(&g, &atlas, 60.0, look, [900, 900]).unwrap();
            let px = c.image.pixels();
            px.iter()
                .filter(|p| p.r() == 0)
                .map(|p| f64::from(p.a()))
                .sum::<f64>()
        };
        let (sharp, soft) = (sum(0.0), sum(0.15));
        assert!((soft / sharp - 1.0).abs() < 0.03, "{sharp} {soft}");
    }
}
