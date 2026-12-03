//! End-to-end integration tests for frame-size (`16 MiB`) and concurrent
//! in-flight request (`1024`) resource bounds.

use std::time::Duration;

use mcp_revolver::proxy::{ProxyExitCode, ProxySession};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use super::harness::{
    TestClient, build_config, current_ambient_env, default_state,
    parse_tool_result, write_fake_mcp_server, write_state,
};

#[tokio::test]
async fn resource_bounds_oversized_child_frame_and_inflight_cap() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["pages"] = json!([["emit_oversized", "hang_forever"]]);
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let shutdown_ms = if cfg!(windows) { "2000" } else { "400" };
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            shutdown_ms,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // 1. Oversized child frame (> 16 MiB) tears down child -> -32000 & Stopped.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "emit_oversized", "arguments": {} }
        }))
        .await;
    let (_, big_err) = client.recv_until_id(&json!(2)).await;
    assert_eq!(big_err["error"]["code"], -32000);

    // Recover via restart_server so we can test 1024 in-flight cap cleanly.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, rec) = client.recv_until_id(&json!(3)).await;
    let (is_err, _) = parse_tool_result(&rec);
    assert!(!is_err);

    // 2. Send 1025 concurrent hang_forever requests -> 1025th rejected -32000.
    for idx in 0..1025_i64 {
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": 1000 + idx,
                "method": "tools/call",
                "params": { "name": "hang_forever", "arguments": {} }
            }))
            .await;
    }
    let (_, cap_err) = client.recv_until_id(&json!(2024)).await;
    assert_eq!(cap_err["error"]["code"], -32000);
    assert!(
        cap_err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("1024")
    );

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn oversized_upstream_stdin_frame_exits_nonzero_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let shutdown_ms = if cfg!(windows) { "2000" } else { "400" };
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            shutdown_ms,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let (client_to_proxy, proxy_stdin) = tokio::io::duplex(256 * 1024);
    let (proxy_stdout, _proxy_to_client) = tokio::io::duplex(256 * 1024);
    let (_, mut writer) = tokio::io::split(client_to_proxy);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    let session = ProxySession::new(cfg, ambient);
    let handle = tokio::spawn(async move {
        session
            .run(
                tokio::io::BufReader::new(proxy_stdin),
                proxy_stdout,
                shutdown_rx,
            )
            .await
    });

    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..260 {
        if writer.write_all(&chunk).await.is_err() {
            break;
        }
    }
    let _ = writer.write_all(b"\n").await;
    drop(writer);

    let code = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("session exit timeout")
        .expect("session panic");
    assert_eq!(code, ProxyExitCode::ERROR);
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_upstream_stdout_shuts_down_bounded_with_exit_124() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let pid_file = tmp.path().join("child.pid");
    let mut state = default_state();
    state["mode"] = json!("flood_stdout");
    state["pidFile"] = json!(pid_file.display().to_string());
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            "250",
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let (_client_to_proxy, proxy_stdin) = tokio::io::duplex(4096);
    // Tiny duplex buffer with no reader guarantees outbound_tx fills and parks
    // the coordinator inside send_upstream.
    let (proxy_stdout, _unread_client_stdout) = tokio::io::duplex(256);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let session = ProxySession::new(cfg, ambient);
    let handle = tokio::spawn(async move {
        session
            .run(
                tokio::io::BufReader::new(proxy_stdin),
                proxy_stdout,
                shutdown_rx,
            )
            .await
    });

    // Wait until the child is live and flooding stdout into the full queue.
    let child_pid: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    tokio::time::sleep(Duration::from_millis(80)).await;

    let _ = shutdown_tx.send(true);
    let code = tokio::time::timeout(Duration::from_millis(1500), handle)
        .await
        .expect("stalled stdout shutdown must complete within bound")
        .expect("session panic");
    assert_eq!(code, ProxyExitCode::UNCONFIRMED_OR_STALLED);

    let res = unsafe { libc::kill(child_pid, 0) };
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(res, -1, "child pid {child_pid} must be terminated");
    assert_eq!(errno, Some(libc::ESRCH));
}

#[cfg(unix)]
#[tokio::test]
async fn stalled_child_stdin_write_interrupts_on_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let pid_file = tmp.path().join("child.pid");
    let mut state = default_state();
    state["mode"] = json!("never_read_stdin");
    state["pidFile"] = json!(pid_file.display().to_string());
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            "250",
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let (client_to_proxy, proxy_stdin) = tokio::io::duplex(512 * 1024);
    let (proxy_stdout, _client_stdout) = tokio::io::duplex(64 * 1024);
    let (_, mut writer) = tokio::io::split(client_to_proxy);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let session = ProxySession::new(cfg, ambient);
    let handle = tokio::spawn(async move {
        session
            .run(
                tokio::io::BufReader::new(proxy_stdin),
                proxy_stdout,
                shutdown_rx,
            )
            .await
    });

    let child_pid: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Push > 256 KiB of notifications to fill the OS child stdin pipe buffer
    // so the coordinator parks inside write_live_child_frame.
    let big_pad = "z".repeat(32 * 1024);
    let frame = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/ping",
        "params": { "pad": big_pad }
    }))
    .expect("encode");
    for _ in 0..12 {
        if writer.write_all(&frame).await.is_err() {
            break;
        }
        if writer.write_all(b"\n").await.is_err() {
            break;
        }
    }
    let _ = writer.flush().await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Trigger shutdown while child stdin write is parked (and client stdin open).
    let _ = shutdown_tx.send(true);
    let code = tokio::time::timeout(Duration::from_millis(1500), handle)
        .await
        .expect("parked child stdin write must interrupt on shutdown")
        .expect("session panic");
    drop(writer);
    assert_eq!(code, ProxyExitCode::OK);

    let res = unsafe { libc::kill(child_pid, 0) };
    let errno = std::io::Error::last_os_error().raw_os_error();
    assert_eq!(res, -1, "child pid {child_pid} must be terminated");
    assert_eq!(errno, Some(libc::ESRCH));
}
