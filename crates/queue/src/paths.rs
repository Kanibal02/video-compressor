//! Turning dropped/picked paths into a list of video files, and the path normalisation used
//! to spot files that are already in the queue.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use vidcomp_core::is_video_file;

/// Expands `paths` into the files to queue, like the Python `add_paths`: folders are walked
/// recursively (files of a folder sorted by name, before its subfolders) keeping only
/// [`vidcomp_core::VIDEO_EXTS`] files whose name doesn't contain `.part.` (our own unfinished
/// outputs); plain files are taken whatever their extension; paths that don't exist are
/// ignored.
///
/// This touches the file system, so a UI that accepts drops of huge folders can call it on
/// a background thread and pass the result to [`crate::Queue::add_paths`].
pub fn collect_video_files<I, P>(paths: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut out = Vec::new();
    for p in paths {
        let p = p.as_ref();
        match fs::metadata(p) {
            Ok(m) if m.is_dir() => walk(p, &mut out),
            Ok(m) if m.is_file() => out.push(p.to_path_buf()),
            _ => {}
        }
    }
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    // os.walk ignores unreadable folders; so do we.
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<OsString> = Vec::new();
    let mut dirs: Vec<OsString> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name();
        if ft.is_symlink() {
            // os.walk lists a link to a folder as a folder but doesn't descend into it
            // (followlinks=False), which also avoids loops through junctions.
            if !fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
                files.push(name);
            }
        } else if ft.is_dir() {
            dirs.push(name);
        } else {
            files.push(name);
        }
    }
    files.sort();
    for name in files {
        let wanted = is_video_file(Path::new(&name)) && !name.to_string_lossy().contains(".part.");
        if wanted {
            out.push(dir.join(name));
        }
    }
    // os.walk visits subfolders in directory-listing order; sorting keeps it deterministic
    // on every file system.
    dirs.sort();
    for name in dirs {
        walk(&dir.join(name), out);
    }
}

#[cfg(windows)]
const SEP: char = '\\';
#[cfg(not(windows))]
const SEP: char = '/';

/// Python `os.path.normpath`: unified separators, `.` and `..` resolved lexically,
/// duplicate separators collapsed.
pub(crate) fn normpath(path: &str) -> String {
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    let (prefix, rest) = split_prefix(&path);
    let rooted = rest.starts_with(SEP);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split(SEP) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    let mut out = String::from(prefix);
    if rooted {
        out.push(SEP);
    }
    out.push_str(&parts.join(&SEP.to_string()));
    if out.is_empty() { ".".into() } else { out }
}

/// Drive (`C:`) or UNC share (`\\server\share`) at the start of a Windows path.
#[cfg(windows)]
fn split_prefix(path: &str) -> (&str, &str) {
    if let Some(unc) = path.strip_prefix("\\\\") {
        let mut it = unc.splitn(3, '\\');
        let server = it.next().unwrap_or("");
        let share = it.next().unwrap_or("");
        if !server.is_empty() && !share.is_empty() {
            let len = 2 + server.len() + 1 + share.len();
            return path.split_at(len);
        }
        return ("", path);
    }
    let b = path.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return path.split_at(2);
    }
    ("", path)
}

#[cfg(not(windows))]
fn split_prefix(path: &str) -> (&str, &str) {
    ("", path)
}

/// Python `os.path.normcase`: case-folded with backslashes on Windows, unchanged elsewhere.
pub(crate) fn normcase(path: &str) -> String {
    if cfg!(windows) {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_normpath_matches_python() {
        let cases = [
            ("C:/a/./b/../c.mp4", r"C:\a\c.mp4"),
            (r"C:\a\\b\", r"C:\a\b"),
            ("C:/../x", r"C:\x"),
            ("a/../../b", r"..\b"),
            (r"\\srv\share\x\..\y.mkv", r"\\srv\share\y.mkv"),
            ("", "."),
            ("C:", "C:"),
            ("C:/", "C:\\"),
        ];
        for (input, want) in cases {
            assert_eq!(normpath(input), want, "{input}");
        }
        assert_eq!(normcase("C:/Videos/A.MP4"), r"c:\videos\a.mp4");
    }

    #[test]
    fn walk_filters_and_sorts() -> std::io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir_all(root.join("sub"))?;
        for name in [
            "b.mp4",
            "A.MKV",
            "notes.txt",
            "clip.part.mp4",
            ".mp4",
            "sub/c.webm",
        ] {
            fs::write(root.join(name), b"x")?;
        }
        fs::write(root.join("loose.txt"), b"x")?;
        let got = collect_video_files([
            root.to_path_buf(),
            root.join("loose.txt"),
            root.join("missing.mp4"),
        ]);
        let names: Vec<String> = got
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(names, ["A.MKV", "b.mp4", "sub/c.webm", "loose.txt"]);
        Ok(())
    }
}
