//! Window activation, Explorer, default apps, URLs, the "done" sound, taskbar identity and the
//! system theme.

use std::path::Path;

use crate::{Error, Result};

/// The AppUserModelID the app has always used, so taskbar pins and grouping carry over from
/// the 1.x (Python) builds.
pub const APP_USER_MODEL_ID: &str = "kanibals.videocompressor";

/// Restores `hwnd` if it is minimised (or shows it if hidden) and asks Windows to make it the
/// foreground window. No synthetic input is used, so Windows may refuse, in which case it
/// flashes the taskbar button instead; the return value says whether the window ended up in
/// the foreground. A forwarded launch calls `AllowSetForegroundWindow` for us first, which is
/// what normally makes this succeed.
///
/// `hwnd` is the raw Win32 handle value, e.g. `Win32WindowHandle::hwnd.get()` from
/// `raw-window-handle`.
pub fn bring_to_front(hwnd: isize) -> bool {
    imp::bring_to_front(hwnd)
}

/// Opens an Explorer window on the file's folder with the file selected. `path` must be
/// absolute and exist. May block briefly while Explorer starts; fine on the UI thread for a
/// click handler, but not in a loop.
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    require_absolute(path)?;
    imp::reveal_in_explorer(path)
}

/// Opens `path` with its default application (the "open" verb). `path` must be absolute.
pub fn open_with_default_app(path: &Path) -> Result<()> {
    require_absolute(path)?;
    imp::shell_open(path.as_os_str())
}

/// Opens an `http://` or `https://` URL in the default browser. Any other scheme (`file:`,
/// `javascript:`, a bare path, a custom protocol handler) is refused, so a URL that came from
/// a release note or a config file can never launch a program.
pub fn open_url(url: &str) -> Result<()> {
    validate_web_url(url)?;
    imp::shell_open(std::ffi::OsStr::new(url))
}

/// Plays the system's default "OK" sound (`MessageBeep(MB_OK)`), as the 1.x app did when a
/// queue finished. Silent if sounds are off.
pub fn beep() {
    imp::beep();
}

/// Sets the process's explicit AppUserModelID; call before creating any window. Use
/// [`APP_USER_MODEL_ID`].
pub fn set_app_user_model_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 128 || id.contains(char::is_whitespace) {
        return Err(Error::invalid(format!("invalid AppUserModelID {id:?}")));
    }
    imp::set_app_user_model_id(id)
}

/// Whether the user picked the dark theme for apps (Settings > Personalisation > Colours).
/// `None` when the setting is absent (Windows before 1809) or not on Windows.
pub fn is_dark_mode() -> Option<bool> {
    imp::is_dark_mode()
}

fn require_absolute(path: &Path) -> Result<()> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "path is not absolute: {}",
            path.display()
        )))
    }
}

/// Accepts only `http://host...` and `https://host...` without whitespace, control characters
/// or quotes, at most 2048 bytes.
pub(crate) fn validate_web_url(url: &str) -> Result<()> {
    let bad = || Error::invalid(format!("not an http(s) URL: {url:?}"));
    let rest = strip_prefix_ignore_case(url, "https://")
        .or_else(|| strip_prefix_ignore_case(url, "http://"))
        .ok_or_else(bad)?;
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    let valid = url.len() <= 2048
        && !authority.is_empty()
        && !authority.contains('@')
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>' | '\\'));
    if valid { Ok(()) } else { Err(bad()) }
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::path::Path;

    use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::Win32::UI::Shell::{
        ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
        SetCurrentProcessExplicitAppUserModelID, ShellExecuteW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        IsIconic, IsWindow, IsWindowVisible, MB_OK, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
        SetForegroundWindow, ShowWindow,
    };
    use windows::core::{HSTRING, w};

    use crate::win::{ComGuard, hstring_path, hstring_str};
    use crate::{Error, Result};

    pub(super) fn bring_to_front(hwnd: isize) -> bool {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        // SAFETY: IsWindow accepts any value and tells us whether it names a live window; the
        // other calls only run on a live window and take no pointers.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return false;
            }
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd).as_bool()
        }
    }

    pub(super) fn reveal_in_explorer(path: &Path) -> Result<()> {
        let wide = hstring_path(path)?;
        let _com = ComGuard::init()?;
        // SAFETY: valid NUL-terminated path; the returned ID list is freed below.
        let pidl = unsafe { ILCreateFromPathW(&wide) };
        if pidl.is_null() {
            return Err(Error::invalid(format!(
                "cannot reveal {}: not found",
                path.display()
            )));
        }
        // With no child items, a full ID list of a file opens its parent folder and selects it.
        // SAFETY: `pidl` is a valid absolute ID list.
        let result = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        // SAFETY: allocated by ILCreateFromPathW, freed once.
        unsafe { ILFree(Some(pidl)) };
        result.map_err(|e| Error::os("SHOpenFolderAndSelectItems", e))
    }

    pub(super) fn shell_open(target: &OsStr) -> Result<()> {
        let wide = hstring_path(Path::new(target))?;
        let _com = ComGuard::init()?;
        // SAFETY: valid strings; no owner window.
        let result = unsafe { ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOWNORMAL) };
        // ShellExecute reports success as a fake HINSTANCE greater than 32.
        if result.0 as usize > 32 {
            Ok(())
        } else {
            Err(Error::Os {
                call: "ShellExecuteW",
                code: result.0 as i32,
                message: String::from("the shell could not open the item"),
            })
        }
    }

    pub(super) fn beep() {
        // Test runs are silent (the preview player checks the same two).
        let test_run = ["VIDCOMP_NO_SOUND", "VIDCOMP_GUI_POS"];
        if test_run.iter().any(|v| std::env::var_os(v).is_some()) {
            return;
        }
        // SAFETY: plain call.
        let _ = unsafe { MessageBeep(MB_OK) };
    }

    pub(super) fn set_app_user_model_id(id: &str) -> Result<()> {
        let id: HSTRING = hstring_str(id)?;
        // SAFETY: valid NUL-terminated string.
        unsafe { SetCurrentProcessExplicitAppUserModelID(&id) }
            .map_err(|e| Error::os("SetCurrentProcessExplicitAppUserModelID", e))
    }

    pub(super) fn is_dark_mode() -> Option<bool> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: the out buffer is a u32 and `size` says so.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("AppsUseLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        (status == ERROR_SUCCESS).then_some(value == 0)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::ffi::OsStr;
    use std::path::Path;

    use crate::{Error, Result};

    pub(super) fn bring_to_front(_hwnd: isize) -> bool {
        false
    }
    pub(super) fn reveal_in_explorer(_path: &Path) -> Result<()> {
        Err(Error::Unsupported)
    }
    pub(super) fn shell_open(_target: &OsStr) -> Result<()> {
        Err(Error::Unsupported)
    }
    pub(super) fn beep() {}
    pub(super) fn set_app_user_model_id(_id: &str) -> Result<()> {
        Err(Error::Unsupported)
    }
    pub(super) fn is_dark_mode() -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_urls_only() {
        for ok in [
            "https://github.com/Kanibal02/video-compressor/releases/latest",
            "HTTPS://example.com",
            "http://example.com:8080/a?b=c#d",
            "https://example.com?x=1",
        ] {
            assert!(validate_web_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "https://",
            "https:///path",
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\calc.exe",
            "javascript:alert(1)",
            "ms-settings:display",
            "ftp://example.com",
            "https://exa mple.com",
            "https://example.com/\"onload",
            "https://example.com/\n",
            "https://user@evil.example",
            "httpsx://example.com",
            "https://example.com\\..\\x",
        ] {
            assert!(validate_web_url(bad).is_err(), "{bad:?}");
        }
        assert!(validate_web_url(&format!("https://e.com/{}", "a".repeat(3000))).is_err());
    }

    #[test]
    fn relative_paths_are_refused_before_any_call() {
        assert!(matches!(
            reveal_in_explorer(Path::new("out.mp4")),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            open_with_default_app(Path::new(r"videos\out.mp4")),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            open_url("file:///C:/x.mp4"),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn app_user_model_id_validation() {
        assert!(set_app_user_model_id("").is_err());
        assert!(set_app_user_model_id("has space").is_err());
    }

    #[test]
    fn bring_to_front_ignores_dead_handles() {
        // A null handle never names a window, so nothing is touched. (No other value is
        // tried: a guessed handle could belong to a real window and raise it.)
        assert!(!bring_to_front(0));
    }

    #[test]
    #[cfg(windows)]
    fn dark_mode_reads_without_error() {
        // Value depends on the machine; just make sure the call works.
        let _ = is_dark_mode();
    }

    #[test]
    #[cfg(windows)]
    fn set_app_user_model_id_on_test_process() {
        // Only affects this test process's taskbar identity.
        set_app_user_model_id(APP_USER_MODEL_ID).unwrap();
    }

    #[test]
    #[ignore = "opens an Explorer window; run by hand"]
    fn reveal_real_file() {
        reveal_in_explorer(&std::env::current_exe().unwrap()).unwrap();
    }

    #[test]
    #[ignore = "opens the default browser; run by hand"]
    fn open_real_url() {
        open_url("https://github.com/Kanibal02/video-compressor").unwrap();
    }

    #[test]
    #[ignore = "opens a file in its default app; run by hand"]
    fn open_real_file() {
        let readme = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        open_with_default_app(&readme).unwrap();
    }

    #[test]
    #[ignore = "plays a sound; run by hand"]
    fn real_beep() {
        beep();
    }
}
