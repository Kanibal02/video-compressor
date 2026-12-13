mod common;

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use common::{Reply, TestServer, dir_listing, scratch_dir};
use sha2::{Digest, Sha256};
use vidcomp_update::{InstallerAsset, UpdateError, Updater};

const NAME: &str = "VideoCompressor-Setup-9.9.9.exe";
const SIZE: usize = 1_000_003;

fn payload() -> Vec<u8> {
    (0..SIZE).map(|i| (i % 251) as u8).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn asset(server: &TestServer, path: &str, sha256: Option<String>) -> InstallerAsset {
    InstallerAsset {
        name: NAME.to_owned(),
        download_url: server.url(path),
        size: SIZE as u64,
        sha256,
    }
}

fn updater(server: &TestServer) -> Updater {
    Updater::loopback_for_tests(server.port, "/api")
}

/// Serves `/dl` as a redirect to `/cdn`, like github.com -> githubusercontent.com.
fn cdn_server(cdn: impl Fn() -> Reply + Send + Sync + 'static) -> TestServer {
    TestServer::start(move |req| match req.path.as_str() {
        "/dl" => Reply::redirect("/cdn?token=secret"),
        p if p.starts_with("/cdn") => cdn(),
        _ => Reply::status(404, ""),
    })
}

fn raw(head: String, body: Vec<u8>) -> Reply {
    Reply::Raw(Box::new(move |s: &mut TcpStream| {
        let _ = s.write_all(head.as_bytes());
        let _ = s.write_all(&body);
    }))
}

#[test]
fn success_with_digest_through_redirect() {
    let data = payload();
    let digest = sha256_hex(&data);
    let served = data.clone();
    let server = cdn_server(move || Reply::ok(served.clone()));
    let dir = scratch_dir("ok-digest");
    let mut calls = Vec::new();
    let path = updater(&server)
        .download_installer(
            &asset(&server, "/dl", Some(digest.to_uppercase())),
            &dir,
            |done, total| calls.push((done, total)),
            &AtomicBool::new(false),
        )
        .unwrap();

    assert_eq!(path, dir.join(NAME));
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(dir_listing(&dir), vec![NAME.to_owned()]);
    assert_eq!(calls.first(), Some(&(0, SIZE as u64)));
    assert_eq!(calls.last(), Some(&(SIZE as u64, SIZE as u64)));
    assert!(calls.windows(2).all(|w| w[0].0 < w[1].0), "{calls:?}");
    assert!(calls.iter().all(|&(_, t)| t == SIZE as u64));
    // ~1 MB at one report per 256 KiB plus start and end.
    assert!(
        (4..=7).contains(&calls.len()),
        "{} progress calls",
        calls.len()
    );
    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].path, "/cdn?token=secret");
    assert_eq!(
        reqs[1].header("user-agent"),
        Some("video-compressor-updater")
    );
}

#[test]
fn success_without_digest_and_replaces_stale_files() {
    let data = payload();
    let served = data.clone();
    let server = cdn_server(move || Reply::ok(served.clone()));
    let dir = scratch_dir("ok-nodigest");
    std::fs::write(dir.join(format!("{NAME}.part")), b"left over from a crash").unwrap();
    std::fs::write(dir.join(NAME), b"older download").unwrap();
    let path = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), data);
    assert_eq!(dir_listing(&dir), vec![NAME.to_owned()]);
}

#[test]
fn creates_missing_destination_dir() {
    let data = payload();
    let server = cdn_server(move || Reply::ok(data.clone()));
    let root = scratch_dir("mkdir");
    let dir = root.join("nested").join("deeper");
    let path = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(path.is_file());
}

#[test]
fn digest_mismatch_deletes_the_file() {
    let server = cdn_server(|| Reply::ok(payload()));
    let dir = scratch_dir("bad-digest");
    let wrong = "0".repeat(64);
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", Some(wrong.clone())),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    match err {
        UpdateError::ChecksumMismatch { expected, actual } => {
            assert_eq!(expected, wrong);
            assert_eq!(actual, sha256_hex(&payload()));
        }
        other => panic!("expected ChecksumMismatch, got {other:?}"),
    }
    assert!(dir_listing(&dir).is_empty(), "{:?}", dir_listing(&dir));
}

#[test]
fn wrong_content_length_is_rejected_before_writing() {
    let server = cdn_server(|| {
        let mut d = payload();
        d.push(0);
        Reply::ok(d)
    });
    let dir = scratch_dir("cl-mismatch");
    let mut calls = 0;
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| calls += 1,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        matches!(err, UpdateError::SizeMismatch { expected, actual } if expected == SIZE as u64 && actual == SIZE as u64 + 1),
        "{err:?}"
    );
    assert_eq!(calls, 0, "no progress before the size check");
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn short_stream_without_content_length_is_a_size_mismatch() {
    let server = cdn_server(|| {
        let mut d = payload();
        d.truncate(SIZE - 10);
        raw("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".into(), d)
    });
    let dir = scratch_dir("short");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        matches!(err, UpdateError::SizeMismatch { actual, .. } if actual == SIZE as u64 - 10),
        "{err:?}"
    );
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn truncated_body_with_content_length_is_a_network_error() {
    let server = cdn_server(|| {
        let mut d = payload();
        d.truncate(SIZE / 2);
        raw(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n"),
            d,
        )
    });
    let dir = scratch_dir("truncated");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(matches!(err, UpdateError::Network(_)), "{err:?}");
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn over_long_stream_is_cut_off_early() {
    let streamed = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&streamed);
    let server = TestServer::start(move |_| {
        let counter = Arc::clone(&counter);
        Reply::Raw(Box::new(move |s: &mut TcpStream| {
            // No Content-Length: the body runs until the server closes, here up to
            // 256 MB. The client must hang up long before that.
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            let chunk = vec![7u8; 64 * 1024];
            for _ in 0..4096 {
                if s.write_all(&chunk).is_err() {
                    break;
                }
                counter.fetch_add(chunk.len() as u64, Ordering::SeqCst);
            }
        }))
    });
    let dir = scratch_dir("overlong");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/x", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    match err {
        UpdateError::SizeMismatch { expected, actual } => {
            assert_eq!(expected, SIZE as u64);
            assert!(
                actual > expected && actual <= expected + 64 * 1024,
                "{actual}"
            );
        }
        other => panic!("expected SizeMismatch, got {other:?}"),
    }
    assert!(dir_listing(&dir).is_empty());
    // Give the server a moment to notice the closed socket.
    std::thread::sleep(Duration::from_millis(300));
    let sent = streamed.load(Ordering::SeqCst);
    assert!(sent < 32 * 1024 * 1024, "server got to write {sent} bytes");
}

#[test]
fn cancel_mid_download_cleans_up() {
    let server = TestServer::start(|_| {
        Reply::Raw(Box::new(|s: &mut TcpStream| {
            let _ = s.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
            // Trickle the body so the client is mid-stream when it cancels.
            let data = payload();
            for chunk in data.chunks(32 * 1024) {
                if s.write_all(chunk).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }))
    });
    let dir = scratch_dir("cancel");
    let cancel = AtomicBool::new(false);
    let mut last = 0;
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/x", None),
            &dir,
            |done, _| {
                last = done;
                if done > 0 {
                    cancel.store(true, Ordering::SeqCst);
                }
            },
            &cancel,
        )
        .unwrap_err();
    assert!(matches!(err, UpdateError::Cancelled), "{err:?}");
    assert!(last > 0 && last < SIZE as u64, "{last}");
    assert!(dir_listing(&dir).is_empty(), "{:?}", dir_listing(&dir));
}

#[test]
fn cancel_before_start_makes_no_request() {
    let server = cdn_server(|| Reply::ok(payload()));
    let dir = scratch_dir("cancel-early");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(true),
        )
        .unwrap_err();
    assert!(matches!(err, UpdateError::Cancelled));
    assert!(server.requests().is_empty());
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn http_error_status_cleans_up() {
    let server = cdn_server(|| Reply::status(404, "gone"));
    let dir = scratch_dir("404");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(matches!(err, UpdateError::HttpStatus(404)), "{err:?}");
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn redirect_off_the_allowed_host_is_refused() {
    let server = TestServer::start(|_| Reply::redirect("https://evil.example/setup.exe?sig=abc"));
    let dir = scratch_dir("evil-redirect");
    let err = updater(&server)
        .download_installer(
            &asset(&server, "/dl", None),
            &dir,
            |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap_err();
    match err {
        UpdateError::DisallowedUrl(url) => assert_eq!(url, "https://evil.example/setup.exe"),
        other => panic!("expected DisallowedUrl, got {other:?}"),
    }
    assert_eq!(server.requests().len(), 1);
    assert!(dir_listing(&dir).is_empty());
}

#[test]
fn hostile_asset_name_stays_inside_dest_dir() {
    let data = payload();
    let server = cdn_server(move || Reply::ok(data.clone()));
    let root = scratch_dir("hostile");
    let dir = root.join("dest");
    let mut a = asset(&server, "/dl", None);
    a.name = "..\\..\\VideoCompressor-Setup-9.9.9.exe".into();
    let path = updater(&server)
        .download_installer(&a, &dir, |_, _| {}, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(path, dir.join(NAME));
    assert_eq!(dir_listing(&root), vec!["dest".to_owned()]);

    a.name = "..".into();
    assert!(matches!(
        updater(&server).download_installer(&a, &dir, |_, _| {}, &AtomicBool::new(false)),
        Err(UpdateError::InvalidAsset(_))
    ));
    a.name = NAME.into();
    a.size = 0;
    assert!(matches!(
        updater(&server).download_installer(&a, &dir, |_, _| {}, &AtomicBool::new(false)),
        Err(UpdateError::InvalidAsset(_))
    ));
}

#[test]
fn github_updater_refuses_non_github_urls_without_connecting() {
    let server = cdn_server(|| Reply::ok(payload()));
    let dir = scratch_dir("policy");
    for url in [
        server.url("/dl"),
        "http://github.com/Kanibal02/video-compressor/releases/download/v1/x.exe".to_owned(),
        "https://objects.githubusercontent.com/x.exe".to_owned(),
    ] {
        let mut a = asset(&server, "/dl", None);
        a.download_url = url.clone();
        let err = Updater::github()
            .download_installer(&a, &dir, |_, _| {}, &AtomicBool::new(false))
            .unwrap_err();
        assert!(
            matches!(err, UpdateError::DisallowedUrl(_)),
            "{url}: {err:?}"
        );
    }
    assert!(server.requests().is_empty());
    assert!(dir_listing(&dir).is_empty());
}
