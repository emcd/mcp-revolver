//! Identity-anchored child process spawning, non-reaping observation, and
//! bounded process-group teardown.

#[cfg(unix)]
mod unix;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, BufReader};
use tokio::task::JoinHandle;
use tracing::{debug, error};

use crate::error::{Result, RevolverError};

/// Process-group signal sent while a handle retains signal authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSignal {
    /// Graceful termination request (`SIGTERM`).
    Term,
    /// Unconditional termination (`SIGKILL`).
    Kill,
}

/// Result of a non-reaping exit status check on a group leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollExitOutcome {
    /// The leader is still executing.
    Running,
    /// The leader has exited (still unreaped zombie pinning the PGID).
    Exited(i32),
    /// Ownership proof was lost (for example `ECHILD`).
    LostProof(i32),
}

/// Result of a single non-blocking `waitpid(WNOHANG)` reap attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapOutcome {
    /// The leader has not terminated yet.
    StillRunning,
    /// The leader was reaped with normalized exit status.
    Reaped(i32),
    /// Reaping failed with lost proof (for example `ECHILD`).
    LostProof(i32),
}

/// Result of the single diagnostic probe performed immediately at the reap
/// boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupProbeOutcome {
    /// `ESRCH` — no process remains in the group.
    Absent,
    /// `0` — at least one process with this PGID is still visible.
    Present,
    /// Ambiguous error (`EPERM` or another `errno`).
    Uncertain(i32),
}

/// Platform operations seam enabling deterministic unit tests of teardown,
/// reap timeouts, and retired-handle signal revocation.
pub trait ProcessOps: Send + Sync {
    /// Observes leader exit without reaping (`waitid(..., WEXITED | WNOWAIT)`).
    fn poll_exit_nonreaping(&self, pid: i32) -> PollExitOutcome;

    /// Sends `sig` to the process group `-pgid`.
    ///
    /// # Errors
    ///
    /// Returns raw OS `errno` if signalling fails (excluding `ESRCH`).
    fn signal_group(
        &self,
        pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32>;

    /// Attempts a single non-blocking reap of `pid`.
    fn try_reap(&self, pid: i32) -> ReapOutcome;

    /// Performs a single diagnostic `kill(-pgid, 0)` probe immediately after
    /// reaping `leader_pid`.
    fn probe_group_at_reap_boundary(&self, pgid: i32) -> GroupProbeOutcome;
}

/// Explicit ownership and signal-authority state for a managed process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipState {
    /// Leader is unreaped and exclusively owned; signalling `-pgid` is allowed.
    AnchoredActive,
    /// Signal authority is permanently revoked; leader is not yet confirmed
    /// reaped. Only reap-only `waitpid(WNOHANG)` is permitted; zero signals.
    RetiredReapOnly,
    /// Leader has been reaped; zero signals and zero probes permitted.
    Reaped,
}

/// Diagnostic outcome of bounded identity-anchored teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownOutcome {
    /// Direct leader reaped and immediate reap-boundary check saw `ESRCH`.
    Confirmed {
        /// Normalized exit code of the direct leader when observed.
        exit_code: Option<i32>,
    },
    /// Teardown could not be confirmed; proxy must enter terminal
    /// `TeardownUnconfirmed`.
    Unconfirmed {
        /// Diagnostic numeric PGID (never re-signalled or re-probed).
        pgid: i32,
        /// Human-readable reason for uncertainty.
        reason: String,
    },
}

/// Exclusive owner of a process group leader separating signal authority from
/// reap state.
pub struct ManagedGroupHandle<O: ProcessOps = SystemProcessOps> {
    pid: i32,
    pgid: i32,
    source_kind: &'static str,
    state: OwnershipState,
    ops: Arc<O>,
}

impl<O: ProcessOps> ManagedGroupHandle<O> {
    /// Constructs a new active handle anchored on `pid` (`pgid == pid`).
    #[must_use]
    pub fn new(
        pid: i32,
        pgid: i32,
        source_kind: &'static str,
        ops: Arc<O>,
    ) -> Self {
        Self {
            pid,
            pgid,
            source_kind,
            state: OwnershipState::AnchoredActive,
            ops,
        }
    }

    /// Constructs a handle starting in a specific ownership state (for
    /// testing retired/reaped refusal invariants).
    #[must_use]
    pub fn with_state(
        pid: i32,
        pgid: i32,
        source_kind: &'static str,
        state: OwnershipState,
        ops: Arc<O>,
    ) -> Self {
        Self {
            pid,
            pgid,
            source_kind,
            state,
            ops,
        }
    }

    /// Returns the leader PID.
    #[must_use]
    pub const fn pid(&self) -> i32 {
        self.pid
    }

    /// Returns the process group ID (`pgid == pid` for owned leaders).
    #[must_use]
    pub const fn pgid(&self) -> i32 {
        self.pgid
    }

    /// Returns the current ownership and signal-authority state.
    #[must_use]
    pub const fn ownership_state(&self) -> OwnershipState {
        self.state
    }

    /// Performs a non-reaping exit poll while anchored.
    ///
    /// If ownership proof is lost (`ECHILD`), immediately revokes signal
    /// authority by transitioning to [`OwnershipState::RetiredReapOnly`].
    pub fn poll_exit(&mut self) -> PollExitOutcome {
        if self.state != OwnershipState::AnchoredActive {
            return PollExitOutcome::LostProof(0);
        }
        let outcome = self.ops.poll_exit_nonreaping(self.pid);
        if matches!(outcome, PollExitOutcome::LostProof(_)) {
            self.state = OwnershipState::RetiredReapOnly;
        }
        outcome
    }

    /// Executes the single-budget, identity-anchored teardown sequence
    /// partitioned as 40% graceful / 40% `SIGTERM` / 20% reserved
    /// post-`SIGKILL` reap window.
    pub async fn teardown(&mut self, timeout: Duration) -> TeardownOutcome {
        match self.state {
            OwnershipState::Reaped => {
                return TeardownOutcome::Confirmed { exit_code: None };
            },
            OwnershipState::RetiredReapOnly => {
                return TeardownOutcome::Unconfirmed {
                    pgid: self.pgid,
                    reason: format!(
                        "{} handle already retired without signal authority",
                        self.source_kind
                    ),
                };
            },
            OwnershipState::AnchoredActive => {},
        }

        let start = Instant::now();
        let total_deadline = start + timeout;
        let graceful_budget = timeout.mul_f64(0.40);
        let term_budget = timeout.mul_f64(0.40);
        let reserved_reap =
            timeout.saturating_sub(graceful_budget + term_budget);
        let reap_floor_deadline =
            total_deadline.checked_sub(reserved_reap).unwrap_or(start);

        let mut leader_exited = false;
        // Phase 1: graceful wait (up to 40%, never touching reserved 20%).
        let graceful_deadline =
            (start + graceful_budget).min(reap_floor_deadline);
        match self.wait_nonreaping_until(graceful_deadline).await {
            WaitNonReaping::Exited => leader_exited = true,
            WaitNonReaping::LostProof(errno) => {
                self.state = OwnershipState::RetiredReapOnly;
                return TeardownOutcome::Unconfirmed {
                    pgid: self.pgid,
                    reason: format!(
                        "lost ownership proof during graceful wait \
                         (errno {errno})"
                    ),
                };
            },
            WaitNonReaping::StillRunning => {},
        }

        // Phase 2: anchored escalation (SIGTERM up to 40%, then SIGKILL
        // while still AnchoredActive so early-exit leader still cleans up
        // in-group descendants).
        if !leader_exited {
            if let Err(errno) =
                self.ops.signal_group(self.pgid, GroupSignal::Term)
            {
                debug!(
                    pgid = self.pgid,
                    errno, "SIGTERM to process group returned error"
                );
            }
            let term_deadline =
                (Instant::now() + term_budget).min(reap_floor_deadline);
            if let WaitNonReaping::LostProof(errno) =
                self.wait_nonreaping_until(term_deadline).await
            {
                self.state = OwnershipState::RetiredReapOnly;
                return TeardownOutcome::Unconfirmed {
                    pgid: self.pgid,
                    reason: format!(
                        "lost ownership proof during SIGTERM wait \
                         (errno {errno})"
                    ),
                };
            }
        }

        // Always issue anchored SIGKILL to -pgid before releasing the anchor
        // so any surviving in-group descendant is terminated even if the
        // leader exited early.
        if let Err(errno) = self.ops.signal_group(self.pgid, GroupSignal::Kill)
        {
            debug!(
                pgid = self.pgid,
                errno, "SIGKILL to process group returned error"
            );
        }
        // Permanently revoke signal authority before reaping.
        self.state = OwnershipState::RetiredReapOnly;

        // Allow asynchronous kernel SIGKILL delivery to in-group descendants
        // to settle while the leader still pins the PGID, before releasing
        // the anchor via waitpid. Zero additional signals are sent.
        if leader_exited {
            let now = Instant::now();
            if total_deadline > now {
                let settle = ((total_deadline - now) / 2)
                    .min(Duration::from_millis(50));
                if !settle.is_zero() {
                    tokio::time::sleep(settle).await;
                }
            }
        }

        // Phase 3: reap within reserved 20% + any unused earlier remainder.
        self.reap_and_confirm_until(total_deadline).await
    }

    async fn wait_nonreaping_until(
        &mut self,
        deadline: Instant,
    ) -> WaitNonReaping {
        let poll_interval = Duration::from_millis(5);
        loop {
            match self.ops.poll_exit_nonreaping(self.pid) {
                PollExitOutcome::Exited(_) => return WaitNonReaping::Exited,
                PollExitOutcome::LostProof(errno) => {
                    return WaitNonReaping::LostProof(errno);
                },
                PollExitOutcome::Running => {},
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitNonReaping::StillRunning;
            }
            tokio::time::sleep(poll_interval.min(deadline - now)).await;
        }
    }

    async fn reap_and_confirm_until(
        &mut self,
        deadline: Instant,
    ) -> TeardownOutcome {
        let poll_interval = Duration::from_millis(5);
        loop {
            match self.ops.try_reap(self.pid) {
                ReapOutcome::Reaped(code) => {
                    self.state = OwnershipState::Reaped;
                    return match self
                        .ops
                        .probe_group_at_reap_boundary(self.pgid)
                    {
                        GroupProbeOutcome::Absent => {
                            TeardownOutcome::Confirmed {
                                exit_code: Some(code),
                            }
                        },
                        GroupProbeOutcome::Present => {
                            error!(
                                pid = self.pid,
                                pgid = self.pgid,
                                source = self.source_kind,
                                "in-group process still visible at reap \
                                 boundary"
                            );
                            TeardownOutcome::Unconfirmed {
                                pgid: self.pgid,
                                reason: format!(
                                    "{} pgid {} still visible at reap boundary",
                                    self.source_kind, self.pgid
                                ),
                            }
                        },
                        GroupProbeOutcome::Uncertain(errno) => {
                            error!(
                                pid = self.pid,
                                pgid = self.pgid,
                                source = self.source_kind,
                                errno,
                                "ambiguous post-reap group probe"
                            );
                            TeardownOutcome::Unconfirmed {
                                pgid: self.pgid,
                                reason: format!(
                                    "{} pgid {} post-reap probe returned \
                                     errno {errno}",
                                    self.source_kind, self.pgid
                                ),
                            }
                        },
                    };
                },
                ReapOutcome::LostProof(errno) => {
                    self.state = OwnershipState::RetiredReapOnly;
                    error!(
                        pid = self.pid,
                        pgid = self.pgid,
                        source = self.source_kind,
                        errno,
                        "reap lost ownership proof"
                    );
                    return TeardownOutcome::Unconfirmed {
                        pgid: self.pgid,
                        reason: format!(
                            "{} pid {} reap failed with errno {errno}",
                            self.source_kind, self.pid
                        ),
                    };
                },
                ReapOutcome::StillRunning => {},
            }
            let now = Instant::now();
            if now >= deadline {
                error!(
                    pid = self.pid,
                    pgid = self.pgid,
                    source = self.source_kind,
                    "leader reap timed out; retiring handle"
                );
                return TeardownOutcome::Unconfirmed {
                    pgid: self.pgid,
                    reason: format!(
                        "{} pid {} reap timed out within reserved window",
                        self.source_kind, self.pid
                    ),
                };
            }
            tokio::time::sleep(poll_interval.min(deadline - now)).await;
        }
    }
}

impl<O: ProcessOps> Drop for ManagedGroupHandle<O> {
    fn drop(&mut self) {
        match self.state {
            OwnershipState::AnchoredActive => {
                let _ = self.ops.signal_group(self.pgid, GroupSignal::Kill);
                self.state = OwnershipState::RetiredReapOnly;
                if matches!(
                    self.ops.try_reap(self.pid),
                    ReapOutcome::Reaped(_)
                ) {
                    self.state = OwnershipState::Reaped;
                }
            },
            OwnershipState::RetiredReapOnly => {
                // Signal authority is revoked: emit ZERO signals, allow at
                // most one non-blocking reap-only attempt.
                if matches!(
                    self.ops.try_reap(self.pid),
                    ReapOutcome::Reaped(_)
                ) {
                    self.state = OwnershipState::Reaped;
                }
            },
            OwnershipState::Reaped => {},
        }
    }
}

enum WaitNonReaping {
    Exited,
    StillRunning,
    LostProof(i32),
}

/// Real OS process-group operations implementation.
#[derive(Debug, Default)]
pub struct SystemProcessOps;

impl ProcessOps for SystemProcessOps {
    fn poll_exit_nonreaping(&self, pid: i32) -> PollExitOutcome {
        #[cfg(unix)]
        {
            unix::poll_exit_nonreaping(pid)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            PollExitOutcome::LostProof(0)
        }
    }

    fn signal_group(
        &self,
        pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        #[cfg(unix)]
        {
            unix::signal_group(pgid, sig)
        }
        #[cfg(not(unix))]
        {
            let _ = (pgid, sig);
            Ok(())
        }
    }

    fn try_reap(&self, pid: i32) -> ReapOutcome {
        #[cfg(unix)]
        {
            unix::try_reap(pid)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            ReapOutcome::LostProof(0)
        }
    }

    fn probe_group_at_reap_boundary(&self, pgid: i32) -> GroupProbeOutcome {
        #[cfg(unix)]
        {
            unix::probe_group_at_reap_boundary(pgid)
        }
        #[cfg(not(unix))]
        {
            let _ = pgid;
            GroupProbeOutcome::Absent
        }
    }
}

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
        if let Some(task) = self.stderr_task.take() {
            let _ =
                tokio::time::timeout(Duration::from_millis(200), task).await;
        }
        outcome
    }
}

/// Spawns a child server process using the pinned absolute executable path
/// via a non-searching, no-fallback `execve` launch primitive on Unix, with
/// `stdin`/`stdout` piped and `stderr` forwarded to proxy `stderr`.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if `fork`, `chdir`, or `execve`
/// fails (including `ENOEXEC` for headerless executable plain-text files).
pub fn spawn_child_process(
    executable: &Path,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<ChildProcess> {
    #[cfg(unix)]
    {
        use tokio::net::unix::pipe::{Receiver, Sender};

        let spawned = unix::spawn_execve_group(
            executable,
            args,
            cwd,
            env,
            unix::StdioPlan::ChildPipes,
        )?;
        let stdin = match spawned.stdin {
            Some(fd) => Some(Sender::from_owned_fd(fd).map_err(|err| {
                RevolverError::ProcessSpawn(format!("stdin pipe: {err}"))
            })?),
            None => None,
        };
        let stdout = match spawned.stdout {
            Some(fd) => {
                let rx = Receiver::from_owned_fd(fd).map_err(|err| {
                    RevolverError::ProcessSpawn(format!("stdout pipe: {err}"))
                })?;
                Some(BufReader::new(rx))
            },
            None => None,
        };
        let stderr_task = match spawned.stderr {
            Some(fd) => {
                let mut reader =
                    Receiver::from_owned_fd(fd).map_err(|err| {
                        RevolverError::ProcessSpawn(format!(
                            "stderr pipe: {err}"
                        ))
                    })?;
                Some(tokio::spawn(async move {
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
                }))
            },
            None => None,
        };
        Ok(ChildProcess {
            handle: ManagedGroupHandle::new(
                spawned.pid,
                spawned.pid,
                "child",
                Arc::new(SystemProcessOps),
            ),
            stdin,
            stdout,
            stderr_task,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (executable, args, cwd, env);
        Err(RevolverError::ProcessSpawn(
            "process spawning is only supported on Unix platforms in 0.1"
                .to_string(),
        ))
    }
}

/// Spawns an operator `--build-with` command in its own process group with
/// null `stdin` and a single merged pipe capturing both `stdout` and `stderr`.
///
/// # Errors
///
/// Returns [`RevolverError::ProcessSpawn`] if spawning the shell fails.
#[cfg(unix)]
pub(crate) fn spawn_build_shell(
    command: &str,
    cwd: &Path,
    ambient_env: &BTreeMap<String, String>,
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
    )?;
    let fd = spawned.stdout.ok_or_else(|| {
        RevolverError::ProcessSpawn(
            "build shell missing merged output pipe".to_string(),
        )
    })?;
    let output_reader = tokio::net::unix::pipe::Receiver::from_owned_fd(fd)
        .map_err(|err| {
            RevolverError::ProcessSpawn(format!("build output pipe: {err}"))
        })?;
    let handle = ManagedGroupHandle::new(
        spawned.pid,
        spawned.pid,
        "build",
        Arc::new(SystemProcessOps),
    );
    Ok((handle, output_reader))
}
