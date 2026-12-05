//! End-to-end integration tests for paginated `tools/list` reservation,
//! collision protection, epoch invalidation (before and mid-scan), cursor
//! cycle refusal, runtime `arguments`/`environment` policies, startup `PATH`
//! pinning, and launch-time `ENOEXEC` rejection.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use mcp_revolver::proxy::ProxyExitCode;
use serde_json::json;
use tempfile::TempDir;

use super::harness::{
    TEST_SHUTDOWN_TIMEOUT_MS, TestClient, build_config, current_ambient_env,
    default_state, parse_tool_result, write_fake_mcp_server, write_state,
};

#[tokio::test]
async fn paginated_tools_list_single_injection_page2_collision_and_cycle() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");

    // 1. Clean 2-page tools/list: restart_server injected ONLY on page 1.
    let mut state = default_state();
    state["pages"] = json!([["echo_info", "alpha"], ["beta"]]);
    write_state(&state_file, &state);
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient.clone());
    let _ = client.initialize_stateful(1).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .await;
    let (_, p1) = client.recv_until_id(&json!(2)).await;
    let p1_names: Vec<&str> = p1["result"]["tools"]
        .as_array()
        .expect("page 1 tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(p1_names, vec!["echo_info", "alpha", "restart_server"]);
    assert_eq!(p1["result"]["nextCursor"], "p1");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": { "cursor": "p1" }
        }))
        .await;
    let (_, p2) = client.recv_until_id(&json!(3)).await;
    let p2_names: Vec<&str> = p2["result"]["tools"]
        .as_array()
        .expect("page 2 tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(p2_names, vec!["beta"]);
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    // 2. Collision on page 2 blocks tools/call(restart_server) BEFORE any
    // client tools/list call!
    state["pages"] = json!([["echo_info"], ["restart_server"]]);
    write_state(&state_file, &state);
    let cfg_col = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client_col = TestClient::spawn(cfg_col, ambient.clone());
    // Skip tools/list and call restart_server directly!
    client_col
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, col_err) = client_col.recv_until_id(&json!(10)).await;
    assert_eq!(col_err["error"]["code"], -32603);
    assert!(
        col_err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("--tool-name")
    );
    assert_eq!(client_col.close_eof().await, ProxyExitCode::OK);

    // 3. Cursor cycle refuses reservation with -32603.
    state["pages"] = json!([["echo_info"]]);
    state["cursorCycle"] = json!(true);
    write_state(&state_file, &state);
    let cfg_cyc = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client_cyc = TestClient::spawn(cfg_cyc, ambient);
    client_cyc
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/list",
            "params": {}
        }))
        .await;
    let (_, cyc_err) = client_cyc.recv_until_id(&json!(20)).await;
    assert_eq!(cyc_err["error"]["code"], -32603);
    assert!(
        cyc_err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("repeated pagination cursor")
    );
    assert_eq!(client_cyc.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn in_generation_list_changed_invalidates_before_and_mid_scan() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["pages"] = json!([["echo_info", "trigger_collision_notification"]]);
    write_state(&state_file, &state);

    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    // Case A: Initially clean (Reserved), child emits list_changed after
    // adding restart_server, client immediately calls restart_server -> -32603.
    let cfg = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg, ambient.clone());
    let _ = client.initialize_stateful(1).await;

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "trigger_collision_notification",
                "arguments": {}
            }
        }))
        .await;
    let (notifs, _) = client.recv_until_id(&json!(2)).await;
    assert!(
        notifs
            .iter()
            .any(|n| n["method"] == "notifications/tools/list_changed")
    );

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, err_resp) = client.recv_until_id(&json!(3)).await;
    assert_eq!(err_resp["error"]["code"], -32603);
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    // Case B: Mid-scan notifications/tools/list_changed emitted between page 1
    // and page 2 after adding restart_server to page 1 -> stale scan discarded,
    // fresh retry observes collision and refuses with -32603.
    state["pages"] = json!([["echo_info"], ["beta"]]);
    state["midScanListChanged"] = json!(true);
    write_state(&state_file, &state);
    let cfg_mid = build_config(
        &[
            "mcp-revolver",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client_mid = TestClient::spawn(cfg_mid, ambient);
    client_mid
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, mid_err) = client_mid.recv_until_id(&json!(10)).await;
    assert_eq!(mid_err["error"]["code"], -32603);
    assert!(
        mid_err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("collision")
    );
    assert_eq!(client_mid.close_eof().await, ProxyExitCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn stateless_arguments_environment_path_pinning_and_launch_enoexec() {
    let tmp = TempDir::new().expect("tempdir");
    let bin_a = tmp.path().join("bin_a");
    let bin_b = tmp.path().join("bin_b");
    fs::create_dir_all(&bin_a).expect("bin_a");
    fs::create_dir_all(&bin_b).expect("bin_b");

    let state_a = tmp.path().join("state_a.json");
    let state_b = tmp.path().join("state_b.json");
    let mut sa = default_state();
    sa["marker"] = json!("from-bin-a");
    write_state(&state_a, &sa);
    let mut sb = default_state();
    sb["marker"] = json!("from-bin-b");
    write_state(&state_b, &sb);

    let script_a = write_fake_mcp_server(&bin_a, "fake-mcp", &state_a);
    let _script_b = write_fake_mcp_server(&bin_b, "fake-mcp", &state_b);

    let mut ambient = BTreeMap::new();
    ambient.insert("PATH".to_string(), bin_a.display().to_string());
    ambient
        .insert("AMBIENT_SECRET".to_string(), "should-not-leak".to_string());
    ambient.insert("KEEP_ME".to_string(), "kept-val".to_string());

    let cfg = build_config(
        &[
            "mcp-revolver",
            "--arguments-regex",
            "--log-level (debug|info)",
            "--inherit-envvar",
            "KEEP_ME",
            "--assign-envvar",
            "RUST_LOG=info",
            "--assign-envvar",
            "DROP_ME=initial",
            "--envvar-regex",
            "^(PATH|DROP_ME|AGENTMUX_.*)$",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            "fake-mcp",
            "--default-flag",
        ],
        tmp.path(),
        &ambient,
    );

    let mut client = TestClient::spawn(cfg, ambient);
    let _ = client.initialize_stateful(1).await;

    // Initial child sees startup default args and hermetic env (no AMBIENT_SECRET).
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, r0) = client.recv_until_id(&json!(2)).await;
    let (_, info0) = parse_tool_result(&r0);
    let pid0 = info0["pid"].as_i64().expect("pid0");
    assert_eq!(info0["marker"], "from-bin-a");
    assert_eq!(info0["argv"], json!(["--default-flag"]));
    assert_eq!(info0["env"]["KEEP_ME"], "kept-val");
    assert_eq!(info0["env"]["RUST_LOG"], "info");
    assert_eq!(info0["env"]["DROP_ME"], "initial");
    assert!(info0["env"].get("AMBIENT_SECRET").is_none());

    // Reject single token containing space under --arguments-regex (live child untouched).
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": { "arguments": ["--log-level debug"] }
            }
        }))
        .await;
    let (_, sp_err) = client.recv_until_id(&json!(3)).await;
    let (is_err, sp_body) = parse_tool_result(&sp_err);
    assert!(is_err);
    assert_eq!(sp_body["backend"]["running"], true);

    // Reject control byte (\n) categorically under --arguments-regex.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": { "arguments": ["--log-level", "debug\n--evil"] }
            }
        }))
        .await;
    let (_, ctl_err) = client.recv_until_id(&json!(4)).await;
    let (is_err, _) = parse_tool_result(&ctl_err);
    assert!(is_err);

    // Reject disallowed envvar key (LD_PRELOAD) without stopping live child.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {
                    "environment": { "LD_PRELOAD": "/tmp/lib.so" }
                }
            }
        }))
        .await;
    let (_, env_err) = client.recv_until_id(&json!(5)).await;
    let (is_err, _) = parse_tool_result(&env_err);
    assert!(is_err);

    // Confirm live child PID is still pid0 (untouched).
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, r_same) = client.recv_until_id(&json!(6)).await;
    let (_, info_same) = parse_tool_result(&r_same);
    assert_eq!(info_same["pid"].as_i64(), Some(pid0));

    // Valid restart with runtime arguments, null deletion, and runtime PATH
    // pointing to bin_b: pinned primary executable MUST still launch bin_a!
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {
                    "arguments": ["--log-level", "debug"],
                    "environment": {
                        "PATH": bin_b.display().to_string(),
                        "AGENTMUX_BUNDLE": "qa",
                        "DROP_ME": null
                    }
                }
            }
        }))
        .await;
    let (_, r_ok) = client.recv_until_id(&json!(7)).await;
    let (is_err, ok_body) = parse_tool_result(&r_ok);
    assert!(!is_err, "override restart failed: {ok_body}");
    assert_eq!(ok_body["arguments"], json!(["--log-level", "debug"]));

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, r1) = client.recv_until_id(&json!(8)).await;
    let (_, info1) = parse_tool_result(&r1);
    assert_eq!(
        info1["marker"], "from-bin-a",
        "runtime child PATH MUST NOT retarget pinned primary executable"
    );
    assert_eq!(info1["argv"], json!(["--log-level", "debug"]));
    assert_eq!(info1["env"]["AGENTMUX_BUNDLE"], "qa");
    assert_eq!(info1["env"]["PATH"], bin_b.display().to_string());
    assert!(info1["env"].get("DROP_ME").is_none());

    // Stateless default reversion when arguments & environment are omitted.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r_rev) = client.recv_until_id(&json!(9)).await;
    let (is_err, rev_body) = parse_tool_result(&r_rev);
    assert!(!is_err, "revert restart failed: {rev_body}");
    assert_eq!(rev_body["arguments"], json!(["--default-flag"]));

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, r2) = client.recv_until_id(&json!(10)).await;
    let (_, info2) = parse_tool_result(&r2);
    assert_eq!(info2["argv"], json!(["--default-flag"]));
    assert_eq!(info2["env"]["DROP_ME"], "initial");
    assert!(info2["env"].get("AGENTMUX_BUNDLE").is_none());

    // Launch-time ENOEXEC check: replace valid pinned executable with a
    // headerless chmod +x plain-text file before restart_server; MUST fail
    // with ENOEXEC and NEVER invoke /bin/sh!
    let marker_file = tmp.path().join("shell-fallback-ran");
    fs::write(&script_a, format!("touch {}\n", marker_file.display()))
        .expect("overwrite with headerless text");
    let mut perms = fs::metadata(&script_a).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_a, perms).expect("chmod");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, enoexec_resp) = client.recv_until_id(&json!(11)).await;
    let (is_err, enoexec_body) = parse_tool_result(&enoexec_resp);
    assert!(is_err, "headerless text file must be rejected at launch");
    assert_eq!(enoexec_body["phase"], "spawn");
    assert_eq!(enoexec_body["backend"]["running"], false);
    assert!(
        !marker_file.exists(),
        "/bin/sh fallback MUST NOT execute headerless text file"
    );

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn raw_frame_duplicate_keys_rejected_preserving_live_child() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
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

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info0_resp) = client.recv_until_id(&json!(2)).await;
    let (_, info0) = parse_tool_result(&info0_resp);
    let pid0 = info0["pid"].as_i64().expect("pid0");

    // 1. Raw wire frame with repeated identical set + null key MUST fail
    // closed without collapsing keys and leave the live child untouched.
    client
        .send_raw(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"APP_FLAG":"1","APP_FLAG":null}}}}"#,
        )
        .await;
    let (_, dup_resp) = client.recv_until_id(&json!(3)).await;
    let (is_err, dup_body) = parse_tool_result(&dup_resp);
    assert!(is_err, "raw duplicate set/null key must be rejected");
    assert_eq!(dup_body["phase"], "validation");
    assert_eq!(dup_body["backend"]["running"], true);

    // 2. JSON escape equivalent key ('\u0041PP_FLAG' == 'APP_FLAG') MUST fail
    // closed and leave the live child untouched.
    client
        .send_raw(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"\u0041PP_FLAG":"1","APP_FLAG":null}}}}"#,
        )
        .await;
    let (_, esc_resp) = client.recv_until_id(&json!(4)).await;
    let (is_err, esc_body) = parse_tool_result(&esc_resp);
    assert!(is_err, "JSON-escaped duplicate key must be rejected");
    assert_eq!(esc_body["phase"], "validation");

    // 3. Ambiguous enclosing 'environment' object MUST fail closed.
    client
        .send_raw(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"restart_server","arguments":{"environment":{"A":"1"},"environment":{"B":"2"}}}}"#,
        )
        .await;
    let (_, enc_resp) = client.recv_until_id(&json!(5)).await;
    let (is_err, enc_body) = parse_tool_result(&enc_resp);
    assert!(
        is_err,
        "ambiguous duplicate enclosing object must be rejected"
    );
    assert_eq!(enc_body["phase"], "validation");

    // Confirm the original live child PID is completely untouched.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info1_resp) = client.recv_until_id(&json!(6)).await;
    let (_, info1) = parse_tool_result(&info1_resp);
    assert_eq!(
        info1["pid"].as_i64(),
        Some(pid0),
        "live child must remain untouched after raw duplicate key refusals"
    );

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}
