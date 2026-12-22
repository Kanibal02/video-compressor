//! Starting ffmpeg for the player: how to decode (GPU or CPU, rotation, HDR), reading raw
//! pictures from a pipe, and making sure every process can be killed from outside.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use vidcomp_core::MediaInfo;
use vidcomp_core::process::{Child, Cmd, command};

/// A lock that stays usable if a thread panicked while holding it.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts a named thread. When the system refuses, the work is silently not done: the
/// preview then stays as it is, which beats taking the app down.
pub(crate) fn run_thread(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new()
        .name(format!("vidcomp-{name}"))
        .spawn(work)
    {
        log::warn!("could not start the {name} thread: {e}");
    }
}

/// The processes of one owner (a player, or one playback of it), so that all of them can be
/// killed at once from the caller's thread.
#[derive(Default)]
pub(crate) struct Group(Mutex<(bool, Vec<Arc<Child>>)>);

impl Group {
    /// `None` once the group is closed, or when the process can't be started.
    pub fn spawn(&self, cmd: &Cmd) -> Option<Proc> {
        if lock(&self.0).0 {
            return None;
        }
        let child = match cmd.spawn() {
            Ok(child) => Arc::new(child),
            Err(e) => {
                log::warn!("could not start ffmpeg: {e}");
                return None;
            }
        };
        let mut group = lock(&self.0);
        if group.0 {
            let _ = child.kill();
            return None;
        }
        group
            .1
            .retain(|c| !matches!(c.wait_timeout(Default::default()), Ok(Some(_))));
        group.1.push(child.clone());
        Some(Proc::new(child))
    }

    /// Whether a process that just stopped may have been killed rather than have failed.
    pub fn is_closed(&self) -> bool {
        lock(&self.0).0
    }

    /// Kills everything and refuses new processes.
    pub fn close(&self) {
        let mut group = lock(&self.0);
        group.0 = true;
        for child in group.1.drain(..) {
            let _ = child.kill();
        }
    }
}

/// A running ffmpeg with its stderr drained (a full pipe would stall it).
pub(crate) struct Proc {
    pub child: Arc<Child>,
    pub stdout: Box<dyn Read + Send>,
    stderr: Option<JoinHandle<String>>,
    /// The source times `showinfo` prints, one per picture, when asked for.
    pub times: std::sync::mpsc::Receiver<f64>,
}

impl Proc {
    fn new(child: Arc<Child>) -> Self {
        let stdout: Box<dyn Read + Send> = match child.take_stdout() {
            Some(out) => Box::new(out),
            None => Box::new(std::io::empty()),
        };
        let (tx, times) = std::sync::mpsc::channel();
        let stderr = child.take_stderr().and_then(|err| {
            thread::Builder::new()
                .name("vidcomp-stderr".into())
                .spawn(move || {
                    let mut last = VecDeque::new();
                    let mut reader = BufReader::new(err);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let text = String::from_utf8_lossy(&line);
                        if let Some(t) = showinfo_time(&text) {
                            let _ = tx.send(t);
                        } else if !text.contains("showinfo") {
                            last.push_back(plain(text.trim()).to_owned());
                            if last.len() > 3 {
                                last.pop_front();
                            }
                        }
                    }
                    Vec::from(last).join("\n")
                })
                .ok()
        });
        Self {
            child,
            stdout,
            stderr,
            times,
        }
    }

    /// The next picture, `None` at the end of the output.
    pub fn read_picture(&mut self, width: u32, height: u32) -> Option<Vec<u8>> {
        let mut rgba = vec![0; width as usize * height as usize * 4];
        self.stdout.read_exact(&mut rgba).ok().map(|()| rgba)
    }

    /// Ends the process without waiting for it.
    pub fn stop(self) {
        let _ = self.child.kill();
    }

    /// Ends the process and returns what it last complained about. Waits for it to go away.
    pub fn finish(mut self) -> String {
        let _ = self.child.kill();
        self.stderr
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default()
    }
}

/// An ffmpeg message without its `[part @ address]` prefix, fit to be shown.
fn plain(line: &str) -> &str {
    match line.strip_prefix('[').and_then(|l| l.split_once("] ")) {
        Some((_, rest)) => rest,
        None => line,
    }
}

pub(crate) fn showinfo_time(line: &str) -> Option<f64> {
    if !line.contains("Parsed_showinfo") {
        return None;
    }
    let rest = line.split("pts_time:").nth(1)?;
    rest.split_whitespace().next()?.parse().ok()
}

/// The largest even size inside `max` with the video's aspect ratio, never above the source.
pub(crate) fn fit(width: u32, height: u32, max: (u32, u32)) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(2)), f64::from(height.max(2)));
    let scale = (f64::from(max.0.max(2)) / w)
        .min(f64::from(max.1.max(2)) / h)
        .min(1.0);
    let even = |v: f64| (((v * scale / 2.0).round() as u32) * 2).max(2);
    (even(w), even(h))
}

const CUDA: u8 = 0;
const D3D11: u8 = 1;
const CPU: u8 = 2;

/// Which way of decoding to use. Starts at the fastest one that can work for the file and
/// falls back when a run gives nothing.
pub(crate) struct Decoder(AtomicU8);

impl Decoder {
    pub fn new(info: &MediaInfo) -> Self {
        // Measured on 4K60: NVDEC with scaling on the GPU decodes HEVC about six times as
        // fast as the CPU, while dav1d (AV1) and H.264 on the CPU are as fast or faster than
        // the GPU and start sooner.
        let heavy = matches!(info.vcodec.as_str(), "hevc" | "vp9")
            && u64::from(info.width) * u64::from(info.height) >= 1920 * 1080
            && matches!(info.pix_fmt.as_str(), "yuv420p" | "yuv420p10le");
        let turnable = info.rotation == 0 || info.gpu_rotatable;
        Self(AtomicU8::new(if heavy && turnable { CUDA } else { CPU }))
    }

    pub fn level(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }

    /// Gives up on `level`; false when there is nothing left to try.
    pub fn fall_back_from(&self, level: u8) -> bool {
        if level >= CPU {
            return false;
        }
        let _ = self
            .0
            .compare_exchange(level, level + 1, Ordering::Relaxed, Ordering::Relaxed);
        true
    }
}

/// What to decode.
pub(crate) struct Job {
    /// Where to seek to, on ffmpeg's `-ss` clock.
    pub start: f64,
    /// Shifts the time stamps back by this before `rate` picks pictures.
    pub shift: f64,
    /// Constant output rate (`num/den` or a number); `None` keeps the source's pictures.
    pub rate: Option<String>,
    pub size: (u32, u32),
    pub level: u8,
    /// Decode keyframes only, starting with the one at or before `start`.
    pub keyframes_only: bool,
    /// Extra filter in front of the scaling.
    pub select: Option<String>,
    /// Report every picture's time on stderr.
    pub times: bool,
    /// How many pictures; 0 = all.
    pub count: u64,
}

impl Job {
    pub fn new(size: (u32, u32), level: u8) -> Self {
        Self {
            start: 0.0,
            shift: 0.0,
            rate: None,
            size,
            level,
            keyframes_only: false,
            select: None,
            times: false,
            count: 0,
        }
    }

    pub fn command(&self, info: &MediaInfo, background: bool) -> Cmd {
        let mut cmd = command(vidcomp_core::ffmpeg_path(), background);
        cmd.args(["-hide_banner", "-nostdin", "-nostats", "-v"]);
        cmd.arg(if self.times { "info" } else { "error" });
        let turned = info.rotation.rem_euclid(180) == 90;
        match self.level {
            CUDA => {
                cmd.args(["-hwaccel", "cuda", "-hwaccel_output_format", "cuda"]);
                if info.rotation != 0 {
                    cmd.arg("-noautorotate");
                }
            }
            D3D11 => {
                cmd.args(["-hwaccel", "d3d11va"]);
            }
            _ => {}
        }
        if background {
            cmd.args(["-threads", "4"]);
        }
        if self.keyframes_only {
            // An exact seek would throw that keyframe away for being early.
            cmd.args(["-skip_frame", "nokey", "-noaccurate_seek"]);
        }
        if self.start > 0.0 {
            cmd.arg("-ss").arg(format!("{:.6}", self.start));
        }
        cmd.arg("-i").arg(&info.path);
        cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"]);
        cmd.arg(self.filters(info, turned));
        if self.count > 0 {
            cmd.arg("-frames:v").arg(self.count.to_string());
        }
        cmd.args([
            "-fps_mode",
            "passthrough",
            "-pix_fmt",
            "rgba",
            "-f",
            "rawvideo",
        ]);
        cmd.arg("-");
        cmd
    }

    fn filters(&self, info: &MediaInfo, turned: bool) -> String {
        let mut chain = Vec::new();
        if self.shift != 0.0 {
            chain.push(format!("setpts=PTS-({:.9})/TB", self.shift));
        }
        if let Some(rate) = &self.rate {
            chain.push(format!("fps=fps={rate}:start_time=0"));
        }
        chain.extend(self.select.clone());
        if self.times {
            chain.push("showinfo=checksum=0".into());
        }
        let (w, h) = self.size;
        // Untagged HD material is BT.709 by convention; swscale would assume BT.601.
        let matrix = if matches!(info.color_space.as_str(), "" | "unknown") && info.height >= 720 {
            ":in_color_matrix=bt709"
        } else {
            ""
        };
        if self.level == CUDA {
            let (pw, ph) = if turned { (h, w) } else { (w, h) };
            let fmt = if info.hdr { "p010le" } else { "nv12" };
            chain.push(format!("scale_cuda={pw}:{ph}:format={fmt}"));
            // The same turns ffmpeg's automatic rotation makes on the CPU.
            match (-i64::from(info.rotation)).rem_euclid(360) {
                90 => chain.push("transpose_cuda=dir=clock".into()),
                180 => chain.push("transpose_cuda=dir=reversal".into()),
                270 => chain.push("transpose_cuda=dir=cclock".into()),
                _ => {}
            }
            chain.push(format!("hwdownload,format={fmt}"));
            if !info.hdr {
                chain.push(format!("scale=flags=bilinear{matrix}"));
            }
        } else {
            chain.push(format!("scale={w}:{h}:flags=bilinear{matrix}"));
        }
        if info.hdr {
            // Tone mapped after scaling: at preview size that is cheap enough.
            chain.push(
                "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
                 tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv"
                    .into(),
            );
        }
        chain.push("format=rgba".into());
        chain.join(",")
    }
}
