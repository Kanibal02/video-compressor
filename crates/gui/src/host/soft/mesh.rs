//! Draws one egui mesh: classifies each triangle (constant colour? constant uv? opaque? part of an
//! axis-aligned quad?) and sends it to the cheapest raster loop that gives the same pixels.
//!
//! Adapted from egui_software_backend 0.0.3 by DGriffin91 (MIT OR Apache-2.0).

use super::color::{mul4, to_vec4};
use super::raster::{DrawInfo, Target, draw_rect, draw_tri};
use super::texture::Texture;
use super::vec::I64Vec2;
use egui::epaint::Vertex;
use egui::{Mesh, Pos2, vec2};

/// Twice the signed area of triangle abc.
#[inline(always)]
pub fn orient2d(a: &Pos2, b: &Pos2, c: &Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

/// `mesh` must already be in pixels, BGRA, counter-clockwise (see `prepare`).
pub fn draw_mesh(
    buf: &mut Target,
    tex: &Texture,
    clip: [I64Vec2; 2],
    mesh: &Mesh,
    subpix_bits: u32,
) {
    if clip[1].x <= clip[0].x || clip[1].y <= clip[0].y {
        return;
    }
    let (idx, verts) = (&mesh.indices, &mesh.vertices);
    let vert = |i: usize| idx.get(i).and_then(|&k| verts.get(k as usize)).copied();
    let clip_f = [
        vec2(clip[0].x as f32, clip[0].y as f32),
        vec2(clip[1].x as f32, clip[1].y as f32),
    ];
    let mut i = 0;
    while i + 2 < idx.len() {
        let (Some(v0), Some(v1), Some(v2)) = (vert(i), vert(i + 1), vert(i + 2)) else {
            break;
        };
        let tri = [v0, v1, v2];
        let min = vec2(
            v0.pos.x.min(v1.pos.x).min(v2.pos.x),
            v0.pos.y.min(v1.pos.y).min(v2.pos.y),
        );
        let max = vec2(
            v0.pos.x.max(v1.pos.x).max(v2.pos.x),
            v0.pos.y.max(v1.pos.y).max(v2.pos.y),
        );
        let size = max - min;
        // Cheap reject: degenerate, or entirely outside the region being redrawn.
        if size.x <= 0.0
            || size.y <= 0.0
            || max.x < clip_f[0].x - 1.0
            || max.y < clip_f[0].y - 1.0
            || min.x > clip_f[1].x + 1.0
            || min.y > clip_f[1].y + 1.0
        {
            i += 3;
            continue;
        }

        let c = [
            v0.color.to_array(),
            v1.color.to_array(),
            v2.color.to_array(),
        ];
        let mut d = DrawInfo {
            clip,
            colors: [to_vec4(&c[0]), to_vec4(&c[1]), to_vec4(&c[2])],
            pos: [v0.pos.to_vec2(), v1.pos.to_vec2(), v2.pos.to_vec2()],
            uv: [v0.uv.to_vec2(), v1.uv.to_vec2(), v2.uv.to_vec2()],
            min,
            max,
            tex_color: [255; 4],
            vert_color: [255; 4],
            tri_color: [255; 4],
        };
        let uv_vary = !(d.uv[0] == d.uv[1] && d.uv[0] == d.uv[2]);
        let col_vary = !(c[0] == c[1] && c[0] == c[2]);
        let mut alpha_blend = true;
        if !uv_vary {
            d.tex_color = tex.sample_bilinear(d.uv[0]);
        }
        if !col_vary {
            d.vert_color = c[0];
        }
        if !uv_vary && !col_vary {
            d.tri_color = mul4(d.vert_color, d.tex_color);
            alpha_blend = d.tri_color[3] != 255;
        }
        if !uv_vary && col_vary && d.tex_color[3] == 255 && c.iter().all(|c| c[3] == 255) {
            alpha_blend = false;
        }

        // egui emits rectangles as two triangles sharing a diagonal; fill those as one span loop.
        if !col_vary
            && let (Some(w0), Some(w1), Some(w2)) = (vert(i + 3), vert(i + 4), vert(i + 5))
            && is_quad(min, max, &tri, &[w0, w1, w2])
            && (orient2d(&v0.pos, &v1.pos, &v2.pos).abs() - size.x * size.y).abs() < 0.5
            && [w0, w1, w2].iter().all(|w| w.color == v0.color)
            && (uv_vary || [w0, w1, w2].iter().all(|w| w.uv == v0.uv))
        {
            if size.x * size.y >= 0.25 {
                draw_rect(buf, tex, &d, false, uv_vary, alpha_blend);
            }
            i += 6;
            continue;
        }

        draw_tri(buf, tex, &d, subpix_bits, col_vary, uv_vary, alpha_blend);
        i += 3;
    }
}

/// Do both triangles only use the corners of the first one's bounding box?
fn is_quad(min: egui::Vec2, max: egui::Vec2, a: &[Vertex; 3], b: &[Vertex; 3]) -> bool {
    a.iter()
        .chain(b.iter())
        .all(|v| (v.pos.x == min.x || v.pos.x == max.x) && (v.pos.y == min.y || v.pos.y == max.y))
}

/// Converts an egui mesh (points, RGBA, any winding) into what `draw_mesh` expects.
pub fn prepare(src: &Mesh, pixels_per_point: f32, out: &mut Mesh) {
    out.texture_id = src.texture_id;
    out.vertices.clear();
    out.vertices.extend(src.vertices.iter().map(|v| {
        let [r, g, b, a] = v.color.to_array();
        Vertex {
            pos: Pos2::new(v.pos.x * pixels_per_point, v.pos.y * pixels_per_point),
            uv: v.uv,
            color: egui::Color32::from_rgba_premultiplied(b, g, r, a),
        }
    }));
    out.indices.clear();
    out.indices.extend_from_slice(&src.indices);
    let n = out.indices.len() / 3 * 3;
    for t in (0..n).step_by(3) {
        let p = |k: usize| out.vertices.get(out.indices[t + k] as usize).map(|v| v.pos);
        if let (Some(a), Some(b), Some(c)) = (p(0), p(1), p(2))
            && orient2d(&a, &b, &c) < 0.0
        {
            out.indices.swap(t + 1, t + 2);
        }
    }
}
