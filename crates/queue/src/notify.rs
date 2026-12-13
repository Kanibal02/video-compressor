//! Wake-up callback delivery: status changes go out at once, progress at most ~10 times a
//! second, always from a dedicated thread and never while the queue's lock is held.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Called (from a background thread) whenever the queue changed. Keep it cheap and
/// non-blocking, e.g. "request a repaint" or "send a message to the UI thread".
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// Progress-only changes are coalesced to one call per this interval.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pending {
    None,
    Progress,
    Now,
}

struct State {
    pending: Pending,
    stopped: bool,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Only plain flags live here, so a poisoned lock is still consistent.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Handle to the delivery thread; does nothing when there is no callback.
pub(crate) struct Notifier {
    inner: Option<Arc<Inner>>,
}

impl Notifier {
    pub fn new(callback: Option<Notify>) -> Self {
        let Some(callback) = callback else {
            return Self { inner: None };
        };
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                pending: Pending::None,
                stopped: false,
            }),
            cv: Condvar::new(),
        });
        let worker = Arc::clone(&inner);
        let spawned = thread::Builder::new()
            .name("vidcomp-notify".into())
            .spawn(move || deliver(&worker, &callback));
        // Without the thread the UI just isn't woken; the queue itself keeps working.
        Self {
            inner: spawned.ok().map(|_| inner),
        }
    }

    /// Something visible changed (status, new row...): call back as soon as possible.
    pub fn now(&self) {
        self.request(Pending::Now);
    }

    /// Only progress numbers changed: call back within the throttle interval.
    pub fn progress(&self) {
        self.request(Pending::Progress);
    }

    fn request(&self, kind: Pending) {
        if let Some(inner) = &self.inner {
            let mut st = inner.lock();
            if kind > st.pending {
                st.pending = kind;
                inner.cv.notify_one();
            }
        }
    }

    /// Stops calling back. Doesn't wait: the callback may be running right now and could be
    /// waiting on the very thread that is shutting the queue down.
    pub fn stop(&self) {
        if let Some(inner) = &self.inner {
            inner.lock().stopped = true;
            inner.cv.notify_one();
        }
    }
}

fn deliver(inner: &Inner, callback: &Notify) {
    let mut last: Option<Instant> = None;
    loop {
        let mut st = inner.lock();
        while st.pending == Pending::None && !st.stopped {
            st = inner.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(last) = last {
            let due = last + PROGRESS_INTERVAL;
            loop {
                let now = Instant::now();
                if st.pending != Pending::Progress || st.stopped || now >= due {
                    break;
                }
                st = inner
                    .cv
                    .wait_timeout(st, due - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        if st.stopped {
            return;
        }
        st.pending = Pending::None;
        drop(st);
        callback();
        last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn progress_is_throttled_and_status_is_not() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let n = Notifier::new(Some(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        })));
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(500) {
            n.progress();
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(150));
        let progress_calls = calls.load(Ordering::SeqCst);
        // ~5 expected (one per 100 ms, plus the trailing one).
        assert!((3..=8).contains(&progress_calls), "{progress_calls}");

        n.now();
        thread::sleep(Duration::from_millis(30));
        assert_eq!(calls.load(Ordering::SeqCst), progress_calls + 1);
        n.stop();
    }
}
