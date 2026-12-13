//! Single instance with file forwarding.
//!
//! The first launch becomes the *primary*: it owns a per-user, per-session named mutex and
//! serves a named pipe from a background thread. Every later launch (Explorer's "Send to"
//! starts one process per selection, sometimes several at once) finds the mutex taken, sends
//! its absolute paths over the pipe, waits for the primary's acknowledgement and exits.
//!
//! - The mutex lives in the session-private `Local\` namespace and its name carries the user
//!   SID; the pipe name carries both the SID and the session id, so other users and other
//!   sessions never meet.
//! - The pipe's DACL grants access to the current user only and remote clients are refused.
//!   A secondary also checks that the pipe server runs as the same user in the same session
//!   before sending anything, and connects with identification-only impersonation rights.
//! - A primary that crashes releases both objects with its process (an abandoned mutex is
//!   taken over), so it never blocks later launches. Races between simultaneous launches are
//!   settled by the mutex; the losers retry until the winner's pipe is up.
//! - Messages are length-checked ([`MAX_MESSAGE_BYTES`]), every path must be absolute, and
//!   anything malformed is answered with a refusal and dropped.

#[cfg(windows)]
mod pipe;
#[cfg(windows)]
mod protocol;

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::{Error, Result};

#[cfg(windows)]
pub use protocol::MAX_MESSAGE_BYTES;
/// Largest message the primary reads (see the Windows implementation).
#[cfg(not(windows))]
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// Outcome of [`acquire`].
#[derive(Debug)]
pub enum Startup {
    /// This process is the primary instance. Keep the [`Instance`] alive for as long as the
    /// app runs; dropping it lets the next launch become primary.
    Primary(Instance),
    /// The paths were handed to the already running instance, which has also been allowed to
    /// bring itself to the foreground. This process should exit.
    Forwarded,
}

/// The primary instance's end of the pipe.
///
/// Each forwarded launch arrives as one `Vec<PathBuf>` of absolute paths. An empty vector is
/// still a launch: the user started the app again, so it should come to the front
/// (see [`crate::bring_to_front`]).
pub struct Instance {
    // Declared first so it drops first: the listener stops (and stops acknowledging launches)
    // before the receiver goes away, so no launch is acknowledged and then lost.
    #[cfg(windows)]
    _server: pipe::Server,
    rx: Receiver<Vec<PathBuf>>,
    notify: Arc<Notify>,
}

impl std::fmt::Debug for Instance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Instance").finish_non_exhaustive()
    }
}

impl Instance {
    /// The next forwarded launch, if one is waiting.
    pub fn try_recv(&self) -> Option<Vec<PathBuf>> {
        self.rx.try_recv().ok()
    }

    /// Waits up to `timeout` for the next forwarded launch.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Vec<PathBuf>> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// Every forwarded launch waiting right now, without blocking.
    pub fn drain(&self) -> impl Iterator<Item = Vec<PathBuf>> + '_ {
        self.rx.try_iter()
    }

    /// Registers a callback run on the listener thread right after each launch is queued,
    /// typically `move || egui_ctx.request_repaint()` so an idle UI wakes up and drains the
    /// queue. Replaces any previous callback. Keep it short: the next launch waits for it.
    pub fn set_notify(&self, callback: impl Fn() + Send + 'static) {
        *self.notify.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(callback));
    }
}

/// Wake-up callback shared with the listener thread.
#[derive(Default)]
struct Notify(Mutex<Option<Box<dyn Fn() + Send>>>);

impl Notify {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn fire(&self) {
        let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(callback) = guard.as_ref() {
            callback();
        }
    }
}

/// Becomes the primary instance of `app_id`, or forwards `paths` to the one already running.
///
/// `app_id` names the kernel objects: 1-64 characters from `A-Z a-z 0-9 . _ -`; use the same
/// value in every build that should share one window (for example
/// [`crate::APP_USER_MODEL_ID`]). Relative `paths` are made absolute against the current
/// directory first; they are not checked for existence (the receiving app decides what to do
/// with missing files). An empty list still asks the primary to come to the front.
///
/// Blocks for at most about five seconds while another launch is starting up or a busy
/// primary drains its queue; [`Error::NotResponding`] means a primary exists but never took
/// the paths. On any error the caller should simply start normally (as a standalone window)
/// rather than drop the user's files.
pub fn acquire(app_id: &str, paths: &[PathBuf]) -> Result<Startup> {
    validate_app_id(app_id)?;
    let absolute = paths
        .iter()
        .map(|p| {
            std::path::absolute(p)
                .map_err(|e| Error::invalid(format!("cannot resolve {}: {e}", p.display())))
        })
        .collect::<Result<Vec<_>>>()?;
    imp::acquire(app_id, &absolute)
}

fn validate_app_id(app_id: &str) -> Result<()> {
    let ok = (1..=64).contains(&app_id.len())
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(Error::invalid(format!(
            "app id must be 1-64 characters of A-Z a-z 0-9 . _ - (got {app_id:?})"
        )))
    }
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    use super::{Instance, Startup, pipe};
    use crate::Result;

    pub(super) fn acquire(app_id: &str, paths: &[PathBuf]) -> Result<Startup> {
        match pipe::acquire(app_id, paths)? {
            pipe::Acquired::Primary { server, rx, notify } => Ok(Startup::Primary(Instance {
                rx,
                notify,
                _server: server,
            })),
            pipe::Acquired::Forwarded => Ok(Startup::Forwarded),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::PathBuf;

    use super::Startup;
    use crate::{Error, Result};

    pub(super) fn acquire(_app_id: &str, _paths: &[PathBuf]) -> Result<Startup> {
        Err(Error::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_validation() {
        assert!(validate_app_id("kanibals.videocompressor").is_ok());
        assert!(validate_app_id("a-b_c.1").is_ok());
        assert!(validate_app_id("").is_err());
        assert!(validate_app_id(&"a".repeat(65)).is_err());
        assert!(validate_app_id(r"Global\evil").is_err());
        assert!(validate_app_id("has space").is_err());
        assert!(validate_app_id("ünïcode").is_err());
    }
}
