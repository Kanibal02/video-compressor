//! Network side: the GitHub API request and the installer download.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use ureq::http::{Response, Uri, header};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::{Agent, Body};

use crate::release::{InstallerAsset, UpdateStatus, parse_version, status_from_json};
use crate::{UpdateError, sanitize_file_name};

/// GitHub rejects API requests without a User-Agent. Deliberately generic: no app
/// version, OS or machine details.
const USER_AGENT: &str = "video-compressor-updater";
const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Kanibal02/video-compressor/releases/latest";
const API_VERSION: &str = "2022-11-28";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole check, including a slow DNS lookup and redirects, must not hang a worker.
const CHECK_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Per read, not total: a 110 MB installer on a slow line may take many minutes, but a
/// stalled connection should still fail instead of hanging forever.
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// The release JSON is ~5 KB; anything near this is not a GitHub release.
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const PROGRESS_STEP_BYTES: u64 = 256 * 1024;

/// Which hosts requests may go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPolicy {
    /// Production: https only; API on api.github.com, downloads start on github.com and
    /// may be redirected to *.githubusercontent.com.
    GitHub,
    /// Tests: plain http, but only to 127.0.0.1 on this one port.
    Loopback { port: u16 },
}

#[derive(Debug, Clone, Copy)]
enum Hop {
    Api,
    DownloadStart,
    DownloadRedirect,
}

/// Update client. [`Updater::github`] is the real thing; the free functions in the crate
/// root use it.
#[derive(Debug, Clone)]
pub struct Updater {
    api_url: String,
    policy: HostPolicy,
}

impl Default for Updater {
    fn default() -> Self {
        Self::github()
    }
}

impl Updater {
    /// Talks to api.github.com for `Kanibal02/video-compressor`, https only.
    pub fn github() -> Self {
        Self {
            api_url: LATEST_RELEASE_URL.to_owned(),
            policy: HostPolicy::GitHub,
        }
    }

    /// Test hook: an updater that talks plain http to `http://127.0.0.1:<port>`, asks
    /// for `<api_path>` instead of the GitHub API, and only downloads from that same
    /// address. It cannot reach any other host.
    #[doc(hidden)]
    pub fn loopback_for_tests(port: u16, api_path: &str) -> Self {
        Self {
            api_url: format!("http://127.0.0.1:{port}{api_path}"),
            policy: HostPolicy::Loopback { port },
        }
    }

    /// Asks GitHub for the newest published release and compares it with
    /// `current_version` (e.g. `env!("CARGO_PKG_VERSION")`). Blocking; run it on a
    /// worker thread. Takes up to ~30 s on a dead network.
    pub fn check(&self, current_version: &str) -> Result<UpdateStatus, UpdateError> {
        let current =
            parse_version(current_version).map_err(|e| UpdateError::InvalidCurrentVersion {
                input: current_version.to_owned(),
                reason: e.to_string(),
            })?;
        let agent = self.agent(CHECK_READ_TIMEOUT, Some(CHECK_TOTAL_TIMEOUT));
        let response = self.get(&agent, &self.api_url, Hop::Api)?;
        let status = response.status().as_u16();
        match status {
            200 => {
                let body = response
                    .into_body()
                    .into_with_config()
                    .limit(MAX_JSON_BYTES)
                    .read_to_vec()
                    .map_err(|e| match e {
                        ureq::Error::BodyExceedsLimit(_) => {
                            UpdateError::InvalidResponse("reply is far too large".into())
                        }
                        e => UpdateError::network(e),
                    })?;
                status_from_json(&body, &current)
            }
            404 => Err(UpdateError::NoReleases),
            403 | 429 => Err(rate_limit_error(response).unwrap_or(UpdateError::HttpStatus(status))),
            _ => Err(UpdateError::HttpStatus(status)),
        }
    }

    /// Downloads `asset` into `dest_dir` and returns the path of the finished file.
    ///
    /// The data streams to `<name>.part`, which is renamed only after the size (and the
    /// SHA-256, when GitHub published one) matched; on any error or cancel the partial
    /// file is removed. `progress(bytes_done, total)` is called on the calling thread
    /// roughly every 256 KiB. `cancel` is polled between reads, so cancelling takes
    /// effect within one network read (at most the 20 s read timeout on a stalled link).
    pub fn download_installer(
        &self,
        asset: &InstallerAsset,
        dest_dir: &Path,
        mut progress: impl FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<PathBuf, UpdateError> {
        if asset.size == 0 {
            return Err(UpdateError::InvalidAsset(
                "GitHub reports a size of 0 bytes".into(),
            ));
        }
        let file_name = sanitize_file_name(&asset.name)
            .ok_or_else(|| UpdateError::InvalidAsset(format!("bad file name {:?}", asset.name)))?;
        self.check_url(&asset.download_url, Hop::DownloadStart)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }
        fs::create_dir_all(dest_dir).map_err(|e| UpdateError::io(dest_dir, e))?;
        let final_path = dest_dir.join(&file_name);
        let mut part = PartFile {
            path: dest_dir.join(format!("{file_name}.part")),
            keep: false,
        };
        self.stream_to(asset, &part.path, &mut progress, cancel)?;
        fs::rename(&part.path, &final_path).map_err(|e| UpdateError::io(&final_path, e))?;
        part.keep = true;
        Ok(final_path)
    }

    fn stream_to(
        &self,
        asset: &InstallerAsset,
        part_path: &Path,
        progress: &mut impl FnMut(u64, u64),
        cancel: &AtomicBool,
    ) -> Result<(), UpdateError> {
        let expected = asset.size;
        let agent = self.agent(DOWNLOAD_READ_TIMEOUT, None);
        let response = self.get(&agent, &asset.download_url, Hop::DownloadRedirect)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(UpdateError::HttpStatus(status));
        }
        // Reject a wrong Content-Length before writing a single byte.
        let announced = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(len) = announced.filter(|&len| len != expected) {
            return Err(UpdateError::SizeMismatch {
                expected,
                actual: len,
            });
        }

        let mut file = File::create(part_path).map_err(|e| UpdateError::io(part_path, e))?;
        let mut reader = response.into_body().into_reader();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut done: u64 = 0;
        let mut reported: u64 = 0;
        progress(0, expected);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(UpdateError::Cancelled);
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(UpdateError::Network(Box::new(e))),
            };
            let chunk = &buf[..n];
            // Stop as soon as the stream runs past the announced size; a server without
            // Content-Length could otherwise fill the disk.
            let total = done + n as u64;
            if total > expected {
                return Err(UpdateError::SizeMismatch {
                    expected,
                    actual: total,
                });
            }
            file.write_all(chunk)
                .map_err(|e| UpdateError::io(part_path, e))?;
            hasher.update(chunk);
            done = total;
            if done - reported >= PROGRESS_STEP_BYTES || done == expected {
                progress(done, expected);
                reported = done;
            }
        }
        if done != expected {
            return Err(UpdateError::SizeMismatch {
                expected,
                actual: done,
            });
        }
        file.sync_all().map_err(|e| UpdateError::io(part_path, e))?;
        drop(file);

        if let Some(want) = &asset.sha256 {
            let got = to_hex(&hasher.finalize());
            if !got.eq_ignore_ascii_case(want) {
                return Err(UpdateError::ChecksumMismatch {
                    expected: want.to_ascii_lowercase(),
                    actual: got,
                });
            }
        }
        Ok(())
    }

    fn agent(&self, read_timeout: Duration, total: Option<Duration>) -> Agent {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            // With native-tls this means the Windows certificate store, which Windows
            // Update keeps current and which honours corporate root CAs.
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let loopback = matches!(self.policy, HostPolicy::Loopback { .. });
        let mut config = Agent::config_builder()
            .tls_config(tls)
            .https_only(!loopback)
            // Status codes are inspected here (rate limits, 404 = no releases).
            .http_status_as_error(false)
            // Redirects are followed by hand so every hop's host can be checked.
            .max_redirects(0)
            .user_agent(USER_AGENT)
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_recv_response(Some(read_timeout))
            .timeout_per_read(Some(read_timeout))
            .timeout_global(total);
        if loopback {
            // A system proxy from the environment must not intercept test traffic.
            config = config.proxy(None);
        }
        config.build().new_agent()
    }

    /// GET with manual redirect following; every hop must pass the host policy.
    fn get(&self, agent: &Agent, url: &str, hop: Hop) -> Result<Response<Body>, UpdateError> {
        let mut current = url.to_owned();
        for _ in 0..=MAX_REDIRECTS {
            let uri = self.check_url(&current, hop)?;
            let mut request = agent.get(&current);
            if matches!(hop, Hop::Api) {
                request = request
                    .header(header::ACCEPT, "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", API_VERSION);
            }
            let response = request.call().map_err(UpdateError::network)?;
            if !response.status().is_redirection() || response.status().as_u16() == 304 {
                return Ok(response);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    UpdateError::InvalidResponse("redirect without a Location".into())
                })?;
            current = resolve_location(&uri, location)?;
        }
        Err(UpdateError::InvalidResponse("too many redirects".into()))
    }

    fn check_url(&self, url: &str, hop: Hop) -> Result<Uri, UpdateError> {
        let refuse = || UpdateError::DisallowedUrl(redact(url).to_owned());
        let uri: Uri = url.parse().map_err(|_| refuse())?;
        let authority = uri.authority().ok_or_else(refuse)?;
        // No credentials in URLs: "https://github.com@evil.example" style tricks and
        // accidental basic-auth both end here.
        if authority.as_str().contains('@') {
            return Err(refuse());
        }
        let host = authority.host().to_ascii_lowercase();
        let scheme = uri.scheme_str().unwrap_or("");
        let allowed = match self.policy {
            HostPolicy::GitHub => {
                let host_ok = match hop {
                    Hop::Api => host == "api.github.com",
                    Hop::DownloadStart => host == "github.com",
                    Hop::DownloadRedirect => {
                        host == "github.com" || host.ends_with(".githubusercontent.com")
                    }
                };
                scheme == "https" && matches!(uri.port_u16(), None | Some(443)) && host_ok
            }
            HostPolicy::Loopback { port } => {
                scheme == "http" && host == "127.0.0.1" && uri.port_u16() == Some(port)
            }
        };
        if allowed { Ok(uri) } else { Err(refuse()) }
    }
}

/// Deletes the `.part` file on every exit path (errors, cancel, a panicking progress
/// callback) unless `keep` was set after the successful rename.
struct PartFile {
    path: PathBuf,
    keep: bool,
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.keep {
            // Best effort: the file may not exist if the request failed before creation.
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Maps a 403/429 response to [`UpdateError::RateLimited`] when GitHub's headers or
/// message say it is one. GitHub uses 403 for both rate limits and real refusals.
fn rate_limit_error(response: Response<Body>) -> Option<UpdateError> {
    let status = response.status().as_u16();
    let headers = response.headers();
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
    };
    let now = unix_now();
    let retry_after = text("retry-after")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|secs| now.saturating_add(secs));
    let reset = text("x-ratelimit-reset").and_then(|v| v.parse::<u64>().ok());
    let exhausted = text("x-ratelimit-remaining") == Some("0");
    let reset_at_unix = retry_after.or(reset);
    if status == 429 || exhausted || retry_after.is_some() {
        return Some(UpdateError::RateLimited { reset_at_unix });
    }
    let body = response
        .into_body()
        .into_with_config()
        .limit(64 * 1024)
        .read_to_string()
        .unwrap_or_default();
    body.to_ascii_lowercase()
        .contains("rate limit")
        .then_some(UpdateError::RateLimited { reset_at_unix })
}

/// Resolves a `Location` header against the URL that produced it.
fn resolve_location(base: &Uri, location: &str) -> Result<String, UpdateError> {
    let location = location.trim();
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let scheme = base.scheme_str().unwrap_or("https");
    if location.starts_with("//") {
        return Ok(format!("{scheme}:{location}"));
    }
    match (location.starts_with('/'), base.authority()) {
        (true, Some(authority)) => Ok(format!("{scheme}://{authority}{location}")),
        _ => Err(UpdateError::DisallowedUrl(redact(location).to_owned())),
    }
}

/// CDN redirect URLs carry signed tokens in the query; keep them out of error text.
fn redact(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            // Writing to a String cannot fail.
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(u: &Updater, url: &str, hop: Hop) -> bool {
        u.check_url(url, hop).is_ok()
    }

    #[test]
    fn github_policy() {
        let g = Updater::github();
        let dl = "https://github.com/Kanibal02/video-compressor/releases/download/v1.0.0/VideoCompressor-Setup-1.0.0.exe";
        assert!(allowed(&g, LATEST_RELEASE_URL, Hop::Api));
        assert!(allowed(&g, dl, Hop::DownloadStart));
        assert!(allowed(&g, "https://GitHub.com:443/x", Hop::DownloadStart));
        assert!(allowed(
            &g,
            "https://release-assets.githubusercontent.com/github-production-release-asset/1?sig=x",
            Hop::DownloadRedirect
        ));
        assert!(allowed(
            &g,
            "https://objects.githubusercontent.com/x",
            Hop::DownloadRedirect
        ));

        let refused = [
            ("http://github.com/x", Hop::DownloadStart),
            ("https://github.com:8443/x", Hop::DownloadStart),
            (
                "https://objects.githubusercontent.com/x",
                Hop::DownloadStart,
            ),
            ("https://github.com.evil.example/x", Hop::DownloadStart),
            ("https://github.com@evil.example/x", Hop::DownloadStart),
            ("https://user@github.com/x", Hop::DownloadStart),
            ("https://evil.example/x", Hop::DownloadRedirect),
            (
                "https://githubusercontent.com.evil.example/x",
                Hop::DownloadRedirect,
            ),
            ("https://evilgithubusercontent.com/x", Hop::DownloadRedirect),
            (
                "http://objects.githubusercontent.com/x",
                Hop::DownloadRedirect,
            ),
            ("https://github.com/x", Hop::Api),
            ("file:///C:/Windows/System32/calc.exe", Hop::DownloadStart),
            ("/relative/only", Hop::DownloadStart),
            ("", Hop::DownloadStart),
            ("http://127.0.0.1:1234/x", Hop::DownloadStart),
        ];
        for (url, hop) in refused {
            assert!(
                !allowed(&g, url, hop),
                "{url} should be refused for {hop:?}"
            );
        }
    }

    #[test]
    fn loopback_policy_is_confined() {
        let t = Updater::loopback_for_tests(5000, "/latest");
        assert!(allowed(&t, "http://127.0.0.1:5000/a", Hop::DownloadStart));
        assert!(!allowed(&t, "http://127.0.0.1:5001/a", Hop::DownloadStart));
        assert!(!allowed(&t, "http://localhost:5000/a", Hop::DownloadStart));
        assert!(!allowed(&t, "https://github.com/a", Hop::DownloadStart));
    }

    #[test]
    fn location_resolution() {
        let base: Uri = "https://github.com/a/b?x=1".parse().unwrap();
        assert_eq!(
            resolve_location(&base, "https://objects.githubusercontent.com/z").unwrap(),
            "https://objects.githubusercontent.com/z"
        );
        assert_eq!(
            resolve_location(&base, "//objects.githubusercontent.com/z").unwrap(),
            "https://objects.githubusercontent.com/z"
        );
        assert_eq!(
            resolve_location(&base, "/c/d").unwrap(),
            "https://github.com/c/d"
        );
        assert!(resolve_location(&base, "c/d").is_err());
    }

    #[test]
    fn hex_and_redact() {
        assert_eq!(to_hex(&[0x00, 0xab, 0x10]), "00ab10");
        assert_eq!(redact("https://h/p?token=secret#f"), "https://h/p");
        assert_eq!(redact("https://h/p"), "https://h/p");
    }
}
