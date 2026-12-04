//! Unit tests for identity-anchored process-group teardown, no-fallback
//! launch-time ENOEXEC rejection, and the `--build-with` runner.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use mcp_revolver::build::{BUILD_OUTPUT_TAIL_BYTES, run_build_command};
use mcp_revolver::error::RevolverError;
#[cfg(unix)]
use mcp_revolver::process::{
    ExecPipeOutcome, ExecStage, LaunchOps, read_exec_status_bounded,
    resolve_launch_outcome, spawn_child_process, spawn_child_with_registrar,
};
use mcp_revolver::process::{
    GroupProbeOutcome, GroupSignal, ManagedGroupHandle, OwnershipState,
    PollExitOutcome, ProcessOps, ReapOutcome, TeardownOutcome,
    finalize_spawned_or_teardown,
};
#[cfg(unix)]
use tempfile::TempDir;
#[cfg(unix)]
use tokio::sync::watch;

struct FakeProcessOps {
    signals: Mutex<Vec<(i32, GroupSignal)>>,
    #[cfg(unix)]
    direct_kills: Mutex<Vec<i32>>,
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
        self.signals.lock().expect("lock").len()
    }

    #[cfg(unix)]
    fn direct_kill_count(&self) -> usize {
        self.direct_kills.lock().expect("lock").len()
    }

    fn probe_count(&self) -> usize {
        self.probes.lock().expect("lock").len()
    }

    fn reap_count(&self) -> usize {
        self.reap_attempts.lock().expect("lock").len()
    }
}

#[cfg(unix)]
impl LaunchOps for FakeProcessOps {
    fn kill_pid_direct(&self, pid: i32) {
        self.direct_kills.lock().expect("lock").push(pid);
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
        #[cfg(windows)]
        assert_eq!(signals_after_teardown, 1); // Handle-only KILL while anchored.
        #[cfg(not(windows))]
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
    let err = spawn_child_process(
        &script,
        &[],
        tmp.path(),
        &env,
        Duration::from_millis(500),
    )
    .await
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
    let mut child = spawn_child_process(
        &script,
        &[],
        tmp.path(),
        &env,
        Duration::from_millis(500),
    )
    .await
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
fn find_python3_unix() -> std::path::PathBuf {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("python3");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    std::path::PathBuf::from("/usr/bin/python3")
}

#[cfg(unix)]
async fn wait_for_nonempty_file(path: &std::path::Path) -> String {
    for _ in 0..200 {
        if let Ok(text) = fs::read_to_string(path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for readiness file {}", path.display());
}

#[cfg(unix)]
#[tokio::test]
async fn stubborn_sigterm_ignoring_child_reaped_cleanly_in_reserved_window() {
    let tmp = TempDir::new().expect("tempdir");
    let ready_file = tmp.path().join("leader-ready");
    let ready_tmp = tmp.path().join("leader-ready.tmp");
    let python = find_python3_unix();
    let code = "import os, pathlib, signal, sys, time\n\
                signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
                tmp, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])\n\
                tmp.write_text(str(os.getpid()))\n\
                tmp.replace(dst)\n\
                while True: time.sleep(10)\n";
    let args = vec![
        "-c".to_string(),
        code.to_string(),
        ready_tmp.display().to_string(),
        ready_file.display().to_string(),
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
    .expect("spawn leader-only stubborn child");
    let reported_pid: i32 = wait_for_nonempty_file(&ready_file)
        .await
        .parse()
        .expect("leader pid");
    assert_eq!(
        reported_pid,
        child.handle.pid(),
        "leader-only helper must report its own PID after installing SIG_IGN"
    );

    let outcome = child.teardown(Duration::from_millis(400)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "leader-only stubborn child (pid {}) must be reaped cleanly within \
         reserved 20% window: {outcome:?}",
        child.handle.pid()
    );
    assert_eq!(child.handle.ownership_state(), OwnershipState::Reaped);
}

#[cfg(unix)]
#[tokio::test]
async fn stubborn_sigterm_ignoring_child_with_acknowledged_descendant_reaped_cleanly()
 {
    let tmp = TempDir::new().expect("tempdir");
    let leader_tmp = tmp.path().join("leader.tmp");
    let leader_ready = tmp.path().join("leader.ready");
    let desc_tmp = tmp.path().join("desc.tmp");
    let desc_ready = tmp.path().join("desc.ready");
    let python = find_python3_unix();
    let desc_code = "import os, pathlib, signal, sys, time\n\
                     signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
                     tmp, dst = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])\n\
                     tmp.write_text(f'{os.getpid()}:{os.getpgrp()}')\n\
                     tmp.replace(dst)\n\
                     while True: time.sleep(10)\n";
    let leader_code = "import os, pathlib, signal, subprocess, sys, time\n\
                       signal.signal(signal.SIGTERM, signal.SIG_IGN)\n\
                       subprocess.Popen([sys.executable, '-c', sys.argv[1], sys.argv[2], sys.argv[3]])\n\
                       tmp, dst = pathlib.Path(sys.argv[4]), pathlib.Path(sys.argv[5])\n\
                       tmp.write_text(str(os.getpid()))\n\
                       tmp.replace(dst)\n\
                       while True: time.sleep(10)\n";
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
    .expect("spawn stubborn leader with descendant");

    let leader_pid: i32 = wait_for_nonempty_file(&leader_ready)
        .await
        .parse()
        .expect("leader pid");
    assert_eq!(leader_pid, child.handle.pid());
    let desc_info = wait_for_nonempty_file(&desc_ready).await;
    let (desc_pid_s, desc_pgid_s) =
        desc_info.split_once(':').expect("desc pid:pgid");
    let desc_pid: i32 = desc_pid_s.parse().expect("desc pid");
    let desc_pgid: i32 = desc_pgid_s.parse().expect("desc pgid");
    assert_ne!(desc_pid, leader_pid, "descendant must be distinct process");
    assert_eq!(
        desc_pgid, leader_pid,
        "descendant must acknowledge membership in leader pgid"
    );
    assert_eq!(
        unsafe { libc::getpgid(desc_pid) },
        leader_pid,
        "OS getpgid must confirm descendant is in leader process group"
    );

    let outcome = child.teardown(Duration::from_millis(400)).await;
    assert!(
        matches!(outcome, TeardownOutcome::Confirmed { .. }),
        "stubborn leader {leader_pid} with acknowledged in-group descendant \
         {desc_pid} must confirm teardown cleanly: {outcome:?}"
    );
    assert_eq!(child.handle.ownership_state(), OwnershipState::Reaped);
    assert!(
        !pid_exists(desc_pid),
        "in-group descendant {desc_pid} must be terminated"
    );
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

#[cfg(unix)]
#[tokio::test]
async fn post_spawn_setup_fault_confirms_real_child_cleanup() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let script = tmp.path().join("sleeper");
    fs::write(&script, "#!/bin/sh\nsleep 30\n").expect("write sleeper");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
        .expect("chmod +x");

    let env: BTreeMap<String, String> = std::env::vars().collect();
    let observed_pid = Arc::new(Mutex::new(None::<i32>));
    let pid_capture = Arc::clone(&observed_pid);

    let res = spawn_child_with_registrar(
        &script,
        &[],
        tmp.path(),
        &env,
        Duration::from_millis(500),
        move |pid, _stdin, _stdout, _stderr| {
            *pid_capture.lock().expect("pid lock") = Some(pid);
            Err("injected post-spawn fd registration fault".to_string())
        },
    )
    .await;

    let err = res.err().expect("injected setup fault must return Err");
    assert!(
        matches!(err, RevolverError::ProcessSpawn(ref msg) if msg.contains("injected post-spawn")),
        "expected confirmed ProcessSpawn error, got: {err:?}"
    );
    let spawned_pid = observed_pid
        .lock()
        .expect("pid lock")
        .expect("registrar must run after real execve");
    assert!(
        !pid_exists(spawned_pid),
        "live child pid {spawned_pid} must be terminated and reaped on \
         post-spawn setup fault"
    );
}

#[tokio::test]
async fn post_spawn_setup_fault_unconfirmed_propagates_terminal_error() {
    let ops = FakeProcessOps::new(
        PollExitOutcome::Running,
        ReapOutcome::StillRunning,
        GroupProbeOutcome::Absent,
    );
    let handle = ManagedGroupHandle::new(55001, 55001, "child", ops.clone());

    let res: mcp_revolver::error::Result<(_, ())> =
        finalize_spawned_or_teardown(
            handle,
            "child",
            Duration::from_millis(100),
            || Err("injected post-spawn fd registration fault".to_string()),
        )
        .await;

    match res {
        Err(RevolverError::TeardownUnconfirmed {
            pgid,
            source_kind,
            reason,
        }) => {
            assert_eq!(pgid, 55001);
            assert_eq!(source_kind, "child");
            assert!(reason.contains("injected post-spawn"));
        },
        Err(other) => {
            panic!("expected TeardownUnconfirmed propagation, got: {other:?}")
        },
        Ok(_) => panic!("expected TeardownUnconfirmed error, got Ok"),
    }

    // Handle was retired and dropped inside finalize_spawned_or_teardown;
    // verify exactly the anchored TERM+KILL occurred before retirement and
    // zero extra signals were emitted by Drop.
    let sigs = ops.signals.lock().expect("signals");
    #[cfg(windows)]
    let expected_sigs = vec![(55001, GroupSignal::Kill)];
    #[cfg(not(windows))]
    let expected_sigs =
        vec![(55001, GroupSignal::Term), (55001, GroupSignal::Kill)];
    assert_eq!(
        *sigs, expected_sigs,
        "Drop after reap timeout must emit zero additional signals"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn exec_status_pipe_and_launch_promotion_require_affirmative_pgid_proof()
{
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    fn make_nonblocking_pipe() -> (OwnedFd, OwnedFd) {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe {
                libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK)
            },
            0
        );
        unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
    }

    // 1. Bare 0-byte EOF without affirmative sentinel MUST classify as
    // Ambiguous (pgid_confirmed = false) and MUST NOT promote when parent
    // setpgid failed; cleanup uses direct-PID kill only (ZERO -pgid signals).
    let (r, w) = make_nonblocking_pipe();
    drop(w);
    let bare_eof =
        read_exec_status_bounded(r, Duration::from_millis(200)).await;
    assert!(matches!(
        bare_eof,
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            ..
        }
    ));

    let ops_reaped = FakeProcessOps::new(
        PollExitOutcome::Running,
        ReapOutcome::Reaped(137),
        GroupProbeOutcome::Absent,
    );
    let res = resolve_launch_outcome(
        61001,
        false,
        bare_eof.clone(),
        "/bin/demo",
        "child",
        Duration::from_millis(100),
        ops_reaped.clone(),
    )
    .await;
    assert!(
        matches!(res, Err(RevolverError::ProcessSpawn(_))),
        "bare EOF with confirmed direct-PID reap must refuse promotion"
    );
    assert_eq!(
        ops_reaped.signal_count(),
        0,
        "must emit ZERO -pgid group signals when group ownership is unproven"
    );
    assert_eq!(
        ops_reaped.direct_kill_count(),
        1,
        "must kill direct leader PID once before bounded reap"
    );

    // Same unproven bare EOF when reap times out MUST propagate
    // TeardownUnconfirmed with ZERO -pgid signals and ZERO Drop signals.
    let ops_unconfirmed = FakeProcessOps::new(
        PollExitOutcome::Running,
        ReapOutcome::StillRunning,
        GroupProbeOutcome::Absent,
    );
    let res_unconf = resolve_launch_outcome(
        61002,
        false,
        bare_eof,
        "/bin/demo",
        "child",
        Duration::from_millis(80),
        ops_unconfirmed.clone(),
    )
    .await;
    assert!(
        matches!(
            res_unconf,
            Err(RevolverError::TeardownUnconfirmed { pgid: 61002, .. })
        ),
        "reap timeout on unproven launch must propagate TeardownUnconfirmed"
    );
    assert_eq!(ops_unconfirmed.signal_count(), 0);
    assert_eq!(ops_unconfirmed.direct_kill_count(), 1);

    // 2. Affirmative 1-byte post-setpgid sentinel (0xAA) followed by clean EOF
    // confirms startup and promotes to AnchoredActive even when parent setpgid
    // lost the race (parent_setpgid_ok == false).
    let (r, w) = make_nonblocking_pipe();
    let ready = [0xAA_u8];
    assert_eq!(
        unsafe { libc::write(w.as_raw_fd(), ready.as_ptr().cast(), 1) },
        1
    );
    drop(w);
    let confirmed =
        read_exec_status_bounded(r, Duration::from_millis(200)).await;
    assert_eq!(confirmed, ExecPipeOutcome::GroupEstablishedNoExecError);
    let ops_ok = FakeProcessOps::new(
        PollExitOutcome::Running,
        ReapOutcome::Reaped(0),
        GroupProbeOutcome::Absent,
    );
    let promoted = resolve_launch_outcome(
        61003,
        false,
        confirmed,
        "/bin/demo",
        "child",
        Duration::from_millis(100),
        ops_ok,
    )
    .await
    .expect("affirmative sentinel + EOF must promote");
    assert_eq!(promoted.ownership_state(), OwnershipState::AnchoredActive);
    let mut promoted = promoted;
    assert!(matches!(
        promoted.teardown(Duration::from_millis(100)).await,
        TeardownOutcome::Confirmed { .. }
    ));

    // 3. Complete 5-byte setpgid failure reports ExecStage::Setpgid
    // (pgid_confirmed = false) and refuses promotion with zero group signals.
    let (r, w) = make_nonblocking_pipe();
    let e = libc::EPERM.to_ne_bytes();
    let frame = [1u8, e[0], e[1], e[2], e[3]];
    assert_eq!(
        unsafe {
            libc::write(w.as_raw_fd(), frame.as_ptr().cast(), frame.len())
        },
        5
    );
    drop(w);
    assert_eq!(
        read_exec_status_bounded(r, Duration::from_millis(200)).await,
        ExecPipeOutcome::ChildError {
            stage: ExecStage::Setpgid,
            errno: libc::EPERM,
            pgid_confirmed: false,
        }
    );

    // 4. Short read and timeout classify as Ambiguous within deadline.
    let (r, w) = make_nonblocking_pipe();
    let partial = [4u8, 0x08];
    assert_eq!(
        unsafe {
            libc::write(w.as_raw_fd(), partial.as_ptr().cast(), partial.len())
        },
        2
    );
    drop(w);
    assert!(matches!(
        read_exec_status_bounded(r, Duration::from_millis(200)).await,
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            ..
        }
    ));

    let (r, _w_held_open) = make_nonblocking_pipe();
    let start = std::time::Instant::now();
    let outcome = read_exec_status_bounded(r, Duration::from_millis(80)).await;
    assert!(matches!(
        outcome,
        ExecPipeOutcome::Ambiguous {
            pgid_confirmed: false,
            ref reason,
        } if reason.contains("timed out")
    ));
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "exec-status pipe wait must stay bounded"
    );
}
