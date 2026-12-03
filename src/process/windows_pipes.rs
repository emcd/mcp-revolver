//! DACL-protected, peer-verified IOCP named pipes and `NUL` input helper for
//! Windows child and `--build-with` processes.

use std::collections::hash_map::RandomState;
use std::ffi::c_void;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::mem::{align_of, size_of};
use std::os::windows::io::{
    AsRawHandle, BorrowedHandle, FromRawHandle, IntoRawHandle, OwnedHandle,
};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::net::windows::named_pipe::NamedPipeServer;
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, GENERIC_READ, GENERIC_WRITE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
};

use crate::error::{Result, RevolverError};

const PIPE_BUFFER_BYTES: u32 = 65_536;

static PIPE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Direction of a single-instance child stdio named pipe pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipeDirection {
    /// Parent writes asynchronously to server end; child reads from client
    /// end (`stdin`).
    ChildStdin,
    /// Child writes to client end; parent reads asynchronously from server end
    /// (`stdout`, `stderr`, or merged build output).
    ChildOutput,
}

/// Verified, initially non-inheritable Windows named pipe pair.
///
/// Both `server` and `client` are created with `bInheritHandle = FALSE` and
/// verified via `GetNamedPipeClientProcessId == GetCurrentProcessId()` before
/// this struct is ever returned.
pub(crate) struct WindowsPipePair {
    /// Non-inheritable overlapped server handle owned by the proxy.
    pub(crate) server: OwnedHandle,
    /// Initially non-inheritable synchronous client handle to be marked
    /// inheritable only inside `INHERIT_SPAWN_LOCK`.
    pub(crate) client: OwnedHandle,
}

/// RAII wrapper around a `LocalAlloc`-allocated Win32 `SECURITY_DESCRIPTOR`.
struct LocalSecurityDescriptor(*mut c_void);

impl LocalSecurityDescriptor {
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for LocalSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by
            // `ConvertStringSecurityDescriptorToSecurityDescriptorW` and has
            // not been freed yet.
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

/// RAII wrapper around a `LocalAlloc`-allocated wide string from
/// `ConvertSidToStringSidW`.
struct LocalWideString(*mut u16);

impl Drop for LocalWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` and
            // has not been freed yet.
            unsafe {
                let _ = LocalFree(self.0.cast::<c_void>());
            }
        }
    }
}

/// Builds an explicit protected current-user-SID security descriptor
/// (`D:P(A;;GA;;;<user-sid>)`), failing closed on any Win32 error rather than
/// falling back to a `NULL` default DACL.
fn build_current_user_protected_sd() -> Result<LocalSecurityDescriptor> {
    let mut raw_token = null_mut();
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle;
    // `raw_token` receives a real handle on success which is immediately
    // wrapped in `OwnedHandle`.
    let opened = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token)
    };
    if opened == 0 || raw_token.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "OpenProcessToken(TOKEN_QUERY) failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw_token` is a valid owned handle returned by
    // `OpenProcessToken`.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };

    let mut needed: u32 = 0;
    // SAFETY: Querying required buffer length with null buffer and zero size.
    let _ = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            null_mut(),
            0,
            &mut needed,
        )
    };
    let last_err = io::Error::last_os_error();
    if needed == 0
        || last_err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
    {
        return Err(RevolverError::ProcessSpawn(format!(
            "GetTokenInformation(TokenUser) size query failed: {last_err}"
        )));
    }
    let min_footprint = size_of::<TOKEN_USER>();
    if (needed as usize) < min_footprint {
        return Err(RevolverError::ProcessSpawn(format!(
            "GetTokenInformation(TokenUser) reported buffer size {needed} \
             smaller than TOKEN_USER ({min_footprint} bytes)"
        )));
    }

    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    struct AlignedBlock([u8; 16]);

    const {
        assert!(align_of::<AlignedBlock>() >= align_of::<TOKEN_USER>());
    }

    let block_count = (needed as usize).div_ceil(size_of::<AlignedBlock>());
    let mut buf = vec![AlignedBlock([0u8; 16]); block_count];
    let buf_byte_len = buf.len() * size_of::<AlignedBlock>();
    let buf_cap_u32 = u32::try_from(buf_byte_len).map_err(|_| {
        RevolverError::ProcessSpawn(
            "GetTokenInformation(TokenUser) buffer exceeds u32::MAX"
                .to_string(),
        )
    })?;
    let mut returned_len: u32 = 0;
    // SAFETY: `buf` is 16-byte aligned (verified >= `align_of::<TOKEN_USER>()`
    // at compile time) and provides `buf_cap_u32 >= needed` writable bytes for
    // `TokenUser` output.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            buf_cap_u32,
            &mut returned_len,
        )
    };
    if ok == 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "GetTokenInformation(TokenUser) failed: {}",
            io::Error::last_os_error()
        )));
    }
    if (returned_len as usize) < min_footprint
        || (returned_len as usize) > buf_byte_len
    {
        return Err(RevolverError::ProcessSpawn(format!(
            "GetTokenInformation(TokenUser) returned invalid length \
             {returned_len} (expected {min_footprint}..={buf_byte_len})"
        )));
    }

    // SAFETY: `buf` is 16-byte aligned (>= `align_of::<TOKEN_USER>()`),
    // initialized by `GetTokenInformation(TokenUser)` with at least
    // `size_of::<TOKEN_USER>()` bytes, and remains alive and unmutated while
    // `sid_ptr` (pointing into trailing SID bytes inside `buf`) is read.
    let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let sid_ptr = token_user.User.Sid;
    if sid_ptr.is_null() {
        return Err(RevolverError::ProcessSpawn(
            "TokenUser returned null SID".to_string(),
        ));
    }

    let mut sid_wide_ptr: *mut u16 = null_mut();
    // SAFETY: `sid_ptr` points to a valid SID inside `buf`.
    let conv_sid =
        unsafe { ConvertSidToStringSidW(sid_ptr, &mut sid_wide_ptr) };
    if conv_sid == 0 || sid_wide_ptr.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "ConvertSidToStringSidW failed: {}",
            io::Error::last_os_error()
        )));
    }
    let _sid_guard = LocalWideString(sid_wide_ptr);

    let mut sid_len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
    while unsafe { *sid_wide_ptr.add(sid_len) } != 0 {
        sid_len += 1;
    }
    // SAFETY: `sid_wide_ptr` is valid for `sid_len` UTF-16 code units.
    let sid_units =
        unsafe { std::slice::from_raw_parts(sid_wide_ptr, sid_len) };

    let mut sddl: Vec<u16> = "D:P(A;;GA;;;".encode_utf16().collect();
    sddl.extend_from_slice(sid_units);
    sddl.extend(")\0".encode_utf16());

    let mut sd_ptr: *mut c_void = null_mut();
    // SAFETY: `sddl` is a NUL-terminated UTF-16 SDDL string; on success
    // `sd_ptr` is `LocalAlloc`-allocated and wrapped in
    // `LocalSecurityDescriptor`.
    let conv_sd = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd_ptr,
            null_mut(),
        )
    };
    if conv_sd == 0 || sd_ptr.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(LocalSecurityDescriptor(sd_ptr))
}

/// Generates a unique local named-pipe path with 128 bits of OS-seeded
/// entropy.
fn next_pipe_name_utf16() -> Vec<u16> {
    // SAFETY: `GetCurrentProcessId` is always safe.
    let pid = unsafe { GetCurrentProcessId() };
    let seq = PIPE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let r1 = RandomState::new().build_hasher().finish();
    let r2 = RandomState::new().build_hasher().finish();
    let name =
        format!(r"\\.\pipe\mcp-revolver-{pid}-{seq}-{r1:016x}{r2:016x}");
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Verifies that the connected client end of `server_handle` belongs to
/// `expected_pid`, failing closed on any Win32 error or PID mismatch.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `GetNamedPipeClientProcessId`
/// fails or reports a PID different from `expected_pid`.
pub fn verify_named_pipe_peer_pid(
    server_handle: BorrowedHandle<'_>,
    expected_pid: u32,
) -> Result<()> {
    let mut client_pid: u32 = 0;
    // SAFETY: `server_handle` is a valid borrowed Win32 named pipe server
    // handle.
    let ok = unsafe {
        GetNamedPipeClientProcessId(
            server_handle.as_raw_handle(),
            &mut client_pid,
        )
    };
    if ok == 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "GetNamedPipeClientProcessId failed: {}",
            io::Error::last_os_error()
        )));
    }
    if client_pid != expected_pid {
        return Err(RevolverError::ProcessSpawn(format!(
            "named pipe peer PID mismatch: expected {expected_pid}, observed \
             {client_pid}"
        )));
    }
    Ok(())
}

/// Creates a single-instance, DACL-protected, non-inheritable Windows named
/// pipe pair and verifies local self-PID peer ownership before returning.
pub(crate) fn create_verified_pipe_pair(
    direction: PipeDirection,
) -> Result<WindowsPipePair> {
    let sd = build_current_user_protected_sd()?;
    let pipe_name = next_pipe_name_utf16();

    let (open_mode, client_access) = match direction {
        PipeDirection::ChildStdin => (
            PIPE_ACCESS_OUTBOUND
                | FILE_FLAG_OVERLAPPED
                | FILE_FLAG_FIRST_PIPE_INSTANCE,
            GENERIC_READ,
        ),
        PipeDirection::ChildOutput => (
            PIPE_ACCESS_INBOUND
                | FILE_FLAG_OVERLAPPED
                | FILE_FLAG_FIRST_PIPE_INSTANCE,
            GENERIC_WRITE,
        ),
    };

    let server_sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.as_ptr(),
        bInheritHandle: 0,
    };

    // SAFETY: `pipe_name` is NUL-terminated UTF-16 and `server_sa` references
    // a valid protected security descriptor alive across this call.
    let raw_server = unsafe {
        CreateNamedPipeW(
            pipe_name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE
                | PIPE_READMODE_BYTE
                | PIPE_WAIT
                | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            &server_sa,
        )
    };
    if raw_server == INVALID_HANDLE_VALUE || raw_server.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "CreateNamedPipeW failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw_server` is a valid owned handle returned by
    // `CreateNamedPipeW`.
    let server = unsafe { OwnedHandle::from_raw_handle(raw_server) };

    let client_sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: Opening the sole instance of our just-created local pipe in
    // process with `bInheritHandle = FALSE`.
    let raw_client = unsafe {
        CreateFileW(
            pipe_name.as_ptr(),
            client_access,
            0,
            &client_sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if raw_client == INVALID_HANDLE_VALUE || raw_client.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "CreateFileW in-process pipe pre-connect failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw_client` is a valid owned handle returned by `CreateFileW`.
    let client = unsafe { OwnedHandle::from_raw_handle(raw_client) };

    // SAFETY: `GetCurrentProcessId` is always safe.
    let self_pid = unsafe { GetCurrentProcessId() };
    verify_named_pipe_peer_pid(server.as_handle(), self_pid)?;

    Ok(WindowsPipePair { server, client })
}

/// Opens the Windows `NUL` device for reading with `bInheritHandle = FALSE`
/// (to be marked inheritable only inside `INHERIT_SPAWN_LOCK` for
/// `--build-with`).
pub(crate) fn open_nul_read_handle() -> Result<OwnedHandle> {
    let nul_name: Vec<u16> = "NUL\0".encode_utf16().collect();
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: `nul_name` is a valid NUL-terminated UTF-16 device path.
    let raw = unsafe {
        CreateFileW(
            nul_name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(RevolverError::ProcessSpawn(format!(
            "CreateFileW(NUL) failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `raw` is a valid owned handle returned by `CreateFileW`.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// Wraps a verified overlapped named-pipe server `OwnedHandle` into a Tokio
/// IOCP [`NamedPipeServer`].
pub(crate) fn into_tokio_named_pipe_server(
    handle: OwnedHandle,
) -> std::result::Result<NamedPipeServer, String> {
    let raw = handle.into_raw_handle();
    // SAFETY: `raw` is a valid, exclusively owned, overlapped named-pipe
    // server handle created with `FILE_FLAG_OVERLAPPED` and pre-connected
    // locally.
    unsafe { NamedPipeServer::from_raw_handle(raw) }
        .map_err(|err| format!("NamedPipeServer::from_raw_handle: {err}"))
}

/// Trait import helper to borrow an [`OwnedHandle`] cleanly.
trait OwnedHandleBorrow {
    fn as_handle(&self) -> BorrowedHandle<'_>;
}

impl OwnedHandleBorrow for OwnedHandle {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        std::os::windows::io::AsHandle::as_handle(self)
    }
}
