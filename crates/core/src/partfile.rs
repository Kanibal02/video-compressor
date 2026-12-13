//! Claiming an output name: the `.part` file an encode writes is created exclusively and
//! held open until it is renamed into place, so two encodes (two jobs of one run, or two
//! processes) can never write the same file.
//!
//! The run-level name reservation in [`crate::output_path_for`] only knows the names one
//! run handed out, so it misses cases that only show up on disk: a second process working
//! on the same folder, a caller that doesn't share its reservations, or a file created
//! after the name was picked. Claiming the `.part` file here closes those.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::pypath;

/// How many alternative names (`stem (2).ext`, ...) to try before giving up.
const MAX_CANDIDATES: u64 = 1000;

/// An exclusively created `.part` file. Deleted on drop (errors, cancel, panics) unless
/// [`PartFile::finish`] renamed it into place.
pub(crate) struct PartFile {
    path: PathBuf,
    /// Kept open while the encode runs: on Windows a file open without delete sharing can't
    /// be deleted, which is how other encodes tell a live `.part` from a crash leftover.
    handle: Option<File>,
}

impl PartFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The open handle, for writing the file ourselves (copy action).
    pub(crate) fn file(&mut self) -> Option<&mut File> {
        self.handle.as_mut()
    }

    /// Closes the file and renames it to `dest`.
    pub(crate) fn finish(mut self, dest: &Path) -> io::Result<()> {
        // Renaming needs every handle closed (ours doesn't share delete access).
        drop(self.handle.take());
        std::fs::rename(&self.path, dest)?;
        // Disarm the drop cleanup: the file now lives under `dest`.
        self.path = PathBuf::new();
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        drop(self.handle.take());
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// `stem.part.ext` for `stem.ext`.
pub(crate) fn part_path(out: &str) -> String {
    let (stem, ext) = pypath::splitext(out);
    format!("{stem}.part{ext}")
}

/// Claims `out` (an absolute path) or, if another encode is writing it, the first free
/// `stem (N).ext`. With `overwrite` off a name that exists on disk is skipped too (it may
/// have appeared after the caller picked it). Returns the final path and its `.part` file.
pub(crate) fn claim(out: &str, overwrite: bool) -> Result<(String, PartFile)> {
    let (stem, ext) = pypath::splitext(out);
    for i in 1..=MAX_CANDIDATES {
        let candidate = if i == 1 {
            out.to_string()
        } else {
            format!("{stem} ({i}){ext}")
        };
        // "Overwrite" covers the name the user's settings produced, never a fallback name.
        if (i > 1 || !overwrite) && Path::new(&candidate).exists() {
            continue;
        }
        let part = PathBuf::from(part_path(&candidate));
        if let Some(handle) = try_create(&part)? {
            return Ok((
                candidate,
                PartFile {
                    path: part,
                    handle: Some(handle),
                },
            ));
        }
    }
    Err(Error::Encode(format!(
        "Could not find a free output name for {out}"
    )))
}

/// Creates `part` exclusively. `Ok(None)` means another encode holds it.
fn try_create(part: &Path) -> io::Result<Option<File>> {
    // A few rounds: a leftover can be removed and then lost to a racing process.
    for _ in 0..3 {
        match open_new(part) {
            Ok(f) => return Ok(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            // Windows also reports a name that is busy (e.g. pending deletion) this way.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && part.exists() => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
        // A live `.part` is held open without delete sharing, so only a leftover of a
        // crashed or killed run can be removed. (Elsewhere than Windows an open file can
        // always be deleted, so there this only guards against leftovers, as Python did.)
        match std::fs::remove_file(part) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn open_new(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // ffmpeg opens its output with read+write sharing (_wsopen with _SH_DENYNO), so it can
    // still write into this file; leaving out FILE_SHARE_DELETE is what blocks deletion
    // and renames by anyone else.
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
}

#[cfg(not(windows))]
fn open_new(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn claims_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let out = s(&dir.path().join("a.mp4"));
        let (path, part) = claim(&out, false).unwrap();
        assert_eq!(path, out);
        assert!(part.path().ends_with("a.part.mp4"));
        assert!(part.path().exists());
        drop(part);
        assert!(!dir.path().join("a.part.mp4").exists());
    }

    #[test]
    fn finish_renames_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let out = s(&dir.path().join("a.mp4"));
        let (path, part) = claim(&out, false).unwrap();
        part.finish(Path::new(&path)).unwrap();
        assert!(Path::new(&out).exists());
        assert!(!dir.path().join("a.part.mp4").exists());
    }

    #[test]
    fn existing_file_is_skipped_unless_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let out = s(&dir.path().join("a.mp4"));
        std::fs::write(&out, b"precious").unwrap();
        let (path, _part) = claim(&out, false).unwrap();
        assert!(path.ends_with("a (2).mp4"), "{path}");
        let (path, _part2) = claim(&out, true).unwrap();
        assert_eq!(path, out);
        assert_eq!(std::fs::read(&out).unwrap(), b"precious");
    }

    #[test]
    fn leftover_part_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let out = s(&dir.path().join("a.mp4"));
        std::fs::write(dir.path().join("a.part.mp4"), b"stale").unwrap();
        let (path, part) = claim(&out, false).unwrap();
        assert_eq!(path, out);
        assert_eq!(std::fs::metadata(part.path()).unwrap().len(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn live_part_moves_to_the_next_name_even_when_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let out = s(&dir.path().join("Clip.mp4"));
        let (first, part) = claim(&out, true).unwrap();
        assert_eq!(first, out);
        // Same file on Windows, different spelling.
        let other = s(&dir.path().join("clip.mp4"));
        let (second, part2) = claim(&other, true).unwrap();
        assert!(second.ends_with("clip (2).mp4"), "{second}");
        assert!(part.path().exists() && part2.path().exists());
    }
}
