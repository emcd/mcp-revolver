//! Child and build-shell spawning with immediate [`ManagedGroupHandle`]
//! ownership and bounded cleanup on post-spawn stream setup failure.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, BufReader};
use tokio::task::JoinHandle;

#[cfg(unix)]
use super::unix;
use super::{
    ManagedGroupHandle, ProcessOps, SystemProcessOps, TeardownOutcome,
};
#[cfg(windows)]
use super::{windows, windows_pipes};
use crate::error::{Result, RevolverError};

/// Running child MCP server handle with piped `stdin`/`stdout` and forwarded
/// `stderr`.
#[cfg(unix)]
pub struct ChildProcess {
    /// Exclusive process-group ownership handle.
    pub handle: ManagedGroupHandle<SystemProcessOps>,
    /// Async non-blocking writer connected to child `stdin`.
    pub stdin: Option<tokio::net::unix::pipe::Sender>,
    /// Buffered async non-blocking reader connected to child `stdout`.
    pub stdout: Option<BufReader<tokio::net::unix::pipe::Receiver>>,
    stderr_task: Option<JoinHandle<()>>,
}

/// Running child MCP server handle with IOCP named-pipe `stdin`/`stdout` and
/// forwarded `stderr` on Windows.
#[cfg(windows)]
pub struct ChildProcess {
    /// Exclusive Win32 Job Object ownership handle.
    pub handle: ManagedGroupHandle<SystemProcessOps>,
    /// Async IOCP writer connected to child `stdin`.
    pub stdin: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    /// Buffered async IOCP reader connected to child `stdout`.
    pub stdout:
        Option<BufReader<tokio::net::windows::named_pipe::NamedPipeServer>>,
    stderr_task: Option<JoinHandle<()>>,
}

/// Running child MCP server handle (unsupported-platform compilation stub).
#[cfg(not(any(unix, windows)))]
pub struct ChildProcess {
    /// Exclusive process-group ownership handle.
    pub handle: ManagedGroupHandle<SystemProcessOps>,
    /// Placeholder writer on unsupported targets.
    pub stdin: Option<tokio::io::Sink>,
    /// Placeholder reader on unsupported targets.
    pub stdout: Option<BufReader<tokio::io::Empty>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl ChildProcess {
    /// Returns the child leader PID.
    #[must_use]
    pub const fn pid(&self) -> i32 {
        self.handle.pid()
    }

    /// Returns the child process group ID.
    #[must_use]
    pub const fn pgid(&self) -> i32 {
        self.handle.pgid()
    }

    /// Drops child `stdin`, runs identity-anchored teardown under `timeout`,
    /// and awaits the `stderr` forwarding task cleanly.
    pub async fn teardown(&mut self, timeout: Duration) -> TeardownOutcome {
        self.stdin.take();
        let outcome = self.handle.teardown(timeout).await;
        if let Some(mut task) = self.stderr_task.take() {
            let drain = (timeout / 4).min(Duration::from_millis(50));
            if tokio::time::timeout(drain, &mut task).await.is_err() {
                task.abort();
            }
        }
        outcome
    }
}

/// Completes fallible post-spawn setup while already holding an active
/// [`ManagedGroupHandle`].
///
/// If `setup` fails, immediately executes bounded identity-anchored teardown
/// under `teardown_timeout`: confirmed cleanup returns
/// [`RevolverError::ProcessSpawn`], while unconfirmed cleanup propagates
/// [`RevolverError::TeardownUnconfirmed`] so callers latch terminal state.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] when `setup` fails and cleanup is
/// confirmed, or [`RevolverError::TeardownUnconfirmed`] when `setup` fails and
/// process-group cleanup cannot be confirmed.
pub async fn finalize_spawned_or_teardown<O, T, F>(
    mut handle: ManagedGroupHandle<O>,
    source_kind: &'static str,
    teardown_timeout: Duration,
    setup: F,
) -> Result<(ManagedGroupHandle<O>, T)>
where
    O: ProcessOps,
    F: FnOnce() -> std::result::Result<T, String>,
{
    match setup() {
        Ok(value) => Ok((handle, value)),
        Err(setup_err) => match handle.teardown(teardown_timeout).await {
            TeardownOutcome::Confirmed { .. } => {
                Err(RevolverError::ProcessSpawn(setup_err))
            },
            TeardownOutcome::Unconfirmed { pgid, reason } => {
                Err(RevolverError::TeardownUnconfirmed {
                    pgid,
                    source_kind,
                    reason: format!(
                        "post-spawn setup failed ({setup_err}) and cleanup \
                         was unconfirmed: {reason}"
                    ),
                })
            },
        },
    }
}

/// Spawns a child server process using the pinned absolute executable path
/// via a non-searching, no-fallback launch primitive (`execve` on Unix;
/// explicit-`lpApplicationName` `CreateProcessW` on a verified native PE
/// `.exe` on Windows), with `stdin`/`stdout` piped and `stderr` forwarded to
/// proxy `stderr`.
///
/// Ownership via [`ManagedGroupHandle`] is acquired immediately upon
/// group/Job establishment. If subsequent async stream registration fails,
/// bounded identity-anchored teardown runs under `teardown_timeout`,
/// returning [`RevolverError::TeardownUnconfirmed`] if cleanup cannot be
/// confirmed.
///
/// # Host Preconditions
///
/// Embedding hosts using real OS process spawning must uphold these
/// process-wide invariants for the entire lifetime of all managed children:
/// - **Unix:** `SIGCHLD` must remain `SIG_DFL` without `SA_NOCLDWAIT`
///   (preflight rejects non-default dispositions before `fork()` without
///   mutating host policy, but cannot detect subsequent disposition changes);
///   no competing waiter (such as `waitpid(-1)` or a custom `SIGCHLD` reaper)
///   may collect managed leaders while handles are live; on Unix targets
///   without atomic `pipe2(O_CLOEXEC)` (such as macOS), avoid concurrent
///   unrelated host process creation that can inherit descriptors while
///   library spawns are in flight.
/// - **Windows:** Library spawns isolate their own `HANDLE_FLAG_INHERIT` +
///   `CreateProcessW` window under a crate-internal lock and pass stdio-only
///   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, but unrelated host code in the same
///   process must not race raw `CreateProcessW(..., bInheritHandles = TRUE)`
///   calls without an attribute list during spawns. Job Object kill-on-close
///   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) is lifecycle management (not a
///   same-user security sandbox): it applies strictly to Job-contained members
///   upon closure of the proxy's last private Job handle, assumes no external
///   actor with privilege over the proxy duplicates that handle, does not
///   govern work delegated to external services outside the Job, and makes no
///   claim of synchronous exit completion on abrupt future drop or OS-forced
///   process termination. Argument delivery follows standard MSVC /
///   `CommandLineToArgvW` quoting rules.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if preflight validation, launch,
/// enclosing-Job association, peer verification, or stream registration fails
/// with confirmed cleanup, or [`RevolverError::TeardownUnconfirmed`] if
/// post-spawn cleanup cannot be confirmed.
pub async fn spawn_child_process(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    teardown_timeout: Duration,
) -> Result<ChildProcess> {
    #[cfg(unix)]
    {
        spawn_child_with_registrar(
            executable,
            args,
            cwd,
            env,
            teardown_timeout,
            register_unix_child_pipes,
        )
        .await
    }
    #[cfg(windows)]
    {
        spawn_child_with_registrar(
            executable,
            args,
            cwd,
            env,
            teardown_timeout,
            register_windows_child_pipes,
        )
        .await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (executable, args, cwd, env, teardown_timeout);
        Err(RevolverError::ProcessSpawn(
            "process spawning is only supported on Unix and Windows platforms"
                .to_string(),
        ))
    }
}

/// Spawns a Windows child server process using native UTF-16 `(name, value)`
/// environment entries directly (without UTF-8 conversion).
///
/// # Host Preconditions
///
/// Embedding hosts on Windows must uphold the handle-inheritance precondition:
/// while `mcp-revolver` serializes its own `HANDLE_FLAG_INHERIT` +
/// `CreateProcessW` window via a crate-internal lock and passes stdio-only
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, unrelated host code in the same
/// process must not race raw `CreateProcessW(..., bInheritHandles = TRUE)`
/// calls without an attribute list during spawns.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if PE verification, enclosing-Job
/// association, named-pipe peer verification, `CreateProcessW`, `ResumeThread`,
/// or IOCP pipe registration fails with confirmed cleanup, or
/// [`RevolverError::TeardownUnconfirmed`] if post-spawn rollback cannot be
/// confirmed.
#[cfg(windows)]
pub async fn spawn_child_process_utf16(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env_utf16: &[(Vec<u16>, Vec<u16>)],
    teardown_timeout: Duration,
) -> Result<ChildProcess> {
    spawn_windows_child_with_registrar_utf16(
        executable,
        args,
        cwd,
        env_utf16,
        teardown_timeout,
        register_windows_child_pipes,
    )
    .await
}

/// Registered Windows child async IOCP named pipes ready to assemble a
/// [`ChildProcess`].
#[cfg(windows)]
pub type RegisteredChildPipes = (
    Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    Option<BufReader<tokio::net::windows::named_pipe::NamedPipeServer>>,
    Option<tokio::net::windows::named_pipe::NamedPipeServer>,
);

#[cfg(windows)]
fn register_windows_child_pipes(
    _pid: i32,
    stdin_h: Option<std::os::windows::io::OwnedHandle>,
    stdout_h: Option<std::os::windows::io::OwnedHandle>,
    stderr_h: Option<std::os::windows::io::OwnedHandle>,
) -> std::result::Result<RegisteredChildPipes, String> {
    let stdin = match stdin_h {
        Some(h) => Some(windows_pipes::into_tokio_named_pipe_server(h)?),
        None => None,
    };
    let stdout = match stdout_h {
        Some(h) => Some(BufReader::new(
            windows_pipes::into_tokio_named_pipe_server(h)?,
        )),
        None => None,
    };
    let stderr = match stderr_h {
        Some(h) => Some(windows_pipes::into_tokio_named_pipe_server(h)?),
        None => None,
    };
    Ok((stdin, stdout, stderr))
}

/// Spawns a Windows child process through the production Job Object +
/// `CreateProcessW` launcher and runs `registrar` while the live process is
/// already owned by [`ManagedGroupHandle`].
///
/// Exposed for deterministic post-spawn fault injection tests against the real
/// production launch path.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if launch fails or `registrar`
/// fails with confirmed teardown, or [`RevolverError::TeardownUnconfirmed`]
/// if post-spawn cleanup cannot be confirmed.
#[cfg(windows)]
pub async fn spawn_child_with_registrar<F>(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    teardown_timeout: Duration,
    registrar: F,
) -> Result<ChildProcess>
where
    F: FnOnce(
        i32,
        Option<std::os::windows::io::OwnedHandle>,
        Option<std::os::windows::io::OwnedHandle>,
        Option<std::os::windows::io::OwnedHandle>,
    ) -> std::result::Result<RegisteredChildPipes, String>,
{
    let env_utf16: Vec<(Vec<u16>, Vec<u16>)> = env
        .iter()
        .map(|(k, v)| {
            (crate::cli::str_to_utf16(k), crate::cli::str_to_utf16(v))
        })
        .collect();
    spawn_windows_child_with_registrar_utf16(
        executable,
        args,
        cwd,
        &env_utf16,
        teardown_timeout,
        registrar,
    )
    .await
}

#[cfg(windows)]
async fn spawn_windows_child_with_registrar_utf16<F>(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env_utf16: &[(Vec<u16>, Vec<u16>)],
    teardown_timeout: Duration,
    registrar: F,
) -> Result<ChildProcess>
where
    F: FnOnce(
        i32,
        Option<std::os::windows::io::OwnedHandle>,
        Option<std::os::windows::io::OwnedHandle>,
        Option<std::os::windows::io::OwnedHandle>,
    ) -> std::result::Result<RegisteredChildPipes, String>,
{
    let spawned = windows::spawn_windows_job_group(
        executable,
        windows::CommandLinePlan::Argv(args),
        cwd,
        windows::WindowsEnvPlan::ExplicitUtf16(env_utf16),
        windows::StdioPlan::ChildPipes,
        "child",
        teardown_timeout,
    )
    .await?;
    let pid = spawned.handle.pid();
    let (stdin_h, stdout_h, stderr_h) =
        (spawned.stdin, spawned.stdout, spawned.stderr);
    let (handle, (stdin, stdout, stderr_rx)) = finalize_spawned_or_teardown(
        spawned.handle,
        "child",
        teardown_timeout,
        move || registrar(pid, stdin_h, stdout_h, stderr_h),
    )
    .await?;

    let stderr_task = stderr_rx.map(|mut reader| {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut sink = tokio::io::stderr();
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if sink.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                let _ = sink.flush().await;
            }
        })
    });

    Ok(ChildProcess {
        handle,
        stdin,
        stdout,
        stderr_task,
    })
}

/// Registered Unix child async pipes ready to assemble a [`ChildProcess`].
#[cfg(unix)]
pub type RegisteredChildPipes = (
    Option<tokio::net::unix::pipe::Sender>,
    Option<BufReader<tokio::net::unix::pipe::Receiver>>,
    Option<tokio::net::unix::pipe::Receiver>,
);

#[cfg(unix)]
fn register_unix_child_pipes(
    _pid: i32,
    stdin_fd: Option<std::os::fd::OwnedFd>,
    stdout_fd: Option<std::os::fd::OwnedFd>,
    stderr_fd: Option<std::os::fd::OwnedFd>,
) -> std::result::Result<RegisteredChildPipes, String> {
    use tokio::net::unix::pipe::{Receiver, Sender};

    let stdin = match stdin_fd {
        Some(fd) => Some(
            Sender::from_owned_fd(fd)
                .map_err(|err| format!("stdin pipe: {err}"))?,
        ),
        None => None,
    };
    let stdout = match stdout_fd {
        Some(fd) => {
            let rx = Receiver::from_owned_fd(fd)
                .map_err(|err| format!("stdout pipe: {err}"))?;
            Some(BufReader::new(rx))
        },
        None => None,
    };
    let stderr = match stderr_fd {
        Some(fd) => Some(
            Receiver::from_owned_fd(fd)
                .map_err(|err| format!("stderr pipe: {err}"))?,
        ),
        None => None,
    };
    Ok((stdin, stdout, stderr))
}

/// Spawns a Unix child process through the production `execve` launcher and
/// runs `registrar` while the live process is already owned by
/// [`ManagedGroupHandle`].
///
/// Exposed for deterministic post-spawn fault injection tests against the real
/// production launch path. Subject to the same lifetime-wide Unix host
/// preconditions documented on [`spawn_child_process`].
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if launch fails or `registrar`
/// fails with confirmed teardown, or [`RevolverError::TeardownUnconfirmed`]
/// if post-spawn cleanup cannot be confirmed.
#[cfg(unix)]
pub async fn spawn_child_with_registrar<F>(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    teardown_timeout: Duration,
    registrar: F,
) -> Result<ChildProcess>
where
    F: FnOnce(
        i32,
        Option<std::os::fd::OwnedFd>,
        Option<std::os::fd::OwnedFd>,
        Option<std::os::fd::OwnedFd>,
    ) -> std::result::Result<RegisteredChildPipes, String>,
{
    let spawned = unix::spawn_execve_group(
        executable,
        args,
        cwd,
        env,
        unix::StdioPlan::ChildPipes,
        "child",
        teardown_timeout,
    )
    .await?;
    let pid = spawned.handle.pid();
    let (stdin_fd, stdout_fd, stderr_fd) =
        (spawned.stdin, spawned.stdout, spawned.stderr);
    let (handle, (stdin, stdout, stderr_rx)) = finalize_spawned_or_teardown(
        spawned.handle,
        "child",
        teardown_timeout,
        move || registrar(pid, stdin_fd, stdout_fd, stderr_fd),
    )
    .await?;

    let stderr_task = stderr_rx.map(|mut reader| {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut sink = tokio::io::stderr();
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if sink.write_all(&buf[..n]).await.is_err() {
                    break;
                }
                let _ = sink.flush().await;
            }
        })
    });

    Ok(ChildProcess {
        handle,
        stdin,
        stdout,
        stderr_task,
    })
}

/// Spawns an operator `--build-with` command in its own process group with
/// null `stdin` and a single merged pipe capturing both `stdout` and `stderr`.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if launch or pipe registration
/// fails with confirmed cleanup, or [`RevolverError::TeardownUnconfirmed`] if
/// post-spawn cleanup cannot be confirmed.
#[cfg(unix)]
pub(crate) async fn spawn_build_shell(
    command: &str,
    cwd: &Path,
    ambient_env: &BTreeMap<String, String>,
    teardown_timeout: Duration,
) -> Result<(
    ManagedGroupHandle<SystemProcessOps>,
    tokio::net::unix::pipe::Receiver,
)> {
    let sh_path = Path::new("/bin/sh");
    let args = vec!["-c".to_string(), command.to_string()];
    let spawned = unix::spawn_execve_group(
        sh_path,
        &args,
        cwd,
        ambient_env,
        unix::StdioPlan::NullStdinMergedOutput,
        "build",
        teardown_timeout,
    )
    .await?;
    let stdout_fd = spawned.stdout;
    finalize_spawned_or_teardown(
        spawned.handle,
        "build",
        teardown_timeout,
        move || {
            let fd = stdout_fd.ok_or_else(|| {
                "build shell missing merged output pipe".to_string()
            })?;
            tokio::net::unix::pipe::Receiver::from_owned_fd(fd)
                .map_err(|err| format!("build output pipe: {err}"))
        },
    )
    .await
}

/// Spawns an operator `--build-with` command on Windows using pinned system
/// `cmd.exe` (`GetSystemDirectoryW` + `\cmd.exe`, `/d /s /c`) inside its own
/// private, non-inheritable, atomically associated Job Object with `NUL`
/// `stdin` and a single merged peer-verified async named pipe for `stdout` and
/// `stderr`.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `cmd.exe` resolution, Job
/// creation/association, `CreateProcessW`, or pipe registration fails with
/// confirmed cleanup, or [`RevolverError::TeardownUnconfirmed`] if post-spawn
/// rollback cannot be confirmed.
#[cfg(windows)]
pub(crate) async fn spawn_build_shell(
    command: &str,
    cwd: &Path,
    env_plan: windows::WindowsEnvPlan<'_>,
    teardown_timeout: Duration,
) -> Result<(
    ManagedGroupHandle<SystemProcessOps>,
    tokio::net::windows::named_pipe::NamedPipeServer,
)> {
    let cmd_path = windows::resolve_system_cmd_exe()?;
    let cmd_exe_quoted =
        crate::cli::quote_windows_arg(&cmd_path.to_string_lossy());
    let raw_cmdline = format!("{cmd_exe_quoted} /d /s /c \"{command}\"");
    let spawned = windows::spawn_windows_job_group(
        &cmd_path,
        windows::CommandLinePlan::Raw(&raw_cmdline),
        cwd,
        env_plan,
        windows::StdioPlan::NullStdinMergedOutput,
        "build",
        teardown_timeout,
    )
    .await?;
    let stdout_h = spawned.stdout;
    finalize_spawned_or_teardown(
        spawned.handle,
        "build",
        teardown_timeout,
        move || {
            let h = stdout_h.ok_or_else(|| {
                "build shell missing merged output pipe".to_string()
            })?;
            windows_pipes::into_tokio_named_pipe_server(h)
        },
    )
    .await
}
