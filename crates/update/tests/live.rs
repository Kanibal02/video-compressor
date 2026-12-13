//! Talks to the real GitHub API. Ignored by default (network, rate limit):
//! cargo test -p vidcomp-update -- --ignored

use std::sync::atomic::{AtomicBool, Ordering};

use vidcomp_update::{UpdateError, UpdateStatus, Version, check, download_installer};

#[test]
#[ignore = "needs internet and uses one GitHub API request"]
fn live_check_against_github() {
    match check("2.0.0") {
        Ok(UpdateStatus::UpToDate { latest }) => {
            println!("2.0.0: up to date, latest release is {latest}");
        }
        Ok(UpdateStatus::Available(r)) => {
            // Only legitimate once a release newer than 2.0.0 exists.
            assert!(r.version > Version::new(2, 0, 0), "{r:?}");
            println!("2.0.0: newer release {} exists", r.version);
        }
        Err(e) => panic!("check(2.0.0) failed: {e}"),
    }

    match check("0.9.0") {
        Ok(UpdateStatus::Available(r)) => {
            println!(
                "0.9.0: update to {} ({}), published {:?}",
                r.version, r.tag, r.published_at
            );
            let installer = r.installer.expect("the release has an installer asset");
            println!(
                "  installer {} {} bytes sha256 {:?}\n  {}",
                installer.name, installer.size, installer.sha256, installer.download_url
            );
            assert_eq!(
                installer.name,
                format!("VideoCompressor-Setup-{}.exe", r.version)
            );
            assert!(installer.download_url.starts_with("https://github.com/"));
            assert!(installer.size > 1_000_000);
            assert!(
                r.html_url
                    .starts_with("https://github.com/Kanibal02/video-compressor/")
            );
        }
        other => panic!("check(0.9.0) should offer an update, got {other:?}"),
    }
}

/// Follows the real github.com -> CDN redirect chain through the host policy, then
/// cancels after the first ~256 KiB so the 110 MB installer is not downloaded.
#[test]
#[ignore = "needs internet; transfers a few hundred KB of the installer, then cancels"]
fn live_download_redirect_chain_then_cancel() {
    let Ok(UpdateStatus::Available(r)) = check("0.0.1") else {
        panic!("no release to test against");
    };
    let asset = r.installer.expect("installer asset");
    let dir = std::env::temp_dir().join("vidcomp-update-live");
    let cancel = AtomicBool::new(false);
    let mut seen = 0;
    let result = download_installer(
        &asset,
        &dir,
        |done, total| {
            assert_eq!(total, asset.size);
            seen = done;
            if done > 0 {
                cancel.store(true, Ordering::SeqCst);
            }
        },
        &cancel,
    );
    println!("received {seen} of {} bytes before cancelling", asset.size);
    assert!(matches!(result, Err(UpdateError::Cancelled)), "{result:?}");
    assert!(seen > 0);
    let leftovers = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(leftovers, 0, "partial file left behind");
    let _ = std::fs::remove_dir(&dir);
}
