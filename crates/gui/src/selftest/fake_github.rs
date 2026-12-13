//! A fake GitHub for the update self-test (`VIDCOMP_UPDATE_TEST=installed|portable`): a tiny
//! HTTP server on 127.0.0.1 answering the "latest release" request and serving a throttled
//! fake installer, so every state of the update UI can be driven without touching the
//! network or running a real installer. The app's update checker is pointed at it through
//! `updates::use_test_server`; vidcomp-update's loopback policy keeps it from reaching any
//! other host.

use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

/// What the fake "latest release" endpoint answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    /// v1.0.0, older than the app.
    UpToDate = 0,
    /// v9.9.9 with an installer whose digest matches.
    Available = 1,
    /// v9.9.9, but the published digest is wrong.
    BadDigest = 2,
    /// 403 with GitHub's rate-limit headers.
    RateLimited = 3,
    /// The connection is dropped without an answer.
    Offline = 4,
    /// 404: no release published.
    NoReleases = 5,
}

impl Mode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Mode::Available,
            2 => Mode::BadDigest,
            3 => Mode::RateLimited,
            4 => Mode::Offline,
            5 => Mode::NoReleases,
            _ => Mode::UpToDate,
        }
    }
}

pub const INSTALLER_NAME: &str = "VideoCompressor-Setup-9.9.9.exe";
/// About 4 s at the served rate: long enough to screenshot and cancel the download.
pub const INSTALLER_SIZE: usize = 6 * 1024 * 1024 + 3;
const CHUNK: usize = 64 * 1024;
const CHUNK_PAUSE: Duration = Duration::from_millis(40);

const NOTES: &str = "## What's new\n\n\
- **Rewritten in Rust**: starts in a blink and uses a fraction of the memory.\n\
- New *Updates* card on the Output tab, with a check on startup.\n\
- Works without a GPU: a CPU renderer takes over on PCs without working graphics drivers.\n\
  - Nested bullet with `code` and a [link](https://github.com/Kanibal02/video-compressor).\n\n\
## Fixes\n\n\
- Sizes land just under the target more often.\n\
- Very long file names no longer push the columns off screen.\n\n\
---\n\n\
Line 1 of a long tail to test scrolling.\nLine 2\nLine 3\nLine 4\nLine 5\nLine 6\nLine 7\n\
Line 8\nLine 9\nLine 10\nLine 11\nLine 12\nLine 13\nLine 14\nLine 15\nLine 16\nLine 17\n\
Line 18\nLine 19\nLine 20\nThe end.";

pub struct FakeGitHub {
    pub port: u16,
    mode: Arc<AtomicU8>,
}

/// Starts the server when `VIDCOMP_UPDATE_TEST` asks for it and points the update checker at
/// it (an installed copy for `installed`, a portable one otherwise).
pub fn from_env() -> Option<FakeGitHub> {
    let kind = std::env::var("VIDCOMP_UPDATE_TEST").ok()?;
    match FakeGitHub::start() {
        Ok(gh) => {
            let installed = kind.trim().eq_ignore_ascii_case("installed");
            log::info!(
                "selftest: fake GitHub on 127.0.0.1:{} (installed build: {installed})",
                gh.port
            );
            crate::updates::use_test_server(gh.port, installed);
            Some(gh)
        }
        Err(e) => {
            log::error!("SELFTEST FAIL could not start the fake GitHub: {e}");
            None
        }
    }
}

impl FakeGitHub {
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let mode = Arc::new(AtomicU8::new(Mode::UpToDate as u8));
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..INSTALLER_SIZE)
                .map(|i| (i % 251) as u8 ^ 0x5a)
                .collect(),
        );
        let digest: String = Sha256::digest(payload.as_slice())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let m = Arc::clone(&mode);
        std::thread::Builder::new()
            .name("fake-github".into())
            .spawn(move || {
                // Lives as long as the process; the test window exits when the script ends.
                for stream in listener.incoming().flatten() {
                    let (m, payload, digest) =
                        (Arc::clone(&m), Arc::clone(&payload), digest.clone());
                    let _ = std::thread::Builder::new()
                        .name("fake-github-conn".into())
                        .spawn(move || serve(stream, port, &m, &payload, &digest));
                }
            })?;
        Ok(Self { port, mode })
    }

    pub fn set_mode(&self, mode: Mode) {
        log::info!("selftest: fake GitHub answers {mode:?}");
        self.mode.store(mode as u8, Ordering::SeqCst);
    }
}

fn serve(mut stream: TcpStream, port: u16, mode: &AtomicU8, payload: &[u8], digest: &str) {
    let Some(path) = read_request(&stream) else {
        return;
    };
    let mode = Mode::from_u8(mode.load(Ordering::SeqCst));
    log::info!("fake GitHub: GET {path} ({mode:?})");
    match path.as_str() {
        "/api" => match mode {
            Mode::UpToDate => reply(&mut stream, 200, &[], &release_json("v1.0.0", port, None)),
            Mode::Available => reply(
                &mut stream,
                200,
                &[],
                &release_json("v9.9.9", port, Some(digest)),
            ),
            Mode::BadDigest => {
                let wrong = "0".repeat(64);
                reply(
                    &mut stream,
                    200,
                    &[],
                    &release_json("v9.9.9", port, Some(&wrong)),
                );
            }
            Mode::RateLimited => {
                let reset = (vidcomp_update::unix_now() + 17 * 60).to_string();
                reply(
                    &mut stream,
                    403,
                    &[
                        ("x-ratelimit-remaining", "0"),
                        ("x-ratelimit-reset", &reset),
                    ],
                    br#"{"message":"API rate limit exceeded for 127.0.0.1."}"#,
                );
            }
            Mode::Offline => {}
            Mode::NoReleases => reply(&mut stream, 404, &[], br#"{"message":"Not Found"}"#),
        },
        // github.com redirects release downloads to its CDN.
        "/dl" => reply(
            &mut stream,
            302,
            &[("Location", &format!("/cdn/{INSTALLER_NAME}?token=x"))],
            b"",
        ),
        p if p.starts_with("/cdn/") => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            for chunk in payload.chunks(CHUNK) {
                if stream.write_all(chunk).is_err() {
                    // The app cancelled and hung up.
                    return;
                }
                std::thread::sleep(CHUNK_PAUSE);
            }
        }
        _ => reply(&mut stream, 404, &[], b"{}"),
    }
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn release_json(tag: &str, port: u16, digest: Option<&str>) -> Vec<u8> {
    let assets = match digest {
        Some(d) => serde_json::json!([{
            "name": INSTALLER_NAME,
            "browser_download_url": format!("http://127.0.0.1:{port}/dl"),
            "size": INSTALLER_SIZE,
            "digest": format!("sha256:{d}"),
            "state": "uploaded",
        }]),
        None => serde_json::json!([]),
    };
    let notes = if tag == "v1.0.0" {
        "Old release."
    } else {
        NOTES
    };
    serde_json::json!({
        "tag_name": tag,
        "name": format!("Video Compressor {tag}"),
        "body": notes,
        "html_url": format!("https://github.com/Kanibal02/video-compressor/releases/tag/{tag}"),
        "published_at": "2026-12-01T12:00:00Z",
        "draft": false,
        "prerelease": false,
        "assets": assets,
    })
    .to_string()
    .into_bytes()
}

fn reply(stream: &mut TcpStream, status: u16, headers: &[(&str, &str)], body: &[u8]) {
    let reason = match status {
        200 => "OK",
        302 => "Found",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (n, v) in headers {
        head.push_str(&format!("{n}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn read_request(stream: &TcpStream) -> Option<String> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let path = line.split_whitespace().nth(1)?.to_owned();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).ok()? == 0 || h.trim_end().is_empty() {
            break;
        }
    }
    Some(path)
}
