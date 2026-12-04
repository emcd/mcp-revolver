//! Unit tests for bounded pre-reap process-group drain observation, cutoff
//! enforcement, non-macOS fallback preservation, and macOS `KERN_PROC_PGRP`
//! visibility.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use mcp_revolver::process::classify_pgrp_members;
use mcp_revolver::process::{
    GroupPreReapObservation, GroupProbeOutcome, GroupSignal,
    ManagedGroupHandle, OwnershipState, PollExitOutcome, ProcessOps,
    ReapOutcome, TeardownOutcome,
};

struct SequencedPreReapOps {
    events: Mutex<Vec<&'static str>>,
    observations: Mutex<VecDeque<GroupPreReapObservation>>,
    reap_outcomes: Mutex<VecDeque<ReapOutcome>>,
    probe_outcome: GroupProbeOutcome,
    observe_delay: Duration,
    cutoff_violations: Mutex<usize>,
    sigterm_seen: Mutex<bool>,
    exit_on_sigterm: bool,
    kill_instant: Mutex<Option<Instant>>,
    first_reap_instant: Mutex<Option<Instant>>,
}

impl SequencedPreReapOps {
    fn new(
        observations: impl Into<VecDeque<GroupPreReapObservation>>,
        reap_outcomes: impl Into<VecDeque<ReapOutcome>>,
        probe_outcome: GroupProbeOutcome,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            observations: Mutex::new(observations.into()),
            reap_outcomes: Mutex::new(reap_outcomes.into()),
            probe_outcome,
            observe_delay: Duration::ZERO,
            cutoff_violations: Mutex::new(0),
            sigterm_seen: Mutex::new(false),
            exit_on_sigterm: false,
            kill_instant: Mutex::new(None),
            first_reap_instant: Mutex::new(None),
        })
    }

    fn with_observe_delay(
        observations: impl Into<VecDeque<GroupPreReapObservation>>,
        reap_outcomes: impl Into<VecDeque<ReapOutcome>>,
        probe_outcome: GroupProbeOutcome,
        observe_delay: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            observations: Mutex::new(observations.into()),
            reap_outcomes: Mutex::new(reap_outcomes.into()),
            probe_outcome,
            observe_delay,
            cutoff_violations: Mutex::new(0),
            sigterm_seen: Mutex::new(false),
            exit_on_sigterm: false,
            kill_instant: Mutex::new(None),
            first_reap_instant: Mutex::new(None),
        })
    }

    fn exiting_during_sigterm(
        observations: impl Into<VecDeque<GroupPreReapObservation>>,
        reap_outcomes: impl Into<VecDeque<ReapOutcome>>,
        probe_outcome: GroupProbeOutcome,
    ) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            observations: Mutex::new(observations.into()),
            reap_outcomes: Mutex::new(reap_outcomes.into()),
            probe_outcome,
            observe_delay: Duration::ZERO,
            cutoff_violations: Mutex::new(0),
            sigterm_seen: Mutex::new(false),
            exit_on_sigterm: true,
            kill_instant: Mutex::new(None),
            first_reap_instant: Mutex::new(None),
        })
    }

    fn events(&self) -> Vec<&'static str> {
        self.events.lock().expect("events").clone()
    }

    fn cutoff_violations(&self) -> usize {
        *self.cutoff_violations.lock().expect("cutoff_violations")
    }

    fn kill_to_reap_elapsed(&self) -> Duration {
        let kill = self
            .kill_instant
            .lock()
            .expect("kill_instant")
            .expect("kill recorded");
        let reap = self
            .first_reap_instant
            .lock()
            .expect("first_reap_instant")
            .expect("reap recorded");
        reap.saturating_duration_since(kill)
    }
}

impl ProcessOps for SequencedPreReapOps {
    fn poll_exit_nonreaping(&self, _pid: i32) -> PollExitOutcome {
        if self.exit_on_sigterm && *self.sigterm_seen.lock().expect("sigterm")
        {
            PollExitOutcome::Exited(0)
        } else {
            PollExitOutcome::Running
        }
    }

    fn signal_group(
        &self,
        _pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        let label = match sig {
            GroupSignal::Term => {
                *self.sigterm_seen.lock().expect("sigterm") = true;
                "term"
            },
            GroupSignal::Kill => {
                *self.kill_instant.lock().expect("kill_instant") =
                    Some(Instant::now());
                "kill"
            },
        };
        self.events.lock().expect("events").push(label);
        Ok(())
    }

    fn observe_group_before_reap(
        &self,
        _pgid: i32,
        _leader_pid: i32,
        deadline: Instant,
    ) -> GroupPreReapObservation {
        let now = Instant::now();
        if now >= deadline {
            *self.cutoff_violations.lock().expect("cutoff_violations") += 1;
        }
        self.events.lock().expect("events").push("observe");
        if !self.observe_delay.is_zero() {
            std::thread::sleep(self.observe_delay);
        }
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
        let mut first =
            self.first_reap_instant.lock().expect("first_reap_instant");
        if first.is_none() {
            *first = Some(Instant::now());
        }
        drop(first);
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
        // 600 ms total -> 120 ms reserved window -> 60 ms observe budget,
        // giving ample headroom over VM timer coalescing for 2 x 5 ms sleeps.
        let outcome = handle.teardown(Duration::from_millis(600)).await;
        assert_eq!(
            outcome,
            TeardownOutcome::Confirmed {
                exit_code: Some(137)
            }
        );
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
    }
    assert_eq!(ops.cutoff_violations(), 0);
    assert_eq!(
        ops.events(),
        vec![
            "term", "kill", "observe", "observe", "observe", "reap", "probe"
        ],
        "pre-reap observation must run strictly after Kill and before Reap \
         with zero additional signals"
    );
}

#[tokio::test]
async fn pre_reap_observation_exhausted_preserves_reap_budget_and_fails_closed()
 {
    // Descendant remains present through pre-reap observation cutoff; teardown
    // must never start an observation at/after cutoff, must preserve budget
    // for multiple reap polls, reap the leader, and still fail closed on the
    // final probe.
    let ops = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::DescendantsPresent],
        vec![ReapOutcome::StillRunning, ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Present,
    );
    {
        let mut handle =
            ManagedGroupHandle::new(8802, 8802, "child", Arc::clone(&ops));
        // 600 ms total -> 120 ms reserved window -> 60 ms observe budget +
        // 60 ms preserved reap budget so 2 reap polls complete reliably even
        // under VM timer coalescing.
        let outcome = handle.teardown(Duration::from_millis(600)).await;
        assert!(
            matches!(outcome, TeardownOutcome::Unconfirmed { pgid: 8802, .. }),
            "persistent descendant at reap boundary must remain Unconfirmed: \
             {outcome:?}"
        );
        assert_eq!(handle.ownership_state(), OwnershipState::Reaped);
    }
    assert_eq!(
        ops.cutoff_violations(),
        0,
        "zero observations may start at or after the observation cutoff"
    );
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

#[tokio::test]
async fn pre_reap_observation_never_starts_new_call_at_or_after_cutoff() {
    // 1. When a synchronous observation overruns the cutoff, zero additional
    // observations may start afterward while reap and boundary probe still
    // run. 500 ms total -> 100 ms reserved -> 50 ms observe budget; 70 ms
    // observe_delay guarantees call #1 starts before cutoff and returns past
    // cutoff while still leaving reap headroom.
    let overrun_ops = SequencedPreReapOps::with_observe_delay(
        vec![GroupPreReapObservation::DescendantsPresent],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Absent,
        Duration::from_millis(70),
    );
    {
        let mut handle = ManagedGroupHandle::new(
            8806,
            8806,
            "child",
            Arc::clone(&overrun_ops),
        );
        let outcome = handle.teardown(Duration::from_millis(500)).await;
        assert_eq!(
            outcome,
            TeardownOutcome::Confirmed {
                exit_code: Some(137)
            }
        );
    }
    assert_eq!(overrun_ops.cutoff_violations(), 0);
    assert_eq!(
        overrun_ops.events(),
        vec!["term", "kill", "observe", "reap", "probe"],
        "overrunning observation must not trigger a second call at/after cutoff"
    );

    // 2. When zero teardown budget remains before pre-reap observation begins,
    // zero observations are launched while final reap and boundary probe still
    // execute.
    let zero_budget_ops = SequencedPreReapOps::new(
        vec![GroupPreReapObservation::DescendantsPresent],
        vec![ReapOutcome::Reaped(137)],
        GroupProbeOutcome::Present,
    );
    {
        let mut handle = ManagedGroupHandle::new(
            8807,
            8807,
            "child",
            Arc::clone(&zero_budget_ops),
        );
        let outcome = handle.teardown(Duration::ZERO).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 8807, .. }
        ));
    }
    assert_eq!(zero_budget_ops.cutoff_violations(), 0);
    assert_eq!(
        zero_budget_ops.events(),
        vec!["term", "kill", "reap", "probe"],
        "exhausted cutoff before observation must skip observe and still reap \
         and probe"
    );
}

#[tokio::test]
async fn pre_reap_observation_unknown_treated_as_unknown_and_never_weakens_final_probe()
 {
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
        let outcome = handle.teardown(Duration::from_millis(300)).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 8803, .. }
        ));
    }
    assert_eq!(ops_present.cutoff_violations(), 0);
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
        let outcome = handle.teardown(Duration::from_millis(300)).await;
        assert_eq!(
            outcome,
            TeardownOutcome::Confirmed {
                exit_code: Some(137)
            }
        );
    }
    assert_eq!(ops_absent.cutoff_violations(), 0);
    assert_eq!(
        ops_absent.events(),
        vec!["term", "kill", "observe", "reap", "probe"]
    );
}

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
        let outcome = handle.teardown(Duration::from_millis(300)).await;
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
    assert_eq!(ops.cutoff_violations(), 0);
    assert_eq!(
        ops.events(),
        vec!["term", "kill", "observe", "reap", "probe"],
        "zero additional signals after authority revocation"
    );
}

#[tokio::test]
async fn unsupported_observation_preserves_zero_sleep_when_leader_exits_during_sigterm()
 {
    // When leader exits during Phase 2 SIGTERM (not Phase 1 graceful wait) on
    // a platform where observe_group_before_reap returns Unsupported, no 50 ms
    // blind settle sleep may be added before reaping.
    let ops = SequencedPreReapOps::exiting_during_sigterm(
        vec![GroupPreReapObservation::Unsupported],
        vec![ReapOutcome::Reaped(0)],
        GroupProbeOutcome::Absent,
    );
    let mut handle =
        ManagedGroupHandle::new(8808, 8808, "child", Arc::clone(&ops));
    // 400 ms total -> 160 ms Phase 1 graceful wait; Phase 2 SIGTERM exits
    // immediately on first poll -> kill-to-reap gap must NOT incur the 50 ms
    // Phase-1 fallback settle sleep.
    let outcome = handle.teardown(Duration::from_millis(400)).await;
    let kill_to_reap = ops.kill_to_reap_elapsed();
    assert_eq!(outcome, TeardownOutcome::Confirmed { exit_code: Some(0) });
    assert_eq!(
        ops.events(),
        vec!["term", "kill", "observe", "reap", "probe"]
    );
    assert!(
        kill_to_reap < Duration::from_millis(25),
        "SIGTERM-exited Unsupported path must not add 50 ms fallback settle \
         sleep; kill_to_reap={kill_to_reap:?}"
    );
}

#[cfg(unix)]
#[test]
fn classify_pgrp_members_validates_full_list_and_requires_positive_leader() {
    assert_eq!(
        classify_pgrp_members(&[42], 42),
        GroupPreReapObservation::LeaderOnly
    );
    assert_eq!(
        classify_pgrp_members(&[42, 43], 42),
        GroupPreReapObservation::DescendantsPresent
    );
    assert_eq!(
        classify_pgrp_members(&[43, 42], 42),
        GroupPreReapObservation::DescendantsPresent
    );
    // Missing leader must be Unknown(ENOENT), even when another PID appears.
    assert_eq!(
        classify_pgrp_members(&[43], 42),
        GroupPreReapObservation::Unknown(libc::ENOENT)
    );
    // Malformed PID anywhere in the slice (even after a non-leader) must be
    // rejected as Unknown(EINVAL).
    assert_eq!(
        classify_pgrp_members(&[43, 0, 42], 42),
        GroupPreReapObservation::Unknown(libc::EINVAL)
    );
    assert_eq!(
        classify_pgrp_members(&[43, -7, 42], 42),
        GroupPreReapObservation::Unknown(libc::EINVAL)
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
async fn macos_kern_proc_pgrp_observes_anchored_leader_and_descendant() {
    use std::collections::BTreeMap;
    use std::fs;

    use mcp_revolver::process::{
        observe_macos_pgrp_before_reap, spawn_child_process,
    };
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

    // 0. Expired deadline before initial layout probe fails closed to
    // Unknown(ETIMEDOUT) and must not cache a permanent layout mismatch.
    assert_eq!(
        observe_macos_pgrp_before_reap(leader_pid, leader_pid, Instant::now()),
        GroupPreReapObservation::Unknown(libc::ETIMEDOUT)
    );

    // 1. Live leader + live acknowledged descendant -> DescendantsPresent
    // (also proving step 0 did not poison layout verification).
    assert_eq!(
        observe_macos_pgrp_before_reap(
            leader_pid,
            leader_pid,
            Instant::now() + Duration::from_secs(5),
        ),
        GroupPreReapObservation::DescendantsPresent,
        "live leader + live descendant must report DescendantsPresent"
    );

    // 1b. Expired deadline after layout probe is cached still refuses
    // KERN_PROC_PGRP syscall admission with Unknown(ETIMEDOUT).
    assert_eq!(
        observe_macos_pgrp_before_reap(leader_pid, leader_pid, Instant::now()),
        GroupPreReapObservation::Unknown(libc::ETIMEDOUT)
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
        observe_macos_pgrp_before_reap(
            leader_pid,
            leader_pid,
            Instant::now() + Duration::from_secs(5),
        ),
        GroupPreReapObservation::DescendantsPresent,
        "unreaped zombie leader + live descendant must report \
         DescendantsPresent"
    );

    // 3. Kill descendant and wait for it to disappear -> KERN_PROC_PGRP
    // must positively observe our unreaped zombie leader as LeaderOnly.
    unsafe {
        libc::kill(desc_pid, libc::SIGKILL);
    }
    let mut saw_leader_only = false;
    let mut last_obs = GroupPreReapObservation::Unsupported;
    for _ in 0..100 {
        last_obs = observe_macos_pgrp_before_reap(
            leader_pid,
            leader_pid,
            Instant::now() + Duration::from_secs(5),
        );
        if last_obs == GroupPreReapObservation::LeaderOnly {
            saw_leader_only = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        saw_leader_only,
        "KERN_PROC_PGRP must observe unreaped zombie leader {leader_pid} \
         as LeaderOnly once descendant {desc_pid} drains; last_obs={last_obs:?}"
    );

    let outcome = child.teardown(Duration::from_millis(400)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "teardown after verified drain must confirm: {outcome:?}"
    );
}
