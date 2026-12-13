//! Starting the downloaded Inno Setup installer and detecting an installed copy.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use crate::UpdateError;

/// Inno Setup command line for an unattended in-place update (documented flags, see
/// <https://jrsoftware.org/ishelp/topic_setupcmdline.htm>):
///
/// - `/SILENT`: no wizard pages, only the progress window, so the user sees something
///   happening after the app closed. (`/VERYSILENT` would look like the app just died.)
/// - `/SUPPRESSMSGBOXES`: answer message boxes with their default instead of blocking.
/// - `/NOCANCEL`: a half-replaced install is worse than waiting a few seconds.
/// - `/NORESTART`: never reboot Windows, even if a file was locked and setup asks to.
/// - `/CLOSEAPPLICATIONS`: if the app (or a forwarded second instance) still holds its
///   files when setup gets there, close it via Restart Manager instead of failing.
///
/// `/RESTARTAPPLICATIONS` is deliberately not passed: it only restarts programs that
/// setup itself closed *and* that registered with Restart Manager, and the app quits on
/// its own before that point. Relaunching after the update is the job of a `[Run]` entry
/// in installer.iss that runs in silent mode (see the crate docs).
pub const SILENT_UPDATE_ARGS: &[&str] = &[
    "/SILENT",
    "/SUPPRESSMSGBOXES",
    "/NOCANCEL",
    "/NORESTART",
    "/CLOSEAPPLICATIONS",
];

/// File name of the log a silent update writes, next to the downloaded installer.
pub const SETUP_LOG_NAME: &str = "setup.log";

/// Where a silent update started from the installer at `installer` writes its log. With
/// `/SUPPRESSMSGBOXES` a failing setup shows nothing, so this file is the only record of
/// what went wrong.
pub fn setup_log_path(installer: &Path) -> PathBuf {
    installer.with_file_name(SETUP_LOG_NAME)
}

/// The full command line of a silent update: [`SILENT_UPDATE_ARGS`] plus `/LOG=<file>`
/// ([`setup_log_path`]).
pub fn silent_update_args(installer: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = SILENT_UPDATE_ARGS.iter().map(OsString::from).collect();
    let mut log = OsString::from("/LOG=");
    log.push(setup_log_path(installer));
    args.push(log);
    args
}

/// Starts the installer at `path` as an independent process and returns immediately.
/// With `silent`, it runs as an unattended in-place update ([`silent_update_args`]);
/// otherwise the normal setup wizard opens. The caller should quit right afterwards so
/// setup can replace the app's files.
pub fn launch_installer(path: &Path, silent: bool) -> Result<(), UpdateError> {
    if !path.is_file() {
        return Err(UpdateError::Launch(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} does not exist", path.display()),
        )));
    }
    let args = if silent {
        silent_update_args(path)
    } else {
        Vec::new()
    };
    spawn_detached(path, &args).map_err(UpdateError::Launch)
}

#[cfg(windows)]
fn spawn_detached(path: &Path, args: &[OsString]) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_ELEVATION_REQUIRED: i32 = 740;

    let spawn = |flags: u32| {
        let mut cmd = Command::new(path);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        // Run from the installer's own folder so setup does not hold a handle on the
        // app's install directory through an inherited working directory.
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            cmd.current_dir(dir);
        }
        // The Child handle is dropped without waiting; that does not stop the process.
        cmd.spawn().map(drop)
    };

    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    // If the app runs inside a job object that kills its children when the app exits
    // (some launchers and terminals do this), the installer must break away from it or
    // it dies the moment the app quits. Jobs that forbid breakaway reject the flag with
    // ACCESS_DENIED, so retry without it.
    match spawn(base | CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => spawn(base),
        other => other,
    }
    .map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED) {
            // installer.iss uses PrivilegesRequired=lowest, so this means the setup
            // script changed; CreateProcess cannot show a UAC prompt.
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the installer needs administrator rights; run it from the release page",
            )
        } else {
            e
        }
    })
}

#[cfg(not(windows))]
fn spawn_detached(_path: &Path, _args: &[OsString]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the installer only runs on Windows",
    ))
}

/// True when the running executable is an Inno Setup installed copy (its folder holds
/// `unins000.exe`). Only then can an in-app update replace it; portable or dev builds
/// should just open the release page.
pub fn is_installed_build() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(is_installed_dir))
        .unwrap_or(false)
}

/// [`is_installed_build`] for an explicit directory.
pub fn is_installed_dir(dir: &Path) -> bool {
    dir.join("unins000.exe").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_installer_is_an_error() {
        let err = launch_installer(Path::new("Z:/definitely/not/here/setup.exe"), true);
        assert!(matches!(err, Err(UpdateError::Launch(e)) if e.kind() == io::ErrorKind::NotFound));
    }

    /// Exercises the real CreateProcess path (detached, job breakaway or its fallback)
    /// with a harmless console tool that rejects the Inno flags and exits at once.
    #[cfg(windows)]
    #[test]
    fn spawns_a_detached_process() {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let tool = Path::new(&root).join("System32").join("where.exe");
        launch_installer(&tool, true).unwrap();
        launch_installer(&tool, false).unwrap();
    }

    #[test]
    fn silent_update_writes_a_log_next_to_the_installer() {
        let installer =
            Path::new("C:/Temp/Video Compressor update/VideoCompressor-Setup-2.0.1.exe");
        let args = silent_update_args(installer);
        assert_eq!(args.len(), SILENT_UPDATE_ARGS.len() + 1);
        for (got, want) in args.iter().zip(SILENT_UPDATE_ARGS) {
            assert_eq!(got, want);
        }
        let log = args.last().unwrap().to_string_lossy().replace('\\', "/");
        assert_eq!(log, "/LOG=C:/Temp/Video Compressor update/setup.log");
        assert_eq!(
            setup_log_path(installer),
            installer.with_file_name("setup.log")
        );
    }

    #[test]
    fn test_binary_is_not_an_installed_build() {
        assert!(!is_installed_build());
    }

    #[test]
    fn installed_dir_detection() {
        let dir =
            std::env::temp_dir().join(format!("vidcomp-update-installed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_installed_dir(&dir));
        std::fs::write(dir.join("unins000.exe"), b"").unwrap();
        assert!(is_installed_dir(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
