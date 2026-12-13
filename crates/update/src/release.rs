//! Parsing GitHub's `releases/latest` payload and comparing versions. Pure functions, no I/O.

use std::cmp::Ordering;

use semver::Version;
use serde::Deserialize;
use serde_json::Value;

use crate::UpdateError;

/// Where the GUI sends people when the API gave no usable release page.
pub const RELEASES_PAGE: &str = "https://github.com/Kanibal02/video-compressor/releases/latest";

const SETUP_PREFIX: &str = "VideoCompressor-Setup-";

/// A published release that is newer than the running app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: Version,
    /// The git tag as written on GitHub, e.g. `v1.0.0`.
    pub tag: String,
    /// Release title; falls back to the tag when the release has none.
    pub name: String,
    /// Release notes as GitHub-flavoured markdown (may be empty).
    pub notes: String,
    /// The release page on github.com, safe to open in a browser.
    pub html_url: String,
    /// RFC 3339 timestamp, e.g. `2026-10-31T18:38:44Z`.
    pub published_at: Option<String>,
    /// The Windows installer, if the release has one.
    pub installer: Option<InstallerAsset>,
}

/// The `VideoCompressor-Setup-<version>.exe` asset of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerAsset {
    pub name: String,
    /// `browser_download_url`; a github.com URL that redirects to a CDN host.
    pub download_url: String,
    /// Size in bytes as reported by GitHub; the download must match it exactly.
    pub size: u64,
    /// Lowercase hex SHA-256, when GitHub published a `sha256:` digest for the asset.
    pub sha256: Option<String>,
}

/// Result of an update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    /// The newest release is not newer than the running app.
    UpToDate {
        latest: Version,
    },
    Available(ReleaseInfo),
}

/// Parses a version or tag such as `2.0.0`, `v1.2.3-beta.1` or `v1.2`.
///
/// A leading `v`/`V` is ignored, and a missing minor or patch number counts as 0, since
/// hand-written tags like `v1.2` are common. Anything else must be strict semver.
pub fn parse_version(input: &str) -> Result<Version, semver::Error> {
    let trimmed = input.trim();
    let bare = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    match Version::parse(bare) {
        Ok(v) => Ok(v),
        Err(err) => {
            let parts: Vec<&str> = bare.split('.').collect();
            let all_numeric = parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            if all_numeric && parts.len() < 3 {
                let padded = match parts.len() {
                    1 => format!("{bare}.0.0"),
                    _ => format!("{bare}.0"),
                };
                Version::parse(&padded).map_err(|_| err)
            } else {
                Err(err)
            }
        }
    }
}

/// True when `latest` is strictly newer than `current` by semver precedence.
///
/// Build metadata (`+abc`) is ignored, as semver requires; a pre-release sorts before
/// its release (`2.0.0-rc.1 < 2.0.0`).
pub fn is_newer(latest: &Version, current: &Version) -> bool {
    latest.cmp_precedence(current) == Ordering::Greater
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    // Kept as raw values so one malformed asset cannot make the whole release unreadable.
    #[serde(default)]
    assets: Vec<Value>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

/// Parses a `releases/latest` JSON body and compares it with the running version.
pub fn status_from_json(body: &[u8], current: &Version) -> Result<UpdateStatus, UpdateError> {
    let release = parse_release(body)?;
    if is_newer(&release.version, current) {
        Ok(UpdateStatus::Available(release))
    } else {
        Ok(UpdateStatus::UpToDate {
            latest: release.version,
        })
    }
}

/// Parses a `releases/latest` JSON body into a [`ReleaseInfo`].
pub fn parse_release(body: &[u8]) -> Result<ReleaseInfo, UpdateError> {
    let api: ApiRelease = serde_json::from_slice(body)
        .map_err(|e| UpdateError::InvalidResponse(format!("release JSON: {e}")))?;
    let version = parse_version(&api.tag_name).map_err(|e| UpdateError::InvalidReleaseVersion {
        tag: api.tag_name.clone(),
        reason: e.to_string(),
    })?;
    let assets: Vec<ApiAsset> = api
        .assets
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    let installer = select_installer(&assets, &version);
    let html_url = api
        .html_url
        .filter(|u| u.starts_with("https://github.com/"))
        .unwrap_or_else(|| RELEASES_PAGE.to_owned());
    let name = api
        .name
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| api.tag_name.clone());
    Ok(ReleaseInfo {
        version,
        tag: api.tag_name,
        name,
        notes: api.body.unwrap_or_default(),
        html_url,
        published_at: api.published_at,
        installer,
    })
}

/// Picks the `VideoCompressor-Setup-*.exe` asset, preferring the one whose file name
/// carries the release's own version, and skipping assets still being uploaded.
fn select_installer(assets: &[ApiAsset], version: &Version) -> Option<InstallerAsset> {
    let candidates: Vec<&ApiAsset> = assets
        .iter()
        .filter(|a| a.state.as_deref().is_none_or(|s| s == "uploaded"))
        .filter(|a| setup_version_part(&a.name).is_some())
        .collect();
    let exact = candidates.iter().find(|a| {
        setup_version_part(&a.name)
            .and_then(|v| parse_version(v).ok())
            .is_some_and(|v| v.cmp_precedence(version) == Ordering::Equal)
    });
    exact.or(candidates.first()).map(|a| InstallerAsset {
        name: a.name.clone(),
        download_url: a.browser_download_url.clone(),
        size: a.size,
        sha256: a.digest.as_deref().and_then(parse_sha256_digest),
    })
}

/// `VideoCompressor-Setup-1.2.3.exe` -> `1.2.3` (case-insensitive on prefix and extension).
fn setup_version_part(name: &str) -> Option<&str> {
    let head = name.get(..SETUP_PREFIX.len())?;
    if !head.eq_ignore_ascii_case(SETUP_PREFIX) {
        return None;
    }
    let rest = &name[SETUP_PREFIX.len()..];
    let ext_at = rest.len().checked_sub(4)?;
    let ext = rest.get(ext_at..)?;
    if !ext.eq_ignore_ascii_case(".exe") {
        return None;
    }
    let version = &rest[..ext_at];
    (!version.is_empty()).then_some(version)
}

/// GitHub publishes asset digests as `sha256:<64 hex>`. Other algorithms or malformed
/// values yield `None`, i.e. "cannot verify", which only skips the hash check; the size
/// check still applies.
fn parse_sha256_digest(digest: &str) -> Option<String> {
    let hex = digest.trim().strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATEST: &[u8] = include_bytes!("../tests/fixtures/releases_latest_v1.0.0.json");

    fn v(s: &str) -> Version {
        parse_version(s).unwrap()
    }

    #[test]
    fn parses_real_payload() {
        let r = parse_release(LATEST).unwrap();
        assert_eq!(r.version, Version::new(1, 0, 0));
        assert_eq!(r.tag, "v1.0.0");
        assert_eq!(r.name, "Video Compressor v1.0.0");
        assert_eq!(
            r.html_url,
            "https://github.com/Kanibal02/video-compressor/releases/tag/v1.0.0"
        );
        assert_eq!(r.published_at.as_deref(), Some("2026-10-31T18:38:44Z"));
        assert!(r.notes.starts_with("Compress videos to an exact file size"));
        assert!(r.notes.contains("## Checksum"));
        let asset = r.installer.unwrap();
        assert_eq!(asset.name, "VideoCompressor-Setup-1.0.0.exe");
        assert_eq!(
            asset.download_url,
            "https://github.com/Kanibal02/video-compressor/releases/download/v1.0.0/VideoCompressor-Setup-1.0.0.exe"
        );
        assert_eq!(asset.size, 111_048_282);
        assert_eq!(
            asset.sha256.as_deref(),
            Some("95b0326ce8d2309359ae1ecd6de1e4bffe0567175556cc6be4532bbb3be2de93")
        );
    }

    #[test]
    fn status_against_real_payload() {
        assert_eq!(
            status_from_json(LATEST, &v("2.0.0")).unwrap(),
            UpdateStatus::UpToDate {
                latest: Version::new(1, 0, 0)
            }
        );
        assert!(matches!(
            status_from_json(LATEST, &v("1.0.0")).unwrap(),
            UpdateStatus::UpToDate { .. }
        ));
        assert!(matches!(
            status_from_json(LATEST, &v("0.9.0")).unwrap(),
            UpdateStatus::Available(_)
        ));
        assert!(matches!(
            status_from_json(LATEST, &v("1.0.0-rc.1")).unwrap(),
            UpdateStatus::Available(_)
        ));
    }

    #[test]
    fn minimal_and_null_fields() {
        let r = parse_release(br#"{"tag_name":"v3.1.0","name":null,"body":null,"html_url":null}"#)
            .unwrap();
        assert_eq!(r.name, "v3.1.0");
        assert_eq!(r.notes, "");
        assert_eq!(r.html_url, RELEASES_PAGE);
        assert_eq!(r.installer, None);
        assert_eq!(r.published_at, None);
    }

    #[test]
    fn rejects_garbage_and_bad_tags() {
        for body in [
            &b"<html>oops</html>"[..],
            b"",
            b"[]",
            b"{}",
            b"{\"tag_name\": 5}",
            b"null",
        ] {
            assert!(
                matches!(parse_release(body), Err(UpdateError::InvalidResponse(_))),
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
        for tag in ["latest", "v1.x", "", "1.0.0.0", "release-2"] {
            let body = format!(r#"{{"tag_name":"{tag}"}}"#);
            assert!(
                matches!(
                    parse_release(body.as_bytes()),
                    Err(UpdateError::InvalidReleaseVersion { .. })
                ),
                "{tag}"
            );
        }
    }

    #[test]
    fn rejects_non_github_release_page() {
        let r =
            parse_release(br#"{"tag_name":"1.0.0","html_url":"https://evil.example/x"}"#).unwrap();
        assert_eq!(r.html_url, RELEASES_PAGE);
        let r = parse_release(br#"{"tag_name":"1.0.0","html_url":"http://github.com/x"}"#).unwrap();
        assert_eq!(r.html_url, RELEASES_PAGE);
    }

    fn asset_json(name: &str, extra: &str) -> String {
        format!(
            r#"{{"name":"{name}","browser_download_url":"https://github.com/o/r/releases/download/t/{name}","size":10{extra}}}"#
        )
    }

    fn release_with(tag: &str, assets: &[String]) -> ReleaseInfo {
        let body = format!(r#"{{"tag_name":"{tag}","assets":[{}]}}"#, assets.join(","));
        parse_release(body.as_bytes()).unwrap()
    }

    #[test]
    fn asset_selection() {
        let r = release_with(
            "v1.2.0",
            &[
                asset_json("checksums.txt", ""),
                asset_json("VideoCompressor-Setup-1.1.0.exe", ""),
                asset_json(
                    "VideoCompressor-Setup-1.2.0.exe",
                    r#","digest":"sha256:AB""#,
                ),
                asset_json("VideoCompressor-1.2.0-portable.zip", ""),
            ],
        );
        let a = r.installer.unwrap();
        assert_eq!(a.name, "VideoCompressor-Setup-1.2.0.exe");
        // Malformed digest: no hash to verify against.
        assert_eq!(a.sha256, None);

        // No exact version match: fall back to the first Setup exe.
        let r = release_with(
            "v1.3.0",
            &[
                asset_json("notes.md", ""),
                asset_json("videocompressor-setup-1.3.0-hotfix.EXE", ""),
            ],
        );
        assert_eq!(
            r.installer.unwrap().name,
            "videocompressor-setup-1.3.0-hotfix.EXE"
        );

        // Half-uploaded assets, malformed entries and other files are skipped.
        let r = release_with(
            "v1.4.0",
            &[
                asset_json("VideoCompressor-Setup-1.4.0.exe", r#","state":"starter""#),
                r#"{"name":"VideoCompressor-Setup-1.4.0.exe","size":"big"}"#.to_owned(),
                "42".to_owned(),
                asset_json("VideoCompressor-Setup-.exe", ""),
                asset_json("VideoCompressor-Setup-1.4.0.msi", ""),
                asset_json("Other-Setup-1.4.0.exe", ""),
            ],
        );
        assert_eq!(r.installer, None);

        let r = release_with(
            "v1.5.0",
            &[asset_json(
                "VideoCompressor-Setup-1.5.0.exe",
                &format!(
                    r#","state":"uploaded","digest":"sha256:{}""#,
                    "A1".repeat(32)
                ),
            )],
        );
        assert_eq!(r.installer.unwrap().sha256, Some("a1".repeat(32)));

        let r = release_with(
            "v1.6.0",
            &[asset_json(
                "VideoCompressor-Setup-1.6.0.exe",
                &format!(r#","digest":"sha512:{}""#, "a".repeat(128)),
            )],
        );
        assert_eq!(r.installer.unwrap().sha256, None);
    }

    #[test]
    fn version_parsing() {
        assert_eq!(v("v1.2.3"), Version::new(1, 2, 3));
        assert_eq!(v("V1.2.3"), Version::new(1, 2, 3));
        assert_eq!(v(" 2.0.0 "), Version::new(2, 0, 0));
        assert_eq!(v("v1.2"), Version::new(1, 2, 0));
        assert_eq!(v("3"), Version::new(3, 0, 0));
        assert_eq!(v("1.0.0-beta.2").pre.as_str(), "beta.2");
        for bad in [
            "", "v", "vv1.0.0", "1.0.x", "1..0", "1.2-beta", "one", "1.0.0.0", "-1.0.0",
        ] {
            assert!(parse_version(bad).is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn version_comparison_table() {
        // (latest, current, latest is an update)
        let table = [
            ("v1.0.0", "0.9.0", true),
            ("v1.0.0", "1.0.0", false),
            ("v1.0.0", "2.0.0", false),
            ("v1.0.1", "1.0.0", true),
            ("v1.10.0", "1.9.0", true),
            ("v2.0.0", "2.0.0-rc.1", true),
            ("v2.0.0-rc.1", "2.0.0", false),
            ("v2.0.0-rc.2", "2.0.0-rc.1", true),
            ("v2.0.0-rc.10", "2.0.0-rc.9", true),
            ("v2.0.0-beta", "2.0.0-alpha", true),
            ("v2.0.0-alpha.1", "2.0.0-alpha", true),
            ("v2.0.0-1", "2.0.0-alpha", false),
            ("v1.0.0+build.5", "1.0.0", false),
            ("v1.0.0", "1.0.0+build.5", false),
            ("v1.1", "1.0.9", true),
        ];
        for (latest, current, expected) in table {
            assert_eq!(
                is_newer(&v(latest), &v(current)),
                expected,
                "{latest} vs {current}"
            );
        }
    }
}
