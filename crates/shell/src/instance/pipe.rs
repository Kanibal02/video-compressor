//! Windows implementation of the single-instance lock and the forwarding pipe.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED_0, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE, PIPE_WAIT,
    SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, GetCurrentProcessId, INFINITE, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, ReleaseMutex, ResetEvent, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows::core::HSTRING;

use super::Notify;
use super::protocol::{self, ACK, MAX_MESSAGE_BYTES, NAK};
use crate::win::{LocalMem, OwnedHandle, is_win32, process_user_sid};
use crate::{Error, Result};

/// How long [`acquire`] keeps retrying while another launch holds the lock.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause between attempts; short because several "Send to" processes usually start together.
const RETRY_DELAY: Duration = Duration::from_millis(15);
/// Server side: a connected client must deliver its message within this time.
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Server side: time to hand over the reply and to wait for the client to hang up.
const SERVER_REPLY_TIMEOUT: Duration = Duration::from_secs(1);
/// Client side: time to write the message and to get the reply. Longer than the server's
/// budget so a healthy primary always answers first.
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Kernel object names derived from the app id, the user and the session.
struct Names {
    pipe: String,
    mutex: String,
    sid: String,
    session: u32,
}

impl Names {
    fn new(app_id: &str) -> Result<Self> {
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
        let sid = process_user_sid(unsafe { GetCurrentProcess() })?;
        let session = session_of(current_pid())?;
        Ok(Self {
            pipe: format!(r"\\.\pipe\{app_id}-{session}-{sid}"),
            mutex: format!(r"Local\{app_id}-{sid}"),
            sid,
            session,
        })
    }
}

pub(super) enum Acquired {
    Primary {
        server: Server,
        rx: Receiver<Vec<PathBuf>>,
        notify: Arc<Notify>,
    },
    Forwarded,
}

pub(super) fn acquire(app_id: &str, paths: &[PathBuf]) -> Result<Acquired> {
    let message = protocol::encode(paths)?;
    let names = Arc::new(Names::new(app_id)?);
    let deadline = Instant::now() + ACQUIRE_TIMEOUT;
    loop {
        if let Some(primary) = try_primary(&names)? {
            return Ok(primary);
        }
        match forward(&names, &message) {
            Ok(()) => return Ok(Acquired::Forwarded),
            Err(Attempt::Retry) => {}
            Err(Attempt::Fail(err)) => return Err(err),
        }
        if Instant::now() >= deadline {
            return Err(Error::NotResponding);
        }
        thread::sleep(RETRY_DELAY);
    }
}

/// Owns the listener thread. Dropping it stops the thread, which closes the pipe and then
/// releases the mutex, in that order, so a launch that sees the mutex free never finds a stale
/// pipe.
pub(super) struct Server {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // SAFETY: the event handle is alive (we hold an Arc to it).
        if unsafe { SetEvent(self.stop.raw()) }.is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
        // If SetEvent failed the thread is left running: joining would hang the app's exit,
        // and process exit cleans up the handles anyway.
    }
}

/// Tries to take the mutex. Ownership of a Win32 mutex belongs to a thread, so the listener
/// thread itself takes it and keeps it for its whole life; we just wait for its verdict.
fn try_primary(names: &Arc<Names>) -> Result<Option<Acquired>> {
    let stop = Arc::new(new_event()?);
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (tx, rx) = mpsc::channel();
    let notify = Arc::new(Notify::default());
    let thread = thread::Builder::new()
        .name("vidcomp-single-instance".into())
        .spawn({
            let names = Arc::clone(names);
            let stop = Arc::clone(&stop);
            let notify = Arc::clone(&notify);
            move || listener(&names, &stop, &ready_tx, &tx, &notify)
        })?;
    match ready_rx.recv() {
        Ok(Ok(true)) => Ok(Some(Acquired::Primary {
            server: Server {
                stop,
                thread: Some(thread),
            },
            rx,
            notify,
        })),
        Ok(Ok(false)) => {
            let _ = thread.join();
            Ok(None)
        }
        Ok(Err(err)) => {
            let _ = thread.join();
            Err(err)
        }
        Err(_) => {
            let _ = thread.join();
            Err(Error::Io(std::io::Error::other(
                "single-instance listener thread exited unexpectedly",
            )))
        }
    }
}

fn listener(
    names: &Names,
    stop: &OwnedHandle,
    ready: &SyncSender<Result<bool>>,
    tx: &Sender<Vec<PathBuf>>,
    notify: &Notify,
) {
    // SAFETY: the name is a valid string; the handle is closed by OwnedHandle.
    let mutex = match unsafe { CreateMutexW(None, false, &HSTRING::from(&names.mutex)) } {
        Ok(handle) => OwnedHandle::new(handle),
        Err(err) => {
            let _ = ready.send(Err(Error::os("CreateMutexW", err)));
            return;
        }
    };
    // SAFETY: valid handle; a zero timeout only polls.
    let wait = unsafe { WaitForSingleObject(mutex.raw(), 0) };
    // WAIT_ABANDONED: the previous owner died without releasing; the mutex is now ours.
    if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED_0 {
        let _ = ready.send(Ok(false));
        return;
    }
    let _owned = MutexOwnership(&mutex);

    let pipe = match create_pipe(names) {
        Ok(pipe) => pipe,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    let event = match new_event() {
        Ok(event) => event,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    if ready.send(Ok(true)).is_err() {
        return;
    }
    serve(&pipe, &event, stop, tx, notify);
    // Locals drop in reverse order: event, pipe, then the mutex is released and closed.
}

/// Releases the mutex on drop; must be dropped on the thread that acquired it.
struct MutexOwnership<'a>(&'a OwnedHandle);

impl Drop for MutexOwnership<'_> {
    fn drop(&mut self) {
        // SAFETY: this thread owns the mutex (acquired in `listener`).
        let _ = unsafe { ReleaseMutex(self.0.raw()) };
    }
}

/// Creates the single pipe instance. One instance is enough (clients queue on
/// `ERROR_PIPE_BUSY`) and keeps the name alive between clients because the handle is only
/// disconnected, never closed. `FILE_FLAG_FIRST_PIPE_INSTANCE` fails if anyone else already
/// created the name.
fn create_pipe(names: &Names) -> Result<OwnedHandle> {
    // Protected DACL: generic all for this user's SID, nobody else (not even read access for
    // Everyone, which the default pipe DACL would grant).
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;{})", names.sid));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: valid string and out pointer; the descriptor is freed by LocalMem.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(|e| Error::os("ConvertStringSecurityDescriptorToSecurityDescriptorW", e))?;
    let _descriptor = LocalMem(descriptor.0);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: valid name and security attributes that outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(&names.pipe),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            64,
            MAX_MESSAGE_BYTES as u32,
            0,
            Some(&attributes),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os("CreateNamedPipeW"));
    }
    Ok(OwnedHandle::new(handle))
}

fn serve(
    pipe: &OwnedHandle,
    event: &OwnedHandle,
    stop: &OwnedHandle,
    tx: &Sender<Vec<PathBuf>>,
    notify: &Notify,
) {
    let mut buf = vec![0u8; MAX_MESSAGE_BYTES];
    loop {
        let connected = overlapped(pipe.raw(), event.raw(), Some(stop.raw()), None, |ov| {
            // SAFETY: `ov` points to an OVERLAPPED that `overlapped` keeps alive until the
            // operation has completed.
            unsafe { ConnectNamedPipe(pipe.raw(), Some(ov)) }
        });
        match connected {
            Ok(Wait::Done(_)) => handle_client(pipe, event, stop, &mut buf, tx, notify),
            Err(err) if is_win32(&err, ERROR_PIPE_CONNECTED) => {
                handle_client(pipe, event, stop, &mut buf, tx, notify);
            }
            Ok(Wait::Stopped) => return,
            // Typically ERROR_NO_DATA: the client connected and left before we looked. Pause
            // briefly so an unexpected persistent error cannot spin the CPU.
            Ok(Wait::TimedOut) | Err(_) => {
                if stopped_within(stop, Duration::from_millis(10)) {
                    return;
                }
            }
        }
        // SAFETY: valid pipe handle; disconnecting an idle instance is harmless.
        let _ = unsafe { DisconnectNamedPipe(pipe.raw()) };
        if stopped_within(stop, Duration::ZERO) {
            return;
        }
    }
}

fn handle_client(
    pipe: &OwnedHandle,
    event: &OwnedHandle,
    stop: &OwnedHandle,
    buf: &mut [u8],
    tx: &Sender<Vec<PathBuf>>,
    notify: &Notify,
) {
    let read = overlapped(
        pipe.raw(),
        event.raw(),
        Some(stop.raw()),
        Some(SERVER_READ_TIMEOUT),
        |ov| {
            // SAFETY: `buf` outlives the operation because `overlapped` waits for completion
            // (or cancellation) before returning.
            unsafe { ReadFile(pipe.raw(), Some(&mut *buf), None, Some(ov)) }
        },
    );
    let reply = match read {
        Ok(Wait::Done(len)) => match buf.get(..len as usize).and_then(protocol::decode) {
            Some(paths) => {
                // The receiver only disappears while the Instance is being dropped.
                let _ = tx.send(paths);
                notify.fire();
                ACK
            }
            None => NAK,
        },
        // Larger than MAX_MESSAGE_BYTES: refuse without reading the rest.
        Err(err) if is_win32(&err, ERROR_MORE_DATA) => NAK,
        // Silent, vanished or stopped: nothing to answer.
        Ok(Wait::TimedOut | Wait::Stopped) | Err(_) => return,
    };
    let written = overlapped(
        pipe.raw(),
        event.raw(),
        Some(stop.raw()),
        Some(SERVER_REPLY_TIMEOUT),
        |ov| {
            // SAFETY: the static one-byte reply outlives the operation.
            unsafe { WriteFile(pipe.raw(), Some(reply_bytes(reply)), None, Some(ov)) }
        },
    );
    if matches!(written, Ok(Wait::Done(1))) {
        // Disconnecting discards data the client has not read yet, so wait for the client to
        // hang up (its read then fails with ERROR_BROKEN_PIPE) before the caller disconnects.
        let mut sink = [0u8; 1];
        let _ = overlapped(
            pipe.raw(),
            event.raw(),
            Some(stop.raw()),
            Some(SERVER_REPLY_TIMEOUT),
            |ov| {
                // SAFETY: `sink` outlives the operation (see above).
                unsafe { ReadFile(pipe.raw(), Some(&mut sink), None, Some(ov)) }
            },
        );
    }
}

fn reply_bytes(reply: u8) -> &'static [u8] {
    if reply == ACK { &[ACK] } else { &[NAK] }
}

/// Why a forwarding attempt did not complete.
enum Attempt {
    /// Transient: no primary pipe yet, pipe busy, primary shutting down. Try again.
    Retry,
    /// Permanent: retrying cannot help.
    Fail(Error),
}

fn forward(names: &Names, message: &[u8]) -> std::result::Result<(), Attempt> {
    let name = HSTRING::from(&names.pipe);
    // SECURITY_IDENTIFICATION: whoever serves the pipe may identify us but never impersonate
    // us, which matters if the name was squatted.
    // SAFETY: valid name; the handle is closed by OwnedHandle.
    let opened = unsafe {
        CreateFileW(
            &name,
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    };
    let pipe = match opened {
        Ok(handle) => OwnedHandle::new(handle),
        Err(err) if is_win32(&err, ERROR_PIPE_BUSY) => {
            // Another launch is talking to the primary; wait for the instance to free up.
            // SAFETY: valid name.
            let _ = unsafe { WaitNamedPipeW(&name, 250) };
            return Err(Attempt::Retry);
        }
        // Not found (primary still starting, or just exited) and anything else transient.
        // Access denied also lands here: the deadline turns a persistent failure into
        // NotResponding instead of guessing.
        Err(_) => return Err(Attempt::Retry),
    };

    let server_pid = trusted_server(&pipe, names).map_err(Attempt::Fail)?;
    let mode = PIPE_READMODE_MESSAGE;
    // SAFETY: valid handle and a pointer to a local that outlives the call.
    unsafe { SetNamedPipeHandleState(pipe.raw(), Some(&mode), None, None) }
        .map_err(|_| Attempt::Retry)?;
    // Our launch usually has the foreground right (Explorer just started us); pass it on so
    // the primary may raise its window. Harmless when we do not have it.
    // SAFETY: plain call.
    let _ = unsafe { AllowSetForegroundWindow(server_pid) };

    match exchange(&pipe, message, CLIENT_IO_TIMEOUT) {
        Ok(Some(ACK)) => Ok(()),
        Ok(Some(_)) => Err(Attempt::Fail(Error::Rejected)),
        Ok(None) | Err(_) => Err(Attempt::Retry),
    }
}

/// Sends `message` on a connected client pipe and returns the one-byte reply, or `None` if the
/// server did not answer in time.
fn exchange(
    pipe: &OwnedHandle,
    message: &[u8],
    timeout: Duration,
) -> windows::core::Result<Option<u8>> {
    let event = new_event().map_err(|_| windows::core::Error::from_thread())?;
    let written = overlapped(pipe.raw(), event.raw(), None, Some(timeout), |ov| {
        // SAFETY: `message` outlives the operation because `overlapped` waits for it.
        unsafe { WriteFile(pipe.raw(), Some(message), None, Some(ov)) }
    })?;
    if !matches!(written, Wait::Done(n) if n as usize == message.len()) {
        return Ok(None);
    }
    let mut reply = [0u8; 1];
    let read = overlapped(pipe.raw(), event.raw(), None, Some(timeout), |ov| {
        // SAFETY: `reply` outlives the operation (see above).
        unsafe { ReadFile(pipe.raw(), Some(&mut reply), None, Some(ov)) }
    })?;
    Ok(matches!(read, Wait::Done(1)).then_some(reply[0]))
}

/// The pipe server's process id, if it runs as our user in our session.
fn trusted_server(pipe: &OwnedHandle, names: &Names) -> Result<u32> {
    let mut pid = 0u32;
    // SAFETY: valid handle and out pointer.
    unsafe { GetNamedPipeServerProcessId(pipe.raw(), &mut pid) }
        .map_err(|e| Error::os("GetNamedPipeServerProcessId", e))?;
    if pid == current_pid() {
        return Ok(pid);
    }
    if session_of(pid).ok() != Some(names.session) {
        return Err(Error::Untrusted);
    }
    // SAFETY: plain call; the handle is closed by OwnedHandle.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map(OwnedHandle::new)
        .map_err(|_| Error::Untrusted)?;
    match process_user_sid(process.raw()) {
        Ok(sid) if sid == names.sid => Ok(pid),
        _ => Err(Error::Untrusted),
    }
}

fn current_pid() -> u32 {
    // SAFETY: plain call.
    unsafe { GetCurrentProcessId() }
}

fn session_of(pid: u32) -> Result<u32> {
    let mut session = 0u32;
    // SAFETY: valid out pointer.
    unsafe { ProcessIdToSessionId(pid, &mut session) }
        .map_err(|e| Error::os("ProcessIdToSessionId", e))?;
    Ok(session)
}

/// A manual-reset, initially clear, unnamed event.
fn new_event() -> Result<OwnedHandle> {
    // SAFETY: plain call; the handle is closed by OwnedHandle.
    unsafe { CreateEventW(None, true, false, None) }
        .map(OwnedHandle::new)
        .map_err(|e| Error::os("CreateEventW", e))
}

/// Waits up to `timeout` for the stop event; true if it is set.
fn stopped_within(stop: &OwnedHandle, timeout: Duration) -> bool {
    // SAFETY: valid handle.
    unsafe { WaitForSingleObject(stop.raw(), millis(Some(timeout))) == WAIT_OBJECT_0 }
}

fn millis(timeout: Option<Duration>) -> u32 {
    // INFINITE is u32::MAX, so clamp just below it.
    timeout.map_or(INFINITE, |t| {
        u32::try_from(t.as_millis()).unwrap_or(INFINITE - 1)
    })
}

/// How an overlapped operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// Completed; bytes transferred.
    Done(u32),
    TimedOut,
    /// The stop event was set.
    Stopped,
}

/// Starts an overlapped operation with `start` and waits for it, for the stop event or for
/// the timeout. On every return path the operation has finished or been cancelled and reaped,
/// so buffers borrowed by `start` and the OVERLAPPED on this stack frame are never used by
/// the kernel after this function returns.
fn overlapped(
    handle: HANDLE,
    event: HANDLE,
    stop: Option<HANDLE>,
    timeout: Option<Duration>,
    start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> windows::core::Result<Wait> {
    // SAFETY: valid event handle.
    unsafe { ResetEvent(event) }?;
    let mut ov = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    match start(&mut ov) {
        // Completed synchronously; the event is set and the result is read below.
        Ok(()) => {}
        Err(err) if is_win32(&err, ERROR_IO_PENDING) => {}
        // Nothing is in flight.
        Err(err) => return Err(err),
    }

    let mut handles = vec![event];
    handles.extend(stop);
    // SAFETY: valid handles.
    let wait = unsafe { WaitForMultipleObjects(&handles, false, millis(timeout)) };
    let mut transferred = 0u32;
    if wait == WAIT_OBJECT_0 {
        // SAFETY: `ov` is the structure the operation was started with, and it is complete.
        unsafe { GetOverlappedResult(handle, &ov, &mut transferred, false) }?;
        return Ok(Wait::Done(transferred));
    }
    // SAFETY: cancel our own operation, then block until the kernel is done with `ov` and the
    // buffer (bWait = true); after that it is safe to let both go.
    unsafe {
        let _ = CancelIoEx(handle, Some(&ov));
        let _ = GetOverlappedResult(handle, &ov, &mut transferred, true);
    }
    if wait == WAIT_TIMEOUT {
        Ok(Wait::TimedOut)
    } else if stop.is_some() && wait.0 == WAIT_OBJECT_0.0 + 1 {
        Ok(Wait::Stopped)
    } else {
        Err(windows::core::Error::from_thread())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{Startup, acquire as public_acquire};

    fn unique_id(tag: &str) -> String {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("vidcomp-unit-{}-{n}-{tag}", std::process::id())
    }

    /// Connects as a raw client to the primary of `app_id`.
    fn connect(app_id: &str) -> OwnedHandle {
        let names = Names::new(app_id).unwrap();
        let name = HSTRING::from(&names.pipe);
        for _ in 0..200 {
            // SAFETY: valid name.
            let opened = unsafe {
                CreateFileW(
                    &name,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            if let Ok(handle) = opened {
                let pipe = OwnedHandle::new(handle);
                let mode = PIPE_READMODE_MESSAGE;
                // SAFETY: valid handle and pointer.
                unsafe { SetNamedPipeHandleState(pipe.raw(), Some(&mode), None, None) }.unwrap();
                return pipe;
            }
            // SAFETY: valid name.
            let _ = unsafe { WaitNamedPipeW(&name, 50) };
            thread::sleep(Duration::from_millis(10));
        }
        panic!("could not connect to {app_id}");
    }

    fn primary(app_id: &str) -> crate::Instance {
        match public_acquire(app_id, &[]).unwrap() {
            Startup::Primary(instance) => instance,
            Startup::Forwarded => panic!("expected to become primary"),
        }
    }

    #[test]
    fn garbage_is_refused_and_ignored() {
        let id = unique_id("garbage");
        let instance = primary(&id);
        for junk in [
            &b"hello"[..],
            b"",
            b"VCSI\x01\xff\xff\xff\xff",
            b"[\"C:\\\\a.mp4\"]",
        ] {
            let pipe = connect(&id);
            let reply = exchange(&pipe, junk, Duration::from_secs(3)).unwrap();
            // An empty message is a zero-length write, which the server may read as one.
            assert!(
                reply == Some(NAK) || (junk.is_empty() && reply.is_none()),
                "{junk:?} -> {reply:?}"
            );
        }
        // A relative path smuggled past the client-side check.
        let mut msg = protocol::encode(&[PathBuf::from(r"C:\x")]).unwrap();
        // "C:\x" becomes "C:xx", which is drive-relative.
        let at = msg.len() - 4;
        msg[at] = b'x';
        let pipe = connect(&id);
        assert_eq!(
            exchange(&pipe, &msg, Duration::from_secs(3)).unwrap(),
            Some(NAK)
        );
        drop(pipe);

        assert_eq!(instance.recv_timeout(Duration::from_millis(200)), None);
        // Still serving after all that.
        let path = PathBuf::from(r"C:\after garbage.mp4");
        assert!(matches!(
            public_acquire(&id, std::slice::from_ref(&path)).unwrap(),
            Startup::Forwarded
        ));
        assert_eq!(instance.try_recv(), Some(vec![path]));
    }

    #[test]
    fn oversized_message_is_ignored() {
        let id = unique_id("oversized");
        let instance = primary(&id);
        let pipe = connect(&id);
        let mut big = protocol::encode(&[]).unwrap();
        big.resize(MAX_MESSAGE_BYTES + 4096, b'A');
        // The server refuses after the first MAX_MESSAGE_BYTES and hangs up, so our write
        // never completes in full; either way nothing may be delivered.
        let reply = exchange(&pipe, &big, Duration::from_secs(3)).ok().flatten();
        assert_ne!(reply, Some(ACK));
        drop(pipe);
        assert_eq!(instance.recv_timeout(Duration::from_millis(200)), None);

        let path = PathBuf::from(r"C:\after oversized.mp4");
        assert!(matches!(
            public_acquire(&id, std::slice::from_ref(&path)).unwrap(),
            Startup::Forwarded
        ));
        assert_eq!(instance.try_recv(), Some(vec![path]));
    }

    #[test]
    fn silent_client_times_out_without_blocking_others_forever() {
        let id = unique_id("silent");
        let instance = primary(&id);
        let silent = connect(&id);
        let started = Instant::now();
        // Queues behind the silent client until the server's read timeout drops it.
        let path = PathBuf::from(r"C:\behind silent.mp4");
        let outcome = public_acquire(&id, std::slice::from_ref(&path)).unwrap();
        assert!(matches!(outcome, Startup::Forwarded));
        assert!(started.elapsed() >= SERVER_READ_TIMEOUT - Duration::from_millis(100));
        assert_eq!(instance.try_recv(), Some(vec![path]));
        drop(silent);
    }

    /// Spawns the `instance` example as a primary and returns it once it says so.
    fn spawn_primary_process(app_id: &str) -> std::process::Child {
        use std::io::{BufRead, BufReader};
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        // The test binary sits somewhere under target/<profile>/ (deps/, or build/<pkg>/<hash>/
        // out/ with the newer build-dir layout); the example is in target/<profile>/examples/.
        let exe = std::env::current_exe().unwrap();
        let example = exe
            .ancestors()
            .map(|dir| dir.join("examples").join("instance.exe"))
            .find(|candidate| candidate.is_file())
            .expect("examples/instance.exe: build with `cargo test -p vidcomp-shell`");
        let mut child = Command::new(example)
            .args([app_id, "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "primary");
        child
    }

    #[test]
    fn abandoned_mutex_is_taken_over() {
        let id = unique_id("abandoned");
        let names = Names::new(&id).unwrap();
        let mut child = spawn_primary_process(&id);
        // Holding our own handle keeps the mutex object alive when its owner dies, so it is
        // abandoned rather than destroyed: the case where launches race a crashing primary.
        // SAFETY: valid name; closed by OwnedHandle.
        let held = OwnedHandle::new(
            unsafe { CreateMutexW(None, false, &HSTRING::from(&names.mutex)) }.unwrap(),
        );
        // SAFETY: valid handle; polling only.
        assert_eq!(unsafe { WaitForSingleObject(held.raw(), 0) }, WAIT_TIMEOUT);
        child.kill().unwrap();
        child.wait().unwrap();
        let instance = primary(&id);
        let path = PathBuf::from(r"C:\after crash.mp4");
        assert!(matches!(
            public_acquire(&id, std::slice::from_ref(&path)).unwrap(),
            Startup::Forwarded
        ));
        assert_eq!(instance.try_recv(), Some(vec![path]));
        drop(held);
    }

    #[test]
    fn pipe_name_is_scoped_to_user_and_session() {
        let names = Names::new("scoped").unwrap();
        assert!(names.sid.starts_with("S-1-"), "{}", names.sid);
        assert!(names.pipe.starts_with(r"\\.\pipe\scoped-"));
        assert!(names.pipe.ends_with(&names.sid));
        assert!(names.pipe.contains(&format!("-{}-", names.session)));
        assert_eq!(names.mutex, format!(r"Local\scoped-{}", names.sid));
    }
}
