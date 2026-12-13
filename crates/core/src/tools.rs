//! Locating ffmpeg/ffprobe and running child processes (hidden console window, optional
//! low priority, time limits, and a kill-on-close job object on Windows). Every process the
//! engine starts goes through [`Cmd::spawn`]: encoder detection, ffprobe, the complexity
//! samples, nvidia-smi and the encodes. One suspended ffmpeg and ffprobe are kept around so
//! that starting them stays fast (see [`keep_warm`]).

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::error::{Error, Result};

/// The installer bundles ffmpeg in an `ffmpeg` folder next to the exe; otherwise use PATH.
fn find_tool(name: &str) -> PathBuf {
    let exe_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("ffmpeg").join(&exe_name)));
    if let Some(path) = bundled.filter(|p| p.is_file()) {
        return path;
    }
    which(name).unwrap_or_else(|| PathBuf::from(name))
}

/// Path of the ffmpeg executable that will be run (bundled, then PATH, else bare name).
pub fn ffmpeg_path() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| find_tool("ffmpeg"))
}

/// Path of the ffprobe executable that will be run (bundled, then PATH, else bare name).
pub fn ffprobe_path() -> &'static Path {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| find_tool("ffprobe"))
}

/// True when both ffmpeg and ffprobe were found.
pub fn ffmpeg_available() -> bool {
    ffmpeg_path().is_file() && ffprobe_path().is_file()
}

/// Searches PATH for an executable (trying the PATHEXT extensions .com and .exe on Windows),
/// like `shutil.which`, except that the current directory is never searched: relative PATH
/// entries (such as `.`) are skipped. Batch files (.bat/.cmd) are never chosen, because
/// `CreateProcessW` runs them through cmd.exe, which doesn't parse arguments the way the
/// quoting here assumes (a file name with `&` or `%` would be interpreted).
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, &std::env::var_os("PATH")?)
}

/// [`which`] over the PATH value `path`.
fn which_in(name: &str, path: &OsStr) -> Option<PathBuf> {
    let exts = executable_extensions(name);
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| exts.iter().map(move |ext| dir.join(with_ext(name, ext))))
        .find(|candidate| candidate.is_file())
}

fn with_ext(name: &str, ext: &OsStr) -> OsString {
    let mut s = OsString::from(name);
    s.push(ext);
    s
}

/// The extensions [`which`] tries, in PATHEXT order: only real programs (.com, .exe).
#[cfg(windows)]
fn executable_extensions(name: &str) -> Vec<OsString> {
    const PROGRAMS: [&str; 2] = [".com", ".exe"];
    let lower = name.to_lowercase();
    if PROGRAMS.iter().any(|e| lower.ends_with(e)) {
        return vec![OsString::new()];
    }
    let pathext = std::env::var("PATHEXT").unwrap_or_default();
    let mut exts: Vec<OsString> = pathext
        .split(';')
        .filter(|e| PROGRAMS.contains(&e.to_lowercase().as_str()))
        .map(OsString::from)
        .collect();
    if exts.is_empty() {
        exts = PROGRAMS.iter().map(OsString::from).collect();
    }
    exts
}

#[cfg(not(windows))]
fn executable_extensions(_name: &str) -> Vec<OsString> {
    vec![OsString::new()]
}

/// A child process to run: stdin closed, stdout and stderr piped, no console window and
/// (optionally) below-normal priority, so encodes don't make the desktop sluggish.
pub(crate) struct Cmd {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    low_priority: bool,
}

pub(crate) fn command(program: impl AsRef<OsStr>, low_priority: bool) -> Cmd {
    Cmd {
        program: program.as_ref().to_os_string(),
        args: Vec::new(),
        cwd: None,
        low_priority,
    }
}

impl Cmd {
    pub(crate) fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub(crate) fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.arg(arg);
        }
        self
    }

    pub(crate) fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Starts the process. On Windows it is a member of a kill-on-close job object from
    /// the moment it exists, so a crashed or force-closed app leaves no ffmpeg behind.
    ///
    /// Joining the job after `CreateProcess` returned (as this did before) was not enough:
    /// starting ffmpeg takes most of a second here, and an app killed during that time left
    /// the half-started child behind with its only thread suspended, forever (measured: 13
    /// of 40 kills in the first 3.5 s of a CLI run).
    pub(crate) fn spawn(&self) -> io::Result<Child> {
        if is_media_tool(&self.program) {
            keep_warm(&self.program);
        }
        imp::spawn(self).map(Child)
    }
}

fn is_media_tool(program: &OsStr) -> bool {
    program == ffmpeg_path().as_os_str() || program == ffprobe_path().as_os_str()
}

/// Set (to anything) to switch [`keep_warm`] off.
const NO_WARM_ENV: &str = "VIDCOMP_NO_WARM";

/// Makes later starts of `program` fast by keeping one suspended process of it for as long
/// as this process lives. Returns at once; the keeper is made on a background thread, once
/// per program. [`Cmd::spawn`] does this for ffmpeg and ffprobe.
///
/// Why: Windows spends about 0.7 s creating a process from the 146 MB static ffmpeg.exe
/// (measured 0.72-0.78 s for `ffmpeg -version`, the same for ffprobe.exe and for the copy
/// the installer bundles), but only when no other process of that exe exists: with one
/// alive, even a suspended one that never ran, the same start takes 0.06 s. Every encode
/// attempt, complexity analysis and probe otherwise pays that again. The keeper never
/// executes anything, uses about 2 MB, and is a member of the kill-on-close job, so it
/// goes away with this process however that ends. Without the job (which then couldn't
/// clean it up) no keeper is made, and none on other systems.
pub(crate) fn keep_warm(program: &OsStr) {
    static STARTED: Mutex<Vec<OsString>> = Mutex::new(Vec::new());
    if std::env::var_os(NO_WARM_ENV).is_some() {
        return;
    }
    {
        let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
        if started.iter().any(|p| p == program) {
            return;
        }
        started.push(program.to_os_string());
    }
    let program = program.to_os_string();
    // Best effort: without the thread or the keeper, starts just stay slow.
    let _ = thread::Builder::new()
        .name("vidcomp-warm".into())
        .spawn(move || imp::keep_warm(&program));
}

/// Starts keeping ffmpeg and ffprobe warm (see [`keep_warm`]) without waiting for it. Worth
/// calling when a program starts: the first probe or encode then already finds the keepers.
pub fn prewarm_tools() {
    if ffmpeg_available() {
        keep_warm(ffmpeg_path().as_os_str());
        keep_warm(ffprobe_path().as_os_str());
    }
}

/// Name of the mutex that exists while the app or the command-line tool runs (see
/// [`hold_running_marker`]). `packaging\installer.iss` has the same name.
pub const RUNNING_MUTEX_NAME: &str = "VideoCompressorRunning";

/// Name of the mutex Video Compressor's setup holds while it runs (`SetupMutex` in
/// `packaging\installer.iss`).
pub const SETUP_MUTEX_NAME: &str = "VideoCompressorSetupMutex";

/// True while a Video Compressor setup runs (in this session). Always false on other systems.
pub fn setup_running() -> bool {
    mutex_exists(SETUP_MUTEX_NAME)
}

/// True when a named mutex `name` exists (in this session's namespace).
fn mutex_exists(name: &str) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::OpenMutexW;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let wide: Vec<u16> = OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated; a handle that was opened is closed right away.
        unsafe {
            let h = OpenMutexW(SYNCHRONIZE, 0, wide.as_ptr());
            if h.is_null() {
                return false;
            }
            CloseHandle(h);
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        false
    }
}

/// Marks this process as a running Video Compressor until it exits, by holding a named
/// mutex. The uninstaller looks for it and asks to close the program first: files of a
/// running program can't be deleted, and an uninstall then leaves them behind for good.
/// (The single-instance mutex can't serve: its name contains the user's SID.) Does nothing
/// on other systems, and nothing is lost if it fails.
pub fn hold_running_marker() {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let name: Vec<u16> = OsStr::new(RUNNING_MUTEX_NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: null security attributes are allowed and `name` is NUL-terminated. The
        // handle is deliberately never closed: the OS does that when the process ends,
        // which is exactly how long the mark should last.
        unsafe {
            windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        }
    }
}

/// A running child process. All methods take `&self`, so one thread can wait while another
/// kills it.
pub(crate) struct Child(imp::Child);

impl Child {
    /// The read end of the child's stdout; `None` after the first call.
    pub(crate) fn take_stdout(&self) -> Option<impl Read + Send + 'static> {
        self.0.take_stdout()
    }

    /// The read end of the child's stderr; `None` after the first call.
    pub(crate) fn take_stderr(&self) -> Option<impl Read + Send + 'static> {
        self.0.take_stderr()
    }

    pub(crate) fn wait(&self) -> io::Result<ExitStatus> {
        self.0.wait()
    }

    /// `None` if the process is still running after `timeout`.
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        self.0.wait_timeout(timeout)
    }

    /// Kills the process; not an error if it has already exited.
    pub(crate) fn kill(&self) -> io::Result<()> {
        self.0.kill()
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::process::{ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
    use std::time::Duration;

    use shared_child::SharedChild;

    pub(super) struct Child(SharedChild);

    pub(super) fn keep_warm(_program: &std::ffi::OsStr) {}

    pub(super) fn spawn(cmd: &super::Cmd) -> io::Result<Child> {
        let mut command = Command::new(&cmd.program);
        command
            .args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        SharedChild::spawn(&mut command).map(Child)
    }

    impl Child {
        pub(super) fn take_stdout(&self) -> Option<ChildStdout> {
            self.0.take_stdout()
        }

        pub(super) fn take_stderr(&self) -> Option<ChildStderr> {
            self.0.take_stderr()
        }

        pub(super) fn wait(&self) -> io::Result<ExitStatus> {
            self.0.wait()
        }

        pub(super) fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
            self.0.wait_timeout(timeout)
        }

        pub(super) fn kill(&self) -> io::Result<()> {
            self.0.kill()
        }
    }
}

/// Process creation through `CreateProcessW` directly: the standard library can't (on
/// stable Rust) pass the attribute list that puts a process into a job as it is created.
#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::ExitStatus;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    /// The job handle, stored as an integer so it can live in a static. It is never
    /// closed: the OS closes it when this process ends, which is what kills the children.
    pub(super) fn job() -> Option<usize> {
        static JOB: OnceLock<Option<usize>> = OnceLock::new();
        *JOB.get_or_init(|| {
            // SAFETY: null security attributes and name are allowed; the returned handle is
            // checked before use.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: JOBOBJECT_EXTENDED_LIMIT_INFORMATION is a plain C struct for which
            // all-zero is a valid value.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `handle` is a valid job handle and `info` is a live struct of the size
            // passed, matching the JobObjectExtendedLimitInformation class.
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            (ok != 0).then_some(handle as usize)
        })
    }

    fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` was just returned to us by the OS and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    fn inheritable() -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        }
    }

    /// An anonymous pipe: (our read end, the child's inheritable write end).
    fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: both out-pointers are valid, and the attributes struct outlives the call.
        if unsafe { CreatePipe(&mut read, &mut write, &inheritable(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let (read, write) = (owned(read)?, owned(write)?);
        // SAFETY: `read` is a valid handle we own.
        if unsafe { SetHandleInformation(read.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((read, write))
    }

    /// An inheritable handle to the null device, for the child's stdin.
    fn null_input() -> io::Result<OwnedHandle> {
        let name: Vec<u16> = "NUL\0".encode_utf16().collect();
        // SAFETY: `name` is NUL-terminated and the attributes struct outlives the call.
        owned(unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &inheritable(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        })
    }

    fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
        let mut w: Vec<u16> = s.encode_wide().collect();
        if w.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nul character in a process argument",
            ));
        }
        w.push(0);
        Ok(w)
    }

    /// Appends one argument the way the Microsoft C runtime (and so ffmpeg) splits a
    /// command line: quoted when empty or containing blanks, backslashes doubled only
    /// where they precede a quote. Same rules as the standard library's `Command`.
    pub(super) fn append_arg(line: &mut Vec<u16>, arg: &OsStr, always_quote: bool) {
        const QUOTE: u16 = b'"' as u16;
        const BACKSLASH: u16 = b'\\' as u16;
        let quote = always_quote
            || arg.is_empty()
            || arg
                .encode_wide()
                .any(|c| c == u16::from(b' ') || c == u16::from(b'\t'));
        if quote {
            line.push(QUOTE);
        }
        let mut backslashes = 0;
        for c in arg.encode_wide() {
            if c == BACKSLASH {
                backslashes += 1;
            } else {
                if c == QUOTE {
                    // 2n+1 backslashes before a literal quote: n are already there.
                    line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(c);
        }
        if quote {
            // Backslashes before the closing quote must not escape it.
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            line.push(QUOTE);
        }
    }

    /// The full path of a program given by bare name, found on PATH only. `CreateProcessW`
    /// would search for such a name itself, and it looks in the current folder before PATH:
    /// an `ffmpeg.exe` lying next to the user's videos would then be run when none is
    /// installed. (The standard library's `Command`, used before, never looked there
    /// either.) A name with a folder in it is left as it is.
    pub(super) fn resolve(program: &OsStr) -> io::Result<PathBuf> {
        let path = Path::new(program);
        let bare = path.parent().is_some_and(|dir| dir.as_os_str().is_empty());
        if !bare {
            return Ok(path.to_path_buf());
        }
        program
            .to_str()
            .and_then(super::which)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "program not found"))
    }

    fn command_line(cmd: &super::Cmd) -> io::Result<Vec<u16>> {
        let mut line = Vec::new();
        append_arg(&mut line, resolve(&cmd.program)?.as_os_str(), true);
        for arg in &cmd.args {
            line.push(u16::from(b' '));
            append_arg(&mut line, arg, false);
        }
        if line.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "nul character in a process argument",
            ));
        }
        line.push(0);
        Ok(line)
    }

    /// A process/thread attribute list holding the handles to inherit and, optionally,
    /// the job to join. Deleted on drop.
    struct Attributes {
        /// `usize` storage keeps the list pointer-aligned.
        list: Vec<usize>,
        /// The attribute values; the list points into these until it is deleted.
        _handles: Box<[HANDLE]>,
        _job: Option<Box<HANDLE>>,
    }

    impl Attributes {
        fn new(handles: &[HANDLE], job: Option<HANDLE>) -> io::Result<Self> {
            let count = 1 + u32::from(job.is_some());
            let mut size = 0usize;
            // SAFETY: a null list with a size out-pointer asks for the size needed; this
            // call is documented to fail with ERROR_INSUFFICIENT_BUFFER.
            unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &mut size) };
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut list = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
            let ptr = list.as_mut_ptr().cast();
            // SAFETY: `list` is at least `size` bytes, as the call above asked for.
            if unsafe { InitializeProcThreadAttributeList(ptr, count, 0, &mut size) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // From here the list is initialised, so `Drop` deletes it on every path.
            let me = Self {
                list,
                _handles: handles.into(),
                _job: job.map(Box::new),
            };
            me.set(
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                me._handles.as_ptr().cast(),
                std::mem::size_of_val(&*me._handles),
            )?;
            if let Some(job) = &me._job {
                me.set(
                    PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                    std::ptr::from_ref::<HANDLE>(job).cast(),
                    std::mem::size_of::<HANDLE>(),
                )?;
            }
            Ok(me)
        }

        fn ptr(&self) -> *mut core::ffi::c_void {
            self.list.as_ptr().cast_mut().cast()
        }

        fn set(
            &self,
            attribute: usize,
            value: *const core::ffi::c_void,
            size: usize,
        ) -> io::Result<()> {
            // SAFETY: the list is initialised, and `value` points to `size` bytes owned by
            // `self` (boxed, so they don't move) that live until the list is deleted.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    self.ptr(),
                    0,
                    attribute,
                    value,
                    size,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            // SAFETY: the list was initialised in `new` and is deleted exactly once.
            unsafe { DeleteProcThreadAttributeList(self.ptr()) };
        }
    }

    pub(super) struct Child {
        process: OwnedHandle,
        stdout: Mutex<Option<File>>,
        stderr: Mutex<Option<File>>,
    }

    /// Creates the process with `attributes`; returns its handle.
    fn create(
        line: &mut [u16],
        cwd: Option<&[u16]>,
        flags: u32,
        std_handles: [HANDLE; 3],
        attributes: &Attributes,
    ) -> io::Result<OwnedHandle> {
        // SAFETY: STARTUPINFOEXW and PROCESS_INFORMATION are plain C structs for which
        // all-zero is a valid value.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = std_handles[0];
        startup.StartupInfo.hStdOutput = std_handles[1];
        startup.StartupInfo.hStdError = std_handles[2];
        startup.lpAttributeList = attributes.ptr();
        // SAFETY: as above.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `line` and `cwd` are NUL-terminated and live across the call (`line` is
        // mutable as CreateProcessW requires); `startup` is a STARTUPINFOEXW with its size
        // set and EXTENDED_STARTUPINFO_PRESENT passed; the attribute list and the handles
        // in it are alive; `info` is a valid out-pointer.
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                std::ptr::null(),
                cwd.map_or(std::ptr::null(), <[u16]>::as_ptr),
                std::ptr::from_ref(&startup.StartupInfo),
                &mut info,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        drop(owned(info.hThread));
        owned(info.hProcess)
    }

    pub(super) fn spawn(cmd: &super::Cmd) -> io::Result<Child> {
        let mut line = command_line(cmd)?;
        let cwd = match &cmd.cwd {
            Some(dir) => Some(wide(dir.as_os_str())?),
            None => None,
        };
        let stdin = null_input()?;
        let (out_read, out_write) = pipe()?;
        let (err_read, err_write) = pipe()?;
        let std_handles = [
            stdin.as_raw_handle(),
            out_write.as_raw_handle(),
            err_write.as_raw_handle(),
        ];
        let mut flags = CREATE_NO_WINDOW;
        if cmd.low_priority {
            flags |= BELOW_NORMAL_PRIORITY_CLASS;
        }
        let job = job().map(|j| j as HANDLE);
        let in_job = Attributes::new(&std_handles, job).and_then(|attributes| {
            create(&mut line, cwd.as_deref(), flags, std_handles, &attributes)
        });
        let process = match (in_job, job) {
            (Ok(process), _) => process,
            (Err(e), None) => return Err(e),
            // Creating it inside the job failed. If that was the job's fault (it needs
            // Windows 10), the process still starts and joins the job afterwards, as before;
            // any other reason (ffmpeg missing...) fails again here with its real error.
            (Err(_), Some(job)) => {
                let attributes = Attributes::new(&std_handles, None)?;
                let process = create(&mut line, cwd.as_deref(), flags, std_handles, &attributes)?;
                // SAFETY: both handles are valid for the duration of the call. Best effort:
                // if it fails the process just isn't killed when the app dies.
                unsafe { AssignProcessToJobObject(job, process.as_raw_handle()) };
                process
            }
        };
        // The child has its own copies now; ours must close so the pipes end when it exits.
        drop((stdin, out_write, err_write));
        Ok(Child {
            process,
            stdout: Mutex::new(Some(File::from(out_read))),
            stderr: Mutex::new(Some(File::from(err_read))),
        })
    }

    /// The suspended keeper processes (see [`super::keep_warm`]). Never closed by us: the
    /// job kills them when this process ends.
    static KEEPERS: Mutex<Vec<OwnedHandle>> = Mutex::new(Vec::new());

    /// Creates the keeper for `program`: a process that is suspended from its first
    /// instruction, inside the kill-on-close job. Nothing is inherited but the null device,
    /// and the main thread's handle is closed, so nothing can ever resume it (if something
    /// did, it would print its version and exit).
    pub(super) fn keep_warm(program: &OsStr) {
        let Some(job) = job() else { return };
        let keeper = || -> io::Result<OwnedHandle> {
            let mut line = Vec::new();
            append_arg(&mut line, resolve(program)?.as_os_str(), true);
            line.extend(" -version\0".encode_utf16());
            if line.iter().filter(|&&c| c == 0).count() != 1 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let null = null_input()?;
            let std_handles = [null.as_raw_handle(); 3];
            let attributes = Attributes::new(&std_handles[..1], Some(job as HANDLE))?;
            create(
                &mut line,
                None,
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                std_handles,
                &attributes,
            )
        };
        if let Ok(process) = keeper() {
            KEEPERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(process);
        }
    }

    /// Raw handles of the keepers made so far.
    #[cfg(test)]
    pub(super) fn keepers() -> Vec<usize> {
        let kept = KEEPERS.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter().map(|h| h.as_raw_handle() as usize).collect()
    }

    impl Child {
        pub(super) fn take_stdout(&self) -> Option<File> {
            self.stdout.lock().unwrap_or_else(|e| e.into_inner()).take()
        }

        pub(super) fn take_stderr(&self) -> Option<File> {
            self.stderr.lock().unwrap_or_else(|e| e.into_inner()).take()
        }

        #[cfg(test)]
        pub(super) fn handle(&self) -> HANDLE {
            self.process.as_raw_handle()
        }

        fn wait_ms(&self, ms: u32) -> io::Result<Option<ExitStatus>> {
            // SAFETY: the process handle is valid for as long as `self` lives.
            match unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0u32;
                    // SAFETY: valid handle and out-pointer.
                    if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                WAIT_TIMEOUT => Ok(None),
                _ => Err(io::Error::last_os_error()),
            }
        }

        pub(super) fn wait(&self) -> io::Result<ExitStatus> {
            match self.wait_ms(INFINITE)? {
                Some(status) => Ok(status),
                None => Err(io::Error::other("waiting for the process timed out")),
            }
        }

        pub(super) fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
            // INFINITE is u32::MAX; anything that long is clamped just below it.
            let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
            self.wait_ms(ms.min(INFINITE - 1))
        }

        pub(super) fn kill(&self) -> io::Result<()> {
            // SAFETY: the process handle is valid for as long as `self` lives.
            if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } != 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            // Terminating a process that already exited is refused with "access denied".
            if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) && self.wait_ms(0)?.is_some()
            {
                return Ok(());
            }
            Err(err)
        }
    }
}

/// Output of a finished helper process.
pub(crate) struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

fn read_all(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            // A read error just truncates the output; the exit status still tells the story.
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

/// Runs a command to completion capturing stdout and stderr (read on their own threads so
/// full pipes can't deadlock). Kills it and returns [`Error::Timeout`] after `timeout`.
pub(crate) fn run_with_timeout(cmd: &Cmd, timeout: Duration, program_name: &str) -> Result<Output> {
    let child = cmd.spawn()?;
    let out = read_all(child.take_stdout());
    let err = read_all(child.take_stderr());
    let status = match child.wait_timeout(timeout)? {
        Some(status) => status,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Timeout {
                program: program_name.to_string(),
                seconds: timeout.as_secs(),
            });
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Exit code as Python reports it (`returncode`): the unsigned DWORD on Windows, the
/// negated signal number for signal deaths on Unix.
pub(crate) fn exit_code(status: ExitStatus) -> i64 {
    #[cfg(windows)]
    {
        status.code().map_or(-1, |c| i64::from(c as u32))
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .map(i64::from)
            .or_else(|| status.signal().map(|s| -i64::from(s)))
            .unwrap_or(-1)
    }
    #[cfg(not(any(windows, unix)))]
    {
        status.code().map_or(-1, i64::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A process that does nothing for about `secs` seconds.
    fn sleeper(secs: u32) -> Cmd {
        if cfg!(windows) {
            let mut cmd = command("ping", false);
            cmd.args(["-n", &(secs + 1).to_string(), "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = command("sleep", false);
            cmd.arg(secs.to_string());
            cmd
        }
    }

    fn shell(script: &str) -> Cmd {
        let (program, flag) = if cfg!(windows) {
            ("cmd", "/c")
        } else {
            ("sh", "-c")
        };
        let mut cmd = command(program, false);
        cmd.args([flag, script]);
        cmd
    }

    #[test]
    fn output_and_exit_code_are_captured() {
        let out = run_with_timeout(&shell("echo hello"), Duration::from_secs(30), "shell").unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
        let out = run_with_timeout(&shell("exit 3"), Duration::from_secs(30), "shell").unwrap();
        assert_eq!(exit_code(out.status), 3);
        assert!(out.stdout.is_empty());
    }

    #[test]
    fn working_directory_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = shell(if cfg!(windows) { "cd" } else { "pwd" });
        cmd.current_dir(dir.path());
        let out = run_with_timeout(&cmd, Duration::from_secs(30), "shell").unwrap();
        let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let same = |a: &Path, b: &Path| a.canonicalize().ok() == b.canonicalize().ok();
        assert!(same(Path::new(&printed), dir.path()), "{printed}");
    }

    /// A helper that hangs is killed when its time is up instead of blocking its caller
    /// (and whatever waits for that) forever.
    #[test]
    fn a_hanging_helper_is_killed_at_its_time_limit() {
        let t0 = Instant::now();
        let err = run_with_timeout(&sleeper(60), Duration::from_millis(300), "sleeper");
        let took = t0.elapsed();
        match err {
            Err(Error::Timeout { program, .. }) => assert_eq!(program, "sleeper"),
            Err(other) => panic!("expected a timeout, got {other:?}"),
            Ok(_) => panic!("expected a timeout, but the helper finished"),
        }
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn kill_and_wait_from_two_threads() {
        let child = std::sync::Arc::new(sleeper(60).spawn().unwrap());
        assert!(
            child
                .wait_timeout(Duration::from_millis(50))
                .unwrap()
                .is_none()
        );
        let waiter = {
            let child = std::sync::Arc::clone(&child);
            thread::spawn(move || child.wait())
        };
        thread::sleep(Duration::from_millis(50));
        child.kill().unwrap();
        let status = waiter.join().unwrap().unwrap();
        assert!(!status.success());
        // Killing a process that is already gone is not an error.
        child.kill().unwrap();
        assert!(child.take_stdout().is_some());
        assert!(child.take_stdout().is_none());
    }

    #[test]
    fn a_missing_program_is_an_error() {
        assert!(
            command("vidcomp-no-such-program-4a1f", false)
                .spawn()
                .is_err()
        );
    }

    /// The mark is there after the call (the uninstaller finds it the same way, by name).
    #[cfg(windows)]
    #[test]
    fn running_marker_can_be_found_by_name() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::OpenMutexW;

        const SYNCHRONIZE: u32 = 0x0010_0000;
        hold_running_marker();
        let name: Vec<u16> = OsStr::new(RUNNING_MUTEX_NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `name` is NUL-terminated; the handle is checked and closed below.
        let found = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
        assert!(!found.is_null(), "the mutex does not exist");
        // SAFETY: `found` is a valid handle that this test owns.
        unsafe { CloseHandle(found) };
        assert!(mutex_exists(RUNNING_MUTEX_NAME));
        assert!(!mutex_exists("VidcompNoSuchMutex-4a1f"));
    }

    /// The installer uses the mutex names this code looks for, and removes the desktop
    /// shortcut on an interactive install only when the previous install had made it (setup
    /// itself can't run in a test, so its script is checked as text).
    #[test]
    fn installer_script_matches_the_mutexes_and_guards_the_desktop_shortcut() {
        let iss = include_str!("../../../packaging/installer.iss");
        assert!(iss.contains(&format!("SetupMutex={SETUP_MUTEX_NAME}")));
        assert!(iss.contains(&format!("#define RunningMutex \"{RUNNING_MUTEX_NAME}\"")));
        let delete = iss
            .find("DeleteFile(ExpandConstant('{autodesktop}")
            .expect("the desktop shortcut is removed somewhere");
        let condition = &iss[iss[..delete].rfind("if ").expect("an if before it")..delete];
        assert!(condition.contains("DesktopTaskWasSelected"), "{condition}");
        assert!(condition.contains("not WizardIsTaskSelected('desktopicon')"));
        assert!(iss.contains("'Inno Setup: Selected Tasks'"));
    }

    /// A bare program name is looked up on PATH here and never left to `CreateProcessW`,
    /// which would try the current folder first.
    #[cfg(windows)]
    #[test]
    fn bare_program_names_are_resolved_on_path_only() {
        let cmd = imp::resolve(OsStr::new("cmd")).unwrap();
        assert!(cmd.is_absolute(), "{cmd:?}");
        assert_eq!(Some(cmd), which("cmd"));
        let missing = imp::resolve(OsStr::new("vidcomp-no-such-program-4a1f")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        // Anything with a folder in it is the caller's choice.
        for given in [r"C:\tools\ffmpeg.exe", r"bin\ffmpeg", "./ffmpeg"] {
            assert_eq!(imp::resolve(OsStr::new(given)).unwrap(), Path::new(given));
        }
    }

    /// PATH lookup takes only .exe/.com files and never a relative PATH entry (which would
    /// search the current folder after all).
    #[cfg(windows)]
    #[test]
    fn path_lookup_skips_batch_files_and_relative_entries() {
        let root = std::env::temp_dir().join(format!("vc-which-{}", std::process::id()));
        let (shims, real) = (root.join("shims"), root.join("real"));
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(shims.join("vcwhich.cmd"), b"@echo off").unwrap();
        std::fs::write(shims.join("vcwhich.bat"), b"@echo off").unwrap();
        std::fs::write(real.join("vcwhich.exe"), b"MZ").unwrap();
        let path = std::env::join_paths([&shims, &real]).unwrap();
        // (PATHEXT spells the extension in capitals; Windows names are case-insensitive.)
        let found = which_in("vcwhich", &path).map(|p| p.to_string_lossy().to_lowercase());
        let want = real.join("vcwhich.exe").to_string_lossy().to_lowercase();
        assert_eq!(found, Some(want));
        assert_eq!(which_in("vcwhich.cmd", &path), None);
        // Only the batch file: nothing is found.
        assert_eq!(which_in("vcwhich", shims.as_os_str()), None);
        // A relative entry is not searched, even when it leads (from the current folder) to a
        // folder that has the file.
        let cwd = std::env::current_dir().unwrap();
        let same_drive = cwd.components().next() == real.components().next();
        if same_drive {
            let mut rel = PathBuf::new();
            for _ in cwd.components().skip(2) {
                rel.push("..");
            }
            rel.push(real.components().skip(2).collect::<PathBuf>());
            assert!(
                rel.is_relative() && rel.join("vcwhich.exe").is_file(),
                "{rel:?}"
            );
            assert_eq!(which_in("vcwhich", rel.as_os_str()), None);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The child must be in the kill-on-close job when `spawn` returns - it is put there
    /// by `CreateProcessW` itself, not afterwards.
    #[cfg(windows)]
    #[test]
    fn children_are_members_of_the_job() {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;

        let job = imp::job().expect("the job object could not be created");
        let child = sleeper(60).spawn().unwrap();
        let mut in_job = 0;
        // SAFETY: both handles are valid, and `in_job` is a valid out-pointer.
        let ok = unsafe { IsProcessInJob(child.0.handle(), job as HANDLE, &mut in_job) };
        child.kill().unwrap();
        child.wait().unwrap();
        assert_ne!(ok, 0, "IsProcessInJob failed");
        assert_ne!(in_job, 0, "the child is not in the job");
    }

    /// One suspended keeper per program, inside the job, however often it is asked for;
    /// and a real start still works next to it.
    #[cfg(windows)]
    #[test]
    fn keeper_is_made_once_and_is_in_the_job() {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        if std::env::var_os(NO_WARM_ENV).is_some() {
            return;
        }
        // Any program will do; one that would exit at once shows that it never runs.
        let program = which("cmd").expect("cmd.exe is on PATH");
        let job = imp::job().expect("the job object could not be created");
        let before = imp::keepers();
        for _ in 0..3 {
            keep_warm(program.as_os_str());
        }
        let t0 = Instant::now();
        let new = loop {
            let new: Vec<usize> = imp::keepers()
                .into_iter()
                .filter(|h| !before.contains(h))
                .collect();
            if !new.is_empty() || t0.elapsed() > Duration::from_secs(20) {
                break new;
            }
            thread::sleep(Duration::from_millis(20));
        };
        thread::sleep(Duration::from_millis(300));
        // Other tests start ffmpeg, whose keepers may appear meanwhile: ours is the first.
        let keeper = *new.first().expect("no keeper was made") as HANDLE;
        let mut in_job = 0;
        // SAFETY: both handles are valid (keepers are never closed) and `in_job` is a valid
        // out-pointer.
        let ok = unsafe { IsProcessInJob(keeper, job as HANDLE, &mut in_job) };
        assert_ne!(ok, 0, "IsProcessInJob failed");
        assert_ne!(in_job, 0, "the keeper is not in the job");
        // SAFETY: valid handle; a zero timeout only asks whether it has exited.
        let state = unsafe { WaitForSingleObject(keeper, 0) };
        assert_eq!(
            state,
            windows_sys::Win32::Foundation::WAIT_TIMEOUT,
            "the keeper ran and exited instead of staying suspended"
        );
        keep_warm(program.as_os_str());
        thread::sleep(Duration::from_millis(300));
        let cmd_keepers = imp::keepers().len() - before.len();
        assert!(
            cmd_keepers <= 3,
            "one keeper per program (cmd, ffmpeg, ffprobe)"
        );
        let out = run_with_timeout(&shell("echo hi"), Duration::from_secs(30), "shell").unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }

    /// The examples from Microsoft's "Parsing C command-line arguments".
    #[cfg(windows)]
    #[test]
    fn arguments_are_quoted_for_the_c_runtime() {
        let quoted = |arg: &str| {
            let mut line = Vec::new();
            imp::append_arg(&mut line, OsStr::new(arg), false);
            String::from_utf16(&line).unwrap()
        };
        assert_eq!(quoted("abc"), "abc");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("de fg"), "\"de fg\"");
        assert_eq!(quoted("a\tb"), "\"a\tb\"");
        assert_eq!(quoted(r"a\\\b"), r"a\\\b");
        assert_eq!(quoted(r#"a\"b"#), r#"a\\\"b"#);
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\my dir\"), r#""C:\my dir\\""#);
        assert_eq!(quoted(r"C:\dir\"), r"C:\dir\");
        assert_eq!(
            quoted("select='not(mod(n\\,2))'"),
            "select='not(mod(n\\,2))'"
        );
    }

    /// What the child actually receives, for arguments with blanks, quotes, a trailing
    /// backslash and non-ASCII letters.
    #[cfg(windows)]
    #[test]
    fn arguments_arrive_unchanged() {
        let args = [
            "two words",
            r#"a "quoted" bit"#,
            r"C:\dir with blank\",
            "ü",
            "",
        ];
        // PowerShell prints each argument it received between brackets.
        let mut cmd = command("powershell", false);
        cmd.args(["-NoProfile", "-NonInteractive", "-File"]);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("echo args.ps1");
        std::fs::write(
            &script,
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8\n\
             foreach ($a in $args) { [Console]::Out.WriteLine('[' + $a + ']') }\n",
        )
        .unwrap();
        cmd.arg(&script).args(args);
        let out = run_with_timeout(&cmd, Duration::from_secs(60), "powershell").unwrap();
        let printed = String::from_utf8_lossy(&out.stdout);
        let got: Vec<&str> = printed.lines().collect();
        let want: Vec<String> = args.iter().map(|a| format!("[{a}]")).collect();
        assert_eq!(
            got,
            want,
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
