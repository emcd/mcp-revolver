//! Unix process-group launch (`fork` + `setpgid` + `chdir` + `execve`),
//! non-reaping exit observation (`waitid(WNOWAIT)`), and reaping primitives.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

pub use super::unix_ops::classify_pgrp_members;
#[cfg(target_os = "macos")]
pub use super::unix_ops::observe_group_before_reap as observe_macos_pgrp_before_reap;
pub(super) use super::unix_ops::{
    observe_group_before_reap, poll_exit_nonreaping,
    probe_group_at_reap_boundary, signal_group, try_reap,
};
use super::unix_ops::{report_exec_stage_errno_and_exit, write_all_intr};
pub(super) use super::unix_pipes::StdioPlan;
use super::unix_pipes::{
    ChildPipeSet, create_cloexec_pipe, set_fd_nonblocking,
};
use crate::error::{Result, RevolverError};
use crate::process::{
    GroupSignal, ManagedGroupHandle, PollExitOutcome, ReapOutcome,
    SystemProcessOps, TeardownOutcome,
};

const TAG_PGID_READY: u8 = 0xAA;
const STAGE_SETPGID: u8 = 1;
const STAGE_STDIO: u8 = 2;
const STAGE_CHDIR: u8 = 3;
const STAGE_EXECVE: u8 = 4;
const ERROR_FRAME_LEN: usize = 5;
const MAX_EXEC_STATUS_LEN: usize = 6;

/// Validates a queried `SIGCHLD` disposition (`sa_sigaction` and `sa_flags`)
/// for compatibility with exclusive non-reaping process-group ownership.
///
/// Requires `SIG_DFL` without `SA_NOCLDWAIT`. Rejects `SIG_IGN` and
/// `SA_NOCLDWAIT` (kernel auto-reaping) as well as any custom `SIGCHLD`
/// handler (which could reap managed leaders concurrently between
/// `waitid(WNOWAIT)` observation and signalling).
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] when `SIGCHLD` is not configured as
/// `SIG_DFL` without `SA_NOCLDWAIT`.
pub fn validate_sigchld_disposition(
    handler: usize,
    flags: libc::c_int,
) -> Result<()> {
    if handler == libc::SIG_IGN {
        return Err(RevolverError::ProcessSpawn(
            "unsupported SIGCHLD disposition (SIG_IGN causes kernel \
             auto-reaping and invalidates process-group ownership); restore \
             SIG_DFL before spawning"
                .to_string(),
        ));
    }
    if (flags & libc::SA_NOCLDWAIT) != 0 {
        return Err(RevolverError::ProcessSpawn(
            "unsupported SIGCHLD disposition (SA_NOCLDWAIT causes kernel \
             auto-reaping and invalidates process-group ownership); clear \
             SA_NOCLDWAIT before spawning"
                .to_string(),
        ));
    }
    if handler != libc::SIG_DFL {
        return Err(RevolverError::ProcessSpawn(
            "unsupported SIGCHLD disposition (custom signal handler \
             installed; only SIG_DFL without SA_NOCLDWAIT is supported for \
             exclusive process-group ownership); restore SIG_DFL before \
             spawning"
                .to_string(),
        ));
    }
    Ok(())
}

/// Queries the current process's `SIGCHLD` disposition without mutating global
/// signal state, refusing to spawn unless `SIGCHLD` is `SIG_DFL` without
/// `SA_NOCLDWAIT`.
///
/// Preflight validation checks a point-in-time snapshot; embedding hosts must
/// preserve `SIG_DFL` without `SA_NOCLDWAIT` and run no competing child waiter
/// (such as `waitpid(-1)` or a custom `SIGCHLD` reaper) for the entire
/// lifetime of all managed children.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `sigaction` fails or `SIGCHLD`
/// is not `SIG_DFL` without `SA_NOCLDWAIT`.
pub fn validate_sigchld_reaping_policy() -> Result<()> {
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    let rc =
        unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old) };
    if rc != 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "sigaction(SIGCHLD) query failed: {}",
            io::Error::last_os_error()
        )));
    }
    validate_sigchld_disposition(old.sa_sigaction, old.sa_flags)
}

/// Explicitly installs default `SIGCHLD` disposition (`SIG_DFL`, flags `0`)
/// for the standalone `mcp-revolver` binary entrypoint, clearing any inherited
/// `SIG_IGN` or `SA_NOCLDWAIT` before spawning managed children.
///
/// Library hosts should NOT call this silently unless they own process-global
/// signal policy.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `sigaction(SIGCHLD, SIG_DFL)`
/// fails.
pub fn install_default_sigchld_for_binary() -> Result<()> {
    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    act.sa_sigaction = libc::SIG_DFL;
    act.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut act.sa_mask);
    }
    let rc =
        unsafe { libc::sigaction(libc::SIGCHLD, &act, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(RevolverError::ProcessSpawn(format!(
            "sigaction(SIGCHLD, SIG_DFL) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// Child-side setup stage that reported an `errno` across the exec-status pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStage {
    /// `setpgid(0, 0)` failed prior to stdio wiring or `execve`.
    Setpgid,
    /// `dup2` stdio wiring failed after `setpgid(0, 0)`.
    Stdio,
    /// `chdir` failed after `setpgid(0, 0)`.
    Chdir,
    /// `execve` failed after `setpgid(0, 0)`.
    Execve,
}

impl ExecStage {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            STAGE_SETPGID => Some(Self::Setpgid),
            STAGE_STDIO => Some(Self::Stdio),
            STAGE_CHDIR => Some(Self::Chdir),
            STAGE_EXECVE => Some(Self::Execve),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Setpgid => "setpgid",
            Self::Stdio => "stdio setup",
            Self::Chdir => "chdir",
            Self::Execve => "execve",
        }
    }
}

/// Classification of the bounded exec-status pipe read after `fork()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecPipeOutcome {
    /// Child affirmatively wrote the post-`setpgid` readiness sentinel and
    /// closed the `O_CLOEXEC` status pipe with no reported setup or `execve`
    /// error.
    ///
    /// This establishes exclusive process-group ownership (`pgid == pid`) and
    /// absence of reported launch errors; it does not prove application
    /// readiness or rule out a pre-`execve` death after the sentinel (which is
    /// safely observed and reaped via the promoted [`ManagedGroupHandle`]).
    GroupEstablishedNoExecError,
    /// Child wrote a complete `(stage, errno)` error frame and exited.
    ChildError {
        /// Setup stage where the child failed.
        stage: ExecStage,
        /// Raw OS `errno` captured in the child.
        errno: i32,
        /// `true` if the child had affirmatively established `setpgid(0, 0)`
        /// prior to failing.
        pgid_confirmed: bool,
    },
    /// Status pipe closed with 0 bytes (bare EOF without affirmative proof),
    /// returned a short/invalid frame, encountered an I/O error, or timed out.
    /// Never treated as launch success.
    Ambiguous {
        /// `true` only if the affirmative post-`setpgid` sentinel byte was
        /// observed before the pipe became ambiguous.
        pgid_confirmed: bool,
        /// Human-readable diagnostic explanation.
        reason: String,
    },
}

/// Extends [`crate::process::ProcessOps`] with direct-PID signalling used only
/// for an unpromoted forked leader whose process group has not been
/// established.
pub trait LaunchOps: crate::process::ProcessOps {
    /// Sends `SIGKILL` to a single direct leader PID (never `-pgid`).
    fn kill_pid_direct(&self, pid: i32);
}

impl LaunchOps for SystemProcessOps {
    fn kill_pid_direct(&self, pid: i32) {
        if pid <= 0 {
            return;
        }
        unsafe {
            let _ = libc::kill(pid, libc::SIGKILL);
        }
    }
}

pub(super) struct SpawnedUnixProcess {
    pub handle: ManagedGroupHandle<SystemProcessOps>,
    pub stdin: Option<OwnedFd>,
    pub stdout: Option<OwnedFd>,
    pub stderr: Option<OwnedFd>,
}

/// Immediate owner for a forked leader before group creation and `execve` are
/// confirmed. Never sends `-pgid` group signals unless `group_established` is
/// explicitly true.
struct UnpromotedLeaderGuard<O: LaunchOps = SystemProcessOps> {
    pid: i32,
    group_established: bool,
    retired: bool,
    reaped: bool,
    ops: Arc<O>,
}

impl<O: LaunchOps> UnpromotedLeaderGuard<O> {
    fn new(pid: i32, group_established: bool, ops: Arc<O>) -> Self {
        Self {
            pid,
            group_established,
            retired: false,
            reaped: false,
            ops,
        }
    }

    fn promote_to_group_handle(
        mut self,
        source_kind: &'static str,
    ) -> ManagedGroupHandle<O> {
        self.reaped = true;
        ManagedGroupHandle::new(
            self.pid,
            self.pid,
            source_kind,
            self.ops.clone(),
        )
    }

    fn kill_leader_pid_once(&mut self) {
        if self.retired || self.reaped {
            return;
        }
        // Verify the unreaped leader is still alive and anchored before
        // sending a direct-PID signal; LostProof (ECHILD) or an already-exited
        // zombie emits zero signals.
        let poll = self.ops.poll_exit_nonreaping(self.pid);
        self.retired = true;
        if matches!(poll, PollExitOutcome::Running) {
            self.ops.kill_pid_direct(self.pid);
        }
    }
}

impl<O: LaunchOps> Drop for UnpromotedLeaderGuard<O> {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if !self.retired {
            let poll = self.ops.poll_exit_nonreaping(self.pid);
            self.retired = true;
            match poll {
                PollExitOutcome::LostProof(_) => {},
                PollExitOutcome::Running => {
                    if self.group_established {
                        let _ =
                            self.ops.signal_group(self.pid, GroupSignal::Kill);
                    } else {
                        self.ops.kill_pid_direct(self.pid);
                    }
                },
                PollExitOutcome::Exited(_) => {
                    if self.group_established {
                        let _ =
                            self.ops.signal_group(self.pid, GroupSignal::Kill);
                    }
                },
            }
        }
        if matches!(self.ops.try_reap(self.pid), ReapOutcome::Reaped(_)) {
            self.reaped = true;
        }
    }
}

/// Reads the non-blocking exec-status pipe `err_r` asynchronously under
/// `timeout`, requiring affirmative post-`setpgid` proof (`0xAA` followed by
/// clean EOF) for [`ExecPipeOutcome::GroupEstablishedNoExecError`]. Bare
/// 0-byte EOF, short frames, invalid stages, read errors, and timeouts
/// classify as [`ExecPipeOutcome::Ambiguous`].
pub async fn read_exec_status_bounded(
    err_r: OwnedFd,
    timeout: Duration,
) -> ExecPipeOutcome {
    let mut reader =
        match tokio::net::unix::pipe::Receiver::from_owned_fd(err_r) {
            Ok(rx) => rx,
            Err(err) => {
                return ExecPipeOutcome::Ambiguous {
                    pgid_confirmed: false,
                    reason: format!(
                        "failed registering exec-status pipe: {err}"
                    ),
                };
            },
        };
    let mut buf = [0u8; MAX_EXEC_STATUS_LEN];
    let mut total = 0usize;
    let deadline = Instant::now() + timeout;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return ExecPipeOutcome::Ambiguous {
                pgid_confirmed: total >= 1 && buf[0] == TAG_PGID_READY,
                reason: format!(
                    "timed out after {} ms waiting for exec-status pipe",
                    timeout.as_millis()
                ),
            };
        }
        let remaining = deadline - now;
        match tokio::time::timeout(remaining, reader.read(&mut buf[total..]))
            .await
        {
            Err(_) => {
                return ExecPipeOutcome::Ambiguous {
                    pgid_confirmed: total >= 1 && buf[0] == TAG_PGID_READY,
                    reason: format!(
                        "timed out after {} ms waiting for exec-status pipe",
                        timeout.as_millis()
                    ),
                };
            },
            Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => {
                continue;
            },
            Ok(Err(err)) => {
                return ExecPipeOutcome::Ambiguous {
                    pgid_confirmed: total >= 1 && buf[0] == TAG_PGID_READY,
                    reason: format!("exec-status pipe read error: {err}"),
                };
            },
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                total += n;
                if total == MAX_EXEC_STATUS_LEN {
                    break;
                }
            },
        }
    }

    classify_exec_status_bytes(&buf[..total])
}

fn classify_exec_status_bytes(bytes: &[u8]) -> ExecPipeOutcome {
    if bytes.is_empty() {
        return ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            reason:
                "exec-status pipe closed with 0 bytes without affirmative \
                     process-group confirmation"
                    .to_string(),
        };
    }
    if bytes == [TAG_PGID_READY] {
        return ExecPipeOutcome::GroupEstablishedNoExecError;
    }
    if bytes.len() == ERROR_FRAME_LEN && bytes[0] == STAGE_SETPGID {
        let errno =
            i32::from_ne_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        return ExecPipeOutcome::ChildError {
            stage: ExecStage::Setpgid,
            errno,
            pgid_confirmed: false,
        };
    }
    if bytes.len() == MAX_EXEC_STATUS_LEN && bytes[0] == TAG_PGID_READY {
        let Some(stage) = ExecStage::from_byte(bytes[1]) else {
            return ExecPipeOutcome::Ambiguous {
                pgid_confirmed: true,
                reason: format!("invalid exec-status stage byte {}", bytes[1]),
            };
        };
        let errno =
            i32::from_ne_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        return ExecPipeOutcome::ChildError {
            stage,
            errno,
            pgid_confirmed: true,
        };
    }
    ExecPipeOutcome::Ambiguous {
        pgid_confirmed: bytes[0] == TAG_PGID_READY,
        reason: format!(
            "incomplete or malformed exec-status frame ({} bytes)",
            bytes.len()
        ),
    }
}

async fn reap_leader_bounded<O: LaunchOps>(
    leader: &mut UnpromotedLeaderGuard<O>,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + timeout;
    let poll_interval = Duration::from_millis(5);
    loop {
        match leader.ops.try_reap(leader.pid) {
            ReapOutcome::Reaped(_) => {
                leader.reaped = true;
                return Ok(());
            },
            ReapOutcome::LostProof(errno) => {
                leader.retired = true;
                return Err(format!(
                    "failed reaping leader pid {} (errno {errno})",
                    leader.pid
                ));
            },
            ReapOutcome::StillRunning => {},
        }
        let now = Instant::now();
        if now >= deadline {
            leader.retired = true;
            return Err(format!(
                "leader pid {} reap timed out after {} ms",
                leader.pid,
                timeout.as_millis()
            ));
        }
        tokio::time::sleep(poll_interval.min(deadline - now)).await;
    }
}

/// Resolves the post-`fork` promotion and conservative cleanup decision from
/// `parent_setpgid_ok` and `pipe_outcome`.
///
/// Only [`ExecPipeOutcome::GroupEstablishedNoExecError`] promotes to a
/// [`ManagedGroupHandle`]. Missing proof (such as bare 0-byte EOF when
/// `parent_setpgid_ok` is `false`) never grants `-pgid` group-signal
/// authority: it kills only the direct leader PID (after confirming unreaped
/// ownership) and performs a bounded reap, propagating
/// [`RevolverError::TeardownUnconfirmed`] if reaping cannot be confirmed.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if launch failed with confirmed
/// cleanup, or [`RevolverError::TeardownUnconfirmed`] if cleanup could not be
/// confirmed within `teardown_timeout`.
pub async fn resolve_launch_outcome<O: LaunchOps>(
    pid: i32,
    parent_setpgid_ok: bool,
    pipe_outcome: ExecPipeOutcome,
    executable_label: &str,
    source_kind: &'static str,
    teardown_timeout: Duration,
    ops: Arc<O>,
) -> Result<ManagedGroupHandle<O>> {
    let leader = UnpromotedLeaderGuard::new(pid, parent_setpgid_ok, ops);
    resolve_guarded_launch_outcome(
        leader,
        pipe_outcome,
        executable_label,
        source_kind,
        teardown_timeout,
    )
    .await
}

async fn resolve_guarded_launch_outcome<O: LaunchOps>(
    mut leader: UnpromotedLeaderGuard<O>,
    pipe_outcome: ExecPipeOutcome,
    executable_label: &str,
    source_kind: &'static str,
    teardown_timeout: Duration,
) -> Result<ManagedGroupHandle<O>> {
    let pid = leader.pid;
    match pipe_outcome {
        ExecPipeOutcome::GroupEstablishedNoExecError => {
            Ok(leader.promote_to_group_handle(source_kind))
        },
        ExecPipeOutcome::ChildError {
            stage,
            errno,
            pgid_confirmed,
        } => {
            leader.group_established = pgid_confirmed;
            let os_err = io::Error::from_raw_os_error(errno);
            let msg = format!(
                "{} '{executable_label}' failed: {os_err} (errno {errno})",
                stage.label()
            );
            match reap_leader_bounded(&mut leader, teardown_timeout).await {
                Ok(()) => Err(RevolverError::ProcessSpawn(msg)),
                Err(reap_err) => Err(RevolverError::TeardownUnconfirmed {
                    pgid: pid,
                    source_kind,
                    reason: format!("{msg}; {reap_err}"),
                }),
            }
        },
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed,
            reason,
        } => {
            if leader.group_established || pgid_confirmed {
                let mut handle = leader.promote_to_group_handle(source_kind);
                match handle.teardown(teardown_timeout).await {
                    TeardownOutcome::Confirmed { .. } => {
                        Err(RevolverError::ProcessSpawn(reason))
                    },
                    TeardownOutcome::Unconfirmed {
                        pgid,
                        reason: td_reason,
                    } => Err(RevolverError::TeardownUnconfirmed {
                        pgid,
                        source_kind,
                        reason: format!(
                            "{reason}; cleanup unconfirmed: {td_reason}"
                        ),
                    }),
                }
            } else {
                leader.kill_leader_pid_once();
                match reap_leader_bounded(&mut leader, teardown_timeout).await
                {
                    Ok(()) => Err(RevolverError::ProcessSpawn(reason)),
                    Err(reap_err) => Err(RevolverError::TeardownUnconfirmed {
                        pgid: pid,
                        source_kind,
                        reason: format!("{reason}; {reap_err}"),
                    }),
                }
            }
        },
    }
}

fn fork_leader_raw(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdio_plan: StdioPlan,
) -> Result<(UnpromotedLeaderGuard, OwnedFd, ChildPipeSet)> {
    validate_sigchld_reaping_policy()?;

    let c_path = path_to_cstring(executable, "executable path")?;
    let c_cwd = path_to_cstring(cwd, "working directory")?;

    let mut c_args = Vec::with_capacity(args.len() + 1);
    c_args.push(c_path.clone());
    for arg in args {
        c_args.push(CString::new(arg.as_bytes()).map_err(|_| {
            RevolverError::ProcessSpawn(
                "argument contains interior NUL byte".to_string(),
            )
        })?);
    }
    let mut argv_ptrs: Vec<*const libc::c_char> =
        c_args.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let mut c_envs = Vec::with_capacity(env.len());
    for (k, v) in env {
        let mut entry = Vec::with_capacity(k.len() + 1 + v.len());
        entry.extend_from_slice(k.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        c_envs.push(CString::new(entry).map_err(|_| {
            RevolverError::ProcessSpawn(format!(
                "environment entry '{k}' contains interior NUL byte"
            ))
        })?);
    }
    let mut envp_ptrs: Vec<*const libc::c_char> =
        c_envs.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    // On Unix platforms without atomic pipe2(O_CLOEXEC) (such as macOS),
    // serialize pipe creation + FD_CLOEXEC setup with fork() across
    // library-initiated launches so no concurrent crate spawn can inherit an
    // uncloexec'd descriptor. The lock is released immediately in the parent
    // after fork() and never touched in the child (which diverges via
    // execve/_exit).
    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    let _fork_fd_guard = {
        static FORK_FD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        FORK_FD_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    let (err_r, err_w) = create_cloexec_pipe()?;
    set_fd_nonblocking(err_r.as_raw_fd())?;
    let mut child_fds = ChildPipeSet::prepare(stdio_plan)?;
    let err_w_raw = err_w.as_raw_fd();

    // SAFETY: All strings, pointer arrays, and file descriptors are prepared
    // before `fork()`. Only async-signal-safe POSIX syscalls run in the child.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let os_err = io::Error::last_os_error();
        return Err(RevolverError::ProcessSpawn(format!(
            "fork failed: {os_err}"
        )));
    }

    if pid == 0 {
        // Child branch: async-signal-safe syscalls only.
        // Never proceed to execve unless setpgid(0, 0) succeeds and the
        // affirmative readiness sentinel is written to the status pipe.
        unsafe {
            if libc::setpgid(0, 0) != 0 {
                report_exec_stage_errno_and_exit(err_w_raw, STAGE_SETPGID);
            }
            if !write_all_intr(err_w_raw, &[TAG_PGID_READY]) {
                libc::_exit(127);
            }
            if child_fds.wire_child_stdio().is_err() {
                report_exec_stage_errno_and_exit(err_w_raw, STAGE_STDIO);
            }
            if libc::chdir(c_cwd.as_ptr()) != 0 {
                report_exec_stage_errno_and_exit(err_w_raw, STAGE_CHDIR);
            }
            libc::execve(
                c_path.as_ptr(),
                argv_ptrs.as_ptr(),
                envp_ptrs.as_ptr(),
            );
            report_exec_stage_errno_and_exit(err_w_raw, STAGE_EXECVE);
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )))]
    drop(_fork_fd_guard);

    // Parent branch: establish leader ownership immediately BEFORE any wait
    // or group-signal authority grant; RAII drops close child pipe ends.
    drop(err_w);
    child_fds.close_child_ends();
    let parent_setpgid_ok = unsafe { libc::setpgid(pid, pid) } == 0;
    let leader = UnpromotedLeaderGuard::new(
        pid,
        parent_setpgid_ok,
        SystemProcessOps::system(),
    );
    Ok((leader, err_r, child_fds))
}

/// Spawns `executable` directly via `fork` + `setpgid(0, 0)` + `chdir` +
/// `execve(2)` with zero heap allocations after `fork`.
///
/// Leader ownership is established immediately upon `fork`, the exec-status
/// pipe and error-path reaps are strictly bounded under `teardown_timeout`,
/// and `-pgid` group-signal authority is granted only once process-group
/// creation is affirmatively established.
pub(super) async fn spawn_execve_group(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    stdio_plan: StdioPlan,
    source_kind: &'static str,
    teardown_timeout: Duration,
) -> Result<SpawnedUnixProcess> {
    let (leader, err_r_owned, mut child_fds) =
        fork_leader_raw(executable, args, cwd, env, stdio_plan)?;
    let pipe_outcome =
        read_exec_status_bounded(err_r_owned, teardown_timeout).await;
    if !matches!(pipe_outcome, ExecPipeOutcome::GroupEstablishedNoExecError) {
        child_fds.close_parent_ends();
    }
    let exec_label = executable.display().to_string();
    let handle = resolve_guarded_launch_outcome(
        leader,
        pipe_outcome,
        &exec_label,
        source_kind,
        teardown_timeout,
    )
    .await?;
    let (stdin, stdout, stderr) = child_fds.into_parent_fds();
    Ok(SpawnedUnixProcess {
        handle,
        stdin,
        stdout,
        stderr,
    })
}

fn path_to_cstring(path: &Path, label: &str) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        RevolverError::ProcessSpawn(format!(
            "{label} '{}' contains NUL byte",
            path.display()
        ))
    })
}
