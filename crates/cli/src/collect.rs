//! Expands the command-line inputs into video files: files as given, folders searched
//! recursively.

use std::fs;
use std::path::{Path, PathBuf};

use vidcomp_core::is_video_file;

/// Result of [`collect`]: files to process, in order, and inputs that don't exist.
#[derive(Debug, Default, PartialEq)]
pub struct Collected {
    pub files: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
}

/// Files are taken as given (any extension); folders are searched recursively for video
/// files, skipping our own unfinished `.part.` outputs. Within a folder the files come
/// first, sorted by name, then each subfolder in name order (`os.walk` top-down; Python
/// left subfolder order to the OS, here it is sorted so runs are reproducible).
pub fn collect(inputs: &[PathBuf]) -> Collected {
    let mut out = Collected::default();
    for p in inputs {
        if p.is_dir() {
            walk(p, &mut out.files);
        } else if p.is_file() {
            out.files.push(p.clone());
        } else {
            out.missing.push(p.clone());
        }
    }
    out
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    // Unreadable folders are skipped silently, as os.walk does.
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            subdirs.push(path);
        } else if kind.is_symlink() && path.is_dir() {
            // os.walk doesn't follow directory links (no cycles), and they aren't files.
        } else {
            names.push(path);
        }
    }
    names.retain(|p| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        is_video_file(p) && !name.contains(".part.")
    });
    names.sort();
    subdirs.sort();
    files.extend(names);
    for sub in subdirs {
        walk(&sub, files);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(path, b"x").unwrap();
    }

    #[test]
    fn folders_files_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("in dir ü");
        for name in [
            "b.mp4",
            "A.MKV",
            "notes.txt",
            "clip_10MB.part.mp4",
            ".mp4",
            "sub/z.webm",
            "sub/deeper/c.gif",
            "a sub/x.mov",
        ] {
            touch(&root.join(name));
        }
        let loose = tmp.path().join("loose.txt");
        touch(&loose);
        let missing = tmp.path().join("nope.mp4");

        let got = collect(&[root.clone(), loose.clone(), missing.clone()]);
        assert_eq!(
            got.files,
            vec![
                root.join("A.MKV"),
                root.join("b.mp4"),
                root.join("a sub").join("x.mov"),
                root.join("sub").join("z.webm"),
                root.join("sub").join("deeper").join("c.gif"),
                // an explicitly named file is taken whatever its extension
                loose,
            ]
        );
        assert_eq!(got.missing, vec![missing]);
    }

    #[test]
    fn empty_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(collect(&[tmp.path().to_path_buf()]), Collected::default());
        assert_eq!(collect(&[]), Collected::default());
    }
}
