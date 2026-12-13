//! Embeds assets/icon.ico as the exe icon and extracts a 64x64 RGBA copy for the window icon
//! (winit wants raw pixels, and decoding at build time keeps an image decoder out of the app).

use std::path::{Path, PathBuf};

const ICON: &str = "assets/icon.ico";
const WINDOW_ICON_SIZE: usize = 64;

fn main() {
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-changed=build.rs");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));

    let ico = std::fs::read(ICON).expect("assets/icon.ico is readable");
    let (size, rgba) = largest_bmp_entry(&ico).expect("icon.ico holds a 32-bit BMP image");
    let small = downscale(&rgba, size, WINDOW_ICON_SIZE);
    std::fs::write(out_dir.join("window_icon.rgba"), small).expect("OUT_DIR is writable");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resources(Path::new(ICON));
    }
}

/// Icon, version info and the Windows "app" metadata Explorer shows.
fn embed_resources(icon: &Path) {
    let mut res = winresource::WindowsResource::new();
    res.set_icon(&icon.to_string_lossy());
    res.set("ProductName", "Video Compressor");
    res.set("FileDescription", "Video Compressor");
    res.set("CompanyName", "Kanibal02");
    // Without the Windows SDK's rc.exe the app still builds, only without an exe icon;
    // packaging checks the icon, so a silent loss would be caught there.
    if let Err(e) = res.compile() {
        println!("cargo:warning=exe icon not embedded (rc.exe from the Windows SDK needed): {e}");
    }
}

/// Decodes the biggest 32-bit BMP image of an .ico file into top-down RGBA rows.
fn largest_bmp_entry(ico: &[u8]) -> Option<(usize, Vec<u8>)> {
    let u16_at = |o: usize| Some(u16::from_le_bytes(ico.get(o..o + 2)?.try_into().ok()?));
    let u32_at = |o: usize| Some(u32::from_le_bytes(ico.get(o..o + 4)?.try_into().ok()?));
    let count = usize::from(u16_at(4)?);
    let mut best: Option<(usize, usize)> = None; // (size, offset)
    for i in 0..count {
        let e = 6 + 16 * i;
        let w = usize::from(*ico.get(e)?);
        let size = if w == 0 { 256 } else { w };
        let offset = u32_at(e + 12)? as usize;
        let is_bmp = u32_at(offset)? == 40;
        let bpp = u16_at(offset + 14)?;
        if is_bmp && bpp == 32 && best.is_none_or(|(s, _)| size > s) {
            best = Some((size, offset));
        }
    }
    let (size, offset) = best?;
    let pixels = ico.get(offset + 40..offset + 40 + size * size * 4)?;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        // BMP rows are stored bottom-up as BGRA.
        let src = &pixels[(size - 1 - y) * size * 4..(size - y) * size * 4];
        let dst = &mut rgba[y * size * 4..(y + 1) * size * 4];
        for (d, s) in dst
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0)
        {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
    }
    Some((size, rgba))
}

/// Box filter with premultiplied alpha, so transparent pixels don't darken the edges.
fn downscale(rgba: &[u8], from: usize, to: usize) -> Vec<u8> {
    let f = from / to;
    let mut out = vec![0u8; to * to * 4];
    for y in 0..to {
        for x in 0..to {
            let mut acc = [0u32; 4];
            for sy in 0..f {
                for sx in 0..f {
                    let i = ((y * f + sy) * from + x * f + sx) * 4;
                    let a = u32::from(rgba[i + 3]);
                    for c in 0..3 {
                        acc[c] += u32::from(rgba[i + c]) * a;
                    }
                    acc[3] += a;
                }
            }
            let o = (y * to + x) * 4;
            let n = (f * f) as u32;
            for c in 0..3 {
                out[o + c] = acc[c].checked_div(acc[3]).unwrap_or(0) as u8;
            }
            out[o + 3] = (acc[3] / n) as u8;
        }
    }
    out
}
