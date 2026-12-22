//! The installed fonts, as files other programs (ffmpeg) can open too.

use std::path::PathBuf;

/// A font family with the files of its regular and bold styles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFamily {
    /// The name Windows shows in font lists, e.g. "Arial Black".
    pub name: String,
    /// A file whose first face is the regular style.
    pub regular: PathBuf,
    /// The same for the bold style, if the family has one.
    pub bold: Option<PathBuf>,
}

/// Every installed font family (for all users and for this one) that can write Latin text,
/// sorted by name. Symbol fonts, vertical "@" fonts and styles that aren't the first face of
/// their file are left out. Takes a fraction of a second: not for the UI thread.
pub fn installed_fonts() -> crate::Result<Vec<FontFamily>> {
    #[cfg(windows)]
    {
        Ok(families(imp::faces()?))
    }
    #[cfg(not(windows))]
    {
        Err(crate::Error::Unsupported)
    }
}

/// One upright style of a family, the first face of its file.
#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Face {
    family: String,
    weight: i32,
    path: PathBuf,
    /// For a variable font: the weight it has when opened without choosing a style.
    default_weight: Option<i32>,
}

/// Groups styles into families: the one nearest to weight 400 is the regular one, a clearly
/// heavier one the bold one.
#[cfg_attr(not(windows), allow(dead_code))]
fn families(mut faces: Vec<Face>) -> Vec<FontFamily> {
    // Every style of a variable font is in the same file, but ffmpeg only gets its default
    // one: the others would look different from their name.
    faces.retain(|f| f.default_weight.is_none_or(|w| (w - f.weight).abs() <= 10));
    faces.sort_by_cached_key(|f| (f.family.to_lowercase(), (f.weight - 400).abs(), f.weight));
    let mut out: Vec<FontFamily> = Vec::new();
    for group in faces.chunk_by(|a, b| a.family.eq_ignore_ascii_case(&b.family)) {
        let regular = &group[0];
        let bold = group
            .iter()
            .filter(|f| f.weight >= (regular.weight + 150).max(600) && f.path != regular.path)
            .min_by_key(|f| (f.weight - 700).abs());
        out.push(FontFamily {
            name: regular.family.clone(),
            regular: regular.path.clone(),
            bold: bold.map(|f| f.path.clone()),
        });
    }
    // A variable font lists its optical sizes or widths as families of their own, which all
    // come out as the same default style: the shortest name stands for them.
    let shortest = |f: &FontFamily| {
        !out.iter()
            .any(|o| o.regular == f.regular && (o.name.len(), &o.name) < (f.name.len(), &f.name))
    };
    out.iter().filter(|f| shortest(f)).cloned().collect()
}

/// The default weight of a variable font, from its `fvar` table.
#[cfg_attr(not(windows), allow(dead_code))]
fn default_weight(fvar: &[u8]) -> Option<i32> {
    let u16_at = |i: usize| {
        Some(usize::from(u16::from_be_bytes(
            *fvar.get(i..)?.first_chunk()?,
        )))
    };
    let (first, count, size) = (u16_at(4)?, u16_at(8)?, u16_at(10)?);
    (0..count).find_map(|i| {
        let axis = fvar.get(first + i * size..)?;
        // Tag, then the smallest, default and largest value as 16.16 fixed point.
        (axis.get(..4)? == b"wght")
            .then(|| axis.get(8..)?.first_chunk())
            .flatten()
            .map(|b| i32::from_be_bytes(*b) >> 16)
    })
}

#[cfg(windows)]
mod imp {
    use super::{Face, default_weight};
    use crate::win::from_wide_buf;
    use crate::{Error, Result};
    use std::path::PathBuf;
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_SIMULATIONS_NONE, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES, DWriteCreateFactory, IDWriteFactory,
        IDWriteFont, IDWriteFontFace, IDWriteFontFile, IDWriteLocalFontFileLoader,
        IDWriteLocalizedStrings,
    };
    use windows::core::{BOOL, Interface, w};

    /// "fvar" the way DirectWrite wants a table's tag.
    const FVAR: u32 = u32::from_le_bytes(*b"fvar");

    pub(super) fn faces() -> Result<Vec<Face>> {
        let os = |what: &'static str| move |e| Error::os(what, e);
        // SAFETY: plain COM calls; every out pointer is a live local of the right type.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(os("DWriteCreateFactory"))?;
            let mut fonts = None;
            // `true`: also fonts installed while the app was running.
            factory
                .GetSystemFontCollection(&mut fonts, true)
                .map_err(os("GetSystemFontCollection"))?;
            let Some(fonts) = fonts else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for i in 0..fonts.GetFontFamilyCount() {
                // One broken family or font doesn't hide the others.
                let Ok(family) = fonts.GetFontFamily(i) else {
                    continue;
                };
                let family_name = family.GetFamilyNames().ok().and_then(|n| name(&n));
                for j in 0..family.GetFontCount() {
                    if let Ok(font) = family.GetFont(j) {
                        out.extend(face(&font, family_name.as_deref()));
                    }
                }
            }
            Ok(out)
        }
    }

    fn face(font: &IDWriteFont, family_name: Option<&str>) -> Option<Face> {
        // SAFETY: as in `faces`.
        unsafe {
            if font.GetSimulations() != DWRITE_FONT_SIMULATIONS_NONE
                || font.GetStyle() != DWRITE_FONT_STYLE_NORMAL
                || font.IsSymbolFont().as_bool()
                || ['A', 'a'].iter().any(|c| {
                    !font
                        .HasCharacter(u32::from(*c))
                        .is_ok_and(|has| has.as_bool())
                })
            {
                return None;
            }
            // The family as Word and Paint list it: "Arial Black" is one of its own there,
            // while DirectWrite counts it as a style of Arial.
            let (mut names, mut exists) = (None, BOOL(0));
            let family = font
                .GetInformationalStrings(
                    DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES,
                    &mut names,
                    &mut exists,
                )
                .ok()
                .and(names)
                .and_then(|n| name(&n))
                .or_else(|| family_name.map(str::to_owned))
                .filter(|n| !n.is_empty() && !n.starts_with('@'))?;
            let face = font.CreateFontFace().ok()?;
            if face.GetIndex() != 0 {
                return None;
            }
            Some(Face {
                family,
                weight: font.GetWeight().0,
                path: path(&face)?,
                default_weight: variable_weight(&face),
            })
        }
    }

    /// The English name, else the first one.
    fn name(names: &IDWriteLocalizedStrings) -> Option<String> {
        // SAFETY: as in `faces`; the buffer has room for the terminating NUL.
        unsafe {
            let (mut index, mut exists) = (0, BOOL(0));
            let found = names.FindLocaleName(w!("en-us"), &mut index, &mut exists);
            if found.is_err() || !exists.as_bool() {
                index = 0;
            }
            let mut buf = vec![0u16; names.GetStringLength(index).ok()? as usize + 1];
            names.GetString(index, &mut buf).ok()?;
            from_wide_buf(&buf).into_string().ok()
        }
    }

    /// The face's file; `None` for fonts that aren't in a local file.
    fn path(face: &IDWriteFontFace) -> Option<PathBuf> {
        // SAFETY: as in `faces`. The key belongs to `file`, which outlives its use.
        unsafe {
            let mut count = 0;
            face.GetFiles(&mut count, None).ok()?;
            if count != 1 {
                return None;
            }
            let mut file: Option<IDWriteFontFile> = None;
            face.GetFiles(&mut count, Some(&mut file)).ok()?;
            let file = file?;
            let loader: IDWriteLocalFontFileLoader = file.GetLoader().ok()?.cast().ok()?;
            let (mut key, mut size) = (std::ptr::null_mut(), 0);
            file.GetReferenceKey(&mut key, &mut size).ok()?;
            let len = loader.GetFilePathLengthFromKey(key, size).ok()?;
            let mut buf = vec![0u16; len as usize + 1];
            loader.GetFilePathFromKey(key, size, &mut buf).ok()?;
            Some(PathBuf::from(from_wide_buf(&buf)))
        }
    }

    fn variable_weight(face: &IDWriteFontFace) -> Option<i32> {
        let (mut data, mut size) = (std::ptr::null_mut(), 0);
        let (mut context, mut exists) = (std::ptr::null_mut(), BOOL(0));
        // SAFETY: as in `faces`. While `exists`, `data` points to `size` bytes that stay valid
        // until the table is released, after the last use.
        unsafe {
            face.TryGetFontTable(FVAR, &mut data, &mut size, &mut context, &mut exists)
                .ok()?;
            let weight = (exists.as_bool() && !data.is_null())
                .then(|| std::slice::from_raw_parts(data.cast::<u8>(), size as usize))
                .and_then(default_weight);
            face.ReleaseFontTable(context);
            weight
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(family: &str, weight: i32, path: &str, default_weight: Option<i32>) -> Face {
        Face {
            family: family.into(),
            weight,
            path: path.into(),
            default_weight,
        }
    }

    #[test]
    fn styles_become_families() {
        let f = families(vec![
            face("Plain", 700, "plainb.ttf", None),
            face("Plain", 400, "plain.ttf", None),
            face("Heavy", 900, "heavy.ttf", None),
            face("Variable", 300, "v.ttf", Some(400)),
            face("Variable", 400, "v.ttf", Some(400)),
            face("Variable", 700, "v.ttf", Some(400)),
            face("Variable Condensed", 400, "v.ttf", Some(400)),
            // Opened as a file this one is thin, whatever style was asked for.
            face("Thin by default", 400, "t.ttf", Some(100)),
        ]);
        let short: Vec<_> = f
            .iter()
            .map(|f| (f.name.as_str(), f.regular.to_str(), f.bold.is_some()))
            .collect();
        assert_eq!(
            short,
            [
                ("Heavy", Some("heavy.ttf"), false),
                ("Plain", Some("plain.ttf"), true),
                ("Variable", Some("v.ttf"), false),
            ]
        );
    }

    #[test]
    fn the_default_weight_is_read() {
        let mut t = vec![0, 1, 0, 0, 0, 16, 0, 2, 0, 2, 0, 20, 0, 0, 0, 0];
        for (tag, default) in [(b"wdth", 100u16), (b"wght", 350)] {
            t.extend(tag);
            t.extend([0; 4]);
            t.extend(default.to_be_bytes());
            t.extend([0; 10]);
        }
        assert_eq!(default_weight(&t), Some(350));
        assert_eq!(default_weight(&t[..40]), None);
        assert_eq!(default_weight(&[]), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_own_fonts_are_found() {
        let t = std::time::Instant::now();
        let f = installed_fonts().unwrap();
        println!("{} families in {:?}", f.len(), t.elapsed());
        let segoe = f.iter().find(|f| f.name == "Segoe UI").unwrap();
        assert!(
            segoe
                .regular
                .to_string_lossy()
                .to_lowercase()
                .ends_with("segoeui.ttf")
        );
        let bold = segoe
            .bold
            .as_ref()
            .unwrap()
            .to_string_lossy()
            .to_lowercase();
        assert!(bold.ends_with("segoeuib.ttf"));
        assert!(
            f.iter()
                .all(|f| f.regular.is_file() && !f.name.starts_with('@'))
        );
        assert!(
            !f.iter()
                .any(|f| f.name == "Marlett" || f.name == "Wingdings")
        );
        for f in &f {
            println!("{} | {} | {:?}", f.name, f.regular.display(), f.bold);
        }
    }
}
