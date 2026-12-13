use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Everything that can go wrong while checking for, downloading or starting an update.
///
/// The `Display` text is written for end users and can be shown in the GUI as-is.
#[derive(Debug)]
#[non_exhaustive]
pub enum UpdateError {
    /// DNS, connect, TLS, timeout or a connection dropped mid-transfer.
    Network(Box<dyn std::error::Error + Send + Sync>),
    /// GitHub's API rate limit (60 requests/hour per IP when unauthenticated) is used up.
    RateLimited {
        /// When the limit resets, as Unix seconds, if GitHub said so.
        reset_at_unix: Option<u64>,
    },
    /// The repository has no published (non-draft, non-pre-release) release yet.
    NoReleases,
    /// Any other unexpected HTTP status.
    HttpStatus(u16),
    /// The server answered, but not with something we understand.
    InvalidResponse(String),
    /// The version string of the running app does not parse as semver.
    InvalidCurrentVersion { input: String, reason: String },
    /// The release tag does not parse as semver, so it cannot be compared.
    InvalidReleaseVersion { tag: String, reason: String },
    /// A download URL or redirect pointed somewhere other than GitHub over https.
    DisallowedUrl(String),
    /// The asset metadata cannot be downloaded safely (empty name, zero size, ...).
    InvalidAsset(String),
    /// The download was not exactly the size the API announced.
    SizeMismatch { expected: u64, actual: u64 },
    /// The downloaded file's SHA-256 differs from the digest GitHub published.
    ChecksumMismatch { expected: String, actual: String },
    /// The cancel flag was raised.
    Cancelled,
    /// A local file operation failed.
    Io { path: PathBuf, source: io::Error },
    /// The installer could not be started.
    Launch(io::Error),
}

impl UpdateError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub(crate) fn network(err: ureq::Error) -> Self {
        Self::Network(Box::new(err))
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(e) => write!(f, "could not reach GitHub: {e}"),
            Self::RateLimited { reset_at_unix } => {
                f.write_str("GitHub's update-check limit was reached")?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                match reset_at_unix {
                    Some(reset) if *reset > now => {
                        let minutes = (reset - now).div_ceil(60);
                        let unit = if minutes == 1 { "minute" } else { "minutes" };
                        write!(f, "; try again in {minutes} {unit}")
                    }
                    _ => f.write_str("; try again later"),
                }
            }
            Self::NoReleases => f.write_str("no releases have been published yet"),
            Self::HttpStatus(code) => write!(f, "GitHub answered with HTTP status {code}"),
            Self::InvalidResponse(why) => write!(f, "unexpected reply from GitHub: {why}"),
            Self::InvalidCurrentVersion { input, reason } => {
                write!(f, "the app's version \"{input}\" is not valid: {reason}")
            }
            Self::InvalidReleaseVersion { tag, reason } => {
                write!(
                    f,
                    "the latest release tag \"{tag}\" is not a valid version: {reason}"
                )
            }
            Self::DisallowedUrl(url) => write!(f, "refusing to download from {url}"),
            Self::InvalidAsset(why) => write!(f, "the release's installer is unusable: {why}"),
            Self::SizeMismatch { expected, actual } => write!(
                f,
                "the download has the wrong size ({actual} bytes, expected {expected})"
            ),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "the download is corrupt: SHA-256 is {actual}, expected {expected}"
            ),
            Self::Cancelled => f.write_str("the download was cancelled"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Launch(e) => write!(f, "could not start the installer: {e}"),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Network(e) => Some(e.as_ref()),
            Self::Io { source, .. } | Self::Launch(source) => Some(source),
            _ => None,
        }
    }
}
