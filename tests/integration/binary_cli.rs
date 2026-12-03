//! Subprocess end-to-end tests invoking the compiled `mcp-revolver` binary,
//! verifying `proxy` subcommand alias, `stdout` JSON-RPC purity, `--log-file`
//! diagnostics, and clean `SIGTERM` termination.

#![cfg(unix)]

use std::fs;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::harness::{default_state, write_fake_mcp_server, write_state};

#[tokio::test]
async fn binary_cli_preserves_stdout_purity_writes_log_file_and_handles_sigterm()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["startupStderr"] = json!("child stderr must never reach stdout");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let log_file = tmp.path().join("logs").join("proxy.log");

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut child = Command::new(bin)
        .arg("proxy")
        .arg("--log-level")
        .arg("info")
        .arg("--log-file")
        .arg(&log_file)
        .arg("--shutdown-timeout-ms")
        .arg("200")
        .arg("--")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-revolver binary");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "bin-test", "version": "0.1" }
        }
    });
    let mut buf = serde_json::to_vec(&init_req).expect("encode");
    buf.push(b'\n');
    stdin.write_all(&buf).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init reply");
    let init_resp: Value =
        serde_json::from_str(&line).expect("stdout must be pure JSON-RPC");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(
        init_resp["result"]["capabilities"]["tools"]["listChanged"],
        true
    );

    // Send notifications/initialized + tools/list.
    for msg in [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    ] {
        let mut bytes = serde_json::to_vec(&msg).expect("encode");
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.expect("write");
    }
    stdin.flush().await.expect("flush");

    line.clear();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("tools/list reply timeout")
        .expect("read tools/list");
    let list_resp: Value =
        serde_json::from_str(&line).expect("pure JSON-RPC tools/list");
    assert_eq!(list_resp["id"], 2);
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"restart_server"));

    // Send SIGTERM while keeping stdin OPEN until after the binary exits,
    // proving signal shutdown does not depend on client EOF.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let status =
        tokio::time::timeout(Duration::from_millis(1200), child.wait())
            .await
            .expect(
                "binary must exit promptly on SIGTERM while stdin stays open",
            )
            .expect("wait binary");
    drop(stdin);
    assert_eq!(status.code(), Some(0), "expected clean SIGTERM exit 0");

    let log_text = fs::read_to_string(&log_file).expect("read log file");
    assert!(
        log_text.contains("spawned initial child MCP server"),
        "expected lifecycle diagnostics in --log-file, got: {log_text}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn binary_cli_exits_promptly_on_sigterm_under_stderr_backpressure() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut child = Command::new(bin)
        .arg("--log-level")
        .arg("info")
        .arg("--shutdown-timeout-ms")
        .arg("200")
        .arg("--")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-revolver binary");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let _unread_stderr = child.stderr.take().expect("stderr");
    let mut reader = BufReader::new(stdout);

    // Handshake first so the child is confirmed live regardless of OS pipe
    // buffer sizing, then instruct the child to flood 80 KiB to stderr while
    // we leave proxy stderr completely unread.
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "stderr-bp-test", "version": "0.1" }
        }
    });
    let mut buf = serde_json::to_vec(&init_req).expect("encode");
    buf.push(b'\n');
    stdin.write_all(&buf).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init reply");
    let init_resp: Value = serde_json::from_str(&line).expect("pure JSON");
    assert_eq!(init_resp["id"], 1);

    let flood = json!({
        "jsonrpc": "2.0",
        "method": "notifications/flood_stderr"
    });
    let mut fbuf = serde_json::to_vec(&flood).expect("encode flood");
    fbuf.push(b'\n');
    stdin.write_all(&fbuf).await.expect("write flood");
    stdin.flush().await.expect("flush flood");

    // Allow the child and stderr forwarder to completely saturate unread fd 2.
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Send SIGTERM while stdin stays OPEN and stderr stays UNREAD.
    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let status =
        tokio::time::timeout(Duration::from_millis(1200), child.wait())
            .await
            .expect(
                "binary must exit promptly on SIGTERM even when stderr is \
                 backpressured and stdin stays open",
            )
            .expect("wait binary");
    drop(stdin);
    assert_eq!(status.code(), Some(0), "expected clean SIGTERM exit 0");
}

#[cfg(unix)]
#[tokio::test]
async fn binary_cli_recovers_from_inherited_sigchld_ignore() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(
            "import os, signal, sys; \
             signal.signal(signal.SIGCHLD, signal.SIG_IGN); \
             os.execv(sys.argv[1], sys.argv[1:])",
        )
        .arg(bin)
        .arg("--shutdown-timeout-ms")
        .arg("300")
        .arg("--")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3 execv wrapper");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "sigchld-test", "version": "0.1" }
        }
    });
    let mut buf = serde_json::to_vec(&init_req).expect("encode");
    buf.push(b'\n');
    stdin.write_all(&buf).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init reply");
    let init_resp: Value = serde_json::from_str(&line).expect("pure JSON");
    assert_eq!(init_resp["id"], 1);

    for msg in [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }),
    ] {
        let mut bytes = serde_json::to_vec(&msg).expect("encode");
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.expect("write");
    }
    stdin.flush().await.expect("flush");

    let mut restart_ok = false;
    for _ in 0..4 {
        line.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .expect("restart reply timeout")
        .expect("read reply");
        let msg: Value = serde_json::from_str(&line).expect("pure JSON");
        if msg.get("id") == Some(&json!(2)) {
            assert_eq!(msg["result"]["isError"], json!(false));
            restart_ok = true;
            break;
        }
    }
    assert!(
        restart_ok,
        "restart_server must succeed under inherited SIG_IGN"
    );

    if let Some(pid) = child.id() {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let status =
        tokio::time::timeout(Duration::from_millis(1200), child.wait())
            .await
            .expect("binary must exit promptly on SIGTERM")
            .expect("wait binary");
    drop(stdin);
    assert_eq!(status.code(), Some(0), "expected clean exit 0");
}

#[cfg(unix)]
#[tokio::test]
async fn binary_cli_handles_closed_stderr_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["startupStderr"] = json!("child stderr under closed proxy fd 2");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);

    let bin = env!("CARGO_BIN_EXE_mcp-revolver");
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("exec 2>&-; exec \"$@\"")
        .arg("_")
        .arg(bin)
        .arg("--shutdown-timeout-ms")
        .arg("300")
        .arg("--")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn closed-stderr wrapper");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "closed-stderr-test", "version": "0.1" }
        }
    });
    let mut buf = serde_json::to_vec(&init_req).expect("encode");
    buf.push(b'\n');
    stdin.write_all(&buf).await.expect("write init");
    stdin.flush().await.expect("flush init");

    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("init reply timeout")
        .expect("read init reply");
    let init_resp: Value = serde_json::from_str(&line).expect("pure JSON");
    assert_eq!(init_resp["id"], 1);

    for msg in [
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }),
    ] {
        let mut bytes = serde_json::to_vec(&msg).expect("encode");
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.expect("write");
    }
    stdin.flush().await.expect("flush");

    let mut restart_ok = false;
    for _ in 0..4 {
        line.clear();
        tokio::time::timeout(
            Duration::from_secs(5),
            reader.read_line(&mut line),
        )
        .await
        .expect("restart reply timeout")
        .expect("read reply");
        let msg: Value = serde_json::from_str(&line).expect("pure JSON");
        if msg.get("id") == Some(&json!(2)) {
            assert_eq!(msg["result"]["isError"], json!(false));
            restart_ok = true;
            break;
        }
    }
    assert!(restart_ok, "restart_server must succeed with closed stderr");

    drop(stdin);
    let status =
        tokio::time::timeout(Duration::from_millis(1200), child.wait())
            .await
            .expect("binary must exit promptly on EOF")
            .expect("wait binary");
    assert_eq!(status.code(), Some(0), "expected clean exit 0");
}
