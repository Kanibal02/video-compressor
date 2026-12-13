mod common;

use std::time::{SystemTime, UNIX_EPOCH};

use common::{Reply, TestServer};
use vidcomp_update::{UpdateError, UpdateStatus, Updater, Version};

const LATEST: &[u8] = include_bytes!("fixtures/releases_latest_v1.0.0.json");
const API_PATH: &str = "/repos/Kanibal02/video-compressor/releases/latest";

fn updater(server: &TestServer) -> Updater {
    Updater::loopback_for_tests(server.port, API_PATH)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[test]
fn ok_reply_compares_versions_and_sends_github_headers() {
    let server = TestServer::start(|req| {
        if req.path == API_PATH {
            Reply::ok(LATEST)
        } else {
            Reply::status(404, "")
        }
    });
    let u = updater(&server);

    match u.check("2.0.0") {
        Ok(UpdateStatus::UpToDate { latest }) => assert_eq!(latest, Version::new(1, 0, 0)),
        other => panic!("expected UpToDate, got {other:?}"),
    }
    match u.check("v0.9.0") {
        Ok(UpdateStatus::Available(r)) => {
            assert_eq!(r.tag, "v1.0.0");
            assert_eq!(
                r.installer.map(|a| a.name).as_deref(),
                Some("VideoCompressor-Setup-1.0.0.exe")
            );
        }
        other => panic!("expected Available, got {other:?}"),
    }

    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    let req = &reqs[0];
    assert_eq!(req.method, "GET");
    assert_eq!(req.header("user-agent"), Some("video-compressor-updater"));
    assert_eq!(req.header("accept"), Some("application/vnd.github+json"));
    assert_eq!(req.header("x-github-api-version"), Some("2022-11-28"));
    // Nothing that identifies the machine or user goes out.
    let names: Vec<&str> = req.headers.iter().map(|(n, _)| n.as_str()).collect();
    for name in &names {
        assert!(
            matches!(
                *name,
                "host" | "user-agent" | "accept" | "x-github-api-version" | "accept-encoding"
            ),
            "unexpected header {name}"
        );
    }
}

#[test]
fn not_found_means_no_releases() {
    let server =
        TestServer::start(|_| Reply::status(404, r#"{"message":"Not Found","status":"404"}"#));
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::NoReleases)
    ));
}

#[test]
fn rate_limit_403_with_github_headers() {
    let reset = now() + 1800;
    let reset_header = reset.to_string();
    let server = TestServer::start(move |_| {
        Reply::with_headers(
            403,
            &[
                ("X-RateLimit-Limit", "60"),
                ("X-RateLimit-Remaining", "0"),
                ("X-RateLimit-Reset", &reset_header),
            ],
            r#"{"message":"API rate limit exceeded for 1.2.3.4.","documentation_url":"https://docs.github.com/rest/overview/resources-in-the-rest-api#rate-limiting"}"#,
        )
    });
    let err = updater(&server).check("1.0.0").unwrap_err();
    match &err {
        UpdateError::RateLimited { reset_at_unix } => assert_eq!(*reset_at_unix, Some(reset)),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    let text = err.to_string();
    assert!(text.contains("try again in 30 minutes"), "{text}");
}

#[test]
fn rate_limit_429_with_retry_after() {
    let server =
        TestServer::start(|_| Reply::with_headers(429, &[("Retry-After", "120")], "slow down"));
    let before = now();
    match updater(&server).check("1.0.0") {
        Err(UpdateError::RateLimited {
            reset_at_unix: Some(at),
        }) => assert!((before + 120..=now() + 120).contains(&at), "{at}"),
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[test]
fn rate_limit_detected_from_message_only() {
    let server = TestServer::start(|_| {
        Reply::status(
            403,
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
        )
    });
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::RateLimited {
            reset_at_unix: None
        })
    ));
}

#[test]
fn plain_403_and_500_are_http_errors() {
    let server = TestServer::start(|req| {
        if req.path == API_PATH {
            Reply::status(403, r#"{"message":"Repository access blocked"}"#)
        } else {
            Reply::status(500, "boom")
        }
    });
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::HttpStatus(403))
    ));
    let other = Updater::loopback_for_tests(server.port, "/elsewhere");
    assert!(matches!(
        other.check("1.0.0"),
        Err(UpdateError::HttpStatus(500))
    ));
}

#[test]
fn garbage_bodies_are_invalid_responses() {
    let bodies: [&[u8]; 5] = [
        b"<html><body>Captive portal login</body></html>",
        b"",
        b"{\"tag_name\": [1, 2]}",
        b"\xff\xfe\x00garbage",
        b"{\"assets\": []}",
    ];
    for body in bodies {
        let server = TestServer::start(move |_| Reply::ok(body));
        let result = updater(&server).check("1.0.0");
        assert!(
            matches!(result, Err(UpdateError::InvalidResponse(_))),
            "{:?} -> {result:?}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn huge_body_is_rejected_without_buffering_it_all() {
    let server = TestServer::start(|_| Reply::ok(vec![b' '; 3 * 1024 * 1024]));
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::InvalidResponse(_))
    ));
}

#[test]
fn unparseable_tag_is_an_error_not_an_update() {
    let server = TestServer::start(|_| Reply::ok(r#"{"tag_name":"nightly","assets":[]}"#));
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::InvalidReleaseVersion { .. })
    ));
}

#[test]
fn invalid_current_version_fails_before_any_request() {
    let server = TestServer::start(|_| Reply::ok(LATEST));
    assert!(matches!(
        updater(&server).check("dev-build"),
        Err(UpdateError::InvalidCurrentVersion { .. })
    ));
    assert!(server.requests().is_empty());
}

#[test]
fn same_host_redirect_is_followed() {
    let server = TestServer::start(|req| match req.path.as_str() {
        API_PATH => {
            Reply::with_headers(301, &[("Location", "/repositories/1/releases/latest")], "")
        }
        "/repositories/1/releases/latest" => Reply::ok(LATEST),
        _ => Reply::status(404, ""),
    });
    assert!(matches!(
        updater(&server).check("0.1.0"),
        Ok(UpdateStatus::Available(_))
    ));
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn redirect_to_another_host_is_refused() {
    let server = TestServer::start(|_| Reply::redirect("http://example.com/releases/latest"));
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::DisallowedUrl(_))
    ));
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn redirect_loop_gives_up() {
    let server = TestServer::start(|_| Reply::redirect(API_PATH));
    assert!(matches!(
        updater(&server).check("1.0.0"),
        Err(UpdateError::InvalidResponse(_))
    ));
    assert_eq!(server.requests().len(), 6);
}

#[test]
fn connection_refused_is_a_network_error() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = Updater::loopback_for_tests(port, API_PATH)
        .check("1.0.0")
        .unwrap_err();
    assert!(matches!(err, UpdateError::Network(_)), "{err:?}");
    assert!(
        err.to_string().starts_with("could not reach GitHub"),
        "{err}"
    );
}
