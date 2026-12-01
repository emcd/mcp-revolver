//! Unit tests for identity-anchored process-group teardown, no-fallback
//! launch-time ENOEXEC rejection, and the `--build-with` runner.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mcp_revolver::build::{BUILD_OUTPUT_TAIL_BYTES, run_build_command};
use mcp_revolver::process::{
    GroupProbeOutcome, GroupSignal, ManagedGroupHandle, OwnershipState,
    PollExitOutcome, ProcessOps, ReapOutcome, TeardownOutcome,
    spawn_child_process,
};
use tempfile::TempDir;
use tokio::sync::watch;

struct FakeProcessOps {
    signals: Mutex<Vec<(i32, GroupSignal)>>,
    probes: Mutex<Vec<i32>>,
    reap_attempts: Mutex<Vec<i32>>,
    poll_outcome: Mutex<PollExitOutcome>,
    reap_outcome: Mutex<ReapOutcome>,
    probe_outcome: Mutex<GroupProbeOutcome>,
}

impl FakeProcessOps {
    fn new(
        poll: PollExitOutcome,
        reap: ReapOutcome,
        probe: GroupProbeOutcome,
    ) -> Arc<Self> {
        Arc::new(Self {
            signals: Mutex::new(Vec::new()),
            probes: Mutex::new(Vec::new()),
            reap_attempts: Mutex::new(Vec::new()),
            poll_outcome: Mutex::new(poll),
            reap_outcome: Mutex::new(reap),
            probe_outcome: Mutex::new(probe),
        })
    }

    fn signal_count(&self) -> usize {
        self.signals.lock().expect("lock").len()
    }

    fn probe_count(&self) -> usize {
        self.probes.lock().expect("lock").len()
    }

    fn reap_count(&self) -> usize {
        self.reap_attempts.lock().expect("lock").len()
    }
}

impl ProcessOps for FakeProcessOps {
    fn poll_exit_nonreaping(&self, _pid: i32) -> PollExitOutcome {
        *self.poll_outcome.lock().expect("lock")
    }

    fn signal_group(
        &self,
        pgid: i32,
        sig: GroupSignal,
    ) -> std::result::Result<(), i32> {
        self.signals.lock().expect("lock").push((pgid, sig));
        Ok(())
    }

    fn try_reap(&self, pid: i32) -> ReapOutcome {
        self.reap_attempts.lock().expect("lock").push(pid);
        *self.reap_outcome.lock().expect("lock")
    }

    fn probe_group_at_reap_boundary(&self, pgid: i32) -> GroupProbeOutcome {
        self.probes.lock().expect("lock").push(pgid);
        *self.probe_outcome.lock().expect("lock")
    }
}

#[tokio::test]
async fn simulated_recycled_number_and_lost_proof_emit_zero_signals() {
    // Handle that has already lost its anchor (e.g., RetiredReapOnly with a
    // remembered numeric PGID) must emit zero signals and zero probes on
    // teardown and Drop.
    let ops = FakeProcessOps::new(
        PollExitOutcome::LostProof(10),
        ReapOutcome::LostProof(10),
        GroupProbeOutcome::Present,
    );
    {
        let mut handle = ManagedGroupHandle::with_state(
            4242,
            4242,
            "child",
            OwnershipState::RetiredReapOnly,
            Arc::clone(&ops),
        );
        let outcome = handle.teardown(Duration::from_millis(120)).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 4242, .. }
        ));
        assert_eq!(ops.signal_count(), 0);
        assert_eq!(ops.probe_count(), 0);
    }
    // Dropping RetiredReapOnly emits zero signals and zero probes (reap-only).
    assert_eq!(ops.signal_count(), 0);
    assert_eq!(ops.probe_count(), 0);
    assert_eq!(ops.reap_count(), 1);

    // Active handle encountering ECHILD during poll immediately revokes signal
    // authority and emits zero signals on teardown or Drop.
    let echild_ops = FakeProcessOps::new(
        PollExitOutcome::LostProof(10),
        ReapOutcome::LostProof(10),
        GroupProbeOutcome::Absent,
    );
    {
        let mut handle = ManagedGroupHandle::new(
            5151,
            5151,
            "child",
            Arc::clone(&echild_ops),
        );
        let outcome = handle.teardown(Duration::from_millis(120)).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 5151, .. }
        ));
        assert_eq!(handle.ownership_state(), OwnershipState::RetiredReapOnly);
        assert_eq!(echild_ops.signal_count(), 0);
        assert_eq!(echild_ops.probe_count(), 0);
    }
    assert_eq!(echild_ops.signal_count(), 0);
}

#[tokio::test]
async fn terminal_reap_timeout_revokes_signal_authority_before_drop() {
    // Simulates an uninterruptible leader that never reaps within the budget:
    // teardown sends TERM + KILL once while AnchoredActive, revokes signal
    // authority on timeout (RetiredReapOnly), and subsequent Drop emits ZERO
    // additional signals (only a single reap-only try_reap).
    let ops = FakeProcessOps::new(
        PollExitOutcome::Running,
        ReapOutcome::StillRunning,
        GroupProbeOutcome::Present,
    );
    let signals_after_teardown;
    {
        let mut handle =
            ManagedGroupHandle::new(7777, 7777, "child", Arc::clone(&ops));
        let outcome = handle.teardown(Duration::from_millis(100)).await;
        assert!(matches!(
            outcome,
            TeardownOutcome::Unconfirmed { pgid: 7777, .. }
        ));
        assert_eq!(handle.ownership_state(), OwnershipState::RetiredReapOnly);
        signals_after_teardown = ops.signal_count();
        assert_eq!(signals_after_teardown, 2); // TERM + KILL while anchored.
        assert_eq!(ops.probe_count(), 0);
    }
    // Drop MUST NOT emit any additional signal after retirement!
    assert_eq!(ops.signal_count(), signals_after_teardown);
    assert_eq!(ops.probe_count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn launch_time_enoexec_rejects_headerless_text_without_shell_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let marker = tmp.path().join("ran-via-sh");
    let script = tmp.path().join("headerless-exec");
    let body = format!("touch '{}'\n", marker.display());
    fs::write(&script, body).expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let err = spawn_child_process(&script, &[], tmp.path(), &env)
        .err()
        .expect("direct execve must reject headerless text with ENOEXEC");
    let msg = err.to_string();
    assert!(
        msg.contains("Exec format error")
            || msg.contains(&format!("errno {}", libc::ENOEXEC)),
        "expected ENOEXEC error, got: {msg}"
    );
    assert!(
        !marker.exists(),
        "headerless executable text must never execute via /bin/sh"
    );
}

#[cfg(unix)]
fn pid_exists(pid: i32) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
#[tokio::test]
async fn benign_leader_exits_first_still_terminates_in_group_grandchild() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let grandchild_pid_file = tmp.path().join("grandchild.pid");
    let script = tmp.path().join("leader-exits-first");
    let body = format!(
        "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nexit 0\n",
        grandchild_pid_file.display()
    );
    fs::write(&script, body).expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut child = spawn_child_process(&script, &[], tmp.path(), &env)
        .expect("spawn leader-exits-first");

    // Wait briefly until the grandchild PID file appears and leader exits.
    let mut grandchild_pid: Option<i32> = None;
    for _ in 0..100 {
        if let Ok(text) = fs::read_to_string(&grandchild_pid_file)
            && let Ok(parsed) = text.trim().parse::<i32>()
        {
            grandchild_pid = Some(parsed);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let gc_pid = grandchild_pid.expect("grandchild pid should be written");

    // Wait for leader to exit (still unreaped zombie pinning PGID).
    for _ in 0..50 {
        if matches!(child.handle.poll_exit(), PollExitOutcome::Exited(0)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let outcome = child.teardown(Duration::from_millis(1000)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "expected confirmed teardown, got {outcome:?}"
    );
    assert_eq!(child.handle.ownership_state(), OwnershipState::Reaped);
    assert!(
        !pid_exists(gc_pid),
        "in-group grandchild {gc_pid} must be terminated"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stubborn_sigterm_ignoring_child_reaped_cleanly_in_reserved_window() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let ready_file = tmp.path().join("ready");
    let script = tmp.path().join("stubborn-child");
    let body = format!(
        "#!/bin/sh\ntrap '' TERM\ntouch '{}'\nwhile true; do sleep 1; done\n",
        ready_file.display()
    );
    fs::write(&script, body).expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let mut child =
        spawn_child_process(&script, &[], tmp.path(), &env).expect("spawn");
    for _ in 0..100 {
        if ready_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ready_file.exists(), "stubborn child should trap TERM");

    let outcome = child.teardown(Duration::from_millis(400)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "stubborn child must be reaped cleanly within reserved 20% window: \
         {outcome:?}"
    );
    assert_eq!(child.handle.ownership_state(), OwnershipState::Reaped);
}

#[cfg(unix)]
#[tokio::test]
async fn build_runner_handles_success_failure_timeout_tail_and_descendants() {
    let tmp = TempDir::new().expect("tempdir");
    let ambient: BTreeMap<String, String> = std::env::vars().collect();
    let (_tx, mut rx) = watch::channel(false);

    // 1. Success + bounded 8 KiB output tail truncation.
    let big_cmd = "i=0; while [ $i -lt 500 ]; do printf '0123456789abcdef0123456789abcdef\n'; i=$((i+1)); done; echo TAIL_MARKER";
    let ok = run_build_command(
        big_cmd,
        tmp.path(),
        &ambient,
        Duration::from_secs(5),
        Duration::from_millis(500),
        &mut rx,
    )
    .await;
    assert!(ok.is_ok(), "build should succeed: {ok:?}");
    assert!(ok.output_tail.len() <= BUILD_OUTPUT_TAIL_BYTES);
    assert!(ok.output_tail.contains("TAIL_MARKER"));

    // 2. Non-zero failure.
    let fail = run_build_command(
        "echo build-failed-msg >&2; exit 7",
        tmp.path(),
        &ambient,
        Duration::from_secs(5),
        Duration::from_millis(500),
        &mut rx,
    )
    .await;
    assert!(!fail.is_ok());
    assert_eq!(fail.exit_code, 7);
    assert!(fail.output_tail.contains("build-failed-msg"));

    // 3. Timeout kills hung build cleanly.
    let timed = run_build_command(
        "sleep 30",
        tmp.path(),
        &ambient,
        Duration::from_millis(150),
        Duration::from_millis(500),
        &mut rx,
    )
    .await;
    assert!(!timed.is_ok());
    assert!(timed.timed_out);
    assert_eq!(timed.exit_code, 124);
    assert!(timed.teardown_unconfirmed_pgid.is_none());

    // 4. Build spawning benign sleeping grandchild that outlives shell leader.
    let gc_file = tmp.path().join("build-gc.pid");
    let gc_cmd =
        format!("sleep 30 & echo $! > '{}'; exit 0", gc_file.display());
    let gc_res = run_build_command(
        &gc_cmd,
        tmp.path(),
        &ambient,
        Duration::from_secs(5),
        Duration::from_millis(500),
        &mut rx,
    )
    .await;
    assert!(
        gc_res.is_ok(),
        "build with background grandchild: {gc_res:?}"
    );
    let gc_pid: i32 = fs::read_to_string(&gc_file)
        .expect("read build grandchild pid")
        .trim()
        .parse()
        .expect("parse pid");
    assert!(
        !pid_exists(gc_pid),
        "build in-group grandchild {gc_pid} must be terminated"
    );
}
