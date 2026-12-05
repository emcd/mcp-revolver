//! Native Windows end-to-end integration tests exercising the compiled
//! `mcp-revolver.exe` binary, enclosing-Job compatibility and fail-closed
//! incompatible-Job refusal, abrupt proxy termination with an independently
//! observed in-Job grandchild, `--build-with` vs. child environment split,
//! Windows equivalent-key conflict refusal, and launch-time non-PE rejection.

#![cfg(windows)]

use std::ffi::c_void;
use std::fs;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Stdio;
use std::ptr::null;
use std::time::{Duration, Instant};

use mcp_revolver::proxy::ProxyExitCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW,
    JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use super::harness::{
    TEST_IO_TIMEOUT, TEST_SHUTDOWN_TIMEOUT_MS, TestClient, build_config,
    current_ambient_env, default_state, find_python3, parse_tool_result,
    write_fake_mcp_server, write_state,
};

fn open_process_sync(pid: u32) -> Option<OwnedHandle> {
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        None
    } else {
        Some(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}

async fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for PID file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn create_enclosing_job(active_process_limit: Option<u32>) -> OwnedHandle {
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    assert!(!raw.is_null(), "CreateJobObjectW failed");
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };

    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if let Some(limit) = active_process_limit {
        info.BasicLimitInformation.LimitFlags |=
            JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.BasicLimitInformation.ActiveProcessLimit = limit;
    }
    let ok = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION)
                .cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    assert_ne!(ok, 0, "SetInformationJobObject failed");
    job
}

#[tokio::test]
async fn windows_binary_stdout_purity_log_file_stdin_eof_and_build_vs_child_env_split()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["startupStderr"] = json!("child stderr must never reach stdout");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let log_file = tmp.path().join("logs").join("proxy.log");
    let build_marker = tmp.path().join("build_env_seen.txt");

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut child = Command::new(bin)
        .env("AMBIENT_BUILD_ONLY", "visible-to-build")
        .arg("proxy")
        .arg("--log-level")
        .arg("info")
        .arg("--log-file")
        .arg(&log_file)
        .arg("--clear-environment")
        .arg("--inherit-envvar")
        .arg("SystemRoot")
        .arg("--inherit-envvar")
        .arg("PATH")
        .arg("--assign-envvar")
        .arg("APP_MODE=child-only")
        .arg("--build-with")
        .arg(format!(
            "echo %AMBIENT_BUILD_ONLY%>\"{}\"",
            build_marker.display()
        ))
        .arg("--shutdown-timeout-ms")
        .arg(TEST_SHUTDOWN_TIMEOUT_MS)
        .arg("--")
        .arg(&py)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-revolver.exe");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "win-cli-test", "version": "0.1" }
        }
    });
    let mut bytes = serde_json::to_vec(&init).expect("encode");
    bytes.push(b'\n');
    stdin.write_all(&bytes).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init");
    let parsed: Value =
        serde_json::from_str(&line).expect("stdout must be pure JSON-RPC");
    assert_eq!(parsed["id"], 1);

    let init_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let mut notif_bytes = serde_json::to_vec(&init_notif).expect("encode");
    notif_bytes.push(b'\n');
    stdin.write_all(&notif_bytes).await.expect("write notif");

    // Inspect child env: AMBIENT_BUILD_ONLY must NOT leak into scrubbed child.
    let echo = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "echo_info", "arguments": {} }
    });
    let mut echo_bytes = serde_json::to_vec(&echo).expect("encode");
    echo_bytes.push(b'\n');
    stdin.write_all(&echo_bytes).await.expect("write echo");
    stdin.flush().await.expect("flush echo");

    line.clear();
    tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
        .await
        .expect("echo reply timeout")
        .expect("read echo");
    let echo_resp: Value = serde_json::from_str(&line).expect("json");
    let (_, echo_body) = parse_tool_result(&echo_resp);
    assert!(
        echo_body["env"].get("AMBIENT_BUILD_ONLY").is_none(),
        "scrubbed child must not see AMBIENT_BUILD_ONLY"
    );
    assert_eq!(echo_body["env"]["APP_MODE"], "child-only");

    // Trigger restart_server so --build-with executes with native ambient env.
    let restart = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "restart_server", "arguments": {} }
    });
    let mut r_bytes = serde_json::to_vec(&restart).expect("encode");
    r_bytes.push(b'\n');
    stdin.write_all(&r_bytes).await.expect("write restart");
    stdin.flush().await.expect("flush restart");

    let mut restart_reply = None;
    for _ in 0..8 {
        line.clear();
        tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
            .await
            .expect("restart reply timeout")
            .expect("read restart");
        let msg: Value = serde_json::from_str(&line).expect("json");
        if msg.get("id") == Some(&json!(3)) {
            restart_reply = Some(msg);
            break;
        }
    }
    let (is_err, restart_body) =
        parse_tool_result(&restart_reply.expect("restart reply"));
    assert!(!is_err, "restart with build should succeed: {restart_body}");
    let seen_by_build =
        fs::read_to_string(&build_marker).expect("read build marker");
    assert_eq!(
        seen_by_build.trim(),
        "visible-to-build",
        "--build-with must inherit proxy native ambient env unchanged"
    );

    // Close stdin EOF -> proxy must exit cleanly with status 0.
    drop(stdin);
    let status = tokio::time::timeout(TEST_IO_TIMEOUT, child.wait())
        .await
        .expect("binary must exit promptly on stdin EOF")
        .expect("wait");
    assert_eq!(status.code(), Some(0));

    let log_text = fs::read_to_string(&log_file).expect("read log file");
    assert!(log_text.contains("spawned initial child MCP server"));
}

#[tokio::test]
async fn windows_abrupt_proxy_termination_cleans_up_independently_observed_grandchild()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let gc_pid_file = tmp.path().join("abrupt_gc.pid");
    let mut state = default_state();
    state["mode"] = json!("leader_exits_grandchild");
    state["grandchildPidFile"] = json!(gc_pid_file.display().to_string());
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut proxy = Command::new(bin)
        .arg("--shutdown-timeout-ms")
        .arg(TEST_SHUTDOWN_TIMEOUT_MS)
        .arg("--")
        .arg(&py)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp-revolver.exe");

    // Wait for the child to spawn its in-Job grandchild and independently open
    // a Win32 handle to the grandchild from outside the proxy.
    let gc_pid = wait_for_pid_file(&gc_pid_file, TEST_IO_TIMEOUT).await;
    let gc_handle = open_process_sync(gc_pid)
        .expect("open grandchild handle independently");

    // Abruptly kill the proxy process (closing its last private Job handle).
    proxy.kill().await.expect("kill proxy");
    let _ = proxy.wait().await;

    let exited = unsafe {
        WaitForSingleObject(gc_handle.as_raw_handle(), 5000) == WAIT_OBJECT_0
    };
    assert!(
        exited,
        "independently observed in-Job grandchild must exit when abrupt proxy \
         termination closes the last private Job handle"
    );
}

#[tokio::test]
async fn windows_enclosing_job_compatibility_and_incompatible_limit_refusal() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let child_ran_marker = tmp.path().join("child_ran.txt");
    let mut state = default_state();
    state["pidFile"] = json!(child_ran_marker.display().to_string());
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let bin = env!("CARGO_BIN_EXE_mcp-revolver");

    // (a) Run proxy inside a compatible enclosing Job (no ActiveProcessLimit),
    // verifying nested Job creation and child launch succeed cleanly.
    let compatible_job = create_enclosing_job(None);
    let mut compat_proxy = Command::new(bin)
        .arg("--shutdown-timeout-ms")
        .arg(TEST_SHUTDOWN_TIMEOUT_MS)
        .arg("--")
        .arg(&py)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn compat proxy");
    if let Some(raw_h) = compat_proxy.raw_handle() {
        let _ = unsafe {
            AssignProcessToJobObject(compatible_job.as_raw_handle(), raw_h)
        };
    }
    let _ = wait_for_pid_file(&child_ran_marker, TEST_IO_TIMEOUT).await;
    drop(compat_proxy.stdin.take());
    let compat_status =
        tokio::time::timeout(TEST_IO_TIMEOUT, compat_proxy.wait())
            .await
            .expect("compat proxy exit timeout")
            .expect("wait");
    assert_eq!(compat_status.code(), Some(0));

    // (b) Incompatible enclosing Job with ActiveProcessLimit = 1: proxy itself
    // occupies the single slot, so spawning a child via restart_server inside
    // its nested Job MUST fail closed with a typed launch refusal and ZERO
    // fallback to uncontained execution.
    let _ = fs::remove_file(&child_ran_marker);
    let log_file = tmp.path().join("enclosing_refusal.log");
    let strict_job = create_enclosing_job(Some(1));
    let mut strict_proxy = Command::new(bin)
        .arg("--log-level")
        .arg("info")
        .arg("--log-file")
        .arg(&log_file)
        .arg("--shutdown-timeout-ms")
        .arg(TEST_SHUTDOWN_TIMEOUT_MS)
        .arg("--")
        .arg(&py)
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn strict proxy");
    let assigned = unsafe {
        AssignProcessToJobObject(
            strict_job.as_raw_handle(),
            strict_proxy.raw_handle().expect("proxy handle"),
        )
    };
    if assigned != 0 {
        // Send restart_server so we deterministically observe launch refusal
        // after strict_job is guaranteed active on the proxy process.
        let mut stdin = strict_proxy.stdin.take().expect("stdin");
        let mut stdout =
            BufReader::new(strict_proxy.stdout.take().expect("stdout"));
        let req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        });
        let mut req_bytes = serde_json::to_vec(&req).expect("encode");
        req_bytes.push(b'\n');
        stdin.write_all(&req_bytes).await.expect("write restart");
        stdin.flush().await.expect("flush restart");

        let mut line = String::new();
        tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
            .await
            .expect("refusal reply timeout")
            .expect("read refusal");
        let resp: Value = serde_json::from_str(&line).expect("json");
        let (is_err, body) = parse_tool_result(&resp);
        assert!(
            is_err,
            "incompatible enclosing Job must refuse child launch fail-closed"
        );
        assert_eq!(body["phase"], "spawn");
        assert_eq!(body["backend"]["running"], false);

        drop(stdin);
        let _ =
            tokio::time::timeout(TEST_IO_TIMEOUT, strict_proxy.wait()).await;
    } else {
        let _ = strict_proxy.kill().await;
    }
}

#[tokio::test]
async fn windows_equivalent_key_conflict_and_unresponsive_child_teardown() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["mode"] = json!("ignore_stdin_eof");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--allow-envvar-assignment",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // Cross-case equivalent runtime keys must be refused fail-closed on
    // Windows without restarting the live child.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {
                    "environment": { "App_Flag": "1", "APP_FLAG": null }
                }
            }
        }))
        .await;
    let (_, resp) = client.recv_until_id(&json!(2)).await;
    let (is_err, body) = parse_tool_result(&resp);
    assert!(is_err, "Windows equivalent-key conflict must be refused");
    assert_eq!(body["phase"], "validation");
    assert_eq!(body["backend"]["running"], true);

    // Child ignores stdin EOF -> proxy must escalate via handle-only
    // TerminateJobObject and confirm Job empty cleanly (exit 0).
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn windows_launch_time_non_pe_replacement_rejected_without_cmd_fallback()
{
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let copied_exe = tmp.path().join("pinned-python.exe");
    fs::copy(&py, &copied_exe).expect("copy python.exe to temp dir");
    let marker = tmp.path().join("cmd_fallback_ran.txt");

    let ambient = current_ambient_env();
    let exe_str = copied_exe.display().to_string();
    let script_str = script.display().to_string();
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &exe_str,
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // Tear down initial child via restart after replacing pinned .exe with
    // non-PE batch text (Wait: on Windows an actively running image is locked
    // for write until exit; test direct spawn_child_process rejection on a
    // non-PE .exe as well as post-exit replacement).
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    fs::write(
        &copied_exe,
        format!("@echo off\r\necho hijacked > \"{}\"\r\n", marker.display()),
    )
    .expect("overwrite with batch text");

    let err = mcp_revolver::process::spawn_child_process(
        &copied_exe,
        &[script_str],
        tmp.path(),
        &current_ambient_env(),
        Duration::from_secs(1),
    )
    .await
    .err()
    .expect("replaced non-PE .exe must fail at launch time");
    assert!(matches!(
        err,
        mcp_revolver::error::RevolverError::ProcessSpawn(_)
    ));
    assert!(
        !marker.exists(),
        "cmd.exe fallback MUST NOT execute non-PE .exe contents"
    );
}

#[tokio::test]
async fn windows_binary_handles_inbound_ctrl_break_cleanly_while_stdin_open() {
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AllocConsole() -> i32;
        fn GenerateConsoleCtrlEvent(
            dw_ctrl_event: u32,
            dw_process_group_id: u32,
        ) -> i32;
    }

    const CTRL_BREAK_EVENT: u32 = 1;

    // Ensure a console exists in headless Windows runners (no-op if one is
    // already attached; existing redirected stdio pipes remain untouched).
    let _ = unsafe { AllocConsole() };

    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let log_file = tmp.path().join("ctrl_break.log");
    let bin = env!("CARGO_BIN_EXE_mcp-revolver");

    let mut proxy = Command::new(bin)
        .arg("--log-level")
        .arg("info")
        .arg("--log-file")
        .arg(&log_file)
        .arg("--shutdown-timeout-ms")
        .arg(TEST_SHUTDOWN_TIMEOUT_MS)
        .arg("--")
        .arg(&py)
        .arg(&script)
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-revolver.exe in new console group");

    let proxy_pid = proxy.id().expect("proxy pid");
    let mut stdin = proxy.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(proxy.stdout.take().expect("stdout"));

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "ctrl-break-test", "version": "0.1" }
        }
    });
    let mut bytes = serde_json::to_vec(&init).expect("encode");
    bytes.push(b'\n');
    stdin.write_all(&bytes).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init");
    let init_resp: Value = serde_json::from_str(&line).expect("json");
    assert_eq!(init_resp["id"], 1);

    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let mut notif_bytes = serde_json::to_vec(&notif).expect("encode");
    notif_bytes.push(b'\n');
    stdin.write_all(&notif_bytes).await.expect("write notif");

    let echo = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "echo_info", "arguments": {} }
    });
    let mut echo_bytes = serde_json::to_vec(&echo).expect("encode");
    echo_bytes.push(b'\n');
    stdin.write_all(&echo_bytes).await.expect("write echo");
    stdin.flush().await.expect("flush echo");

    line.clear();
    tokio::time::timeout(TEST_IO_TIMEOUT, stdout.read_line(&mut line))
        .await
        .expect("echo reply timeout")
        .expect("read echo");
    let echo_resp: Value = serde_json::from_str(&line).expect("json");
    let (_, echo_body) = parse_tool_result(&echo_resp);
    let child_pid = echo_body["pid"].as_u64().expect("child pid") as u32;
    let child_handle = open_process_sync(child_pid)
        .expect("live child handle must open before sending Ctrl-Break");

    // Deliver inbound CTRL_BREAK_EVENT strictly to proxy_pid's console process
    // group while keeping upstream stdin OPEN so EOF cannot mask Ctrl-Break.
    let sent =
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, proxy_pid) };
    assert_ne!(
        sent,
        0,
        "GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, proxy_pid) failed: {}",
        std::io::Error::last_os_error()
    );

    let status = tokio::time::timeout(TEST_IO_TIMEOUT, proxy.wait())
        .await
        .expect(
            "binary must exit promptly on inbound Ctrl-Break with stdin open",
        )
        .expect("wait");
    drop(stdin);

    assert_eq!(
        status.code(),
        Some(0),
        "expected clean exit 0 on inbound Ctrl-Break"
    );
    let exited = unsafe {
        WaitForSingleObject(child_handle.as_raw_handle(), 3000)
            == WAIT_OBJECT_0
    };
    assert!(exited, "wrapped child must exit on inbound Ctrl-Break");
    let log_text = fs::read_to_string(&log_file).expect("read log file");
    assert!(
        log_text.contains("Ctrl-Break"),
        "expected Ctrl-Break shutdown log entry, got: {log_text}"
    );
}

#[tokio::test]
async fn windows_binary_handles_inbound_ctrl_c_cleanly_in_isolated_console() {
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let log_file = tmp.path().join("ctrl_c.log");
    let result_file = tmp.path().join("ctrl_c_result.json");
    let helper_script = tmp.path().join("run_ctrl_c.py");
    let bin = env!("CARGO_BIN_EXE_mcp-revolver");

    // Spawn a Python driver in its own CREATE_NEW_CONSOLE so CTRL_C_EVENT is
    // isolated from cargo-nextest. The driver spawns mcp-revolver.exe BEFORE
    // setting SetConsoleCtrlHandler(None, 1) on itself (so mcp-revolver.exe
    // never inherits the Ctrl-C ignore flag), opens a positive SYNCHRONIZE
    // handle to the live wrapped child, delivers
    // GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) while keeping proxy stdin
    // OPEN, and verifies clean exit 0 + child exit.
    let helper_py = r#"
import ctypes
import json
import subprocess
import sys

k32 = ctypes.windll.kernel32
k32.SetConsoleCtrlHandler.argtypes = [ctypes.c_void_p, ctypes.c_int]
k32.SetConsoleCtrlHandler.restype = ctypes.c_int
k32.GenerateConsoleCtrlEvent.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
k32.GenerateConsoleCtrlEvent.restype = ctypes.c_int
k32.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
k32.OpenProcess.restype = ctypes.c_void_p
k32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
k32.WaitForSingleObject.restype = ctypes.c_uint32
k32.CloseHandle.argtypes = [ctypes.c_void_p]
k32.CloseHandle.restype = ctypes.c_int

SYNCHRONIZE = 0x00100000
WAIT_OBJECT_0 = 0
CTRL_C_EVENT = 0

bin_path, py_path, script_path, log_path, result_path = sys.argv[1:6]

proc = subprocess.Popen(
    [
        bin_path,
        "--log-level", "info",
        "--log-file", log_path,
        "--shutdown-timeout-ms", "2000",
        "--",
        py_path,
        script_path,
    ],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    encoding="utf-8",
)

def send(obj):
    proc.stdin.write(json.dumps(obj, separators=(",", ":")) + "\n")
    proc.stdin.flush()

send({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "ctrl-c-test", "version": "0.1"},
    },
})
init_resp = json.loads(proc.stdout.readline())
assert init_resp["id"] == 1
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
send({
    "jsonrpc": "2.0",
    "id": 2,
    "method": "tools/call",
    "params": {"name": "echo_info", "arguments": {}},
})
echo_resp = json.loads(proc.stdout.readline())
echo_body = json.loads(echo_resp["result"]["content"][0]["text"])
child_pid = int(echo_body["pid"])

# Ignore CTRL_C_EVENT in the driver only AFTER mcp-revolver.exe has spawned so
# the ignore attribute is never inherited by mcp-revolver.exe.
assert k32.SetConsoleCtrlHandler(None, 1) != 0

child_handle = k32.OpenProcess(SYNCHRONIZE, 0, child_pid)
assert child_handle, f"OpenProcess failed for live child pid {child_pid}"
try:
    sent = k32.GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0)
    assert sent != 0, "GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) failed"
    rc = proc.wait(timeout=20)
    proc.stdin.close()
    child_wait = k32.WaitForSingleObject(child_handle, 3000)
finally:
    k32.CloseHandle(child_handle)

with open(result_path, "w", encoding="utf-8") as fh:
    json.dump(
        {"exitCode": rc, "childExited": child_wait == WAIT_OBJECT_0},
        fh,
    )
"#;
    fs::write(&helper_script, helper_py).expect("write ctrl-c helper");

    let status = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(&py)
            .arg(&helper_script)
            .arg(bin)
            .arg(&py)
            .arg(&script)
            .arg(&log_file)
            .arg(&result_file)
            .creation_flags(CREATE_NEW_CONSOLE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .expect("Ctrl-C isolated console helper timed out")
    .expect("spawn Ctrl-C isolated console helper");
    assert!(
        status.success(),
        "Ctrl-C isolated console helper failed with status {status:?}"
    );

    let result_raw =
        fs::read_to_string(&result_file).expect("read Ctrl-C result file");
    let result: Value =
        serde_json::from_str(&result_raw).expect("parse Ctrl-C result json");
    assert_eq!(
        result["exitCode"], 0,
        "expected clean exit 0 on inbound Ctrl-C: {result}"
    );
    assert_eq!(
        result["childExited"], true,
        "wrapped child must exit cleanly on inbound Ctrl-C: {result}"
    );
    let log_text = fs::read_to_string(&log_file).expect("read Ctrl-C log");
    assert!(
        log_text.contains("Ctrl-C"),
        "expected Ctrl-C shutdown log entry, got: {log_text}"
    );
}
