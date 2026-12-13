use std::fmt;
use std::io;

/// Everything the engine can fail with. [`Error::Cancelled`] is not a failure: it means a
/// [`crate::CancelToken`] stopped the work.
#[derive(Debug)]
pub enum Error {
    /// ffmpeg/ffprobe reported an error or the input is unusable. The text is user-facing
    /// (usually the tail of ffmpeg's error output), like Python's `EncodeError`.
    Encode(String),
    /// The job was cancelled through a [`crate::CancelToken`].
    Cancelled,
    /// A helper process did not finish within its time limit.
    Timeout { program: String, seconds: u64 },
    /// A trim time that [`crate::parse_time`] could not read; holds the original text.
    BadTime(String),
    /// Starting a process or a file operation failed.
    Io(io::Error),
}

impl Error {
    /// True for [`Error::Cancelled`].
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Encode(msg) => f.write_str(msg),
            Error::Cancelled => f.write_str("Cancelled"),
            Error::Timeout { program, seconds } => {
                write!(f, "{program} timed out after {seconds} seconds")
            }
            Error::BadTime(text) => write!(f, "Bad time: {}", crate::pyfmt::py_repr(text)),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// Result alias used across the engine.
pub type Result<T, E = Error> = std::result::Result<T, E>;
