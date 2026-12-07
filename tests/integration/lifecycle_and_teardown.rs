//! End-to-end integration tests for `--build-with` gating, concurrent restart
//! rejection, unconfirmed build/child teardown latches, crash reply draining,
//! hung replacement recovery, resource bounds, and real process-group cleanup.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mcp_revolver::build::BuildOutcome;
use mcp_revolver::error::Result;
use mcp_revolver::process::{ChildProcess, TeardownOutcome};
use mcp_revolver::proxy::{
    BoxFuture, ProxyExitCode, ProxyRuntime, SystemProxyRuntime,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;

use super::harness::{
    TEST_SHUTDOWN_TIMEOUT_MS, TEST_STARTUP_TIMEOUT_MS, TestClient,
    build_config, current_ambient_env, default_state, parse_tool_result,
    write_fake_mcp_server, write_state,
};

struct UnconfirmedBuildRuntime {
    inner: SystemProxyRuntime,
    build_calls: AtomicUsize,
    spawn_calls: AtomicUsize,
}

impl ProxyRuntime for UnconfirmedBuildRuntime {
    fn spawn_child<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env: &'a BTreeMap<String, String>,
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        self.spawn_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .spawn_child(executable, args, cwd, env, teardown_timeout)
    }

    fn teardown_child<'a>(
        &'a self,
        child: &'a mut ChildProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, TeardownOutcome> {
        self.inner.teardown_child(child, timeout)
    }

    fn run_build<'a>(
        &'a self,
        _command: &'a str,
        _cwd: &'a Path,
        _ambient_env: &'a BTreeMap<String, String>,
        _build_timeout: Duration,
        _shutdown_timeout: Duration,
        _shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            BuildOutcome {
                ran: true,
                exit_code: 124,
                timed_out: false,
                cancelled: false,
                output_tail: "simulated unconfirmed build cleanup".to_string(),
                teardown_unconfirmed_pgid: Some(777_001),
                teardown_reason: Some("reap timed out".to_string()),
            }
        })
    }
}

struct UnconfirmedChildTeardownRuntime {
    inner: SystemProxyRuntime,
    build_calls: AtomicUsize,
    spawn_calls: AtomicUsize,
    teardown_calls: AtomicUsize,
}

impl ProxyRuntime for UnconfirmedChildTeardownRuntime {
    fn spawn_child<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env: &'a BTreeMap<String, String>,
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        self.spawn_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .spawn_child(executable, args, cwd, env, teardown_timeout)
    }

    fn teardown_child<'a>(
        &'a self,
        child: &'a mut ChildProcess,
        timeout: Duration,
    ) -> BoxFuture<'a, TeardownOutcome> {
        self.teardown_calls.fetch_add(1, Ordering::SeqCst);
        let pgid = child.pgid();
        Box::pin(async move {
            // Reap the real child so zero test processes leak, then report
            // Unconfirmed to exercise the terminal latch end-to-end.
            let _ = child.teardown(timeout).await;
            TeardownOutcome::Unconfirmed {
                pgid,
                reason: "simulated reap timeout / lost anchor".to_string(),
            }
        })
    }

    fn run_build<'a>(
        &'a self,
        command: &'a str,
        cwd: &'a Path,
        ambient_env: &'a BTreeMap<String, String>,
        build_timeout: Duration,
        shutdown_timeout: Duration,
        shutdown_rx: &'a mut watch::Receiver<bool>,
    ) -> BoxFuture<'a, BuildOutcome> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.run_build(
            command,
            cwd,
            ambient_env,
            build_timeout,
            shutdown_timeout,
            shutdown_rx,
        )
    }
}

#[tokio::test]
async fn build_with_fail_timeout_pass_and_concurrent_restart() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    // 1. Failing build preserves live child PID.
    #[cfg(unix)]
    let fail_build_cmd = "echo build-failed-msg >&2; exit 1";
    #[cfg(windows)]
    let fail_build_cmd = "echo build-failed-msg 1>&2 & exit /b 1";
    let cfg_fail = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            fail_build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg_fail, ambient.clone());
    let _ = client.initialize_stateful(1).await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info1_resp) = client.recv_until_id(&json!(2)).await;
    let (_, info1) = parse_tool_result(&info1_resp);
    let pid1 = info1["pid"].as_i64().expect("pid1");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, build_fail_resp) = client.recv_until_id(&json!(3)).await;
    let (is_err, fail_body) = parse_tool_result(&build_fail_resp);
    assert!(is_err);
    assert_eq!(fail_body["build"]["exitCode"], 1);
    assert_eq!(fail_body["backend"]["restarted"], false);
    assert_eq!(fail_body["backend"]["running"], true);
    assert!(
        fail_body["build"]["outputTail"]
            .as_str()
            .unwrap_or_default()
            .contains("build-failed-msg")
    );

    // Live child PID unchanged.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info2_resp) = client.recv_until_id(&json!(4)).await;
    let (_, info2) = parse_tool_result(&info2_resp);
    assert_eq!(info2["pid"].as_i64(), Some(pid1));
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    // 2. Timed-out build preserves live child PID.
    #[cfg(unix)]
    let timeout_build_cmd = "sleep 10";
    #[cfg(windows)]
    let timeout_build_cmd = "ping -n 15 127.0.0.1 >nul";
    let timeout_shutdown_ms = if cfg!(windows) { "2500" } else { "300" };
    let cfg_timeout = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            timeout_build_cmd,
            "--build-timeout-ms",
            "120",
            "--shutdown-timeout-ms",
            timeout_shutdown_ms,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client_to = TestClient::spawn(cfg_timeout, ambient.clone());
    let _ = client_to.initialize_stateful(1).await;
    client_to
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, to_resp) = client_to.recv_until_id(&json!(2)).await;
    let (is_err, to_body) = parse_tool_result(&to_resp);
    assert!(is_err);
    assert_eq!(to_body["build"]["timedOut"], true);
    assert_ne!(
        to_body
            .get("teardownUnconfirmed")
            .and_then(serde_json::Value::as_bool),
        Some(true),
        "timed-out build teardown must confirm cleanly: {to_body}"
    );
    assert_eq!(to_body["backend"]["running"], true);
    assert_eq!(client_to.close_eof().await, ProxyExitCode::OK);

    // 3. Passing build + concurrent overlapping restart_server rejection.
    #[cfg(unix)]
    let pass_build_cmd = "sleep 0.25 && echo build-ok";
    #[cfg(windows)]
    let pass_build_cmd = "ping -n 2 127.0.0.1 >nul && echo build-ok";
    let cfg_ok = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            pass_build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client_ok = TestClient::spawn(cfg_ok, ambient);
    let _ = client_ok.initialize_stateful(1).await;

    // Send two overlapping restart_server calls back-to-back.
    client_ok
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    client_ok
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;

    let mut resp_10 = None;
    let mut resp_11 = None;
    while resp_10.is_none() || resp_11.is_none() {
        let frame = client_ok.recv().await;
        if frame.get("id") == Some(&json!(10)) {
            resp_10 = Some(frame);
        } else if frame.get("id") == Some(&json!(11)) {
            resp_11 = Some(frame);
        }
    }
    let (err11, body11) = parse_tool_result(&resp_11.expect("resp 11"));
    assert!(err11, "concurrent restart must fail immediately: {body11}");
    assert_eq!(body11["phase"], "concurrent");

    let (err10, body10) = parse_tool_result(&resp_10.expect("resp 10"));
    assert!(!err10, "first restart must succeed: {body10}");
    assert_eq!(body10["build"]["ran"], true);
    assert_eq!(body10["build"]["exitCode"], 0);
    assert_eq!(body10["backend"]["restarted"], true);
    assert_eq!(client_ok.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn unconfirmed_build_teardown_keeps_live_child_forwarding_and_exits_124()
{
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            "true",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let runtime = Arc::new(UnconfirmedBuildRuntime {
        inner: SystemProxyRuntime,
        build_calls: AtomicUsize::new(0),
        spawn_calls: AtomicUsize::new(0),
    });

    let mut client =
        TestClient::spawn_with_runtime(cfg, ambient, Arc::clone(&runtime));
    let _ = client.initialize_stateful(1).await;

    // First restart triggers unconfirmed build teardown.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(2)).await;
    let (is_err, b1) = parse_tool_result(&r1);
    assert!(is_err);
    assert_eq!(b1["teardownUnconfirmed"], true);
    assert_eq!(b1["backend"]["restarted"], false);
    assert_eq!(
        b1["backend"]["running"], true,
        "positively owned live child must still be reported running: {b1}"
    );
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 1);

    // Live child continues serving ordinary requests cleanly.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, echo_resp) = client.recv_until_id(&json!(3)).await;
    let (is_err, echo_body) = parse_tool_result(&echo_resp);
    assert!(!is_err);
    assert!(echo_body["pid"].as_i64().is_some());

    // Subsequent restart_server MUST refuse without running build or spawn.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r2) = client.recv_until_id(&json!(4)).await;
    let (is_err, b2) = parse_tool_result(&r2);
    assert!(is_err);
    assert_eq!(b2["teardownUnconfirmed"], true);
    assert_eq!(b2["backend"]["running"], true);
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 1);

    // Shutdown cleanly tears down live child and exits 124.
    assert_eq!(
        client.close_eof().await,
        ProxyExitCode::UNCONFIRMED_OR_STALLED
    );
}

#[tokio::test]
async fn terminal_child_teardown_unconfirmed_blocks_builds_spawns_and_signals()
{
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            "true",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let runtime = Arc::new(UnconfirmedChildTeardownRuntime {
        inner: SystemProxyRuntime,
        build_calls: AtomicUsize::new(0),
        spawn_calls: AtomicUsize::new(0),
        teardown_calls: AtomicUsize::new(0),
    });

    let mut client =
        TestClient::spawn_with_runtime(cfg, ambient, Arc::clone(&runtime));
    let _ = client.initialize_stateful(1).await;

    // Trigger restart -> old child teardown returns Unconfirmed.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(2)).await;
    let (is_err, b1) = parse_tool_result(&r1);
    assert!(is_err);
    assert_eq!(b1["teardownUnconfirmed"], true);
    assert_eq!(b1["backend"]["running"], false);
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.teardown_calls.load(Ordering::SeqCst), 1);

    // Non-restart requests fail immediately with -32000.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, req_err) = client.recv_until_id(&json!(3)).await;
    assert_eq!(req_err["error"]["code"], -32000);

    // Subsequent restart_server emits ZERO builds, ZERO spawns, ZERO teardowns.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r2) = client.recv_until_id(&json!(4)).await;
    let (is_err, b2) = parse_tool_result(&r2);
    assert!(is_err);
    assert_eq!(b2["teardownUnconfirmed"], true);
    assert_eq!(b2["backend"]["running"], false);
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.teardown_calls.load(Ordering::SeqCst), 1);

    // Shutdown sends ZERO additional teardowns and exits 124.
    assert_eq!(
        client.close_eof().await,
        ProxyExitCode::UNCONFIRMED_OR_STALLED
    );
    assert_eq!(runtime.teardown_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unexpected_crash_drains_buffered_reply_and_hung_replacement_recovers()
{
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["pages"] =
        json!([["echo_info", "reply_then_crash", "hang_forever"]]);
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let startup_timeout_ms = if cfg!(windows) { "2000" } else { "350" };
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            startup_timeout_ms,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // Send hang_forever (id=2) then reply_then_crash (id=3): child replies
    // to id=3 and immediately exits while id=2 remains unanswered.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "hang_forever", "arguments": {} }
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "reply_then_crash", "arguments": {} }
        }))
        .await;

    let mut r2 = None;
    let mut r3 = None;
    while r2.is_none() || r3.is_none() {
        let frame = client.recv().await;
        if frame.get("id") == Some(&json!(2)) {
            r2 = Some(frame);
        } else if frame.get("id") == Some(&json!(3)) {
            r3 = Some(frame);
        }
    }
    let (err3, body3) = parse_tool_result(&r3.expect("r3"));
    assert!(!err3, "buffered reply for id=3 must be delivered: {body3}");
    assert_eq!(body3["replied"], true);
    assert_eq!(
        r2.expect("r2")["error"]["code"],
        -32000,
        "unanswered id=2 must receive synthesized -32000"
    );

    // While Stopped, tools/list still exposes restart_server.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": {}
        }))
        .await;
    let (_, list_stopped) = client.recv_until_id(&json!(4)).await;
    assert_eq!(list_stopped["result"]["tools"][0]["name"], "restart_server");

    // Hung replacement times out under --startup-timeout-ms -> Stopped.
    state["mode"] = json!("hang_on_init");
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, hung_resp) = client.recv_until_id(&json!(5)).await;
    let (is_err, hung_body) = parse_tool_result(&hung_resp);
    assert!(is_err);
    assert_eq!(hung_body["phase"], "readiness");
    assert_eq!(hung_body["backend"]["running"], false);

    // Subsequent restart_server recovers cleanly once server is fixed!
    state["mode"] = json!("normal");
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, ok_resp) = client.recv_until_id(&json!(6)).await;
    let (is_err, ok_body) = parse_tool_result(&ok_resp);
    assert!(!is_err, "recovery after hung replacement failed: {ok_body}");
    assert_eq!(ok_body["backend"]["running"], true);

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn real_unresponsive_sigterm_child_and_leader_exits_first_grandchild() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let gc_pid_file = tmp.path().join("gc.pid");
    let mut state = default_state();
    state["mode"] = json!("ignore_sigterm");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            "350",
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // Switch next generation to leader_exits_grandchild and restart; the
    // SIGTERM-ignoring old child must be SIGKILLed and reaped cleanly!
    state["mode"] = json!("leader_exits_grandchild");
    state["grandchildPidFile"] = json!(gc_pid_file.display().to_string());
    state["pages"] = json!([["echo_info", "exit_immediately"]]);
    write_state(&state_file, &state);

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(2)).await;
    let (is_err, b1) = parse_tool_result(&r1);
    assert!(
        !is_err,
        "SIGTERM-ignoring child must be reaped cleanly within reserved window: \
         {b1}"
    );
    assert_eq!(b1["backend"]["running"], true);

    // Wait briefly until grandchild pid file is populated.
    let gc_pid: i32 = loop {
        if let Ok(text) = fs::read_to_string(&gc_pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Tell leader to exit immediately; anchored teardown must kill grandchild!
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "exit_immediately", "arguments": {} }
        }))
        .await;
    let (_, exit_err) = client.recv_until_id(&json!(3)).await;
    assert_eq!(exit_err["error"]["code"], -32000);

    // Confirm grandchild is dead (ESRCH).
    let res = unsafe { libc::kill(gc_pid, 0) };
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(res, -1, "grandchild pid {gc_pid} must be terminated");
    assert_eq!(errno, Some(libc::ESRCH));

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn stateful_2026_07_28_restart_and_concurrent_refusal_include_result_type()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["protocolVersion"] = json!("2026-07-28");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    #[cfg(unix)]
    let pass_build_cmd = "sleep 0.25 && echo build-ok";
    #[cfg(windows)]
    let pass_build_cmd = "ping -n 2 127.0.0.1 >nul && echo build-ok";
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            pass_build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        }))
        .await;
    let (_, init_resp) = client.recv_until_id(&json!(1)).await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2026-07-28");
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;

    let mut resp_10 = None;
    let mut resp_11 = None;
    while resp_10.is_none() || resp_11.is_none() {
        let frame = client.recv().await;
        if frame.get("id") == Some(&json!(10)) {
            resp_10 = Some(frame);
        } else if frame.get("id") == Some(&json!(11)) {
            resp_11 = Some(frame);
        }
    }
    let r10 = resp_10.expect("resp 10");
    let r11 = resp_11.expect("resp 11");
    assert_eq!(r10["result"]["resultType"], "complete");
    assert_eq!(r11["result"]["resultType"], "complete");
    let (err10, _) = parse_tool_result(&r10);
    let (err11, body11) = parse_tool_result(&r11);
    assert!(!err10);
    assert!(err11);
    assert_eq!(body11["phase"], "concurrent");
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}
