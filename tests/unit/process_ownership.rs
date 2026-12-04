//! Unit tests for exclusive wait ownership preconditions, sticky teardown
//! confirmation, lost-proof refusal, and post-sentinel exit cleanup.

use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(not(windows))]
use mcp_revolver::process::GroupPreReapObservation;
#[cfg(unix)]
use mcp_revolver::process::{
    ExecPipeOutcome, LaunchOps, classify_pgrp_members, resolve_launch_outcome,
    spawn_child_process, validate_sigchld_disposition,
    validate_sigchld_reaping_policy,
};
use mcp_revolver::process::{
    GroupProbeOutcome, GroupSignal, ManagedGroupHandle, OwnershipState,
    PollExitOutcome, ProcessOps, ReapOutcome, TeardownOutcome,
};

struct RecordingProcessOps {
    signals: Mutex<Vec<(i32, GroupSignal)>>,
    #[cfg(unix)]
    direct_kills: Mutex<Vec<i32>>,
    probes: Mutex<Vec<i32>>,
    reap_attempts: Mutex<Vec<i32>>,
    poll_outcome: Mutex<PollExitOutcome>,
    reap_outcome: Mutex<ReapOutcome>,
    probe_outcome: Mutex<GroupProbeOutcome>,
}

impl RecordingProcessOps {
    fn new(
        poll: PollExitOutcome,
        reap: ReapOutcome,
        probe: GroupProbeOutcome,
    ) -> Arc<Self> {
        Arc::new(Self {
            signals: Mutex::new(Vec::new()),
            #[cfg(unix)]
            direct_kills: Mutex::new(Vec::new()),
            probes: Mutex::new(Vec::new()),
            reap_attempts: Mutex::new(Vec::new()),
            poll_outcome: Mutex::new(poll),
            reap_outcome: Mutex::new(reap),
            probe_outcome: Mutex::new(probe),
        })
    }

    fn signal_count(&self) -> usize {
        self.signals.lock().expect("signals lock").len()
    }

    #[cfg(unix)]
    fn direct_kill_count(&self) -> usize {
        self.direct_kills.lock().expect("direct_kills lock").len()
    }

    fn probe_count(&self) -> usize {
        self.probes.lock().expect("probes lock").len()
    }

    fn reap_count(&self) -> usize {
        self.reap_attempts.lock().expect("reap_attempts lock").len()
    }
}

#[cfg(unix)]
impl LaunchOps for RecordingProcessOps {
    fn kill_pid_direct(&self, pid: i32) {
        self.direct_kills
            .lock()
            .expect("direct_kills lock")
            .push(pid);
    }
}

impl ProcessOps for RecordingProcessOps {
    fn poll_exit_nonreaping(&self, _pid: i32) -> PollExitOutcome {
        *self.poll_outcome.lock().expect("poll lock")
    }

    fn signal_group(
        &self,
        pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        self.signals.lock().expect("signals lock").push((pgid, sig));
        Ok(())
    }

    fn try_reap(&self, pid: i32) -> ReapOutcome {
        self.reap_attempts.lock().expect("reap lock").push(pid);
        *self.reap_outcome.lock().expect("reap_outcome lock")
    }

    fn probe_group_at_reap_boundary(&self, pgid: i32) -> GroupProbeOutcome {
        self.probes.lock().expect("probes lock").push(pgid);
        *self.probe_outcome.lock().expect("probe_outcome lock")
    }
}

#[cfg(unix)]
extern "C" fn dummy_sigchld_handler(_sig: libc::c_int) {}

#[cfg(unix)]
#[test]
fn sigchld_policy_validation_rejects_auto_reap_dispositions() {
    let err_ign = validate_sigchld_disposition(libc::SIG_IGN, 0)
        .expect_err("SIG_IGN must be rejected");
    assert!(
        err_ign.to_string().contains("SIG_IGN"),
        "expected SIG_IGN diagnostic, got: {err_ign}"
    );

    let err_nocldwait =
        validate_sigchld_disposition(libc::SIG_DFL, libc::SA_NOCLDWAIT)
            .expect_err("SA_NOCLDWAIT must be rejected");
    assert!(
        err_nocldwait.to_string().contains("SA_NOCLDWAIT"),
        "expected SA_NOCLDWAIT diagnostic, got: {err_nocldwait}"
    );

    let custom_addr = dummy_sigchld_handler as *const () as usize;
    let err_custom = validate_sigchld_disposition(custom_addr, 0)
        .expect_err("custom SIGCHLD handler must be rejected");
    assert!(
        err_custom.to_string().contains("custom signal handler"),
        "expected custom handler diagnostic, got: {err_custom}"
    );
    let err_siginfo =
        validate_sigchld_disposition(custom_addr, libc::SA_SIGINFO)
            .expect_err("SA_SIGINFO custom handler must be rejected");
    assert!(
        err_siginfo.to_string().contains("custom signal handler"),
        "expected custom handler diagnostic for SA_SIGINFO, got: {err_siginfo}"
    );

    validate_sigchld_disposition(libc::SIG_DFL, 0)
        .expect("SIG_DFL without SA_NOCLDWAIT must be accepted");
    validate_sigchld_reaping_policy()
        .expect("default test process SIGCHLD disposition must be accepted");
}

#[tokio::test]
async fn active_drop_observing_lost_proof_emits_zero_signals() {
    let ops = RecordingProcessOps::new(
        PollExitOutcome::LostProof(10),
        ReapOutcome::LostProof(10),
        GroupProbeOutcome::Present,
    );
    {
        let handle =
            ManagedGroupHandle::new(62000, 62000, "child", Arc::clone(&ops));
        assert_eq!(handle.ownership_state(), OwnershipState::AnchoredActive);
    }
    assert_eq!(
        ops.signal_count(),
        0,
        "Drop observing LostProof (ECHILD) must emit zero group signals"
    );
    assert_eq!(ops.probe_count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn ambiguous_launch_lost_proof_or_exited_emits_zero_signals() {
    use mcp_revolver::error::RevolverError;

    // LostProof (ECHILD) during ambiguous direct-PID cleanup must emit zero
    // direct kills and zero group signals, returning TeardownUnconfirmed.
    let lost_ops = RecordingProcessOps::new(
        PollExitOutcome::LostProof(libc::ECHILD),
        ReapOutcome::LostProof(libc::ECHILD),
        GroupProbeOutcome::Present,
    );
    let res = resolve_launch_outcome(
        62001,
        false,
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            reason: "bare EOF without sentinel".to_string(),
        },
        "/bin/demo",
        "child",
        Duration::from_millis(80),
        Arc::clone(&lost_ops),
    )
    .await;
    let err = res
        .err()
        .expect("expected TeardownUnconfirmed on lost proof");
    assert!(
        matches!(err, RevolverError::TeardownUnconfirmed { pgid: 62001, .. }),
        "expected TeardownUnconfirmed on lost proof, got: {err:?}"
    );
    assert_eq!(lost_ops.signal_count(), 0);
    assert_eq!(lost_ops.direct_kill_count(), 0);
    assert_eq!(lost_ops.probe_count(), 0);

    // Already-exited unpromoted leader needs reap only, zero signals.
    let exited_ops = RecordingProcessOps::new(
        PollExitOutcome::Exited(127),
        ReapOutcome::Reaped(127),
        GroupProbeOutcome::Absent,
    );
    let res_exited = resolve_launch_outcome(
        62002,
        false,
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            reason: "bare EOF after pre-sentinel exit".to_string(),
        },
        "/bin/demo",
        "child",
        Duration::from_millis(80),
        Arc::clone(&exited_ops),
    )
    .await;
    let err_exited = res_exited
        .err()
        .expect("expected confirmed ProcessSpawn after reaping exited leader");
    assert!(
        matches!(err_exited, RevolverError::ProcessSpawn(_)),
        "expected confirmed ProcessSpawn after reaping exited leader, \
         got: {err_exited:?}"
    );
    assert_eq!(exited_ops.signal_count(), 0);
    assert_eq!(exited_ops.direct_kill_count(), 0);
    assert_eq!(exited_ops.reap_count(), 1);
}

#[tokio::test]
async fn teardown_confirmation_is_sticky_after_unconfirmed_reap_probes() {
    for (pgid, probe) in [
        (63001, GroupProbeOutcome::Present),
        (63002, GroupProbeOutcome::Uncertain(1)),
    ] {
        let ops = RecordingProcessOps::new(
            PollExitOutcome::Running,
            ReapOutcome::Reaped(0),
            probe,
        );
        let mut handle =
            ManagedGroupHandle::new(pgid, pgid, "child", Arc::clone(&ops));

        let first = handle.teardown(Duration::from_millis(120)).await;
        assert!(
            matches!(first, TeardownOutcome::Unconfirmed { pgid: p, .. } if p == pgid),
            "first teardown after {probe:?} must be Unconfirmed, got: {first:?}"
        );
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
        assert_eq!(handle.terminal_outcome(), Some(&first));
        let sigs_after_first = ops.signal_count();
        let probes_after_first = ops.probe_count();
        let reaps_after_first = ops.reap_count();
        #[cfg(unix)]
        {
            assert_eq!(sigs_after_first, 2);
            assert_eq!(probes_after_first, 1);
        }
        #[cfg(windows)]
        {
            // Windows teardown never sends outbound GroupSignal::Term; only
            // a single handle-anchored Kill is issued, followed by bounded
            // read-only Job-empty polling on Present (or single failure on
            // Uncertain).
            assert_eq!(sigs_after_first, 1);
            if matches!(probe, GroupProbeOutcome::Present) {
                assert!(probes_after_first >= 1);
            } else {
                assert_eq!(probes_after_first, 1);
            }
        }
        assert_eq!(reaps_after_first, 1);

        // Repeated teardown MUST return the exact same Unconfirmed outcome,
        // never fabricating Confirmed and emitting zero new signals/probes.
        let second = handle.teardown(Duration::from_millis(120)).await;
        assert_eq!(second, first);
        assert_eq!(ops.signal_count(), sigs_after_first);
        assert_eq!(ops.probe_count(), probes_after_first);
        assert_eq!(ops.reap_count(), reaps_after_first);
    }

    // Even a handle constructed directly in Reaped state without a cached
    // confirmation must never fabricate Confirmed.
    let ops_reaped = RecordingProcessOps::new(
        PollExitOutcome::LostProof(10),
        ReapOutcome::LostProof(10),
        GroupProbeOutcome::Absent,
    );
    let mut reaped_handle = ManagedGroupHandle::with_state(
        63003,
        63003,
        "child",
        OwnershipState::Reaped,
        Arc::clone(&ops_reaped),
    );
    let outcome = reaped_handle.teardown(Duration::from_millis(80)).await;
    assert!(matches!(
        outcome,
        TeardownOutcome::Unconfirmed { pgid: 63003, .. }
    ));
    assert_eq!(ops_reaped.signal_count(), 0);
    assert_eq!(ops_reaped.probe_count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn post_sentinel_immediate_or_pre_exec_exit_cleans_up_cleanly() {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    // 1. Simulated pre-exec death after sentinel + pipe close: promoted handle
    // observes Exited(127) and completes Confirmed teardown cleanly, with
    // sticky outcome on repeat call.
    let ops = RecordingProcessOps::new(
        PollExitOutcome::Exited(127),
        ReapOutcome::Reaped(127),
        GroupProbeOutcome::Absent,
    );
    let mut handle = resolve_launch_outcome(
        64001,
        false,
        ExecPipeOutcome::GroupEstablishedNoExecError,
        "/bin/demo",
        "child",
        Duration::from_millis(100),
        Arc::clone(&ops),
    )
    .await
    .expect("sentinel + EOF establishes group handle");
    assert_eq!(handle.poll_exit(), PollExitOutcome::Exited(127));
    let first = handle.teardown(Duration::from_millis(120)).await;
    assert_eq!(
        first,
        TeardownOutcome::Confirmed {
            exit_code: Some(127)
        }
    );
    assert_eq!(ops.probe_count(), 1);
    let second = handle.teardown(Duration::from_millis(120)).await;
    assert_eq!(second, first);
    assert_eq!(ops.probe_count(), 1);

    // 2. Real Unix child that exits immediately after group establishment
    // (before any MCP exchange) is cleanly observed and reaped.
    let tmp = TempDir::new().expect("tempdir");
    let script = tmp.path().join("exit-42");
    fs::write(&script, "#!/bin/sh\nexit 42\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut child = spawn_child_process(
        &script,
        &[],
        tmp.path(),
        &env,
        Duration::from_millis(500),
    )
    .await
    .expect("spawn immediate-exit child");

    for _ in 0..100 {
        if matches!(child.handle.poll_exit(), PollExitOutcome::Exited(42)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(child.handle.poll_exit(), PollExitOutcome::Exited(42));
    let outcome = child.teardown(Duration::from_millis(500)).await;
    assert_eq!(
        outcome,
        TeardownOutcome::Confirmed {
            exit_code: Some(42)
        }
    );
    assert_eq!(child.handle.ownership_state(), OwnershipState::Reaped);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_launches_do_not_inherit_sibling_internal_fds() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;
    use tokio::io::AsyncBufReadExt;

    // Record any pre-existing inheritable (non-CLOEXEC) fds in the test runner
    // so the assertion detects any descriptor leaked by mcp-revolver launches.
    let mut baseline_inheritable = BTreeSet::new();
    for fd in 3..256_i32 {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
            baseline_inheritable.insert(fd);
        }
    }

    let tmp = TempDir::new().expect("tempdir");
    let script = tmp.path().join("fd-probe");
    let body = "\
#!/usr/bin/env python3
import os, sys
opened = []
for fd in range(3, 256):
    try:
        os.fstat(fd)
        opened.append(fd)
    except OSError:
        pass
sys.stdout.write('OPEN:' + ','.join(str(x) for x in opened) + '\\n')
sys.stdout.flush()
sys.stdin.read()
";
    fs::write(&script, body).expect("write fd-probe");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let script_path = script.clone();
        let cwd = tmp.path().to_path_buf();
        let child_env = env.clone();
        tasks.push(tokio::spawn(async move {
            spawn_child_process(
                &script_path,
                &[],
                &cwd,
                &child_env,
                Duration::from_millis(800),
            )
            .await
            .expect("concurrent spawn must succeed")
        }));
    }

    let mut children = Vec::with_capacity(tasks.len());
    for task in tasks {
        children.push(task.await.expect("spawn task panic"));
    }

    // 1. Every concurrently spawned child must report zero newly inherited fds
    // in 3..256 (all internal status and stdio pipes had atomic CLOEXEC).
    for (idx, child) in children.iter_mut().enumerate() {
        let stdout = child.stdout.as_mut().expect("child stdout");
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            stdout.read_line(&mut line),
        )
        .await
        .expect("probe line timeout")
        .expect("read probe line");
        let payload = line.trim().strip_prefix("OPEN:").unwrap_or_else(|| {
            panic!("child {idx} unexpected line: {line:?}")
        });
        let leaked: Vec<i32> = payload
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<i32>().expect("fd number"))
            .filter(|fd| !baseline_inheritable.contains(fd))
            .collect();
        assert!(
            leaked.is_empty(),
            "concurrently spawned child {idx} inherited internal fds: \
             {leaked:?}"
        );
    }

    // 2. While siblings 1..7 remain live, close child 0's stdin and verify its
    // stdout hits EOF promptly (proving no sibling inherited child 0's stdout
    // write end and pinned EOF).
    let mut first = children.remove(0);
    first.stdin.take();
    let mut eof_line = String::new();
    let n = tokio::time::timeout(
        Duration::from_secs(3),
        first
            .stdout
            .as_mut()
            .expect("first stdout")
            .read_line(&mut eof_line),
    )
    .await
    .expect("child 0 stdout EOF must not be pinned by live siblings")
    .expect("read eof");
    assert_eq!(n, 0, "expected clean EOF on child 0 stdout");
    assert_eq!(
        first.teardown(Duration::from_millis(500)).await,
        TeardownOutcome::Confirmed { exit_code: Some(0) }
    );

    // 3. Cleanly terminate and reap all remaining concurrent siblings.
    for mut child in children {
        child.stdin.take();
        assert_eq!(
            child.teardown(Duration::from_millis(500)).await,
            TeardownOutcome::Confirmed { exit_code: Some(0) }
        );
    }
}

#[cfg(not(windows))]
struct SequencedPreReapOps {
    events: Mutex<Vec<&'static str>>,
    observations: Mutex<std::collections::VecDeque<GroupPreReapObservation>>,
    reap_outcomes: Mutex<std::collections::VecDeque<ReapOutcome>>,
    probe_outcome: GroupProbeOutcome,
}

#[cfg(not(windows))]
impl SequencedPreReapOps {
    fn new(
        observations: impl Into<
            std::collections::VecDeque<GroupPreReapObservation>,
        >,
        reap_outcomes: impl Into<std::collections::VecDeque<ReapOutcome>>,
        probe_outcome: GroupProbeOutcome,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            observations: Mutex::new(observations.into()),
            reap_outcomes: Mutex::new(reap_outcomes.into()),
            probe_outcome,
        })
    }

    fn events(&self) -> Vec<&'static str> {
        self.events.lock().expect("events").clone()
    }
}

#[cfg(not(windows))]
impl ProcessOps for SequencedPreReapOps {
    fn poll_exit_nonreaping(&self, _pid: i32) -> PollExitOutcome {
        PollExitOutcome::Running
    }

    fn signal_group(
        &self,
        _pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        let label = match sig {
            GroupSignal::Term => "term",
            GroupSignal::Kill => "kill",
        };
        self.events.lock().expect("events").push(label);
        Ok(())
    }

    fn observe_group_before_reap(
        &self,
        _pgid: i32,
        _leader_pid: i32,
    ) -> GroupPreReapObservation {
        self.events.lock().expect("events").push("observe");
        let mut q = self.observations.lock().expect("observations");
        if q.len() > 1 {
            q.pop_front().expect("non-empty")
        } else {
            q.front()
                .copied()
                .unwrap_or(GroupPreReapObservation::Unsupported)
        }
    }

    fn try_reap(&self, _pid: i32) -> ReapOutcome {
        self.events.lock().expect("events").push("reap");
        let mut q = self.reap_outcomes.lock().expect("reap_outcomes");
        if q.len() > 1 {
            q.pop_front().expect("non-empty")
        } else {
            q.front().copied().unwrap_or(ReapOutcome::StillRunning)
        }
    }

    fn probe_group_at_reap_boundary(&self, _pgid: i32) -> GroupProbeOutcome {
        self.events.lock().expect("events").push("probe");
        self.probe_outcome
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn pre_reap_observation_drains_descendants_before_reap_without_extra_signals()
 {
    let ops = SequencedPreReapOps::new(
        vec![
            GroupPreReapObservation::DescendantsPresent,
            GroupPreReapObservation::DescendantsPresent,
            GroupPreReapObservation::LeaderOnly,
        ],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Absent,
    );
    {
        let mut handle =
            ManagedGroupHandle::new(8801, 8801, "child", Arc::clone(&ops));
        let outcome = handle.teardown(Duration::from_millis(200)).await;
        assert_eq!(
            outcome,
            TeardownOutcome::Confirmed {
                exit_code: Some(137)
            }
        );
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
    }
    assert_eq!(
        ops.events(),
        vec![
            "term", "kill", "observe", "observe", "observe", "reap", "probe"
        ],
        "pre-reap observation must run strictly after Kill and before Reap \
         with zero additional signals"
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn pre_reap_observation_exhausted_preserves_reap_budget_and_fails_closed()
 {
    // Descendant remains present through pre-reap observation deadline;
    // teardown must bound observation, preserve budget for multiple reap
    // polls, reap the leader, and still fail closed on the final probe.
    let ops = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::DescendantsPresent],
        vec![ReapOutcome::StillRunning, ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Present,
    );
    {
        let mut handle =
            ManagedGroupHandle::new(8802, 8802, "child", Arc::clone(&ops));
        let outcome = handle.teardown(Duration::from_millis(200)).await;
        assert!(
            matches!(outcome, TeardownOutcome::Unconfirmed { pgid: 8802, .. }),
            "persistent descendant at reap boundary must remain Unconfirmed: \
             {outcome:?}"
        );
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
    }
    let events = ops.events();
    let kill_idx = events.iter().position(|&e| e == "kill").expect("kill");
    let first_reap_idx =
        events.iter().position(|&e| e == "reap").expect("reap");
    let probe_idx = events.iter().position(|&e| e == "probe").expect("probe");
    assert!(
        events[kill_idx + 1..first_reap_idx]
            .iter()
            .all(|&e| e == "observe")
            && first_reap_idx > kill_idx + 1,
        "observations must be bounded strictly between kill and reap: \
         {events:?}"
    );
    assert_eq!(
        events.iter().filter(|&&e| e == "reap").count(),
        2,
        "preserved reap budget must accommodate StillRunning -> Reaped: \
         {events:?}"
    );
    assert!(probe_idx > first_reap_idx);
    assert_eq!(
        events
            .iter()
            .filter(|&&e| e == "term" || e == "kill")
            .count(),
        2,
        "zero signals may be emitted after authority revocation: {events:?}"
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn pre_reap_observation_unknown_treated_as_unknown_and_never_weakens_final_probe()
 {
    // Denied/truncated/failed pre-reap enumeration must stop immediately
    // without burning reap budget and defer to fail-closed final boundary
    // probe.
    let ops_present = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::Unknown(1)],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Present,
    );
    {
        let mut handle = ManagedGroupHandle::new(
            8803,
            8803,
            "child",
            Arc::clone(&ops_present),
        );
        let outcome = handle.teardown(Duration::from_millis(150)).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 8803, .. }
        ));
    }
    assert_eq!(
        ops_present.events(),
        vec!["term", "kill", "observe", "reap", "probe"]
    );

    let ops_absent = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::Unknown(1)],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Absent,
    );
    {
        let mut handle = ManagedGroupHandle::new(
            8804,
            8804,
            "child",
            Arc::clone(&ops_absent),
        );
        let outcome = handle.teardown(Duration::from_millis(150)).await;
        assert_eq!(
            outcome,
            TeardownOutcome::Confirmed {
                exit_code: Some(137)
            }
        );
    }
    assert_eq!(
        ops_absent.events(),
        vec!["term", "kill", "observe", "reap", "probe"]
    );
}

#[cfg(not(windows))]
#[tokio::test]
async fn final_reap_boundary_eperm_remains_unconfirmed_even_after_leader_only_observation()
 {
    let ops = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::LeaderOnly],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Uncertain(1),
    );
    {
        let mut handle =
            ManagedGroupHandle::new(8805, 8805, "child", Arc::clone(&ops));
        let outcome = handle.teardown(Duration::from_millis(150)).await;
        match outcome {
            TeardownOutcome::Unconfirmed { pgid, reason } => {
                assert_eq!(pgid, 8805);
                assert!(
                    reason.contains("errno 1"),
                    "expected errno 1 in reason, got: {reason}"
                );
            },
            other => {
                panic!(
                    "EPERM at reap boundary must remain Unconfirmed: {other:?}"
                )
            },
        }
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
    }
    assert_eq!(
        ops.events(),
        vec!["term", "kill", "observe", "reap", "probe"],
        "zero additional signals after authority revocation"
    );
}

#[cfg(unix)]
#[test]
fn classify_pgrp_members_requires_positive_leader_and_rejects_empty_or_invalid()
 {
    assert_eq!(
        classify_pgrp_members(&[42], 42),
        GroupPreReapObservation::LeaderOnly
    );
    assert_eq!(
        classify_pgrp_members(&[42, 43], 42),
        GroupPreReapObservation::DescendantsPresent
    );
    assert_eq!(
        classify_pgrp_members(&[43], 42),
        GroupPreReapObservation::DescendantsPresent
    );
    assert_eq!(
        classify_pgrp_members(&[], 42),
        GroupPreReapObservation::Unknown(libc::ENOENT)
    );
    assert_eq!(
        classify_pgrp_members(&[0, 42], 42),
        GroupPreReapObservation::Unknown(libc::EINVAL)
    );
    assert_eq!(
        classify_pgrp_members(&[42], 0),
        GroupPreReapObservation::Unknown(libc::EINVAL)
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_proc_listpgrppids_observes_anchored_leader_and_descendant_visibility()
 {
    use mcp_revolver::process::observe_macos_pgrp_before_reap;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    let tmp = TempDir::new().expect("tempdir");
    let leader_tmp = tmp.path().join("leader.tmp");
    let leader_ready = tmp.path().join("leader.ready");
    let desc_tmp = tmp.path().join("desc.tmp");
    let desc_ready = tmp.path().join("desc.ready");
    let python = std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("python3"))
                .find(|c| c.is_file())
        })
        .unwrap_or_else(|| std::path::PathBuf::from("/usr/bin/python3"));

    let desc_code = "import os, pathlib, sys, time\n\
                     tmp, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])\n\
                     tmp.write_text(f'{os.getpid()}:{os.getpgrp()}')\n\
                     tmp.replace(dst)\n\
                     time.sleep(60)\n";
    let leader_code = "import os, pathlib, subprocess, sys, time\n\
                       subprocess.Popen([sys.executable, '-c', sys.argv[1], sys.argv[2], sys.argv[3]])\n\
                       tmp, dst = pathlib.Path(sys.argv[4]), pathlib.Path(sys.argv[5])\n\
                       tmp.write_text(str(os.getpid()))\n\
                       tmp.replace(dst)\n\
                       time.sleep(60)\n";
    let args = vec![
        "-c".to_string(),
        leader_code.to_string(),
        desc_code.to_string(),
        desc_tmp.display().to_string(),
        desc_ready.display().to_string(),
        leader_tmp.display().to_string(),
        leader_ready.display().to_string(),
    ];

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut child = spawn_child_process(
        &python,
        &args,
        tmp.path(),
        &env,
        Duration::from_millis(500),
    )
    .await
    .expect("spawn macos visibility fixture");

    let wait_file = |p: std::path::PathBuf| async move {
        for _ in 0..200 {
            if let Ok(s) = fs::read_to_string(&p) {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timeout waiting for {}", p.display());
    };
    let leader_pid: i32 =
        wait_file(leader_ready).await.parse().expect("leader pid");
    assert_eq!(leader_pid, child.handle.pid());
    let desc_raw = wait_file(desc_ready).await;
    let (desc_pid_s, desc_pgid_s) =
        desc_raw.split_once(':').expect("desc pid:pgid");
    let desc_pid: i32 = desc_pid_s.parse().expect("desc pid");
    let desc_pgid: i32 = desc_pgid_s.parse().expect("desc pgid");
    assert_eq!(desc_pgid, leader_pid);

    // 1. Live leader + live acknowledged descendant -> DescendantsPresent.
    assert_eq!(
        observe_macos_pgrp_before_reap(leader_pid, leader_pid),
        GroupPreReapObservation::DescendantsPresent,
        "live leader + live descendant must report DescendantsPresent"
    );

    // 2. Kill leader only (keeping it unreaped zombie via waitid(WNOWAIT))
    // while descendant remains alive -> still DescendantsPresent.
    unsafe {
        libc::kill(leader_pid, libc::SIGKILL);
    }
    for _ in 0..100 {
        if matches!(child.handle.poll_exit(), PollExitOutcome::Exited(_)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(matches!(
        child.handle.poll_exit(),
        PollExitOutcome::Exited(_)
    ));
    assert_eq!(
        observe_macos_pgrp_before_reap(leader_pid, leader_pid),
        GroupPreReapObservation::DescendantsPresent,
        "unreaped zombie leader + live descendant must report \
         DescendantsPresent"
    );

    // 3. Kill descendant and wait for it to disappear -> proc_listpgrppids
    // must positively observe our unreaped zombie leader as LeaderOnly.
    unsafe {
        libc::kill(desc_pid, libc::SIGKILL);
    }
    let mut saw_leader_only = false;
    let mut last_obs = GroupPreReapObservation::Unsupported;
    for _ in 0..100 {
        last_obs = observe_macos_pgrp_before_reap(leader_pid, leader_pid);
        if last_obs == GroupPreReapObservation::LeaderOnly {
            saw_leader_only = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        saw_leader_only,
        "proc_listpgrppids must observe unreaped zombie leader {leader_pid} \
         as LeaderOnly once descendant {desc_pid} drains; last_obs={last_obs:?}"
    );

    let outcome = child.teardown(Duration::from_millis(400)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "teardown after verified drain must confirm: {outcome:?}"
    );
}
