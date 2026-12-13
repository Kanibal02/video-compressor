//! Small RAII wrappers and conversions shared by the Windows implementations.

use std::ffi::OsString;
use std::marker::PhantomData;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL, LocalFree, RPC_E_CHANGED_MODE,
    WIN32_ERROR,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::OpenProcessToken;
use windows::core::{HSTRING, PWSTR};

use crate::{Error, Result};

/// An owned kernel handle, closed on drop.
#[derive(Debug)]
pub(crate) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    /// Takes ownership of `handle`; it must be a valid handle nobody else closes.
    pub(crate) fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own the handle and nothing uses it after this point.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: kernel handles are process-wide values, not tied to the thread that created them;
// every operation the crate performs on them (waits, SetEvent, pipe I/O) is thread-safe.
unsafe impl Send for OwnedHandle {}
// SAFETY: as above; shared access only ever passes the handle value to thread-safe APIs.
unsafe impl Sync for OwnedHandle {}

/// Memory returned by an API that must be released with `LocalFree`.
pub(crate) struct LocalMem(pub(crate) *mut core::ffi::c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate with LocalAlloc and
            // is freed exactly once.
            unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

/// Keeps COM initialised (single-threaded apartment) on the current thread for its lifetime.
/// Shell APIs such as `ShellExecuteW`, `SHOpenFolderAndSelectItems` and `IShellLinkW` require
/// it. When the thread already runs COM in another mode (winit's UI thread uses OLE/STA, a
/// worker might be MTA) we use that instead of failing.
pub(crate) struct ComGuard {
    uninit: bool,
    // CoUninitialize must run on the thread that initialised.
    _not_send: PhantomData<*const ()>,
}

impl ComGuard {
    pub(crate) fn init() -> Result<Self> {
        // SAFETY: plain call with no pointers; balanced by CoUninitialize in Drop when it
        // succeeded (S_OK and S_FALSE both count as a reference).
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            Ok(Self {
                uninit: true,
                _not_send: PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                uninit: false,
                _not_send: PhantomData,
            })
        } else {
            Err(Error::os("CoInitializeEx", hr.into()))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninit {
            // SAFETY: balances the successful CoInitializeEx on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Converts a path for a `PCWSTR` parameter, refusing embedded NULs (which would silently
/// truncate the string on the Windows side).
pub(crate) fn hstring_path(path: &Path) -> Result<HSTRING> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(Error::invalid(format!(
            "path contains a NUL character: {}",
            path.display()
        )));
    }
    Ok(HSTRING::from(path))
}

/// Same as [`hstring_path`] for plain strings.
pub(crate) fn hstring_str(text: &str) -> Result<HSTRING> {
    if text.contains('\0') {
        return Err(Error::invalid("text contains a NUL character"));
    }
    Ok(HSTRING::from(text))
}

/// Reads a NUL-terminated UTF-16 string out of a fixed buffer filled by an API.
pub(crate) fn from_wide_buf(buf: &[u16]) -> OsString {
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..len])
}

/// Converts a `PWSTR` returned by an API into a path. The caller still owns the memory.
///
/// # Safety
/// `text` must be null or point to a valid NUL-terminated UTF-16 string.
pub(crate) unsafe fn pwstr_to_path(text: PWSTR) -> PathBuf {
    if text.is_null() {
        return PathBuf::new();
    }
    // SAFETY: guaranteed by the caller.
    PathBuf::from(OsString::from_wide(unsafe { text.as_wide() }))
}

/// Whether a `windows::core::Error` carries the given Win32 error code.
pub(crate) fn is_win32(err: &windows::core::Error, code: WIN32_ERROR) -> bool {
    err.code() == code.to_hresult()
}

/// The string SID ("S-1-5-21-...") of the user a process runs as.
pub(crate) fn process_user_sid(process: HANDLE) -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: `token` is a valid out pointer; the handle is closed by OwnedHandle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }
        .map_err(|e| Error::os("OpenProcessToken", e))?;
    let token = OwnedHandle::new(token);

    let mut needed = 0u32;
    // SAFETY: size query with no buffer; `needed` is a valid out pointer.
    match unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut needed) } {
        Err(e) if !is_win32(&e, ERROR_INSUFFICIENT_BUFFER) => {
            return Err(Error::os("GetTokenInformation", e));
        }
        _ => {}
    }
    // TOKEN_USER holds a pointer, so the buffer must be pointer-aligned: allocate u64s.
    let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    let len = u32::try_from(buf.len() * 8).unwrap_or(u32::MAX);
    // SAFETY: the buffer is writable for `len` bytes and 8-byte aligned.
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            len,
            &mut needed,
        )
    }
    .map_err(|e| Error::os("GetTokenInformation", e))?;
    // SAFETY: the call succeeded, so the start of the aligned buffer holds a TOKEN_USER whose
    // SID pointer points into the same buffer, which outlives this borrow.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };

    let mut text = PWSTR::null();
    // SAFETY: the SID is valid (see above); `text` is a valid out pointer freed by LocalMem.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }
        .map_err(|e| Error::os("ConvertSidToStringSidW", e))?;
    let _free = LocalMem(text.0.cast());
    // SAFETY: on success `text` is a NUL-terminated string.
    unsafe { text.to_string() }.map_err(|_| Error::invalid("SID is not valid UTF-16"))
}
