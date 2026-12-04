//! Identity-anchored child process spawning, non-reaping observation, and
//! bounded process-group teardown.

mod spawn;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
mod unix_ops;
#[cfg(unix)]
mod unix_pipes;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_ops;
#[cfg(windows)]
mod windows_pipes;

use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{debug, error};

#[cfg(any(unix, windows))]
pub(crate) use self::spawn::spawn_build_shell;
#[cfg(windows)]
pub use self::spawn::spawn_child_process_utf16;
pub use self::spawn::{
    ChildProcess, finalize_spawned_or_teardown, spawn_child_process,
};
#[cfg(any(unix, windows))]
pub use self::spawn::{RegisteredChildPipes, spawn_child_with_registrar};
#[cfg(target_os = "macos")]
pub use self::unix::observe_macos_pgrp_before_reap;
#[cfg(unix)]
pub use self::unix::{
    ExecPipeOutcome, ExecStage, LaunchOps, classify_pgrp_members,
    install_default_sigchld_for_binary, read_exec_status_bounded,
    resolve_launch_outcome, validate_sigchld_disposition,
    validate_sigchld_reaping_policy,
};
#[cfg(windows)]
pub(crate) use self::windows::WindowsEnvPlan;
#[cfg(windows)]
pub use self::windows_pipes::verify_named_pipe_peer_pid;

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

/// Result of a read-only pre-reap process-group membership observation
/// performed while the direct leader still pins the PGID (prior to `waitpid`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupPreReapObservation {
    /// Active pre-reap observation is not used on this platform or mock.
    Unsupported,
    /// Positively observed the unreaped `leader_pid` in `pgid` and zero other
    /// members.
    LeaderOnly,
    /// Observed at least one non-leader member still in `pgid`.
    DescendantsPresent,
    /// Enumeration failed, was denied, was truncated, or omitted `leader_pid`.
    /// Treated as unknown, never as empty.
    Unknown(i32),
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

    /// Observes process-group membership read-only while `leader_pid` still
    /// pins `pgid` unreaped (prior to `waitpid`), honoring `deadline` as a
    /// best-effort cutoff before any synchronous syscall or retry.
    ///
    /// Defaults to [`GroupPreReapObservation::Unsupported`] on platforms and
    /// test doubles that do not implement active pre-reap group observation.
    fn observe_group_before_reap(
        &self,
        _pgid: i32,
        _leader_pid: i32,
        _deadline: Instant,
    ) -> GroupPreReapObservation {
        GroupPreReapObservation::Unsupported
    }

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

/// Exclusive owner of a process group leader separating signal authority,
/// reap state, and sticky terminal teardown confirmation.
///
/// Production handles (`ManagedGroupHandle<SystemProcessOps>`) can only be
/// created by the crate's internal launch path because [`SystemProcessOps`]
/// cannot be constructed externally; callers may supply custom [`ProcessOps`]
/// implementations strictly for deterministic testing.
pub struct ManagedGroupHandle<O: ProcessOps = SystemProcessOps> {
    pid: i32,
    pgid: i32,
    source_kind: &'static str,
    state: OwnershipState,
    terminal_outcome: Option<TeardownOutcome>,
    ops: Arc<O>,
}

impl<O: ProcessOps> ManagedGroupHandle<O> {
    /// Constructs a new active handle anchored on `pid` (`pgid == pid`).
    ///
    /// External callers can invoke this only with custom test [`ProcessOps`]
    /// implementations, never with [`SystemProcessOps`].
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
            terminal_outcome: None,
            ops,
        }
    }

    /// Constructs a handle starting in a specific ownership state (for
    /// testing retired/reaped refusal invariants with custom [`ProcessOps`]).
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
            terminal_outcome: None,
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

    /// Returns the sticky terminal teardown decision, if teardown has already
    /// reached a terminal result.
    #[must_use]
    pub const fn terminal_outcome(&self) -> Option<&TeardownOutcome> {
        self.terminal_outcome.as_ref()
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
    ///
    /// The first terminal decision (`Confirmed` or `Unconfirmed`) is sticky:
    /// repeated calls return that exact decision without emitting any further
    /// signals or probes.
    pub async fn teardown(&mut self, timeout: Duration) -> TeardownOutcome {
        if let Some(outcome) = &self.terminal_outcome {
            return outcome.clone();
        }
        let outcome = self.teardown_once(timeout).await;
        self.terminal_outcome = Some(outcome.clone());
        outcome
    }

    async fn teardown_once(&mut self, timeout: Duration) -> TeardownOutcome {
        match self.state {
            OwnershipState::Reaped => {
                return TeardownOutcome::Unconfirmed {
                    pgid: self.pgid,
                    reason: format!(
                        "{} handle already reaped without confirmed teardown",
                        self.source_kind
                    ),
                };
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
        #[cfg(windows)]
        let (graceful_budget, reserved_reap) = {
            let graceful = timeout.mul_f64(0.80);
            let reserved = timeout.saturating_sub(graceful);
            (graceful, reserved)
        };
        #[cfg(not(windows))]
        let (graceful_budget, term_budget, reserved_reap) = {
            let graceful = timeout.mul_f64(0.40);
            let term = timeout.mul_f64(0.40);
            let reserved = timeout.saturating_sub(graceful + term);
            (graceful, term, reserved)
        };
        let reap_floor_deadline =
            total_deadline.checked_sub(reserved_reap).unwrap_or(start);

        let mut leader_exited_gracefully = false;
        // Phase 1: graceful stdin-close wait (up to 40% on Unix, up to 80% on
        // Windows with zero outbound console-group signals, never touching the
        // reserved 20% post-kill floor).
        let graceful_deadline =
            (start + graceful_budget).min(reap_floor_deadline);
        match self.wait_nonreaping_until(graceful_deadline).await {
            WaitNonReaping::Exited => leader_exited_gracefully = true,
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

        // Phase 2 (Unix only): anchored SIGTERM escalation (up to 40%).
        // Windows never sends outbound numeric GenerateConsoleCtrlEvent calls.
        #[cfg(not(windows))]
        if !leader_exited_gracefully {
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

        // Always issue anchored unconditional termination (SIGKILL to -pgid on
        // Unix; TerminateJobObject on Windows) before releasing the anchor so
        // any surviving in-group/in-Job descendant is terminated even if the
        // leader exited early.
        if let Err(errno) = self.ops.signal_group(self.pgid, GroupSignal::Kill)
        {
            debug!(
                pgid = self.pgid,
                errno, "unconditional group termination returned error"
            );
        }
        // Permanently revoke signal/termination authority before reaping.
        self.state = OwnershipState::RetiredReapOnly;

        // On Unix, wait for in-group descendants to drain while the unreaped
        // leader still pins the PGID (prior to releasing the anchor via
        // waitpid), preserving reap budget and emitting zero additional
        // signals.
        #[cfg(not(windows))]
        self.wait_for_pre_reap_group_drain(
            total_deadline,
            leader_exited_gracefully,
        )
        .await;
        #[cfg(windows)]
        let _ = leader_exited_gracefully;

        // Phase 3: reap/wait and confirm within reserved 20% + unused earlier
        // remainder.
        self.reap_and_confirm_until(total_deadline).await
    }

    #[cfg(not(windows))]
    async fn wait_for_pre_reap_group_drain(
        &self,
        total_deadline: Instant,
        leader_exited_gracefully: bool,
    ) {
        // Compute cutoff before any observation so at least half of the
        // remaining teardown budget is reserved for reaping the leader.
        let start = Instant::now();
        let observe_deadline =
            start + (total_deadline.saturating_duration_since(start) / 2);
        if start >= observe_deadline {
            debug!(
                pid = self.pid,
                pgid = self.pgid,
                source = self.source_kind,
                "skipping pre-reap group observation because cutoff is \
                 already reached"
            );
            return;
        }

        let poll_interval = Duration::from_millis(5);
        loop {
            let now = Instant::now();
            if now >= observe_deadline {
                debug!(
                    pid = self.pid,
                    pgid = self.pgid,
                    source = self.source_kind,
                    "pre-reap group observation cutoff reached; proceeding to \
                     reap"
                );
                return;
            }
            match self.ops.observe_group_before_reap(
                self.pgid,
                self.pid,
                observe_deadline,
            ) {
                GroupPreReapObservation::Unsupported => {
                    // Platforms without active pre-reap observation preserve
                    // the original Phase-1 graceful-exit settle trigger only
                    // (zero added delay on SIGTERM-exited or SIGKILL paths).
                    if leader_exited_gracefully {
                        let after = Instant::now();
                        if total_deadline > after {
                            let settle = ((total_deadline - after) / 2)
                                .min(Duration::from_millis(50));
                            if !settle.is_zero() {
                                tokio::time::sleep(settle).await;
                            }
                        }
                    }
                    return;
                },
                GroupPreReapObservation::LeaderOnly => return,
                GroupPreReapObservation::Unknown(errno) => {
                    debug!(
                        pid = self.pid,
                        pgid = self.pgid,
                        source = self.source_kind,
                        errno,
                        "pre-reap group observation returned unknown; \
                         proceeding to fail-closed reap boundary"
                    );
                    return;
                },
                GroupPreReapObservation::DescendantsPresent => {
                    let after_obs = Instant::now();
                    if after_obs >= observe_deadline {
                        debug!(
                            pid = self.pid,
                            pgid = self.pgid,
                            source = self.source_kind,
                            "pre-reap group observation cutoff reached with \
                             descendants still present; proceeding to reap"
                        );
                        return;
                    }
                    tokio::time::sleep(
                        poll_interval.min(observe_deadline - after_obs),
                    )
                    .await;
                },
            }
        }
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
                    #[cfg(windows)]
                    {
                        return self
                            .confirm_windows_job_empty_until(code, deadline)
                            .await;
                    }
                    #[cfg(not(windows))]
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

    #[cfg(windows)]
    async fn confirm_windows_job_empty_until(
        &self,
        exit_code: i32,
        deadline: Instant,
    ) -> TeardownOutcome {
        let poll_interval = Duration::from_millis(5);
        loop {
            match self.ops.probe_group_at_reap_boundary(self.pgid) {
                GroupProbeOutcome::Absent => {
                    return TeardownOutcome::Confirmed {
                        exit_code: Some(exit_code),
                    };
                },
                GroupProbeOutcome::Uncertain(errno) => {
                    error!(
                        pid = self.pid,
                        pgid = self.pgid,
                        source = self.source_kind,
                        errno,
                        "QueryInformationJobObject failed during teardown \
                         confirmation"
                    );
                    return TeardownOutcome::Unconfirmed {
                        pgid: self.pgid,
                        reason: format!(
                            "{} job {} confirmation query failed with error \
                             {errno}",
                            self.source_kind, self.pgid
                        ),
                    };
                },
                GroupProbeOutcome::Present => {
                    let now = Instant::now();
                    if now >= deadline {
                        error!(
                            pid = self.pid,
                            pgid = self.pgid,
                            source = self.source_kind,
                            "Windows Job Object still had ActiveProcesses > 0 \
                             at teardown deadline"
                        );
                        return TeardownOutcome::Unconfirmed {
                            pgid: self.pgid,
                            reason: format!(
                                "{} job {} still had active processes at \
                                 teardown deadline",
                                self.source_kind, self.pgid
                            ),
                        };
                    }
                    tokio::time::sleep(poll_interval.min(deadline - now))
                        .await;
                },
            }
        }
    }
}

impl<O: ProcessOps> Drop for ManagedGroupHandle<O> {
    fn drop(&mut self) {
        match self.state {
            OwnershipState::AnchoredActive => {
                // Verify ownership proof via non-reaping wait before emitting
                // any signal: if ECHILD / lost proof is observed, revoke
                // signal authority immediately without signalling.
                let still_anchored = !matches!(
                    self.ops.poll_exit_nonreaping(self.pid),
                    PollExitOutcome::LostProof(_)
                );
                self.state = OwnershipState::RetiredReapOnly;
                if still_anchored {
                    let _ =
                        self.ops.signal_group(self.pgid, GroupSignal::Kill);
                }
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

/// Real OS process-group / Job Object operations implementation.
///
/// Unconstructible outside this crate so safe external callers cannot mint
/// real OS signal/termination authority from raw numeric PIDs.
#[cfg(not(windows))]
#[derive(Debug)]
pub struct SystemProcessOps(());

/// Real OS Job Object process operations implementation on Windows.
///
/// Holds per-handle private kernel `OwnedHandle`s for the leader process and
/// its Job Object; unconstructible outside this crate.
#[cfg(windows)]
#[derive(Debug)]
pub struct SystemProcessOps {
    handles: windows_ops::WindowsProcessHandles,
}

impl SystemProcessOps {
    #[cfg(unix)]
    pub(crate) fn system() -> Arc<Self> {
        Arc::new(Self(()))
    }

    #[cfg(windows)]
    pub(crate) fn from_windows_handles(
        handles: windows_ops::WindowsProcessHandles,
    ) -> Arc<Self> {
        Arc::new(Self { handles })
    }
}

impl ProcessOps for SystemProcessOps {
    fn poll_exit_nonreaping(&self, pid: i32) -> PollExitOutcome {
        #[cfg(unix)]
        {
            unix::poll_exit_nonreaping(pid)
        }
        #[cfg(windows)]
        {
            let _ = pid;
            self.handles.poll_exit_nonreaping()
        }
        #[cfg(not(any(unix, windows)))]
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
        #[cfg(windows)]
        {
            let _ = pgid;
            self.handles.signal_group(sig)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (pgid, sig);
            Ok(())
        }
    }

    fn observe_group_before_reap(
        &self,
        pgid: i32,
        leader_pid: i32,
        deadline: Instant,
    ) -> GroupPreReapObservation {
        #[cfg(unix)]
        {
            unix::observe_group_before_reap(pgid, leader_pid, deadline)
        }
        #[cfg(not(unix))]
        {
            let _ = (pgid, leader_pid, deadline);
            GroupPreReapObservation::Unsupported
        }
    }

    fn try_reap(&self, pid: i32) -> ReapOutcome {
        #[cfg(unix)]
        {
            unix::try_reap(pid)
        }
        #[cfg(windows)]
        {
            let _ = pid;
            self.handles.try_reap()
        }
        #[cfg(not(any(unix, windows)))]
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
        #[cfg(windows)]
        {
            let _ = pgid;
            self.handles.probe_job_empty()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pgid;
            GroupProbeOutcome::Absent
        }
    }
}
