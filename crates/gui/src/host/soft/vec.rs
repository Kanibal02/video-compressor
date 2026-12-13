//! The two tiny vector types the rasteriser needs (egui has no Vec4 / integer vectors).

use core::ops::{Add, AddAssign, Mul, Shr, Sub};

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Vec4 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Vec4 {
    #[inline(always)]
    pub const fn new(x: f32, y: f32, z: f32, w: f32) -> Self {
        Self { x, y, z, w }
    }

    #[inline(always)]
    pub fn clamp01(self) -> Self {
        Self::new(
            self.x.clamp(0.0, 1.0),
            self.y.clamp(0.0, 1.0),
            self.z.clamp(0.0, 1.0),
            self.w.clamp(0.0, 1.0),
        )
    }
}

impl Add for Vec4 {
    type Output = Self;
    #[inline(always)]
    fn add(self, r: Self) -> Self {
        Self::new(self.x + r.x, self.y + r.y, self.z + r.z, self.w + r.w)
    }
}

impl Add<f32> for Vec4 {
    type Output = Self;
    #[inline(always)]
    fn add(self, r: f32) -> Self {
        Self::new(self.x + r, self.y + r, self.z + r, self.w + r)
    }
}

impl AddAssign for Vec4 {
    #[inline(always)]
    fn add_assign(&mut self, r: Self) {
        *self = *self + r;
    }
}

impl Sub for Vec4 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, r: Self) -> Self {
        Self::new(self.x - r.x, self.y - r.y, self.z - r.z, self.w - r.w)
    }
}

impl Mul for Vec4 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, r: Self) -> Self {
        Self::new(self.x * r.x, self.y * r.y, self.z * r.z, self.w * r.w)
    }
}

impl Mul<f32> for Vec4 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, r: f32) -> Self {
        Self::new(self.x * r, self.y * r, self.z * r, self.w * r)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct I64Vec2 {
    pub x: i64,
    pub y: i64,
}

#[inline(always)]
pub const fn i64vec2(x: i64, y: i64) -> I64Vec2 {
    I64Vec2 { x, y }
}

impl I64Vec2 {
    #[inline(always)]
    pub fn from_vec2(v: egui::Vec2) -> Self {
        i64vec2(v.x as i64, v.y as i64)
    }

    #[inline(always)]
    pub fn min(self, v: Self) -> Self {
        i64vec2(self.x.min(v.x), self.y.min(v.y))
    }

    #[inline(always)]
    pub fn max(self, v: Self) -> Self {
        i64vec2(self.x.max(v.x), self.y.max(v.y))
    }
}

impl Add<i64> for I64Vec2 {
    type Output = Self;
    #[inline(always)]
    fn add(self, r: i64) -> Self {
        i64vec2(self.x + r, self.y + r)
    }
}

impl Sub for I64Vec2 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, r: Self) -> Self {
        i64vec2(self.x - r.x, self.y - r.y)
    }
}

impl Sub<i64> for I64Vec2 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, r: i64) -> Self {
        i64vec2(self.x - r, self.y - r)
    }
}

impl Mul<i64> for I64Vec2 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, r: i64) -> Self {
        i64vec2(self.x * r, self.y * r)
    }
}

impl Shr<u32> for I64Vec2 {
    type Output = Self;
    #[inline(always)]
    fn shr(self, r: u32) -> Self {
        i64vec2(self.x >> r, self.y >> r)
    }
}
