//! Output file naming.

use std::collections::HashSet;
use std::path::Path;

use crate::fmt::fmt_fps;
use crate::plan::{Action, Plan};
use crate::probe::MediaInfo;
use crate::pyfmt::py_strip;
use crate::pypath;
use crate::pystr_format;
use crate::settings::Settings;

/// `path` if nothing exists there, else `stem (2).ext`, `stem (3).ext`, ...
pub fn unique_path(path: &str) -> String {
    if !Path::new(path).exists() {
        return path.to_string();
    }
    let (stem, ext) = pypath::splitext(path);
    (2u64..)
        .map(|i| format!("{stem} ({i}){ext}"))
        .find(|p| !Path::new(p).exists())
        .unwrap_or_else(|| path.to_string())
}

/// Characters Windows doesn't allow in file names.
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect()
}

/// Output path for a job, from the name template (`{name} {target} {res} {fps} {codec}`),
/// output folder and container. Never returns the source path itself. Avoids the paths in
/// `reserve` (paths already given to other jobs in this run) and, unless overwrite is on,
/// files that exist; the first free `stem (N).ext` is used instead. The chosen path is
/// added to `reserve`.
///
/// A "Cut only" plan ([`Action::Cut`]) ignores the template: source name plus `_cut`, in
/// the source's container where that can take it, else mkv. One that keeps the quality
/// ([`Plan::keep_quality`]) is called source name plus `_edit`.
///
/// Two deliberate differences from Python: reservations count even with overwrite on
/// (overwrite replaces files from before the run, it never lets two jobs of one run write
/// the same name), and on Windows they compare case-insensitively with `/` equal to `\`,
/// like the file system. Python also added a second suffix (`clip (4) (2).mp4`) when a
/// numbered name was reserved; numbering here always starts from the plain name.
/// [`crate::encode`] additionally claims the file on disk and moves to a free name when
/// another encode (e.g. another process) is already writing this one.
pub fn output_path_for(
    info: &MediaInfo,
    plan: &Plan,
    s: &Settings,
    reserve: Option<&mut HashSet<String>>,
) -> String {
    let (src_dir, base) = pypath::split(&info.path);
    let stem = pypath::splitext(base).0;
    let ext = if plan.action == Action::Cut {
        format!(".{}", crate::cutonly::container_ext(&info.path))
    } else if plan.action == Action::Encode {
        format!(".{}", s.container)
    } else {
        let src_ext = pypath::splitext(base).1.trim_start_matches('.');
        format!(
            ".{}",
            if src_ext.is_empty() {
                s.container.as_str()
            } else {
                src_ext
            }
        )
    };
    let target = s.target_label();
    let res = format!("{}p", plan.short_side());
    let fps = fmt_fps(plan.fps);
    let fps = py_strip(&fps);
    let codec = s.encoder_spec().codec.as_str();
    let tokens = [
        ("name", stem),
        ("target", target.as_str()),
        ("res", res.as_str()),
        ("fps", fps),
        ("codec", codec),
    ];
    let template = if s.name_template.is_empty() {
        "{name}_{target}"
    } else {
        s.name_template.as_str()
    };
    let name = if plan.action == Action::Cut {
        // The template is about target, size and codec, none of which a cut changes.
        format!("{stem}_cut")
    } else if plan.keep_quality {
        format!("{stem}_edit")
    } else {
        pystr_format::format(template, &tokens).unwrap_or_else(|_| format!("{stem}_{target}"))
    };
    let name = sanitize(&name);
    let name = match py_strip(&name) {
        "" => stem.to_string(),
        n => n.to_string(),
    };

    let out_dir = if s.output_dir.is_empty() {
        src_dir.as_str()
    } else {
        s.output_dir.as_str()
    };
    let mut path = pypath::join(out_dir, &format!("{name}{ext}"));
    if pypath::normalized_abs(&path) == pypath::normalized_abs(&info.path) {
        path = pypath::join(out_dir, &format!("{name}_compressed{ext}"));
    }
    let reserved = |p: &str| reserve.as_deref().is_some_and(|r| is_reserved(r, p));
    // "Overwrite" covers the name the settings produced, never a numbered fallback.
    if reserved(&path) || (!s.overwrite && Path::new(&path).exists()) {
        let (stem, ext) = pypath::splitext(&path);
        if let Some(free) = (2u64..)
            .map(|i| format!("{stem} ({i}){ext}"))
            .find(|p| !reserved(p) && !Path::new(p).exists())
        {
            path = free;
        }
    }
    if let Some(reserved) = reserve {
        reserved.insert(path.clone());
    }
    path
}

/// How the file system compares paths: on Windows case-insensitively, `/` same as `\`.
fn path_key(p: &str) -> String {
    if cfg!(windows) {
        p.replace('/', "\\").to_lowercase()
    } else {
        p.to_string()
    }
}

fn is_reserved(reserved: &HashSet<String>, path: &str) -> bool {
    if reserved.contains(path) {
        return true;
    }
    let key = path_key(path);
    reserved.iter().any(|r| path_key(r) == key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Plan;
    use crate::settings::Container;

    fn info(path: &str) -> MediaInfo {
        MediaInfo {
            path: path.into(),
            size: 1,
            duration: 1.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            fps_frac: "60/1".into(),
            vcodec: "h264".into(),
            pix_fmt: String::new(),
            bit_depth: 8,
            rotation: 0,
            gpu_rotatable: false,
            hdr: false,
            color_trc: String::new(),
            color_primaries: String::new(),
            color_space: String::new(),
            variable_fps: false,
            vbitrate: None,
            audio: Vec::new(),
        }
    }

    #[test]
    fn unique_path_counts_up() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.mp4");
        let ps = p.to_string_lossy().into_owned();
        assert_eq!(unique_path(&ps), ps);
        std::fs::write(&p, b"x").unwrap();
        let second = unique_path(&ps);
        assert!(second.ends_with("a (2).mp4"), "{second}");
        std::fs::write(&second, b"x").unwrap();
        assert!(unique_path(&ps).ends_with("a (3).mp4"));
    }

    #[test]
    fn names_and_reservations() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clip.mp4");
        std::fs::write(&src, b"x").unwrap();
        let i = info(&src.to_string_lossy());
        let plan = Plan {
            width: 1280,
            height: 720,
            fps: 30.0,
            ..Default::default()
        };
        let mut s = Settings {
            name_template: "{name}".into(),
            ..Default::default()
        };
        let mut reserve = HashSet::new();
        // same name as the source -> "_compressed"
        let p1 = output_path_for(&i, &plan, &s, Some(&mut reserve));
        assert!(p1.ends_with("clip_compressed.mp4"), "{p1}");
        let p2 = output_path_for(&i, &plan, &s, Some(&mut reserve));
        assert!(p2.ends_with("clip_compressed (2).mp4"), "{p2}");

        // A suffixed name that already exists on disk is skipped, not overwritten.
        std::fs::write(dir.path().join("clip_compressed (3).mp4"), b"precious").unwrap();
        let p3 = output_path_for(&i, &plan, &s, Some(&mut reserve));
        assert!(p3.ends_with("clip_compressed (4).mp4"), "{p3}");
        assert_eq!(reserve.len(), 3);

        // Numbering starts from the plain name: no "clip_compressed (4) (2).mp4".
        std::fs::write(dir.path().join("clip_compressed.mp4"), b"x").unwrap();
        let p4 = output_path_for(&i, &plan, &s, Some(&mut reserve));
        assert!(p4.ends_with("clip_compressed (5).mp4"), "{p4}");

        // Overwrite replaces what existed before the run, but jobs of one run still get
        // their own files.
        s.overwrite = true;
        let mut run = HashSet::new();
        let o1 = output_path_for(&i, &plan, &s, Some(&mut run));
        assert!(o1.ends_with("clip_compressed.mp4"), "{o1}");
        let o2 = output_path_for(&i, &plan, &s, Some(&mut run));
        assert!(o2.ends_with("clip_compressed (2).mp4"), "{o2}");
        let o3 = output_path_for(&i, &plan, &s, Some(&mut run));
        assert!(
            o3.ends_with("clip_compressed (4).mp4"),
            "{o3}: (3) exists on disk"
        );
        s.overwrite = false;

        s.name_template = "{name}_{res}{fps}_{codec}:{target}".into();
        s.container = Container::Mkv;
        let p = output_path_for(&i, &plan, &s, None);
        assert!(p.ends_with("clip_720p30_hevc_10MB.mkv"), "{p}");
        s.name_template = "{nope}".into();
        assert!(output_path_for(&i, &plan, &s, None).ends_with("clip_10MB.mkv"));
        s.name_template = "  ".into();
        assert!(output_path_for(&i, &plan, &s, None).ends_with("clip.mkv"));
    }

    #[cfg(windows)]
    #[test]
    fn reservations_ignore_case_and_slashes_on_windows() {
        let i = info("Q:\\no_such_dir\\clip.mp4");
        let plan = Plan::default();
        let s = Settings::default();
        let mut reserve = HashSet::from(["q:/NO_SUCH_DIR/CLIP_10MB.MP4".to_string()]);
        let p = output_path_for(&i, &plan, &s, Some(&mut reserve));
        assert_eq!(p, "Q:\\no_such_dir\\clip_10MB (2).mp4");
        assert!(reserve.contains(&p));
    }
}
