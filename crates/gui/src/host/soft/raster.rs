//! Triangle and rectangle rasterisation (fixed-point edge functions, top-left fill rule, so
//! adjacent triangles of a mesh never overlap or leave gaps).
//!
//! Adapted from egui_software_backend 0.0.3 by DGriffin91 (MIT OR Apache-2.0): SIMD paths and
//! the `constify` / `strength_reduce` helpers removed, everything safe Rust.

use super::color::{blend, blend_span_const, blend_span_tinted, blend_span_varying, mul4, to_u8x4};
use super::texture::Texture;
use super::vec::{I64Vec2, Vec4, i64vec2};
use core::ops::{Add, Mul, Sub};
use egui::{Vec2, vec2};

/// A BGRA pixel buffer, row-major, no padding.
pub struct Target<'a> {
    pub data: &'a mut [[u8; 4]],
    pub width: usize,
}

impl Target<'_> {
    /// Pixels `x0..x1` of row `y`; callers clamp to the buffer, out of range gives an empty span.
    #[inline(always)]
    pub fn span(&mut self, x0: usize, x1: usize, y: usize) -> &mut [[u8; 4]] {
        let row = y * self.width;
        self.data.get_mut(row + x0..row + x1).unwrap_or_default()
    }
}

/// Everything about one triangle (or rectangle) the inner loops need.
pub struct DrawInfo {
    /// Pixel bounds `[min, max)` that may be written.
    pub clip: [I64Vec2; 2],
    pub colors: [Vec4; 3],
    pub pos: [Vec2; 3],
    pub uv: [Vec2; 3],
    pub min: Vec2,
    pub max: Vec2,
    pub tex_color: [u8; 4],
    pub vert_color: [u8; 4],
    pub tri_color: [u8; 4],
}

#[inline(always)]
fn orient2d(a: &I64Vec2, b: &I64Vec2, c: &I64Vec2) -> i64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

#[inline(always)]
fn is_top_left(a: &I64Vec2, b: &I64Vec2) -> bool {
    let dy = b.y - a.y;
    dy > 0 || (dy == 0 && b.x - a.x < 0)
}

struct EdgeStep {
    step: I64Vec2,
    row: i64,
}

impl EdgeStep {
    fn new(p0: &I64Vec2, p1: &I64Vec2, origin: &I64Vec2, subpix: i64) -> Self {
        let a = p0.y - p1.y;
        let b = p1.x - p0.x;
        let c = p0.x * p1.y - p0.y * p1.x;
        Self {
            step: i64vec2(a * subpix, b * subpix),
            row: a * origin.x + b * origin.y + c,
        }
    }
}

/// Walks the three edge functions over the triangle's pixel bounds.
struct Stepper {
    edges: [EdgeStep; 3],
    weight: [i64; 3],
    bias: [i64; 3],
}

impl Stepper {
    /// Returns (pixel min, pixel max, stepper), or None if the triangle is
    /// back-facing, degenerate or fully clipped.
    fn new(
        clip: [I64Vec2; 2],
        tri: &[Vec2; 3],
        subpix_bits: u32,
    ) -> Option<(I64Vec2, I64Vec2, Self)> {
        let subpix: i64 = 1 << subpix_bits;
        let half = subpix >> 1;
        let fsub = subpix as f32;
        let p0 = I64Vec2::from_vec2(tri[0] * fsub);
        let p1 = I64Vec2::from_vec2(tri[1] * fsub);
        let p2 = I64Vec2::from_vec2(tri[2] * fsub);
        let area = orient2d(&p0, &p1, &p2);
        if area <= 0 {
            return None;
        }
        let pmin = p0.min(p1).min(p2);
        let pmax = p0.max(p1).max(p2);
        let min = ((pmin - half) >> subpix_bits).max(clip[0]).min(clip[1]);
        let max = ((pmax + half) >> subpix_bits).max(clip[0]).min(clip[1]);
        let size = max - min;
        if size.x <= 0 || size.y <= 0 {
            return None;
        }
        let origin = min * subpix + half;
        let stepper = Self {
            edges: [
                EdgeStep::new(&p1, &p2, &origin, subpix),
                EdgeStep::new(&p2, &p0, &origin, subpix),
                EdgeStep::new(&p0, &p1, &origin, subpix),
            ],
            weight: [0; 3],
            bias: [
                if is_top_left(&p1, &p2) { 0 } else { -1 },
                if is_top_left(&p2, &p0) { 0 } else { -1 },
                if is_top_left(&p0, &p1) { 0 } else { -1 },
            ],
        };
        Some((min, max, stepper))
    }

    #[inline(always)]
    fn row_start(&mut self) {
        for i in 0..3 {
            self.weight[i] = self.edges[i].row + self.bias[i];
        }
    }

    #[inline(always)]
    fn row_step(&mut self) {
        for e in &mut self.edges {
            e.row += e.step.y;
        }
    }

    /// Covered columns `[start, end)` of the current row, relative to the bounds' min x.
    #[inline(always)]
    fn row_span(&self, max_cols: i64) -> Option<(i64, i64)> {
        let mut start: u64 = 0;
        let mut end = u64::MAX;
        for i in 0..3 {
            let w = self.weight[i];
            let sx = self.edges[i].step.x;
            if w < 0 {
                if sx > 0 {
                    start = start.max((-w as u64).div_ceil(sx as u64));
                } else {
                    return None;
                }
            } else if sx < 0 {
                end = end.min(w as u64 / (-sx) as u64 + 1);
            }
        }
        let end = end.min(max_cols.max(0) as u64);
        (start < end).then_some((start as i64, end as i64))
    }
}

/// A per-vertex attribute (colour or uv) as a plane over the screen, evaluated at pixel centres
/// from absolute coordinates. Incremental stepping would make a pixel's value depend on where
/// the loop started, and the damage-limited redraw starts at different places than a full one.
#[derive(Default, Clone, Copy)]
struct Plane<T> {
    base: T,
    dx: T,
    dy: T,
}

impl<T> Plane<T>
where
    T: Copy + Add<Output = T> + Sub<Output = T> + Mul<f32, Output = T>,
{
    fn new(pos: &[Vec2; 3], attr: &[T; 3]) -> Self {
        let (p0, p1, p2) = (pos[0], pos[1], pos[2]);
        let area = (p1.x - p0.x) * (p2.y - p0.y) - (p1.y - p0.y) * (p2.x - p0.x);
        let inv = if area.abs() > f32::EPSILON {
            1.0 / area
        } else {
            0.0
        };
        let (d1, d2) = (attr[1] - attr[0], attr[2] - attr[0]);
        let dx = (d1 * (p2.y - p0.y) - d2 * (p1.y - p0.y)) * inv;
        let dy = (d2 * (p1.x - p0.x) - d1 * (p2.x - p0.x)) * inv;
        let base = attr[0] + dx * (0.5 - p0.x) + dy * (0.5 - p0.y);
        Self { base, dx, dy }
    }

    #[inline(always)]
    fn row(&self, y: i64) -> T {
        self.base + self.dy * y as f32
    }

    #[inline(always)]
    fn at(&self, row: T, x: usize) -> T {
        row + self.dx * x as f32
    }
}

/// Picks the monomorphised inner loop for the three "does this vary" flags.
macro_rules! dispatch3 {
    ($f:ident, $a:expr, $b:expr, $c:expr, ($($arg:expr),*)) => {
        match ($a, $b, $c) {
            (false, false, false) => $f::<false, false, false>($($arg),*),
            (false, false, true) => $f::<false, false, true>($($arg),*),
            (false, true, false) => $f::<false, true, false>($($arg),*),
            (false, true, true) => $f::<false, true, true>($($arg),*),
            (true, false, false) => $f::<true, false, false>($($arg),*),
            (true, false, true) => $f::<true, false, true>($($arg),*),
            (true, true, false) => $f::<true, true, false>($($arg),*),
            (true, true, true) => $f::<true, true, true>($($arg),*),
        }
    };
}

pub fn draw_tri(
    buf: &mut Target,
    tex: &Texture,
    d: &DrawInfo,
    subpix_bits: u32,
    col_vary: bool,
    uv_vary: bool,
    alpha_blend: bool,
) {
    dispatch3!(
        draw_tri_impl,
        col_vary,
        uv_vary,
        alpha_blend,
        (buf, tex, d, subpix_bits)
    );
}

fn draw_tri_impl<const COL_VARY: bool, const UV_VARY: bool, const BLEND: bool>(
    buf: &mut Target,
    tex: &Texture,
    d: &DrawInfo,
    subpix_bits: u32,
) {
    let Some((min, max, mut st)) = Stepper::new(d.clip, &d.pos, subpix_bits) else {
        return;
    };
    let col = if COL_VARY {
        Plane::new(&d.pos, &d.colors)
    } else {
        Plane::default()
    };
    let uv = if UV_VARY {
        Plane::new(&d.pos, &d.uv)
    } else {
        Plane::default()
    };
    let max_cols = max.x - min.x;
    for y in min.y..max.y {
        st.row_start();
        if let Some((start, end)) = st.row_span(max_cols) {
            let (x0, x1) = ((min.x + start) as usize, (min.x + end) as usize);
            let (col_row, uv_row) = (col.row(y), uv.row(y));
            let dst = buf.span(x0, x1, y as usize);
            if BLEND && !UV_VARY {
                if COL_VARY {
                    let mut x = x0;
                    blend_span_varying(
                        d.tex_color,
                        || {
                            let v = to_u8x4(&col.at(col_row, x));
                            x += 1;
                            v
                        },
                        dst,
                    );
                } else {
                    blend_span_const(d.tri_color, dst);
                }
            } else {
                for (px, x) in dst.iter_mut().zip(x0..) {
                    let src = if UV_VARY || COL_VARY {
                        let t = if UV_VARY {
                            tex.sample_bilinear(uv.at(uv_row, x))
                        } else {
                            d.tex_color
                        };
                        let v = if COL_VARY {
                            to_u8x4(&col.at(col_row, x))
                        } else {
                            d.vert_color
                        };
                        mul4(v, t)
                    } else {
                        d.tri_color
                    };
                    *px = if BLEND { blend(src, *px) } else { src };
                }
            }
        }
        st.row_step();
    }
}

pub fn draw_rect(
    buf: &mut Target,
    tex: &Texture,
    d: &DrawInfo,
    col_vary: bool,
    uv_vary: bool,
    alpha_blend: bool,
) {
    dispatch3!(
        draw_rect_impl,
        col_vary,
        uv_vary,
        alpha_blend,
        (buf, tex, d)
    );
}

/// Axis-aligned quads (the bulk of egui's output: panel fills, glyphs) skip edge functions entirely.
fn draw_rect_impl<const COL_VARY: bool, const UV_VARY: bool, const BLEND: bool>(
    buf: &mut Target,
    tex: &Texture,
    d: &DrawInfo,
) {
    let min_x = ((d.min.x + 0.5) as i64).max(d.clip[0].x);
    let min_y = ((d.min.y + 0.5) as i64).max(d.clip[0].y);
    let max_x = ((d.max.x + 0.5) as i64).min(d.clip[1].x);
    let max_y = ((d.max.y + 0.5) as i64).min(d.clip[1].y);
    if max_x <= min_x || max_y <= min_y {
        return;
    }
    let (min_x, min_y, max_x, max_y) = (
        min_x as usize,
        min_y as usize,
        max_x as usize,
        max_y as usize,
    );

    if !UV_VARY && !COL_VARY {
        for y in min_y..max_y {
            let dst = buf.span(min_x, max_x, y);
            if BLEND {
                blend_span_const(d.tri_color, dst);
            } else {
                dst.fill(d.tri_color);
            }
        }
        return;
    }

    let min_uv = vec2(
        d.uv[0].x.min(d.uv[1].x).min(d.uv[2].x),
        d.uv[0].y.min(d.uv[1].y).min(d.uv[2].y),
    );
    let max_uv = vec2(
        d.uv[0].x.max(d.uv[1].x).max(d.uv[2].x),
        d.uv[0].y.max(d.uv[1].y).max(d.uv[2].y),
    );
    let uv_step = (max_uv - min_uv) / (d.max - d.min);
    // uv at the centre of the quad's first pixel as if unclipped, so a clipped (partial) redraw
    // samples exactly what a full redraw does.
    let (sx, sy) = ((d.min.x + 0.5) as i64, (d.min.y + 0.5) as i64);
    let uv0 =
        min_uv + uv_step * (vec2(sx as f32, sy as f32) - d.min).max(Vec2::ZERO) + uv_step * 0.5;
    let ts0 = uv0 * tex.fsize;
    let ts_max = max_uv * tex.fsize;
    let (skip_x, skip_y) = (
        (min_x as i64 - sx).max(0) as usize,
        (min_y as i64 - sy).max(0) as usize,
    );

    // Glyph quads map texels 1:1 onto pixels: copy rows straight from the atlas.
    let nearest = {
        let step = uv_step * tex.fsize;
        let centre_off = (ts0 - ts0.floor() - vec2(0.5, 0.5)).abs();
        let one = (step - Vec2::splat(1.0)).abs();
        let eps = 0.01;
        one.x < eps && one.y < eps && centre_off.x < eps && centre_off.y < eps
    };
    let in_bounds = ts0.x >= 0.0
        && ts0.y >= 0.0
        && (ts_max.x as usize) < tex.width
        && (ts_max.y as usize) < tex.height;

    if nearest && in_bounds {
        let (tx, mut ty) = (ts0.x as usize + skip_x, ts0.y as usize + skip_y);
        for y in min_y..max_y {
            let start = ty * tex.width + tx;
            let Some(src) = tex.data.get(start..start + (max_x - min_x)) else {
                break;
            };
            blend_span_tinted(src, d.vert_color, buf.span(min_x, max_x, y));
            ty += 1;
        }
    } else {
        for y in min_y..max_y {
            let v = uv0.y + uv_step.y * (y as i64 - sy) as f32;
            for (px, x) in buf.span(min_x, max_x, y).iter_mut().zip(min_x..) {
                let u = uv0.x + uv_step.x * (x as i64 - sx) as f32;
                let src = mul4(d.vert_color, tex.sample_bilinear(vec2(u, v)));
                *px = blend(src, *px);
            }
        }
    }
}
