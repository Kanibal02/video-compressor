//! Update checker: asks GitHub for the latest release of Video Compressor, and can
//! download and start its installer.
//!
//! Everything here blocks; run it on a worker thread. No async runtime is involved.
//!
//! Typical GUI flow:
//!
//! 1. On startup, if [`should_check`] says an hour has passed since the last check, call
//!    [`check`] on a worker thread with `env!("CARGO_PKG_VERSION")`. Store the check
//!    time even when it fails, so a rate limit or an offline machine is not hammered.
//! 2. On [`UpdateStatus::Available`], skip it silently if the user chose "skip this
//!    version" for that `tag`; otherwise show `name`, `notes` and the buttons.
//! 3. If [`is_installed_build`] and the release has an `installer`, offer
//!    "Update now": [`download_installer`] into [`default_download_dir`], then
//!    [`launch_installer`] with `silent = true` and quit. Otherwise open `html_url`.
//!
//! The silent update relaunches the app only if installer.iss has a `[Run]` entry that
//! runs in silent mode (the 1.0.0 script's entry has `skipifsilent`).

mod client;
mod error;
mod install;
mod release;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub use client::Updater;
pub use error::UpdateError;
pub use install::{
    SETUP_LOG_NAME, SILENT_UPDATE_ARGS, is_installed_build, is_installed_dir, launch_installer,
    setup_log_path, silent_update_args,
};
pub use release::{
    InstallerAsset, RELEASES_PAGE, ReleaseInfo, UpdateStatus, is_newer, parse_release,
    parse_version,
};
pub use semver::Version;

/// Suggested `min_interval_secs` for [`should_check`]: at most one automatic check an hour.
/// GitHub allows 60 unauthenticated API requests an hour per IP address.
pub const CHECK_INTERVAL_SECS: u64 = 60 * 60;

/// Checks GitHub for a release newer than `current_version` (see [`Updater::check`]).
pub fn check(current_version: &str) -> Result<UpdateStatus, UpdateError> {
    Updater::github().check(current_version)
}

/// Downloads and verifies the installer (see [`Updater::download_installer`]).
pub fn download_installer(
    asset: &InstallerAsset,
    dest_dir: &Path,
    progress: impl FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<PathBuf, UpdateError> {
    Updater::github().download_installer(asset, dest_dir, progress, cancel)
}

/// A per-user scratch folder for the downloaded installer (`%TEMP%\VideoCompressor-update`).
pub fn default_download_dir() -> PathBuf {
    std::env::temp_dir().join("VideoCompressor-update")
}

/// Whether an automatic check is due. A `last_check` in the future (the clock was set
/// back, or the settings file came from another machine) counts as stale, so a bad
/// timestamp can never block checks for good. Pass 0 for "never checked".
pub fn should_check(last_check_unix_secs: u64, now_unix_secs: u64, min_interval_secs: u64) -> bool {
    match now_unix_secs.checked_sub(last_check_unix_secs) {
        Some(elapsed) => elapsed >= min_interval_secs,
        None => true,
    }
}

/// Current time as Unix seconds (0 if the clock is before 1970), for [`should_check`].
pub fn unix_now() -> u64 {
    client::unix_now()
}

/// Turns a release asset name into a file name that stays inside the download folder:
/// only the last path component is kept, characters Windows forbids become `_`, leading
/// and trailing dots/spaces are dropped and DOS device names (`CON`, `NUL`, ...) get a
/// `_` prefix. Returns `None` when nothing usable is left or the name is over 200 chars.
pub(crate) fn sanitize_file_name(name: &str) -> Option<String> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed.chars().count() > 200 {
        return None;
    }
    let stem = trimmed.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.len() == 4
        && upper.as_bytes()[3].is_ascii_digit());
    Some(if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_check_table() {
        let hour = CHECK_INTERVAL_SECS;
        let now = 1_796_934_840;
        assert!(should_check(0, now, hour), "never checked");
        assert!(!should_check(now, now, hour), "just checked");
        assert!(!should_check(now - hour + 1, now, hour));
        assert!(should_check(now - hour, now, hour), "exactly one interval");
        assert!(should_check(now - 10 * hour, now, hour));
        assert!(
            should_check(now + 60, now, hour),
            "last check in the future"
        );
        assert!(should_check(u64::MAX, now, hour));
        assert!(should_check(now, now, 0), "zero interval always checks");
        assert!(!should_check(0, 0, hour), "clock at epoch, never checked");
    }

    #[test]
    fn sanitizing() {
        let ok = |input: &str, want: &str| {
            assert_eq!(
                sanitize_file_name(input).as_deref(),
                Some(want),
                "{input:?}"
            );
        };
        ok(
            "VideoCompressor-Setup-1.0.0.exe",
            "VideoCompressor-Setup-1.0.0.exe",
        );
        ok("../../Windows/evil.exe", "evil.exe");
        ok("..\\..\\evil.exe", "evil.exe");
        ok("C:\\Windows\\System32\\x.exe", "x.exe");
        ok("C:evil.exe", "C_evil.exe");
        ok("setup.exe:stream", "setup.exe_stream");
        ok("a<b>c|d?e*f\"g.exe", "a_b_c_d_e_f_g.exe");
        ok("tab\there.exe", "tab_here.exe");
        ok(" .hidden.exe. ", "hidden.exe");
        ok("NUL.exe", "_NUL.exe");
        ok("com1.exe", "_com1.exe");
        ok("lpt9", "_lpt9");
        ok("COM10.exe", "COM10.exe");
        ok("CONSOLE.exe", "CONSOLE.exe");
        ok("Setup-ü.exe", "Setup-ü.exe");
        for bad in ["", ".", "..", "../", "dir/", "...", "  ", "a\\..", "/"] {
            assert_eq!(sanitize_file_name(bad), None, "{bad:?}");
        }
        assert_eq!(sanitize_file_name(&"a".repeat(201)), None);
        assert!(sanitize_file_name(&"a".repeat(200)).is_some());
    }
}
