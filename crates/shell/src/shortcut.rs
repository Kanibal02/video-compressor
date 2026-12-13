//! `.lnk` shortcuts through `IShellLinkW`/`IPersistFile`, and the per-user "Send to" entry.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// File name of the app's shortcuts. The 1.x installer used the same name in the "Send to"
/// and Start Menu folders, so installing from either side replaces the other's entry.
pub const SHORTCUT_NAME: &str = "Video Compressor.lnk";

/// Description written into shortcuts the app creates (shown as the tooltip).
pub const SHORTCUT_DESCRIPTION: &str = "Compress videos to a target size";

/// The fields of a shell shortcut this app cares about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shortcut {
    /// Program or file the shortcut points at (absolute).
    pub target: PathBuf,
    /// Command-line arguments, already quoted as the target expects. Explorer's "Send to"
    /// appends the selected files after these.
    pub arguments: String,
    /// Start-in folder; `None` leaves it empty.
    pub working_dir: Option<PathBuf>,
    /// Icon file and index within it; `None` uses the target's default icon.
    pub icon: Option<(PathBuf, i32)>,
    /// Tooltip text.
    pub description: String,
}

impl Shortcut {
    /// The shortcut the app installs for itself: `exe` with no arguments, started in its own
    /// folder, using its own first icon.
    pub fn for_app(exe: &Path) -> Self {
        Self {
            target: exe.to_path_buf(),
            arguments: String::new(),
            working_dir: exe.parent().map(Path::to_path_buf),
            icon: Some((exe.to_path_buf(), 0)),
            description: SHORTCUT_DESCRIPTION.to_owned(),
        }
    }
}

/// Writes `shortcut` to `lnk_path`, replacing any existing file. The folder must exist.
pub fn create_shortcut(lnk_path: &Path, shortcut: &Shortcut) -> Result<()> {
    for (what, path) in [("shortcut path", lnk_path), ("target", &shortcut.target)] {
        if !path.is_absolute() {
            return Err(Error::invalid(format!(
                "{what} is not absolute: {}",
                path.display()
            )));
        }
    }
    imp::create(lnk_path, shortcut)
}

/// Reads the fields of the shortcut at `lnk_path` without resolving it (no disk search, no
/// UI even when the target is gone).
pub fn read_shortcut(lnk_path: &Path) -> Result<Shortcut> {
    imp::read(lnk_path)
}

/// The current user's "Send to" folder (`FOLDERID_SendTo`).
pub fn sendto_dir() -> Result<PathBuf> {
    imp::known_folder(imp::Folder::SendTo)
}

/// The current user's Start Menu "Programs" folder (`FOLDERID_Programs`).
pub fn start_menu_programs_dir() -> Result<PathBuf> {
    imp::known_folder(imp::Folder::Programs)
}

/// Adds (or refreshes) "Video Compressor" in the right-click "Send to" menu, pointing at
/// `exe`. Returns the shortcut's path.
pub fn sendto_install(exe: &Path) -> Result<PathBuf> {
    install_in(&sendto_dir()?, exe)
}

/// Removes the "Send to" entry. Returns whether there was one to remove.
pub fn sendto_remove() -> Result<bool> {
    remove_in(&sendto_dir()?)
}

/// Whether the "Send to" entry exists and points at `exe` (a shortcut left by an older install
/// elsewhere counts as not installed, so the app can offer to fix it).
pub fn sendto_installed(exe: &Path) -> bool {
    sendto_dir().is_ok_and(|dir| installed_in(&dir, exe))
}

pub(crate) fn install_in(dir: &Path, exe: &Path) -> Result<PathBuf> {
    let lnk = dir.join(SHORTCUT_NAME);
    create_shortcut(&lnk, &Shortcut::for_app(exe))?;
    Ok(lnk)
}

pub(crate) fn remove_in(dir: &Path) -> Result<bool> {
    match std::fs::remove_file(dir.join(SHORTCUT_NAME)) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn installed_in(dir: &Path, exe: &Path) -> bool {
    read_shortcut(&dir.join(SHORTCUT_NAME)).is_ok_and(|link| same_file(&link.target, exe))
}

/// Path equality the way Windows sees it: through canonicalisation when both exist (which
/// irons out 8.3 names, `..` and case), otherwise a case-insensitive comparison.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()),
    }
}

#[cfg(windows)]
mod imp {
    use std::path::{Path, PathBuf};

    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_Programs, FOLDERID_SendTo, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
        SLGP_RAWPATH, ShellLink,
    };
    use windows::core::Interface;

    use super::Shortcut;
    use crate::win::{ComGuard, from_wide_buf, hstring_path, hstring_str, pwstr_to_path};
    use crate::{Error, Result};

    /// Big enough for any path or argument string a shortcut can hold.
    const BUF_UNITS: usize = 32_768;

    pub(super) enum Folder {
        SendTo,
        Programs,
    }

    pub(super) fn known_folder(folder: Folder) -> Result<PathBuf> {
        let id = match folder {
            Folder::SendTo => FOLDERID_SendTo,
            Folder::Programs => FOLDERID_Programs,
        };
        // SAFETY: valid GUID pointer; the returned string is freed with CoTaskMemFree.
        let text = unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DEFAULT, None) }
            .map_err(|e| Error::os("SHGetKnownFolderPath", e))?;
        // SAFETY: on success `text` is a valid NUL-terminated string we now own.
        let path = unsafe { pwstr_to_path(text) };
        // SAFETY: allocated by the shell with CoTaskMemAlloc, freed once.
        unsafe { CoTaskMemFree(Some(text.0.cast_const().cast())) };
        Ok(path)
    }

    fn new_link() -> Result<IShellLinkW> {
        // SAFETY: COM is initialised by the caller's ComGuard.
        unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| Error::os("CoCreateInstance(ShellLink)", e))
    }

    pub(super) fn create(lnk_path: &Path, shortcut: &Shortcut) -> Result<()> {
        let lnk = hstring_path(lnk_path)?;
        let target = hstring_path(&shortcut.target)?;
        let arguments = hstring_str(&shortcut.arguments)?;
        let description = hstring_str(&shortcut.description)?;
        let working_dir = shortcut
            .working_dir
            .as_deref()
            .map(hstring_path)
            .transpose()?;
        let icon = shortcut
            .icon
            .as_ref()
            .map(|(file, index)| hstring_path(file).map(|file| (file, *index)))
            .transpose()?;

        let _com = ComGuard::init()?;
        let link = new_link()?;
        let set = |call, result: windows::core::Result<()>| result.map_err(|e| Error::os(call, e));
        // SAFETY: COM object created above; every string is NUL-terminated and outlives the
        // call that receives it.
        unsafe {
            set("IShellLinkW::SetPath", link.SetPath(&target))?;
            set("IShellLinkW::SetArguments", link.SetArguments(&arguments))?;
            set(
                "IShellLinkW::SetDescription",
                link.SetDescription(&description),
            )?;
            if let Some(dir) = &working_dir {
                set(
                    "IShellLinkW::SetWorkingDirectory",
                    link.SetWorkingDirectory(dir),
                )?;
            }
            if let Some((file, index)) = &icon {
                set(
                    "IShellLinkW::SetIconLocation",
                    link.SetIconLocation(file, *index),
                )?;
            }
            let file: IPersistFile = link
                .cast()
                .map_err(|e| Error::os("QueryInterface(IPersistFile)", e))?;
            set("IPersistFile::Save", file.Save(&lnk, true))
        }
    }

    pub(super) fn read(lnk_path: &Path) -> Result<Shortcut> {
        let lnk = hstring_path(lnk_path)?;
        let _com = ComGuard::init()?;
        let link = new_link()?;
        let mut buf = vec![0u16; BUF_UNITS];
        // SAFETY: COM object created above; `buf` is a writable buffer whose length the
        // bindings pass along; Load gets a NUL-terminated path.
        unsafe {
            let file: IPersistFile = link
                .cast()
                .map_err(|e| Error::os("QueryInterface(IPersistFile)", e))?;
            file.Load(&lnk, STGM_READ)
                .map_err(|e| Error::os("IPersistFile::Load", e))?;

            // SLGP_RAWPATH: the stored path, not one re-resolved against the current disk.
            link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
                .map_err(|e| Error::os("IShellLinkW::GetPath", e))?;
            let target = PathBuf::from(from_wide_buf(&buf));

            buf.fill(0);
            link.GetArguments(&mut buf)
                .map_err(|e| Error::os("IShellLinkW::GetArguments", e))?;
            let arguments = from_wide_buf(&buf).to_string_lossy().into_owned();

            buf.fill(0);
            link.GetWorkingDirectory(&mut buf)
                .map_err(|e| Error::os("IShellLinkW::GetWorkingDirectory", e))?;
            let dir = from_wide_buf(&buf);
            let working_dir = (!dir.is_empty()).then(|| PathBuf::from(dir));

            buf.fill(0);
            let mut index = 0i32;
            link.GetIconLocation(&mut buf, &mut index)
                .map_err(|e| Error::os("IShellLinkW::GetIconLocation", e))?;
            let icon_file = from_wide_buf(&buf);
            let icon = (!icon_file.is_empty()).then(|| (PathBuf::from(icon_file), index));

            buf.fill(0);
            link.GetDescription(&mut buf)
                .map_err(|e| Error::os("IShellLinkW::GetDescription", e))?;
            let description = from_wide_buf(&buf).to_string_lossy().into_owned();

            Ok(Shortcut {
                target,
                arguments,
                working_dir,
                icon,
                description,
            })
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::{Path, PathBuf};

    use super::Shortcut;
    use crate::{Error, Result};

    pub(super) enum Folder {
        SendTo,
        Programs,
    }

    pub(super) fn known_folder(_folder: Folder) -> Result<PathBuf> {
        Err(Error::Unsupported)
    }
    pub(super) fn create(_lnk_path: &Path, _shortcut: &Shortcut) -> Result<()> {
        Err(Error::Unsupported)
    }
    pub(super) fn read(_lnk_path: &Path) -> Result<Shortcut> {
        Err(Error::Unsupported)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A fresh folder under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "vidcomp-shell-{}-{n}-{tag} ünï",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn round_trip_all_fields() {
        let dir = TempDir::new("roundtrip");
        let target = dir.0.join("Vidéo Compressor.exe");
        std::fs::write(&target, b"MZ").unwrap();
        let icon = dir.0.join("icon.ico");
        let link = Shortcut {
            target: target.clone(),
            arguments: r#"--flag "C:\some path\日本.mp4""#.to_owned(),
            working_dir: Some(dir.0.clone()),
            icon: Some((icon, 3)),
            description: "Compress videos – test".to_owned(),
        };
        let lnk = dir.0.join("test shortcut.lnk");
        create_shortcut(&lnk, &link).unwrap();
        assert!(lnk.is_file());
        assert_eq!(read_shortcut(&lnk).unwrap(), link);

        // Overwriting works and empty optional fields come back as None.
        let minimal = Shortcut {
            target,
            ..Shortcut::default()
        };
        create_shortcut(&lnk, &minimal).unwrap();
        assert_eq!(read_shortcut(&lnk).unwrap(), minimal);
    }

    #[test]
    fn sendto_style_install_in_temp_dir() {
        let dir = TempDir::new("sendto");
        let exe = dir.0.join("Video Compressor.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let other = dir.0.join("Other.exe");
        std::fs::write(&other, b"MZ").unwrap();

        assert!(!installed_in(&dir.0, &exe));
        let lnk = install_in(&dir.0, &exe).unwrap();
        assert_eq!(lnk.file_name().unwrap(), SHORTCUT_NAME);
        assert!(installed_in(&dir.0, &exe));
        let upper = PathBuf::from(exe.to_string_lossy().to_uppercase());
        assert!(installed_in(&dir.0, &upper), "case-insensitive match");
        assert!(!installed_in(&dir.0, &other));

        let read = read_shortcut(&lnk).unwrap();
        assert_eq!(read, Shortcut::for_app(&exe));
        assert_eq!(read.description, SHORTCUT_DESCRIPTION);

        assert!(remove_in(&dir.0).unwrap());
        assert!(!remove_in(&dir.0).unwrap());
        assert!(!installed_in(&dir.0, &exe));
    }

    #[test]
    fn rejects_relative_paths_and_missing_files() {
        let dir = TempDir::new("bad");
        let link = Shortcut::for_app(Path::new("relative.exe"));
        assert!(matches!(
            create_shortcut(&dir.0.join("x.lnk"), &link),
            Err(Error::InvalidInput(_))
        ));
        let link = Shortcut::for_app(&std::env::current_exe().unwrap());
        assert!(matches!(
            create_shortcut(Path::new("x.lnk"), &link),
            Err(Error::InvalidInput(_))
        ));
        assert!(read_shortcut(&dir.0.join("missing.lnk")).is_err());
        std::fs::write(dir.0.join("garbage.lnk"), b"not a shortcut").unwrap();
        assert!(read_shortcut(&dir.0.join("garbage.lnk")).is_err());
    }

    #[test]
    fn known_folders_resolve_without_writing() {
        let sendto = sendto_dir().unwrap();
        assert!(sendto.is_absolute());
        assert!(sendto.ends_with("SendTo"), "{}", sendto.display());
        let programs = start_menu_programs_dir().unwrap();
        assert!(programs.is_absolute());
        assert!(programs.ends_with("Programs"), "{}", programs.display());
        // Read-only query of the real entry; the answer depends on the machine.
        let _ = sendto_installed(&std::env::current_exe().unwrap());
    }

    #[test]
    #[ignore = "writes and then removes the real Send to entry; run by hand"]
    fn real_sendto_install_and_remove() {
        let exe = std::env::current_exe().unwrap();
        sendto_install(&exe).unwrap();
        assert!(sendto_installed(&exe));
        assert!(sendto_remove().unwrap());
    }
}
