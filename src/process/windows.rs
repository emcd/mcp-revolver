//! Native Windows `CreateProcessW` launcher with atomic
//! `PROC_THREAD_ATTRIBUTE_JOB_LIST` association, stdio-only
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` isolation under `INHERIT_SPAWN_LOCK`,
//! immediate RAII `ManagedGroupHandle` ownership, and pinned system `cmd.exe`
//! resolution.

use std::ffi::c_void;
use std::io;
use std::mem::{align_of, size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, HANDLE, HANDLE_FLAG_INHERIT,
    SetHandleInformation,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
};

use super::spawn::finalize_spawned_or_teardown;
use super::windows_ops::{self, create_private_job_object};
use super::windows_pipes::{
    PipeDirection, create_verified_pipe_pair, open_nul_read_handle,
};
use super::{ManagedGroupHandle, SystemProcessOps};
use crate::cli::{
    build_windows_command_line, is_ambiguous_windows_relative_path,
    serialize_windows_env_block_utf16, verify_windows_pe_file,
};
use crate::error::{Result, RevolverError};

/// Crate-internal lock held continuously from marking the first child or build
/// stdio handle inheritable (`SetHandleInformation(HANDLE_FLAG_INHERIT)`)
/// through `CreateProcessW` and RAII closing/dropping of every parent copy of
/// those handles on both success and error paths.
static INHERIT_SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Stdio wiring plan for a Windows spawned process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StdioPlan {
    /// Separate peer-verified named pipes for child `stdin`, `stdout`, and
    /// `stderr`.
    ChildPipes,
    /// `NUL` on `stdin` and one merged peer-verified named pipe wired to both
    /// `stdout` and `stderr` (for `--build-with`).
    NullStdinMergedOutput,
}

/// Command-line construction plan for a Windows spawned process.
pub(crate) enum CommandLinePlan<'a> {
    /// Standard MSVC / `CommandLineToArgvW` quoting of `executable` + `args`.
    Argv(&'a [String]),
    /// Explicit raw command line (used for pinned `cmd.exe /d /s /c "..."`).
    Raw(&'a str),
}

/// Environment block strategy for a Windows spawned process.
pub(crate) enum WindowsEnvPlan<'a> {
    /// Explicit native UTF-16 `(name, value)` entries serialized into a sorted
    /// `CREATE_UNICODE_ENVIRONMENT` block.
    ExplicitUtf16(&'a [(Vec<u16>, Vec<u16>)]),
    /// Inherit the proxy's native ambient environment unchanged
    /// (`lpEnvironment = NULL`).
    InheritAmbient,
}

/// Live Windows process owned by [`ManagedGroupHandle`] with verified,
/// non-inheritable overlapped named-pipe server handles ready for Tokio IOCP
/// registration.
pub(crate) struct SpawnedWindowsGroup {
    pub(crate) handle: ManagedGroupHandle<SystemProcessOps>,
    pub(crate) stdin: Option<OwnedHandle>,
    pub(crate) stdout: Option<OwnedHandle>,
    pub(crate) stderr: Option<OwnedHandle>,
}

/// 16-byte-aligned backing storage block satisfying Win32 pointer/struct
/// alignment requirements on both `x86_64` and `aarch64` Windows for opaque
/// `PROC_THREAD_ATTRIBUTE_LIST` buffers.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct AlignedAttrBlock([u8; 16]);

/// RAII guard for a Win32 `PROC_THREAD_ATTRIBUTE_LIST` allocation backed by
/// explicitly 16-byte-aligned storage.
struct ProcThreadAttrList {
    buf: Vec<AlignedAttrBlock>,
    initialized: bool,
}

impl ProcThreadAttrList {
    fn new(attribute_count: u32) -> Result<Self> {
        const {
            assert!(
                align_of::<AlignedAttrBlock>() >= align_of::<*mut c_void>()
            );
            assert!(align_of::<AlignedAttrBlock>() >= align_of::<usize>());
        }

        let mut size: usize = 0;
        // SAFETY: Querying required byte size for `attribute_count` entries.
        let _ = unsafe {
            InitializeProcThreadAttributeList(
                null_mut(),
                attribute_count,
                0,
                &mut size,
            )
        };
        let last_err = io::Error::last_os_error();
        if size == 0
            || last_err.raw_os_error()
                != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        {
            return Err(RevolverError::ProcessSpawn(format!(
                "InitializeProcThreadAttributeList size query failed: \
                 {last_err}"
            )));
        }
        let blocks = size.div_ceil(size_of::<AlignedAttrBlock>());
        let mut buf = vec![AlignedAttrBlock([0u8; 16]); blocks];
        let mut capacity = blocks * size_of::<AlignedAttrBlock>();
        // SAFETY: `buf` is 16-byte aligned (verified >= pointer/usize
        // alignment at compile time) and provides `capacity >= size` writable
        // bytes for Win32 `PROC_THREAD_ATTRIBUTE_LIST` initialization.
        let ok = unsafe {
            InitializeProcThreadAttributeList(
                buf.as_mut_ptr().cast::<c_void>()
                    as LPPROC_THREAD_ATTRIBUTE_LIST,
                attribute_count,
                0,
                &mut capacity,
            )
        };
        if ok == 0 {
            return Err(RevolverError::ProcessSpawn(format!(
                "InitializeProcThreadAttributeList failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(Self {
            buf,
            initialized: true,
        })
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast::<c_void>() as LPPROC_THREAD_ATTRIBUTE_LIST
    }

    fn update_attribute<T>(
        &mut self,
        attribute: usize,
        values: &mut [T],
    ) -> Result<()> {
        // SAFETY: `self` is initialized, and the caller guarantees `values`
        // outlives `CreateProcessW` and `self`.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.as_mut_ptr(),
                0,
                attribute,
                values.as_mut_ptr().cast::<c_void>(),
                std::mem::size_of_val(values),
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            return Err(RevolverError::ProcessSpawn(format!(
                "UpdateProcThreadAttribute(0x{attribute:x}) failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: `self.buf` holds an initialized attribute list.
            unsafe {
                DeleteProcThreadAttributeList(self.as_mut_ptr());
            }
        }
    }
}

/// Resolves Windows's system `cmd.exe` strictly from `GetSystemDirectoryW` +
/// `\cmd.exe` (never bare `cmd.exe` from runtime `PATH`) and runs diagnostic
/// PE verification on it.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `GetSystemDirectoryW` fails or
/// the resulting `cmd.exe` path fails PE verification.
pub(crate) fn resolve_system_cmd_exe() -> Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is valid for `buf.len()` `u16` elements.
        let written =
            unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) }
                as usize;
        if written == 0 {
            return Err(RevolverError::ProcessSpawn(format!(
                "GetSystemDirectoryW failed: {}",
                io::Error::last_os_error()
            )));
        }
        if written < buf.len() {
            buf.truncate(written);
            break;
        }
        buf.resize(written + 1, 0);
    }
    let sys_dir = PathBuf::from(OsString::from_wide(&buf));
    let cmd_path = sys_dir.join("cmd.exe");
    verify_windows_pe_file("cmd.exe", &cmd_path).map_err(|err| {
        RevolverError::ProcessSpawn(format!(
            "system cmd.exe verification failed: {err}"
        ))
    })?;
    Ok(cmd_path)
}

/// Spawns a Windows process atomically associated with a private,
/// non-inheritable Job Object (`PROC_THREAD_ATTRIBUTE_JOB_LIST` +
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), immediately binds `ManagedGroupHandle`
/// ownership prior to `ResumeThread`, and runs bounded rollback if resuming
/// fails.
pub(crate) async fn spawn_windows_job_group(
    executable: &Path,
    cmd_plan: CommandLinePlan<'_>,
    cwd: &Path,
    env_plan: WindowsEnvPlan<'_>,
    stdio_plan: StdioPlan,
    source_kind: &'static str,
    teardown_timeout: Duration,
) -> Result<SpawnedWindowsGroup> {
    if !executable.is_absolute()
        || executable
            .to_str()
            .is_some_and(is_ambiguous_windows_relative_path)
    {
        return Err(RevolverError::ProcessSpawn(format!(
            "Windows executable path '{}' must be strictly absolute \
             (drive-relative and root-relative paths are refused)",
            executable.display()
        )));
    }
    verify_windows_pe_file(&executable.to_string_lossy(), executable)
        .map_err(|err| RevolverError::ProcessSpawn(err.to_string()))?;

    let app_name_wide: Vec<u16> = executable
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if app_name_wide[..app_name_wide.len() - 1].contains(&0) {
        return Err(RevolverError::ProcessSpawn(
            "executable path must not contain NUL".to_string(),
        ));
    }

    let cmd_str = match cmd_plan {
        CommandLinePlan::Raw(raw) => raw.to_string(),
        CommandLinePlan::Argv(args) => {
            build_windows_command_line(&executable.to_string_lossy(), args)
        },
    };
    let mut cmd_line_wide: Vec<u16> =
        cmd_str.encode_utf16().chain(std::iter::once(0)).collect();
    if cmd_line_wide[..cmd_line_wide.len() - 1].contains(&0) {
        return Err(RevolverError::ProcessSpawn(
            "command line must not contain NUL".to_string(),
        ));
    }

    let cwd_wide: Vec<u16> = cwd
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut env_block: Option<Vec<u16>> = match env_plan {
        WindowsEnvPlan::ExplicitUtf16(entries) => Some(
            serialize_windows_env_block_utf16(entries)
                .map_err(|err| RevolverError::ProcessSpawn(err.to_string()))?,
        ),
        WindowsEnvPlan::InheritAmbient => None,
    };

    // Private, non-inheritable Job Object; never placed in
    // PROC_THREAD_ATTRIBUTE_HANDLE_LIST and never duplicated/exposed.
    let job_handle = create_private_job_object()?;

    // Create all pipes and NUL handles initially non-inheritable and verify
    // local self-PID peer ownership BEFORE acquiring INHERIT_SPAWN_LOCK or
    // marking any handle inheritable.
    let (
        server_stdin,
        server_stdout,
        server_stderr,
        client_stdin,
        client_stdout,
        client_stderr,
    ) = match stdio_plan {
        StdioPlan::ChildPipes => {
            let stdin_pair =
                create_verified_pipe_pair(PipeDirection::ChildStdin)?;
            let stdout_pair =
                create_verified_pipe_pair(PipeDirection::ChildOutput)?;
            let stderr_pair =
                create_verified_pipe_pair(PipeDirection::ChildOutput)?;
            (
                Some(stdin_pair.server),
                Some(stdout_pair.server),
                Some(stderr_pair.server),
                stdin_pair.client,
                stdout_pair.client,
                Some(stderr_pair.client),
            )
        },
        StdioPlan::NullStdinMergedOutput => {
            let nul_in = open_nul_read_handle()?;
            let merged_pair =
                create_verified_pipe_pair(PipeDirection::ChildOutput)?;
            (
                None,
                Some(merged_pair.server),
                None,
                nul_in,
                merged_pair.client,
                None,
            )
        },
    };

    // Hold INHERIT_SPAWN_LOCK continuously from marking the first stdio handle
    // inheritable through CreateProcessW and RAII closing/dropping of every
    // parent copy of those handles on both success and every error path.
    let created = {
        let _spawn_guard = INHERIT_SPAWN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Nested scope guarantees all client-side OwnedHandles are closed
        // BEFORE `_spawn_guard` is released on both Ok and Err returns.
        create_process_under_inherit_lock(
            &app_name_wide,
            &mut cmd_line_wide,
            &cwd_wide,
            env_block.as_deref_mut(),
            &job_handle,
            client_stdin,
            client_stdout,
            client_stderr,
        )
    }?;

    let CreatedWindowsProcess {
        pid,
        process_handle,
        thread_handle,
    } = created;

    // Immediately bind process_handle + private job_handle into an active
    // ManagedGroupHandle BEFORE ResumeThread or any subsequent setup step.
    let ops = SystemProcessOps::from_windows_handles(
        windows_ops::WindowsProcessHandles::new(process_handle, job_handle),
    );
    let handle = ManagedGroupHandle::new(pid, pid, source_kind, ops);

    let (handle, ()) = finalize_spawned_or_teardown(
        handle,
        source_kind,
        teardown_timeout,
        move || resume_primary_thread(&thread_handle),
    )
    .await?;

    Ok(SpawnedWindowsGroup {
        handle,
        stdin: server_stdin,
        stdout: server_stdout,
        stderr: server_stderr,
    })
}

struct CreatedWindowsProcess {
    pid: i32,
    process_handle: OwnedHandle,
    thread_handle: OwnedHandle,
}

#[allow(clippy::too_many_arguments)]
fn create_process_under_inherit_lock(
    app_name_wide: &[u16],
    cmd_line_wide: &mut [u16],
    cwd_wide: &[u16],
    env_block: Option<&mut [u16]>,
    job_handle: &OwnedHandle,
    client_stdin: OwnedHandle,
    client_stdout: OwnedHandle,
    client_stderr: Option<OwnedHandle>,
) -> Result<CreatedWindowsProcess> {
    // Take ownership of all inheritable child/build handles in this function
    // so every handle is unconditionally closed on drop before the caller
    // releases INHERIT_SPAWN_LOCK.
    let h_stdin = client_stdin.as_raw_handle();
    let h_stdout = client_stdout.as_raw_handle();
    let h_stderr = client_stderr
        .as_ref()
        .map_or(h_stdout, AsRawHandle::as_raw_handle);

    mark_inheritable(h_stdin)?;
    mark_inheritable(h_stdout)?;
    if let Some(ref stderr_h) = client_stderr {
        mark_inheritable(stderr_h.as_raw_handle())?;
    }

    let mut inherit_list: Vec<HANDLE> = if client_stderr.is_some() {
        vec![h_stdin, h_stdout, h_stderr]
    } else {
        vec![h_stdin, h_stdout]
    };
    let mut job_list: [HANDLE; 1] = [job_handle.as_raw_handle()];

    // Two attributes: stdio-only HANDLE_LIST + atomic JOB_LIST.
    // Fails closed with typed ProcessSpawn refusal and zero uncontained
    // fallback if the enclosing Job or OS rejects either attribute.
    let mut attr_list = ProcThreadAttrList::new(2)?;
    attr_list.update_attribute(
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
        &mut inherit_list,
    )?;
    attr_list.update_attribute(
        PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
        &mut job_list,
    )?;

    // SAFETY: `STARTUPINFOEXW` is plain old data.
    let mut startup_ex: STARTUPINFOEXW = unsafe { zeroed() };
    startup_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup_ex.StartupInfo.hStdInput = h_stdin;
    startup_ex.StartupInfo.hStdOutput = h_stdout;
    startup_ex.StartupInfo.hStdError = h_stderr;
    startup_ex.lpAttributeList = attr_list.as_mut_ptr();

    // SAFETY: `PROCESS_INFORMATION` is plain old data.
    let mut proc_info: PROCESS_INFORMATION = unsafe { zeroed() };

    let env_ptr = env_block
        .map_or(null_mut(), |slice| slice.as_mut_ptr().cast::<c_void>());

    // CREATE_NEW_PROCESS_GROUP is retained solely to isolate the child from
    // interactive Ctrl-C pressed on the proxy's console; the proxy never
    // invokes outbound GenerateConsoleCtrlEvent.
    let flags = CREATE_SUSPENDED
        | CREATE_NEW_PROCESS_GROUP
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT;

    // SAFETY: All wide buffers, handle lists, and `startup_ex` remain valid
    // across `CreateProcessW`. `client_stdin`/`client_stdout`/`client_stderr`
    // are dropped right after this call returns while `INHERIT_SPAWN_LOCK` is
    // still held.
    let ok = unsafe {
        CreateProcessW(
            app_name_wide.as_ptr(),
            cmd_line_wide.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            env_ptr,
            cwd_wide.as_ptr(),
            &startup_ex.StartupInfo,
            &mut proc_info,
        )
    };
    if ok == 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "CreateProcessW failed (atomic Job/handle launch refused): {}",
            io::Error::last_os_error()
        )));
    }

    // Wrap returned OS handles immediately in RAII `OwnedHandle`s.
    // SAFETY: `CreateProcessW` succeeded and returned valid owned process and
    // primary thread handles.
    let process_handle =
        unsafe { OwnedHandle::from_raw_handle(proc_info.hProcess) };
    // SAFETY: Same as above for `hThread`.
    let thread_handle =
        unsafe { OwnedHandle::from_raw_handle(proc_info.hThread) };
    let pid = i32::try_from(proc_info.dwProcessId).unwrap_or(i32::MAX);

    drop(client_stderr);
    drop(client_stdout);
    drop(client_stdin);

    Ok(CreatedWindowsProcess {
        pid,
        process_handle,
        thread_handle,
    })
}

fn mark_inheritable(handle: HANDLE) -> Result<()> {
    // SAFETY: `handle` is a valid owned handle created by this process.
    let ok = unsafe {
        SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
    };
    if ok == 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "SetHandleInformation(HANDLE_FLAG_INHERIT) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn resume_primary_thread(
    thread_handle: &OwnedHandle,
) -> std::result::Result<(), String> {
    // SAFETY: `thread_handle` is the valid owned primary thread handle of our
    // suspended child process.
    let prev_suspend_count =
        unsafe { ResumeThread(thread_handle.as_raw_handle()) };
    if prev_suspend_count == u32::MAX {
        return Err(format!(
            "ResumeThread failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}
