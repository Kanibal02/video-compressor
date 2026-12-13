//! CPU copies of egui's textures (font atlas, user images), stored BGRA to match the framebuffer.

use super::color::{rgba_to_bgra, to_u8x4, to_vec4};
use egui::{Color32, TextureFilter, TextureOptions, Vec2, vec2};

pub struct Texture {
    pub data: Vec<[u8; 4]>,
    /// egui puts a white texel at uv (0, 0) so solid shapes can share the font texture.
    uv_zero: [u8; 4],
    width_extent: i32,
    height_extent: i32,
    pub width: usize,
    pub height: usize,
    pub fsize: Vec2,
    options: TextureOptions,
}

impl Texture {
    pub fn new(options: TextureOptions, size: [usize; 2], pixels: &[Color32]) -> Self {
        let data: Vec<[u8; 4]> = pixels.iter().map(|p| rgba_to_bgra(p.to_array())).collect();
        Self {
            uv_zero: data.first().copied().unwrap_or([255; 4]),
            data,
            width_extent: size[0] as i32 - 1,
            height_extent: size[1] as i32 - 1,
            width: size[0],
            height: size[1],
            fsize: vec2(size[0] as f32, size[1] as f32),
            options,
        }
    }

    /// Copies a sub-image (egui's partial atlas updates) into place, ignoring anything out of bounds.
    pub fn update(&mut self, pos: [usize; 2], size: [usize; 2], pixels: &[Color32]) {
        for y in 0..size[1] {
            let (dy, row) = (pos[1] + y, y * size[0]);
            if dy >= self.height {
                break;
            }
            for x in 0..size[0] {
                let dx = pos[0] + x;
                if dx >= self.width {
                    break;
                }
                if let (Some(d), Some(p)) =
                    (self.data.get_mut(dx + dy * self.width), pixels.get(row + x))
                {
                    *d = rgba_to_bgra(p.to_array());
                }
            }
        }
        if pos == [0, 0] {
            self.uv_zero = self.data.first().copied().unwrap_or([255; 4]);
        }
    }

    #[inline(always)]
    fn texel(&self, x: i32, y: i32) -> [u8; 4] {
        let x = x.clamp(0, self.width_extent.max(0)) as usize;
        let y = y.clamp(0, self.height_extent.max(0)) as usize;
        self.data
            .get(x + y * self.width)
            .copied()
            .unwrap_or_default()
    }

    pub fn sample_bilinear(&self, uv: Vec2) -> [u8; 4] {
        if uv == Vec2::ZERO {
            return self.uv_zero;
        }
        let mirror = |v: f32| ((v * 0.5 + 0.5).fract() - 0.5) * 2.0;
        let uv = match self.options.wrap_mode {
            egui::TextureWrapMode::ClampToEdge => uv,
            egui::TextureWrapMode::Repeat => vec2(uv.x.fract(), uv.y.fract()),
            egui::TextureWrapMode::MirroredRepeat => vec2(mirror(uv.x), mirror(uv.y)),
        };
        let sx = uv.x * self.fsize.x - 0.5;
        let sy = uv.y * self.fsize.y - 0.5;
        let (x0, y0) = (sx.floor() as i32, sy.floor() as i32);
        let (fx, fy) = (sx - x0 as f32, sy - y0 as f32);
        let c00 = self.texel(x0, y0);
        if self.options.magnification == TextureFilter::Nearest || (fx == 0.0 && fy == 0.0) {
            return c00;
        }
        let v00 = to_vec4(&c00);
        let v10 = to_vec4(&self.texel(x0 + 1, y0));
        let v01 = to_vec4(&self.texel(x0, y0 + 1));
        let v11 = to_vec4(&self.texel(x0 + 1, y0 + 1));
        let top = v00 * (1.0 - fx) + v10 * fx;
        let bottom = v01 * (1.0 - fx) + v11 * fx;
        to_u8x4(&(top * (1.0 - fy) + bottom * fy))
    }
}
