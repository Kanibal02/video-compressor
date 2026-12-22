//! "Cut only": copies the kept parts of a file without re-encoding.
//!
//! Each part is copied into a file of its own and the files are joined with ffmpeg's
//! concat demuxer; a single part is written straight to the output. Copied video can only
//! start at a keyframe, so a part begins at the last one at or before its start.

use std::path::Path;
use std::time::Duration;

use crate::edit::{Span, edited_duration};
use crate::editcmd::LEAD;
use crate::encode::{CancelToken, ProgressFn, run_ffmpeg};
use crate::error::{Error, Result};
use crate::probe::MediaInfo;
use crate::pyfmt::fmt_fixed;
use crate::pypath;
use crate::settings::Settings;
use crate::tools;

/// Extension of the output, without the dot: the source's when it is one of the containers
/// that take what they held, else mkv, which takes nearly every codec.
pub(crate) fn container_ext(src: &str) -> &'static str {
    let (_, base) = pypath::split(src);
    let ext = pypath::splitext(base).1.to_lowercase();
    match ext.as_str() {
        ".mp4" | ".m4v" => "mp4",
        ".mov" => "mov",
        ".webm" => "webm",
        _ => "mkv",
    }
}

fn base_cmd() -> Vec<String> {
    let mut c = vec![tools::ffmpeg_path().to_string_lossy().into_owned()];
    c.extend(
        "-hide_banner -nostdin -y -loglevel error -progress pipe:1 -nostats"
            .split(' ')
            .map(String::from),
    );
    c
}

fn add(cmd: &mut Vec<String>, args: &[&str]) {
    cmd.extend(args.iter().map(|a| a.to_string()));
}

/// The end of every command that writes `out`.
fn output_args(cmd: &mut Vec<String>, s: &Settings, out: &str) {
    if s.strip_metadata {
        add(cmd, &["-map_metadata", "-1"]);
    }
    if matches!(container_ext(out), "mp4" | "mov") {
        add(cmd, &["-movflags", "+faststart"]);
    }
    add(cmd, &["-max_muxing_queue_size", "4096", out]);
}

/// Copies `segs` (not empty) of `info` into `out`. `work` is a folder on the output's
/// drive for the parts, which together are as big as the output.
pub(crate) fn cut(
    info: &MediaInfo,
    s: &Settings,
    segs: &[Span],
    out: &str,
    work: &Path,
    mut cb: Option<&mut ProgressFn<'_>>,
    token: Option<&CancelToken>,
) -> Result<()> {
    let total = edited_duration(segs).max(0.1);
    // Copying the parts and joining them take about as long as each other.
    let joins = segs.len() > 1;
    let mut run = |cmd: &[String], dur: f64, from: f64, share: f64, dir: Option<&Path>| match cb
        .as_deref_mut()
    {
        Some(outer) => {
            let mut sub =
                |f: f64, sp: Option<f64>, st: &str| outer((from + f * share).min(1.0), sp, st);
            let cb: Option<&mut ProgressFn<'_>> = Some(&mut sub);
            run_ffmpeg(cmd, dur, cb, token, s.low_priority, dir, "Cutting")
        }
        None => run_ffmpeg(cmd, dur, None, token, s.low_priority, dir, "Cutting"),
    };

    // Only the mp4/mov and Matroska demuxers seek to exactly the keyframe asked for (an
    // MPEG-TS file landed one keyframe early or late, whatever the offset), so everything
    // else becomes a Matroska file first.
    let ext = container_ext(&info.path);
    let src_ext = pypath::splitext(&info.path).1.to_lowercase();
    let seekable = ext != "mkv" || src_ext == ".mkv";
    let src = if seekable {
        info.path.clone()
    } else {
        let whole = work.join("whole.mkv").to_string_lossy().into_owned();
        let mut cmd = base_cmd();
        add(&mut cmd, &["-fflags", "+genpts", "-i", &info.path]);
        add(&mut cmd, &["-map", "0:V:0", "-map", "0:a?", "-c", "copy"]);
        add(&mut cmd, &[&whole]);
        run(&cmd, info.duration, 0.0, 0.0, None)?;
        whole
    };

    // The mp4/mov demuxer seeks by presentation time. For others ffmpeg seeks 3/23 s
    // earlier when the video has B-frames, which would start a keyframe too early.
    let (b_frames, begin) = stream_facts(&src)?;
    let early = if b_frames && matches!(ext, "mkv" | "webm") {
        3.0 / 23.0 + 0.001
    } else {
        0.0
    };
    let mut done = 0.0;
    let mut list = String::new();
    for (i, seg) in segs.iter().enumerate() {
        let mut cmd = base_cmd();
        let key = if seg.start > LEAD {
            keyframe_before(&src, seg.start, begin)?
        } else {
            0.0
        };
        // The copy's clock runs from here, `ahead` seconds after its first frame.
        let ahead = if key > 0.0 { early } else { 0.0 };
        let from = key + ahead;
        if from > 0.0 {
            add(&mut cmd, &["-ss", &fmt_fixed(from, 6)]);
        }
        add(&mut cmd, &["-i", &src]);
        add(&mut cmd, &["-map", "0:V:0", "-map", "0:a?", "-c", "copy"]);
        if seg.end < info.duration - 0.01 {
            let len = fmt_fixed((seg.end - LEAD - from).max(0.001), 6);
            add(&mut cmd, &["-t", &len]);
            // -t goes by decoding time, which can be some frames behind the time shown, so
            // that many too many are copied (5 on an AV1 recording). Without B-frames no
            // frame needs a later one and they can go; with B-frames they have to stay.
            if !b_frames {
                let drop = format!("noise=drop='gte(pts*tb,{len})'");
                add(&mut cmd, &["-bsf:v", &drop]);
            }
        }
        // Sound from before the keyframe would overlap the end of the part before.
        let drop = format!("noise=drop='lt(pts*tb,-{})'", fmt_fixed(ahead + LEAD, 6));
        add(&mut cmd, &["-bsf:a", &drop]);
        let share = seg.len() / total * if joins { 0.5 } else { 1.0 };
        if joins {
            let name = format!("part{i}.{ext}");
            add(&mut cmd, &["-map_chapters", "-1"]);
            add(&mut cmd, &[&work.join(&name).to_string_lossy()]);
            list.push_str(&format!("file '{name}'\n"));
        } else {
            output_args(&mut cmd, s, out);
        }
        run(&cmd, seg.len(), done, share, None)?;
        done += share;
    }
    if joins {
        std::fs::write(work.join("parts.txt"), list)?;
        let mut cmd = base_cmd();
        // The parts are named relative to the list. The source is only opened for its
        // metadata (title, recording date), which the concat demuxer doesn't pass on.
        add(&mut cmd, &["-f", "concat", "-safe", "0", "-i", "parts.txt"]);
        add(&mut cmd, &["-i", &src, "-map", "0:v", "-map", "0:a?"]);
        add(&mut cmd, &["-c", "copy", "-map_metadata", "1"]);
        add(&mut cmd, &["-map_chapters", "-1"]);
        output_args(&mut cmd, s, out);
        run(&cmd, total, done, 1.0 - done, Some(work))?;
    }
    Ok(())
}

fn ffprobe(args: &[&str], path: &str) -> Result<String> {
    let mut cmd = tools::command(tools::ffprobe_path(), false);
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(args)
        .args(["-of", "csv=p=0"])
        .arg(path);
    let out = tools::run_with_timeout(&cmd, Duration::from_secs(60), "ffprobe")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Encode(format!(
            "Could not read the keyframes: {}",
            err.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the video has B-frames, and the file's start time: ffprobe's packet times count
/// from there, ffmpeg's `-ss` and everything in the editor from 0.
fn stream_facts(path: &str) -> Result<(bool, f64)> {
    let text = ffprobe(
        &["-show_entries", "stream=has_b_frames:format=start_time"],
        path,
    )?;
    Ok(parse_facts(&text))
}

/// The stream's line comes first, the format's last.
fn parse_facts(text: &str) -> (bool, f64) {
    let mut lines = text.lines().map(|l| l.trim().trim_end_matches(','));
    let first = lines.next().unwrap_or("");
    let begin = lines.filter_map(|l| l.parse::<f64>().ok()).next_back();
    (
        first.parse::<u32>().is_ok_and(|n| n > 0),
        begin.filter(|b| b.is_finite()).unwrap_or(0.0),
    )
}

/// Time of the last keyframe at or before `t` seconds, 0 when there is none. `begin` is the
/// file's start time.
fn keyframe_before(path: &str, t: f64, begin: f64) -> Result<f64> {
    let t = t + begin;
    // ffprobe starts reading at a keyframe before the given time, usually the one wanted.
    // Where that seek lands too late, look further back.
    for back in [0.5, 10.0, 60.0, f64::INFINITY] {
        let from = (t - back).max(begin.min(0.0));
        let range = format!("{}%{}", fmt_fixed(from, 3), fmt_fixed(t + 0.2, 3));
        let text = ffprobe(
            &[
                "-show_entries",
                "packet=pts_time,flags",
                "-read_intervals",
                &range,
            ],
            path,
        )?;
        if let Some(key) = last_keyframe(&text, t) {
            return Ok((key - begin).max(0.0));
        }
        if from <= begin.min(0.0) {
            break;
        }
    }
    Ok(0.0)
}

/// The latest keyframe not after `t` in ffprobe's `pts_time,flags` lines.
fn last_keyframe(text: &str, t: f64) -> Option<f64> {
    text.lines()
        .filter_map(|l| {
            let mut fields = l.trim().split(',');
            let pts: f64 = fields.next()?.parse().ok()?;
            let key = fields.next()?.contains('K');
            // Cuts placed on a frame may differ from its time stamp by rounding.
            (key && pts <= t + LEAD).then_some(pts)
        })
        .reduce(f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers() {
        for (src, ext) in [
            ("C:\\v\\a.MP4", "mp4"),
            ("a.m4v", "mp4"),
            ("a.mov", "mov"),
            ("a.webm", "webm"),
            ("a.mkv", "mkv"),
            ("a.avi", "mkv"),
            ("a.ts", "mkv"),
            ("no extension", "mkv"),
        ] {
            assert_eq!(container_ext(src), ext, "{src}");
        }
    }

    #[test]
    fn facts_lines() {
        assert_eq!(parse_facts("2\r\n1.978667\r\n"), (true, 1.978667));
        assert_eq!(parse_facts("0,\n0.000000\n"), (false, 0.0));
        // Streams listed once more under their program (MPEG-TS), and nothing known.
        assert_eq!(parse_facts("1\n1\n1.4\n"), (true, 1.4));
        assert_eq!(parse_facts("0\nN/A\n"), (false, 0.0));
        assert_eq!(parse_facts(""), (false, 0.0));
    }

    #[test]
    fn keyframe_lines() {
        let text = "4.000000,K__\r\n4.033333,___\r\n6.000000,K__,\r\nN/A,K__\r\n8.000000,K__\r\n";
        assert_eq!(last_keyframe(text, 7.0), Some(6.0));
        assert_eq!(last_keyframe(text, 5.9998), Some(6.0));
        assert_eq!(last_keyframe(text, 5.9), Some(4.0));
        assert_eq!(last_keyframe(text, 3.0), None);
    }
}
