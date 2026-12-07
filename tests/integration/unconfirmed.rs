//! End-to-end integration tests for terminal `TeardownUnconfirmed` propagation
//! on post-spawn stream setup failure.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mcp_revolver::build::BuildOutcome;
use mcp_revolver::error::{Result, RevolverError};
use mcp_revolver::process::{ChildProcess, TeardownOutcome};
use mcp_revolver::proxy::{
    BoxFuture, ProxyExitCode, ProxyRuntime, SystemProxyRuntime,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;

use super::harness::{
    TestClient, build_config, current_ambient_env, default_state,
    parse_tool_result, write_fake_mcp_server, write_state,
};

struct PostSpawnUnconfirmedRuntime {
    inner: SystemProxyRuntime,
    spawn_calls: AtomicUsize,
    build_calls: AtomicUsize,
}

impl ProxyRuntime for PostSpawnUnconfirmedRuntime {
    fn spawn_child<'a>(
        &'a self,
        executable: &'a Path,
        args: &'a [String],
        cwd: &'a Path,
        env: &'a BTreeMap<String, String>,
        teardown_timeout: Duration,
    ) -> BoxFuture<'a, Result<ChildProcess>> {
        let call = self.spawn_calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            self.inner.spawn_child(
                executable,
                args,
                cwd,
                env,
                teardown_timeout,
            )
        } else {
            Box::pin(async {
                Err(RevolverError::TeardownUnconfirmed {
                    pgid: 888_001,
                    source_kind: "child",
                    reason: "post-spawn setup failed and cleanup unconfirmed"
                        .to_string(),
                })
            })
        }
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
async fn post_spawn_setup_unconfirmed_latches_terminal_state_in_proxy() {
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
            "400",
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let runtime = Arc::new(PostSpawnUnconfirmedRuntime {
        inner: SystemProxyRuntime,
        spawn_calls: AtomicUsize::new(0),
        build_calls: AtomicUsize::new(0),
    });

    let mut client =
        TestClient::spawn_with_runtime(cfg, ambient, Arc::clone(&runtime));
    let _ = client.initialize_stateful(1).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(2)).await;
    assert!(r1["result"].get("resultType").is_none());
    let (is_err, b1) = parse_tool_result(&r1);
    assert!(is_err);
    assert_eq!(b1["phase"], "spawn");
    assert_eq!(b1["teardownUnconfirmed"], true);
    assert_eq!(b1["backend"]["running"], false);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r2) = client.recv_until_id(&json!(3)).await;
    assert!(r2["result"].get("resultType").is_none());
    let (is_err, b2) = parse_tool_result(&r2);
    assert!(is_err);
    assert_eq!(b2["teardownUnconfirmed"], true);
    assert_eq!(runtime.spawn_calls.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.build_calls.load(Ordering::SeqCst), 1);

    assert_eq!(
        client.close_eof().await,
        ProxyExitCode::UNCONFIRMED_OR_STALLED
    );
}

#[tokio::test]
async fn stateful_2026_07_28_unconfirmed_refusal_includes_result_type() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["protocolVersion"] = json!("2026-07-28");
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--build-with",
            "true",
            "--shutdown-timeout-ms",
            "400",
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let runtime = Arc::new(PostSpawnUnconfirmedRuntime {
        inner: SystemProxyRuntime,
        spawn_calls: AtomicUsize::new(0),
        build_calls: AtomicUsize::new(0),
    });

    let mut client =
        TestClient::spawn_with_runtime(cfg, ambient, Arc::clone(&runtime));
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
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(2)).await;
    assert_eq!(r1["result"]["resultType"], "complete");
    let (is_err, b1) = parse_tool_result(&r1);
    assert!(is_err);
    assert_eq!(b1["teardownUnconfirmed"], true);

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r2) = client.recv_until_id(&json!(3)).await;
    assert_eq!(r2["result"]["resultType"], "complete");
    let (is_err, b2) = parse_tool_result(&r2);
    assert!(is_err);
    assert_eq!(b2["teardownUnconfirmed"], true);

    assert_eq!(
        client.close_eof().await,
        ProxyExitCode::UNCONFIRMED_OR_STALLED
    );
}
