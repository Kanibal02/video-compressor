use std::fmt;

/// Result alias used by every fallible function in this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong in the shell layer.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The crate was built for a platform other than Windows.
    Unsupported,
    /// An argument was rejected before any system call was made: a relative path, an empty
    /// file list, a URL that is not http(s), an app id with characters a kernel object name
    /// cannot hold, and so on.
    InvalidInput(String),
    /// A Windows API call failed. `code` is the HRESULT (Win32 errors are wrapped as
    /// `0x8007xxxx`), `message` is the system's text for it.
    Os {
        call: &'static str,
        code: i32,
        message: String,
    },
    /// A std I/O operation failed (spawning the listener thread, removing a shortcut file).
    Io(std::io::Error),
    /// Another instance owns the single-instance lock but did not take our paths before the
    /// deadline. The caller should start normally rather than lose the files.
    NotResponding,
    /// The running instance received the message and refused it as malformed.
    Rejected,
    /// The pipe that answered is not served by a process of this user in this session
    /// (someone squatting the name). Nothing was sent to it.
    Untrusted,
}

impl Error {
    /// Shorthand for [`Error::InvalidInput`].
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidInput(msg.into())
    }

    #[cfg(windows)]
    pub(crate) fn os(call: &'static str, err: windows::core::Error) -> Self {
        Self::Os {
            call,
            code: err.code().0,
            message: err.message(),
        }
    }

    /// Builds an [`Error::Os`] from the calling thread's last-error value, for APIs that report
    /// failure through a sentinel return value instead of a `Result`.
    #[cfg(windows)]
    pub(crate) fn last_os(call: &'static str) -> Self {
        Self::os(call, windows::core::Error::from_thread())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("only supported on Windows"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Os {
                call,
                code,
                message,
            } => {
                // HRESULTs are conventionally shown as unsigned hex.
                let code = *code as u32;
                let message = message.trim();
                if message.is_empty() {
                    write!(f, "{call} failed (0x{code:08X})")
                } else {
                    write!(f, "{call} failed (0x{code:08X}): {message}")
                }
            }
            Self::Io(err) => err.fmt(f),
            Self::NotResponding => {
                f.write_str("another instance is running but did not accept the files in time")
            }
            Self::Rejected => f.write_str("the running instance rejected the message"),
            Self::Untrusted => {
                f.write_str("the single-instance pipe is not owned by this user and session")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
