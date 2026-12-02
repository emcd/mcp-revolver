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

/// Running child MCP server handle (non-Unix compilation stub).
#[cfg(not(unix))]
pub struct ChildProcess {
    /// Exclusive process-group ownership handle.
    pub handle: ManagedGroupHandle<SystemProcessOps>,
    /// Placeholder writer on non-Unix targets.
    pub stdin: Option<tokio::io::Sink>,
    /// Placeholder reader on non-Unix targets.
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
/// via a non-searching, no-fallback `execve` launch primitive on Unix, with
/// `stdin`/`stdout` piped and `stderr` forwarded to proxy `stderr`.
///
/// Ownership via [`ManagedGroupHandle`] is acquired immediately upon
/// group establishment. If subsequent async stream registration fails,
/// bounded identity-anchored teardown runs under `teardown_timeout`,
/// returning [`RevolverError::TeardownUnconfirmed`] if cleanup cannot be
/// confirmed.
///
/// # Host Preconditions
///
/// Embedding hosts using real Unix process spawning must uphold these
/// process-wide invariants for the entire lifetime of all managed children:
/// - `SIGCHLD` must remain `SIG_DFL` without `SA_NOCLDWAIT` (preflight
///   rejects non-default dispositions before `fork()` without mutating host
///   policy, but cannot detect subsequent disposition changes).
/// - No competing waiter (such as `waitpid(-1)` or a custom `SIGCHLD` reaper)
///   may collect managed leaders while handles are live.
/// - On Unix platforms without atomic `pipe2(O_CLOEXEC)` (such as macOS),
///   library-internal spawns serialize pipe setup with `fork()`, while
///   unrelated host process creation that can inherit descriptors (including
///   `fork()` and host spawn APIs) must not race concurrently with spawns.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if preflight validation, `fork`,
/// `chdir`, `execve`, or stream registration fails with confirmed cleanup, or
/// [`RevolverError::TeardownUnconfirmed`] if post-spawn cleanup cannot be
/// confirmed.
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
    #[cfg(not(unix))]
    {
        let _ = (executable, args, cwd, env, teardown_timeout);
        Err(RevolverError::ProcessSpawn(
            "process spawning is only supported on Unix platforms in 0.1"
                .to_string(),
        ))
    }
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
