//! Putting files on the clipboard the way Explorer does, so Ctrl+V pastes the files themselves
//! (into Discord, Explorer, mail clients) rather than their names.

use std::path::PathBuf;

use crate::Result;

/// Replaces the clipboard contents with `paths` as a file list (`CF_HDROP`) plus
/// `Preferred DropEffect = DROPEFFECT_COPY`, which tells Explorer the paste is a copy, not a
/// move. Every path must be absolute; the files are not checked for existence.
///
/// Retries for a short while if another program holds the clipboard open.
pub fn copy_files(paths: &[PathBuf]) -> Result<()> {
    imp::copy_files(paths)
}

/// Builds the `CF_HDROP` payload: a `DROPFILES` header followed by NUL-terminated UTF-16 paths
/// and a final extra NUL.
#[cfg(windows)]
pub(crate) fn dropfiles(paths: &[PathBuf]) -> Result<Vec<u8>> {
    use std::os::windows::ffi::OsStrExt;

    use crate::Error;

    /// sizeof(DROPFILES): pFiles u32, pt POINT (2 x i32), fNC BOOL, fWide BOOL.
    const HEADER: u32 = 20;

    if paths.is_empty() {
        return Err(Error::invalid("no files to copy"));
    }
    let mut out = Vec::with_capacity(HEADER as usize + paths.len() * 128);
    out.extend_from_slice(&HEADER.to_le_bytes()); // pFiles: offset of the file list
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0i32.to_le_bytes()); // fNC
    out.extend_from_slice(&1i32.to_le_bytes()); // fWide: UTF-16 names
    for path in paths {
        if !path.is_absolute() {
            return Err(Error::invalid(format!(
                "path is not absolute: {}",
                path.display()
            )));
        }
        let start = out.len();
        for unit in path.as_os_str().encode_wide() {
            if unit == 0 {
                return Err(Error::invalid(format!(
                    "path contains a NUL character: {}",
                    path.display()
                )));
            }
            out.extend_from_slice(&unit.to_le_bytes());
        }
        if out.len() == start {
            return Err(Error::invalid("empty path"));
        }
        out.extend_from_slice(&[0, 0]);
    }
    out.extend_from_slice(&[0, 0]);
    Ok(out)
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_COPY};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    use windows::core::w;

    use crate::{Error, Result};

    pub(super) fn copy_files(paths: &[PathBuf]) -> Result<()> {
        let data = super::dropfiles(paths)?;
        // EmptyClipboard makes the window passed to OpenClipboard the owner, and
        // SetClipboardData is documented to fail when that owner is NULL, so borrow a hidden
        // message-only window for the duration. The data stays after it is destroyed.
        let window = MessageWindow::new()?;
        let _open = OpenClipboardGuard::open(window.0)?;
        // SAFETY: the clipboard is open on this thread.
        unsafe { EmptyClipboard() }.map_err(|e| Error::os("EmptyClipboard", e))?;
        set_data(u32::from(CF_HDROP.0), &data)?;
        // SAFETY: constant, NUL-terminated name.
        let effect = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
        if effect == 0 {
            return Err(Error::last_os("RegisterClipboardFormatW"));
        }
        set_data(effect, &DROPEFFECT_COPY.0.to_le_bytes())
    }

    /// Copies `bytes` into movable global memory and hands it to the clipboard, which then
    /// owns it.
    fn set_data(format: u32, bytes: &[u8]) -> Result<()> {
        // SAFETY: plain allocation; freed below unless the clipboard takes ownership.
        let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
            .map_err(|e| Error::os("GlobalAlloc", e))?;
        // SAFETY: `memory` is a live movable block of `bytes.len()` bytes.
        let target = unsafe { GlobalLock(memory) };
        if target.is_null() {
            let err = Error::last_os("GlobalLock");
            // SAFETY: we still own the block.
            let _ = unsafe { GlobalFree(Some(memory)) };
            return Err(err);
        }
        // SAFETY: `target` is writable for `bytes.len()` bytes and does not overlap `bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast::<u8>(), bytes.len());
            // Reports an "error" with code 0 once the lock count reaches zero; nothing to do.
            let _ = GlobalUnlock(memory);
        }
        // SAFETY: the clipboard is open and emptied by us; on success the system owns `memory`.
        match unsafe { SetClipboardData(format, Some(HANDLE(memory.0))) } {
            Ok(_) => Ok(()),
            Err(err) => {
                // SAFETY: ownership did not transfer, so we free the block.
                let _ = unsafe { GlobalFree(Some(memory)) };
                Err(Error::os("SetClipboardData", err))
            }
        }
    }

    /// A hidden message-only window (never shown, never activated) used as clipboard owner.
    struct MessageWindow(HWND);

    impl MessageWindow {
        fn new() -> Result<Self> {
            // SAFETY: the predefined STATIC class needs no registration; HWND_MESSAGE makes the
            // window message-only, so it is invisible and cannot take focus.
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    w!("STATIC"),
                    None,
                    WINDOW_STYLE::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .map(Self)
            .map_err(|e| Error::os("CreateWindowExW", e))
        }
    }

    impl Drop for MessageWindow {
        fn drop(&mut self) {
            // SAFETY: we created the window on this thread and destroy it once.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    struct OpenClipboardGuard;

    impl OpenClipboardGuard {
        /// Another app (a clipboard manager, a remote-desktop client) may hold the clipboard for
        /// a moment, so retry for up to about half a second.
        fn open(owner: HWND) -> Result<Self> {
            let mut last = None;
            for _ in 0..25 {
                // SAFETY: `owner` is a live window created on this thread.
                match unsafe { OpenClipboard(Some(owner)) } {
                    Ok(()) => return Ok(Self),
                    Err(err) => last = Some(err),
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(last.map_or_else(
                || Error::invalid("clipboard unavailable"),
                |e| Error::os("OpenClipboard", e),
            ))
        }
    }

    impl Drop for OpenClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: we opened the clipboard on this thread.
            let _ = unsafe { CloseClipboard() };
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    use crate::{Error, Result};

    pub(super) fn copy_files(_paths: &[PathBuf]) -> Result<()> {
        Err(Error::Unsupported)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    /// Parses a DROPFILES buffer back into paths, the way a paste target would.
    fn parse(buf: &[u8]) -> Vec<PathBuf> {
        let offset = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(
            i32::from_le_bytes(buf[16..20].try_into().unwrap()),
            1,
            "fWide"
        );
        let units: Vec<u16> = buf[offset..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        assert_eq!(&units[units.len() - 2..], &[0, 0], "double NUL terminator");
        units[..units.len() - 2]
            .split(|&u| u == 0)
            .map(|name| PathBuf::from(OsString::from_wide(name)))
            .collect()
    }

    #[test]
    fn header_matches_the_windows_struct() {
        use windows::Win32::UI::Shell::DROPFILES;
        assert_eq!(size_of::<DROPFILES>(), 20);
        let buf = dropfiles(&[PathBuf::from(r"C:\a.mp4")]).unwrap();
        // SAFETY: test-only read of a POD struct from a buffer at least that large.
        let header: DROPFILES = unsafe { std::ptr::read_unaligned(buf.as_ptr().cast()) };
        // The bindings declare DROPFILES packed, so copy fields out instead of borrowing them.
        let (files, wide, nc) = (header.pFiles, header.fWide, header.fNC);
        assert_eq!(files, 20);
        assert!(wide.as_bool());
        assert!(!nc.as_bool());
    }

    #[test]
    fn non_ascii_and_long_paths_round_trip() {
        let long = PathBuf::from(format!(r"C:\{}\out.mp4", "deep folder ".repeat(40)));
        assert!(long.as_os_str().len() > 260);
        let paths = vec![
            PathBuf::from(r"C:\Users\Someone\Videos\a clip (compressed).mp4"),
            PathBuf::from(r"D:\Видео\日本語 クリップ 🎬.mp4"),
            PathBuf::from(r"\\nas\share\clip.mp4"),
            long,
        ];
        let buf = dropfiles(&paths).unwrap();
        assert_eq!(buf.len() % 2, 0);
        assert_eq!(parse(&buf), paths);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(dropfiles(&[]).is_err());
        assert!(dropfiles(&[PathBuf::from("relative.mp4")]).is_err());
        assert!(dropfiles(&[PathBuf::from("C:\\a\0b.mp4")]).is_err());
    }

    #[test]
    #[ignore = "replaces the real clipboard contents; run by hand, then paste into Explorer"]
    fn copy_to_real_clipboard() {
        let exe = std::env::current_exe().unwrap();
        copy_files(&[exe]).unwrap();
    }
}
