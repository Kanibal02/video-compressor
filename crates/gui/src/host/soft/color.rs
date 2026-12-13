//! Pixel arithmetic on premultiplied 8-bit colours, in the same (gamma) space egui's GPU painters
//! blend in when they render to a non-sRGB swapchain, so both paths produce the same pixels.

use super::vec::Vec4;

/// Premultiplied "over": `src + dst * (1 - src.a)`, the blend state egui's painters use.
#[inline(always)]
pub fn blend(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    let a = src[3];
    if a == 255 {
        return src;
    }
    if a == 0 && src == [0; 4] {
        return dst;
    }
    // Four channels at once in one u64 (Van Aken's division-free x/255).
    let inv = u64::from(0xFF ^ a);
    let d = spread(u32::from_le_bytes(dst));
    let r16 = d * inv + 0x0080_0080_0080_0080;
    let r8 = (r16 + ((r16 >> 8) & 0x00FF_00FF_00FF_00FF)) >> 8;
    let r8 = r8 & 0x00FF_00FF_00FF_00FF;
    let packed = (r8 | (r8 >> 8)) & 0x0000_FFFF_0000_FFFF;
    let packed = (packed | (packed >> 16)) as u32;
    let d = packed.to_le_bytes();
    [
        d[0].saturating_add(src[0]),
        d[1].saturating_add(src[1]),
        d[2].saturating_add(src[2]),
        d[3].saturating_add(src[3]),
    ]
}

/// `0xAABBGGRR` -> `0x00AA00BB00GG00RR`.
#[inline(always)]
fn spread(c: u32) -> u64 {
    let x = u64::from(c);
    let x = ((x & 0xFFFF_0000) << 16) | (x & 0xFFFF);
    ((x & 0x0000_FF00_0000_FF00) << 8) | (x & 0x0000_00FF_0000_00FF)
}

/// `a * b / 255` for unorm bytes, rounded.
#[inline(always)]
fn unorm_mult(a: u32, b: u32) -> u32 {
    let mut x = a * b + 0x80;
    x += x >> 8;
    x >> 8
}

#[inline(always)]
pub fn mul4(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    [
        unorm_mult(a[0].into(), b[0].into()) as u8,
        unorm_mult(a[1].into(), b[1].into()) as u8,
        unorm_mult(a[2].into(), b[2].into()) as u8,
        unorm_mult(a[3].into(), b[3].into()) as u8,
    ]
}

/// `dst[i] = blend(src, dst[i])`
#[inline]
pub fn blend_span_const(src: [u8; 4], dst: &mut [[u8; 4]]) {
    match src[3] {
        255 => dst.fill(src),
        _ if src == [0; 4] => {}
        _ => dst.iter_mut().for_each(|p| *p = blend(src, *p)),
    }
}

/// `dst[i] = blend(src[i] * tint, dst[i])`
#[inline]
pub fn blend_span_tinted(src: &[[u8; 4]], tint: [u8; 4], dst: &mut [[u8; 4]]) {
    if tint == [255; 4] {
        for (p, s) in dst.iter_mut().zip(src) {
            *p = blend(*s, *p);
        }
    } else {
        for (p, s) in dst.iter_mut().zip(src) {
            *p = blend(mul4(tint, *s), *p);
        }
    }
}

/// `dst[i] = blend(tint_fn() * src, dst[i])`
#[inline]
pub fn blend_span_varying(src: [u8; 4], mut tint_fn: impl FnMut() -> [u8; 4], dst: &mut [[u8; 4]]) {
    for p in dst.iter_mut() {
        *p = blend(mul4(tint_fn(), src), *p);
    }
}

#[inline(always)]
pub fn to_u8x4(v: &Vec4) -> [u8; 4] {
    let v = v.clamp01() * 255.0 + 0.5;
    [v.x as u8, v.y as u8, v.z as u8, v.w as u8]
}

#[inline(always)]
pub fn to_vec4(v: &[u8; 4]) -> Vec4 {
    Vec4::new(
        f32::from(v[0]) / 255.0,
        f32::from(v[1]) / 255.0,
        f32::from(v[2]) / 255.0,
        f32::from(v[3]) / 255.0,
    )
}

/// egui colours are RGBA; the Win32 DIB (softbuffer) is BGRX in memory.
#[inline(always)]
pub fn rgba_to_bgra(a: [u8; 4]) -> [u8; 4] {
    [a[2], a[1], a[0], a[3]]
}
