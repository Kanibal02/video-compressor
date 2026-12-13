//! CPU renderer for egui output, for machines where no GPU API is usable.
//!
//! The raster loops are adapted from egui_software_backend 0.0.3 by DGriffin91 (MIT OR
//! Apache-2.0, licence texts next to this file). What is new here is damage tracking: the
//! framebuffer persists between frames, every clipped primitive is fingerprinted, and only the
//! pixels covered by primitives that appeared, disappeared or changed are cleared and redrawn.
//! A progress bar ticking redraws a few rows of the window instead of all of it, and the same
//! rectangles are handed to the presenter so only they are copied to the screen.

mod color;
mod mesh;
mod raster;
mod texture;
mod vec;

use egui::{ClippedPrimitive, Mesh, Rect, TextureId, TexturesDelta, epaint::Primitive};
use raster::Target;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use texture::Texture;
use vec::i64vec2;

/// Damage is tracked on a grid of square tiles this many pixels wide.
const TILE: usize = 16;

/// A pixel rectangle `[x0, x1) x [y0, y1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl PixelRect {
    pub fn width(&self) -> usize {
        self.x1 - self.x0
    }
    pub fn height(&self) -> usize {
        self.y1 - self.y0
    }
    fn intersect(&self, o: &Self) -> Option<Self> {
        let r = Self {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        };
        (r.x0 < r.x1 && r.y0 < r.y1).then_some(r)
    }
}

/// What one primitive looked like last frame: enough to tell whether its pixels may have changed.
#[derive(Clone, Copy)]
struct Record {
    hash: u64,
    bounds: PixelRect,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct FrameStats {
    /// The whole window was redrawn.
    pub full: bool,
}

pub struct SoftRenderer {
    textures: HashMap<TextureId, Texture>,
    prev: Vec<Record>,
    size: (usize, usize),
    clear: [u8; 4],
    hasher: std::hash::RandomState,
    scratch: Mesh,
    tiles: Vec<bool>,
}

impl SoftRenderer {
    /// `clear` is the window background as egui `Color32` (sRGB, opaque).
    pub fn new(clear: egui::Color32) -> Self {
        let [r, g, b, _] = clear.to_array();
        Self {
            textures: HashMap::new(),
            prev: Vec::new(),
            size: (0, 0),
            clear: [b, g, r, 255],
            hasher: std::hash::RandomState::new(),
            scratch: Mesh::default(),
            tiles: Vec::new(),
        }
    }

    /// Renders a frame into `pixels` (the previous frame's content, `width * height` BGRX words,
    /// size given as `[width, height]`)
    /// and returns the rectangles that changed. `full` forces a complete redraw (first frame,
    /// resize, or a buffer whose old content is not available).
    pub fn render(
        &mut self,
        pixels: &mut [u32],
        [width, height]: [usize; 2],
        prims: &[ClippedPrimitive],
        delta: &TexturesDelta,
        pixels_per_point: f32,
        full: bool,
    ) -> (Vec<PixelRect>, FrameStats) {
        let mut full = full || self.size != (width, height);
        self.size = (width, height);
        full |= self.apply_textures(delta);

        let screen = PixelRect {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        };
        let records: Vec<Option<Record>> = prims
            .iter()
            .map(|p| self.record(p, pixels_per_point, &screen))
            .collect();

        let damage = if full || pixels.len() < width * height {
            vec![screen]
        } else {
            self.damage(&records, &screen)
        };
        self.prev = records.iter().flatten().copied().collect();

        let data: &mut [[u8; 4]] = bytemuck::cast_slice_mut(pixels);
        let mut target = Target { data, width };
        for rect in &damage {
            for y in rect.y0..rect.y1 {
                target.span(rect.x0, rect.x1, y).fill(self.clear);
            }
        }
        for (prim, rec) in prims.iter().zip(&records) {
            let (Some(rec), Primitive::Mesh(mesh)) = (rec, &prim.primitive) else {
                continue;
            };
            let Some(tex) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let mut prepared = false;
            for rect in &damage {
                let Some(r) = rec.bounds.intersect(rect) else {
                    continue;
                };
                if !prepared {
                    mesh::prepare(mesh, pixels_per_point, &mut self.scratch);
                    prepared = true;
                }
                // Same rule as the GPU scissor: clip rect in points, rounded outwards to pixels.
                let c = clip_px(prim.clip_rect, pixels_per_point, &r);
                // Big meshes get fewer subpixel bits so the fixed-point edge maths cannot overflow.
                let bits = if rec.bounds.width() > 4096 || rec.bounds.height() > 4096 {
                    2
                } else {
                    8
                };
                mesh::draw_mesh(&mut target, tex, c, &self.scratch, bits);
            }
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
        let stats = FrameStats {
            full: damage.first() == Some(&screen),
        };
        (damage, stats)
    }

    /// Returns true if an existing texture was replaced wholesale (its texels may differ under
    /// unchanged meshes, so everything must be redrawn).
    fn apply_textures(&mut self, delta: &TexturesDelta) -> bool {
        let mut replaced = false;
        for (id, updates) in &delta.set {
            for d in updates {
                let egui::ImageData::Color(img) = &d.image;
                match d.pos {
                    Some(pos) => {
                        if let Some(t) = self.textures.get_mut(id) {
                            t.update(pos, img.resolution(), img.pixels());
                        }
                    }
                    None => {
                        replaced |= self.textures.contains_key(id);
                        self.textures
                            .insert(*id, Texture::new(d.options, img.resolution(), img.pixels()));
                    }
                }
            }
        }
        replaced
    }

    /// Fingerprint and on-screen pixel bounds of a primitive (None if it draws nothing).
    fn record(&self, prim: &ClippedPrimitive, ppp: f32, screen: &PixelRect) -> Option<Record> {
        let Primitive::Mesh(mesh) = &prim.primitive else {
            return None;
        };
        if mesh.indices.is_empty() || mesh.vertices.is_empty() {
            return None;
        }
        let mut h = self.hasher.build_hasher();
        h.write_u32(ppp.to_bits());
        h.write_u64(match mesh.texture_id {
            TextureId::Managed(id) => id,
            TextureId::User(id) => id ^ (1 << 63),
        });
        let c = prim.clip_rect;
        for v in [c.min.x, c.min.y, c.max.x, c.max.y] {
            h.write_u32(v.to_bits());
        }
        let mut min = egui::pos2(f32::INFINITY, f32::INFINITY);
        let mut max = egui::pos2(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for v in &mesh.vertices {
            min = min.min(v.pos);
            max = max.max(v.pos);
            h.write_u64(u64::from(v.pos.x.to_bits()) | (u64::from(v.pos.y.to_bits()) << 32));
            h.write_u64(u64::from(v.uv.x.to_bits()) | (u64::from(v.uv.y.to_bits()) << 32));
            h.write_u32(u32::from_le_bytes(v.color.to_array()));
        }
        for i in &mesh.indices {
            h.write_u32(*i);
        }
        let mesh_rect = Rect::from_min_max(min, max).intersect(c);
        if !mesh_rect.is_positive() {
            return None;
        }
        // One pixel of slack: anti-aliasing feathering and rounding never reach further.
        let px = |v: f32| (v * ppp).floor().max(0.0) as usize;
        let bounds = PixelRect {
            x0: px(mesh_rect.min.x).saturating_sub(1),
            y0: px(mesh_rect.min.y).saturating_sub(1),
            x1: px(mesh_rect.max.x) + 2,
            y1: px(mesh_rect.max.y) + 2,
        };
        bounds.intersect(screen).map(|bounds| Record {
            hash: h.finish(),
            bounds,
        })
    }

    /// Rectangles covering every pixel whose stack of primitives differs from last frame.
    ///
    /// A pixel can only change if a primitive covering it now or before was added, removed or
    /// altered (a different fingerprint), or if primitives that exist in both frames were
    /// reordered. Reordering is rare (a popup raised) and simply redraws everything.
    fn damage(&mut self, records: &[Option<Record>], screen: &PixelRect) -> Vec<PixelRect> {
        let mut remaining: HashMap<u64, usize> = HashMap::new();
        for r in &self.prev {
            *remaining.entry(r.hash).or_default() += 1;
        }
        let mut dirty: Vec<PixelRect> = Vec::new();
        let mut kept_new: Vec<u64> = Vec::new();
        for r in records.iter().flatten() {
            match remaining.get_mut(&r.hash) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    kept_new.push(r.hash);
                }
                _ => dirty.push(r.bounds),
            }
        }
        // Entries left in `remaining` are primitives that went away; the rest were kept, and
        // the kept ones must appear in the same order.
        let mut kept_prev: Vec<u64> = Vec::with_capacity(kept_new.len());
        let mut kept_count: HashMap<u64, usize> = HashMap::new();
        for h in &kept_new {
            *kept_count.entry(*h).or_default() += 1;
        }
        for r in &self.prev {
            match kept_count.get_mut(&r.hash) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    kept_prev.push(r.hash);
                }
                _ => dirty.push(r.bounds),
            }
        }
        if kept_prev != kept_new {
            return vec![*screen];
        }
        self.merge(&dirty, screen)
    }

    /// Snaps damage to the tile grid and merges it into a few non-overlapping rectangles
    /// (overlap would mean drawing the same pixels twice).
    fn merge(&mut self, dirty: &[PixelRect], screen: &PixelRect) -> Vec<PixelRect> {
        if dirty.is_empty() {
            return Vec::new();
        }
        let tw = screen.x1.div_ceil(TILE);
        let th = screen.y1.div_ceil(TILE);
        self.tiles.clear();
        self.tiles.resize(tw * th, false);
        for r in dirty {
            for ty in r.y0 / TILE..r.y1.div_ceil(TILE).min(th) {
                self.tiles[ty * tw + r.x0 / TILE..ty * tw + r.x1.div_ceil(TILE).min(tw)].fill(true);
            }
        }
        let dirty_tiles = self.tiles.iter().filter(|t| **t).count();
        if dirty_tiles * 10 >= tw * th * 7 {
            return vec![*screen];
        }
        // Horizontal runs per tile row, merged downwards while the run is identical.
        let mut out: Vec<PixelRect> = Vec::new();
        let mut open: Vec<(usize, usize, usize)> = Vec::new(); // (index in out, tx0, tx1)
        for ty in 0..th {
            let row = &self.tiles[ty * tw..(ty + 1) * tw];
            let mut runs = Vec::new();
            let mut tx = 0;
            while tx < tw {
                if row[tx] {
                    let s = tx;
                    while tx < tw && row[tx] {
                        tx += 1;
                    }
                    runs.push((s, tx));
                } else {
                    tx += 1;
                }
            }
            let mut next_open = Vec::new();
            for (s, e) in runs {
                let y1 = ((ty + 1) * TILE).min(screen.y1);
                if let Some(&(i, _, _)) = open.iter().find(|o| o.1 == s && o.2 == e) {
                    out[i].y1 = y1;
                    next_open.push((i, s, e));
                } else {
                    out.push(PixelRect {
                        x0: s * TILE,
                        y0: ty * TILE,
                        x1: (e * TILE).min(screen.x1),
                        y1,
                    });
                    next_open.push((out.len() - 1, s, e));
                }
            }
            open = next_open;
        }
        out
    }
}

/// Clip rectangle in points -> integer pixel bounds, intersected with the region being drawn.
fn clip_px(clip: Rect, ppp: f32, region: &PixelRect) -> [vec::I64Vec2; 2] {
    let x0 = ((clip.min.x * ppp).round().max(0.0) as usize).max(region.x0);
    let y0 = ((clip.min.y * ppp).round().max(0.0) as usize).max(region.y0);
    let x1 = ((clip.max.x * ppp).round().max(0.0) as usize).min(region.x1);
    let y1 = ((clip.max.y * ppp).round().max(0.0) as usize).min(region.y1);
    [
        i64vec2(x0 as i64, y0 as i64),
        i64vec2(x1.max(x0) as i64, y1.max(y0) as i64),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, Pos2, RawInput, Stroke, StrokeKind, pos2, vec2};

    const W: usize = 640;
    const H: usize = 400;
    const BG: Color32 = Color32::from_rgb(0x16, 0x17, 0x1d);

    /// A frame of a progress bar, a moving circle and a popup-like box that comes and goes.
    fn frame(ctx: &egui::Context, n: usize) -> egui::FullOutput {
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(W as f32, H as f32))),
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| {
            let p = ui.painter();
            p.rect_filled(
                Rect::from_min_size(pos2(10.0, 10.0), vec2(300.0, 20.0)),
                6.0,
                Color32::DARK_GRAY,
            );
            let f = n as f32 / 6.0;
            p.rect_filled(
                Rect::from_min_size(pos2(10.0, 10.0), vec2(300.0 * f, 20.0)),
                6.0,
                Color32::from_rgb(0x6d, 0x5c, 0xff),
            );
            p.circle_filled(
                pos2(30.0 + 40.0 * n as f32, 120.0),
                18.5,
                Color32::from_rgba_unmultiplied(255, 200, 0, 180),
            );
            if n % 2 == 1 {
                p.rect(
                    Rect::from_min_size(pos2(150.0, 60.0), vec2(120.0, 90.0)),
                    8.0,
                    Color32::from_rgb(0x23, 0x24, 0x2d),
                    Stroke::new(1.0, Color32::WHITE),
                    StrokeKind::Inside,
                );
            }
            p.line_segment(
                [pos2(20.0, 380.0), pos2(120.0, 330.0 - n as f32 * 9.0)],
                Stroke::new(1.5, Color32::LIGHT_BLUE),
            );
        })
    }

    /// The damage-limited frames (what the CPU host shows) must be pixel-identical to
    /// redrawing everything (the gate's SPIKE_SOFT_VERIFY check as a test).
    #[test]
    fn damage_limited_frames_match_full_redraws() {
        let ctx = egui::Context::default();
        let mut damaged = SoftRenderer::new(BG);
        let mut full = SoftRenderer::new(BG);
        let mut buf_damaged = vec![0u32; W * H];
        let mut buf_full = vec![0u32; W * H];
        let mut partial_frames = 0;
        for n in 0..7 {
            let mut out = frame(&ctx, n);
            let prims = ctx.tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point);
            let (_, stats) = damaged.render(
                &mut buf_damaged,
                [W, H],
                &prims,
                &out.textures_delta,
                out.pixels_per_point,
                n == 0,
            );
            full.render(
                &mut buf_full,
                [W, H],
                &prims,
                &out.textures_delta,
                out.pixels_per_point,
                true,
            );
            out.textures_delta.clear();
            partial_frames += usize::from(!stats.full);
            let differing = buf_damaged
                .iter()
                .zip(&buf_full)
                .filter(|(a, b)| (**a & 0xFF_FFFF) != (**b & 0xFF_FFFF))
                .count();
            assert_eq!(
                differing, 0,
                "frame {n}: {differing} pixels differ from a full redraw"
            );
        }
        assert!(
            partial_frames >= 4,
            "damage tracking redrew everything ({partial_frames} partial frames)"
        );
    }
}
