//! String path helpers with the exact semantics of Python's `os.path` (`ntpath` on Windows,
//! `posixpath` elsewhere). Output file names must match the Python app character for
//! character, which `std::path` does not guarantee (it normalises differently).

#[cfg(windows)]
const SEPS: &[char] = &['\\', '/'];
#[cfg(not(windows))]
const SEPS: &[char] = &['/'];

#[cfg(windows)]
const SEP: char = '\\';
#[cfg(not(windows))]
const SEP: char = '/';

fn is_sep(c: char) -> bool {
    SEPS.contains(&c)
}

/// `ntpath.splitroot`: (drive, root, tail).
#[cfg(windows)]
fn splitroot(p: &str) -> (&str, &str, &str) {
    let norm: Vec<char> = p.chars().map(|c| if c == '/' { '\\' } else { c }).collect();
    // byte offset of char index i (separators and ':' are ASCII so slicing stays valid)
    let byte_at = |i: usize| p.char_indices().nth(i).map_or(p.len(), |(b, _)| b);
    let find_sep = |from: usize| {
        norm.iter()
            .skip(from)
            .position(|&c| c == '\\')
            .map(|i| i + from)
    };
    if norm.first() == Some(&'\\') {
        if norm.get(1) == Some(&'\\') {
            // UNC drives (\\server\share, \\?\UNC\server\share) and device drives (\\.\device)
            let prefix: String = norm.iter().take(8).collect::<String>().to_uppercase();
            let start = if prefix == "\\\\?\\UNC\\" { 8 } else { 2 };
            let Some(index) = find_sep(start) else {
                return (p, "", "");
            };
            let Some(index2) = find_sep(index + 1) else {
                return (p, "", "");
            };
            let (b2, b3) = (byte_at(index2), byte_at(index2 + 1));
            (&p[..b2], &p[b2..b3], &p[b3..])
        } else {
            // relative path with root, e.g. \Windows
            ("", &p[..1], &p[1..])
        }
    } else if norm.get(1) == Some(&':') {
        let (b2, b3) = (byte_at(2), byte_at(3));
        if norm.get(2) == Some(&'\\') {
            (&p[..b2], &p[b2..b3], &p[b3..])
        } else {
            (&p[..b2], "", &p[b2..])
        }
    } else {
        ("", "", p)
    }
}

/// `posixpath.splitroot` (only the parts `split`/`join` need).
#[cfg(not(windows))]
fn splitroot(p: &str) -> (&str, &str, &str) {
    match p.strip_prefix('/') {
        Some(rest) => ("", &p[..1], rest),
        None => ("", "", p),
    }
}

/// `os.path.split`: (head, tail) where tail has no separators.
pub(crate) fn split(p: &str) -> (String, &str) {
    #[cfg(windows)]
    {
        let (d, r, rest) = splitroot(p);
        let i = rest.rfind(is_sep).map_or(0, |i| i + 1);
        let (head, tail) = rest.split_at(i);
        (format!("{d}{r}{}", head.trim_end_matches(is_sep)), tail)
    }
    #[cfg(not(windows))]
    {
        let i = p.rfind('/').map_or(0, |i| i + 1);
        let (head, tail) = p.split_at(i);
        let trimmed = head.trim_end_matches('/');
        let head = if trimmed.is_empty() { head } else { trimmed };
        (head.to_string(), tail)
    }
}

/// `os.path.splitext`: (root, ext); leading dots of the file name don't start an extension.
pub(crate) fn splitext(p: &str) -> (&str, &str) {
    let sep_index = p.rfind(is_sep);
    let Some(dot) = p.rfind('.') else {
        return (p, "");
    };
    if sep_index.is_some_and(|s| dot < s) {
        return (p, "");
    }
    let name_start = sep_index.map_or(0, |s| s + 1);
    if p[name_start..dot].chars().any(|c| c != '.') {
        (&p[..dot], &p[dot..])
    } else {
        (p, "")
    }
}

/// `os.path.join(a, b)` for a relative `b` without a drive (our generated file names).
pub(crate) fn join(a: &str, b: &str) -> String {
    #[cfg(windows)]
    {
        let (drive, root, path) = splitroot(a);
        let (b_drive, b_root, b_path) = splitroot(b);
        if !b_root.is_empty() || !b_drive.is_empty() {
            // Not produced by our callers (names have separators and ':' replaced); keep
            // the "second path wins" behaviour anyway.
            return b.to_string();
        }
        let mut result = path.to_string();
        if !result.is_empty() && !result.ends_with(is_sep) {
            result.push(SEP);
        }
        result.push_str(b_path);
        // add a separator between a UNC drive and a non-absolute path
        if !result.is_empty()
            && root.is_empty()
            && !drive.is_empty()
            && !drive.ends_with([':', '\\', '/'])
        {
            return format!("{drive}{SEP}{result}");
        }
        format!("{drive}{root}{result}")
    }
    #[cfg(not(windows))]
    {
        if b.starts_with('/') {
            b.to_string()
        } else if a.is_empty() || a.ends_with('/') {
            format!("{a}{b}")
        } else {
            format!("{a}{SEP}{b}")
        }
    }
}

/// `os.path.normcase(os.path.abspath(p))`, for comparing two paths for identity.
pub(crate) fn normalized_abs(p: &str) -> String {
    let abs =
        std::path::absolute(p).map_or_else(|_| p.to_string(), |a| a.to_string_lossy().into_owned());
    if cfg!(windows) {
        abs.replace('/', "\\").to_lowercase()
    } else {
        abs
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn split_matches_ntpath() {
        assert_eq!(split("Q:\\dir\\clip.mp4"), ("Q:\\dir".into(), "clip.mp4"));
        assert_eq!(split("Q:/dir//clip.mp4"), ("Q:/dir".into(), "clip.mp4"));
        assert_eq!(split("Q:\\clip.mp4"), ("Q:\\".into(), "clip.mp4"));
        assert_eq!(split("clip.mp4"), (String::new(), "clip.mp4"));
        assert_eq!(
            split("\\\\srv\\share\\a.mp4"),
            ("\\\\srv\\share\\".into(), "a.mp4")
        );
        assert_eq!(split("C:a.mp4"), ("C:".into(), "a.mp4"));
    }

    #[test]
    fn splitext_matches_python() {
        assert_eq!(splitext("a\\b.c.mp4"), ("a\\b.c", ".mp4"));
        assert_eq!(splitext("a\\.hidden"), ("a\\.hidden", ""));
        assert_eq!(splitext("a.d\\file"), ("a.d\\file", ""));
        assert_eq!(splitext("..x"), ("..x", ""));
        assert_eq!(splitext("x."), ("x", "."));
        assert_eq!(splitext("..x.y"), ("..x", ".y"));
    }

    #[test]
    fn join_matches_ntpath() {
        assert_eq!(join("Q:\\out", "a.mp4"), "Q:\\out\\a.mp4");
        assert_eq!(join("Q:\\out\\", "a.mp4"), "Q:\\out\\a.mp4");
        assert_eq!(join("Q:/fwd/", "a.mp4"), "Q:/fwd/a.mp4");
        assert_eq!(join("Q:", "a.mp4"), "Q:a.mp4");
        assert_eq!(join("", "a.mp4"), "a.mp4");
        assert_eq!(join("\\\\srv\\share", "a.mp4"), "\\\\srv\\share\\a.mp4");
    }
}
