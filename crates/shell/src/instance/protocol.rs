//! Wire format between a secondary launch and the primary instance.
//!
//! One pipe message per connection:
//!
//! ```text
//! "VCSI"  version:u8  count:u32le  { units:u32le  utf16le[units] } * count
//! ```
//!
//! Paths travel as raw UTF-16 so names that are not valid Unicode (unpaired surrogates, which
//! NTFS allows) survive the trip. The primary answers with one byte: [`ACK`] or [`NAK`].

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::{Error, Result};

const MAGIC: [u8; 4] = *b"VCSI";
const VERSION: u8 = 1;
const HEADER_LEN: usize = MAGIC.len() + 1 + 4;

/// Reply: the paths were accepted and queued.
pub(crate) const ACK: u8 = 0xA5;
/// Reply: the message was malformed and dropped.
pub(crate) const NAK: u8 = 0x5A;

/// Largest message the primary reads. A "Send to" launch is bounded by the 32 767-character
/// command line, i.e. 64 KiB of UTF-16, so 1 MiB leaves plenty of room while keeping a
/// misbehaving client from making the primary allocate without limit.
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// Longest path Windows supports, in UTF-16 units.
const MAX_PATH_UNITS: usize = 32_767;

/// Serialises `paths`, which must already be absolute.
pub(crate) fn encode(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let count = u32::try_from(paths.len()).map_err(|_| Error::invalid("too many paths"))?;
    let mut out = Vec::with_capacity(HEADER_LEN + paths.len() * 128);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&count.to_le_bytes());
    for path in paths {
        if !path.is_absolute() {
            return Err(Error::invalid(format!(
                "path is not absolute: {}",
                path.display()
            )));
        }
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        if units.is_empty() || units.len() > MAX_PATH_UNITS || units.contains(&0) {
            return Err(Error::invalid(format!(
                "path cannot be forwarded: {}",
                path.display()
            )));
        }
        // Lossless: len <= MAX_PATH_UNITS was checked just above.
        out.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        if out.len() > MAX_MESSAGE_BYTES {
            return Err(Error::invalid(format!(
                "too many paths to forward (message over {MAX_MESSAGE_BYTES} bytes)"
            )));
        }
    }
    Ok(out)
}

/// Parses a message, or `None` if anything about it is off. Never panics, whatever the bytes.
pub(crate) fn decode(msg: &[u8]) -> Option<Vec<PathBuf>> {
    if msg.len() > MAX_MESSAGE_BYTES || msg.len() < HEADER_LEN {
        return None;
    }
    let (header, mut rest) = msg.split_at(HEADER_LEN);
    if header[..4] != MAGIC || header[4] != VERSION {
        return None;
    }
    let count = read_u32(&header[5..9])? as usize;
    // Each entry needs at least its 4-byte length plus one unit, which bounds the allocation.
    if count > rest.len() / 6 {
        return None;
    }
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        let (len, tail) = rest.split_at_checked(4)?;
        let units = read_u32(len)? as usize;
        if units == 0 || units > MAX_PATH_UNITS {
            return None;
        }
        let (body, tail) = tail.split_at_checked(units * 2)?;
        // `body` has an even length, so there is no remainder.
        let wide: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        if wide.contains(&0) {
            return None;
        }
        let path = PathBuf::from(OsString::from_wide(&wide));
        if !is_acceptable(&path) {
            return None;
        }
        paths.push(path);
        rest = tail;
    }
    rest.is_empty().then_some(paths)
}

/// Only fully qualified paths (`C:\...` or `\\server\share\...`) are accepted: a relative or
/// drive-relative path would be resolved against the primary's working directory, which is
/// not what the sender meant.
fn is_acceptable(path: &Path) -> bool {
    path.is_absolute()
}

fn read_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide_path(units: &[u16]) -> PathBuf {
        PathBuf::from(OsString::from_wide(units))
    }

    #[test]
    fn round_trip_keeps_paths_exactly() {
        let lone_surrogate: Vec<u16> = r"C:\clips\bad".encode_utf16().chain([0xD800]).collect();
        let long = format!(r"C:\{}\clip.mp4", "very long folder name ".repeat(40));
        let paths = vec![
            PathBuf::from(r"C:\Videos\ultimate jump.mp4"),
            PathBuf::from(r"D:\Видео\日本語 クリップ 🎬.mkv"),
            PathBuf::from(r"\\nas\share\clip.mov"),
            PathBuf::from(long),
            wide_path(&lone_surrogate),
        ];
        let msg = encode(&paths).expect("encodes");
        assert_eq!(decode(&msg), Some(paths));
    }

    #[test]
    fn empty_list_is_a_valid_wake_up() {
        let msg = encode(&[]).expect("encodes");
        assert_eq!(msg.len(), HEADER_LEN);
        assert_eq!(decode(&msg), Some(Vec::new()));
    }

    #[test]
    fn encode_rejects_relative_and_oversized() {
        assert!(encode(&[PathBuf::from("clip.mp4")]).is_err());
        assert!(encode(&[PathBuf::from(r"C:clip.mp4")]).is_err());
        assert!(encode(&[PathBuf::from(r"\clip.mp4")]).is_err());
        let long = PathBuf::from(format!(r"C:\{}", "a".repeat(30_000)));
        let many = vec![long; 20];
        assert!(matches!(encode(&many), Err(Error::InvalidInput(_))));
    }

    #[test]
    fn decode_rejects_garbage_without_panicking() {
        let good = encode(&[PathBuf::from(r"C:\a.mp4"), PathBuf::from(r"C:\b.mp4")]).unwrap();
        assert!(decode(&good).is_some());
        // Every truncation and every single-byte corruption must be handled.
        for cut in 0..good.len() {
            assert_eq!(decode(&good[..cut]), None, "truncated at {cut}");
        }
        for i in 0..good.len() {
            for flip in [0x01u8, 0x80, 0xFF] {
                let mut bad = good.clone();
                bad[i] ^= flip;
                let _ = decode(&bad);
            }
        }
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(decode(&trailing), None);
        assert_eq!(decode(b""), None);
        assert_eq!(decode(b"[\"C:\\\\a.mp4\"]"), None);
        assert_eq!(decode(&vec![0xFF; MAX_MESSAGE_BYTES + 1]), None);
    }

    #[test]
    fn decode_rejects_relative_nul_and_huge_counts() {
        let mut msg = encode(&[PathBuf::from(r"C:\x")]).unwrap();
        // Rewrite the path "C:\x" into "C:xx", which is drive-relative.
        msg[HEADER_LEN + 4 + 4] = b'x';
        assert_eq!(decode(&msg), None);

        let mut msg = encode(&[PathBuf::from(r"C:\x")]).unwrap();
        let last = msg.len() - 2;
        msg[last] = 0;
        assert_eq!(decode(&msg), None);

        let mut msg = encode(&[]).unwrap();
        msg[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(decode(&msg), None);
    }
}
