//! End-to-end integration tests for stateful `initialize` relay, SEP-2575
//! stateless `server/discover` relay, legacy crash-on-discover recovery,
//! server-initiated requests, and version/capability compatibility gates.

use mcp_revolver::proxy::ProxyExitCode;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::harness::{
    TEST_SHUTDOWN_TIMEOUT_MS, TEST_STARTUP_TIMEOUT_MS, TestClient,
    build_config, current_ambient_env, default_state, parse_tool_result,
    write_fake_mcp_server, write_state,
};

#[tokio::test]
async fn stateful_initialize_relay_restart_and_compatibility_rejection() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["pages"] = json!([["echo_info", "alpha", "beta"]]);
    state["startupStderr"] = json!("child stderr diagnostic noise");
    write_state(&state_file, &state);

    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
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

    let mut client = TestClient::spawn(config, ambient);
    let init_resp = client.initialize_stateful(1).await;
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fake-mcp");
    assert_eq!(
        init_resp["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    assert_eq!(
        init_resp["result"]["capabilities"]["resources"]["subscribe"],
        true
    );

    // Non-intercepted method with custom _meta passes through verbatim.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": { "uri": "file:///demo", "_meta": { "progressToken": "t1" } }
        }))
        .await;
    let (_, passthrough) = client.recv_until_id(&json!(2)).await;
    assert_eq!(passthrough["result"]["echoMethod"], "resources/read");
    assert_eq!(
        passthrough["result"]["echoParams"]["_meta"]["progressToken"],
        "t1"
    );

    // Server-initiated request (roots/list) + client response roundtrip.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "ask_client_roots", "arguments": {} }
        }))
        .await;
    let srv_req = client.recv().await;
    assert_eq!(srv_req["method"], "roots/list");
    assert_eq!(srv_req["id"], "srv-roots-1");
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": "srv-roots-1",
            "result": { "roots": [{ "uri": "file:///workspace" }] }
        }))
        .await;
    let (_, roots_call_resp) = client.recv_until_id(&json!(3)).await;
    let (is_err, roots_body) = parse_tool_result(&roots_call_resp);
    assert!(!is_err);
    assert_eq!(
        roots_body["rootsReply"]["result"]["roots"][0]["uri"],
        "file:///workspace"
    );

    // Capture initial child PID.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info1_resp) = client.recv_until_id(&json!(4)).await;
    let (_, info1) = parse_tool_result(&info1_resp);
    let pid1 = info1["pid"].as_i64().expect("pid1");

    // Change tools for next generation and restart.
    state["pages"] = json!([["echo_info", "alpha", "gamma"]]);
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": { "reason": "add gamma" }
            }
        }))
        .await;
    let (notifs, restart_resp) = client.recv_until_id(&json!(5)).await;
    let methods: Vec<&str> = notifs
        .iter()
        .filter_map(|m| m.get("method").and_then(Value::as_str))
        .collect();
    assert!(methods.contains(&"notifications/tools/list_changed"));
    assert!(methods.contains(&"notifications/resources/list_changed"));

    let (is_err, body) = parse_tool_result(&restart_resp);
    assert!(
        restart_resp["result"].get("resultType").is_none(),
        "pre-2026-07-28 stateful restart must omit resultType: {restart_resp}"
    );
    assert!(!is_err, "expected successful restart, got: {body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["baselineAvailable"], true);
    assert_eq!(body["toolsAdded"], json!(["gamma"]));
    assert_eq!(body["toolsRemoved"], json!(["beta"]));
    assert_eq!(body["toolCount"], 3);
    assert_eq!(body["backend"]["restarted"], true);
    assert_eq!(body["backend"]["running"], true);

    // Verify new child received replayed initialize + notifications/initialized.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, info2_resp) = client.recv_until_id(&json!(6)).await;
    let (_, info2) = parse_tool_result(&info2_resp);
    assert_ne!(info2["pid"].as_i64().expect("pid2"), pid1);
    assert_eq!(info2["initParams"]["protocolVersion"], "2025-03-26");
    let stateful_internal_metas: Vec<&Value> = info2["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .map(|e| &e["meta"])
        .collect();
    assert!(
        !stateful_internal_metas.is_empty()
            && stateful_internal_metas.iter().all(|m| m.is_null()),
        "stateful internal tools/list must not attach unsolicited _meta: \
         {stateful_internal_metas:?}"
    );
    assert_eq!(info2["initializedReceived"], true);

    // Reject replacement negotiating a different protocolVersion.
    state["protocolVersion"] = json!("2024-11-05");
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, mismatch_resp) = client.recv_until_id(&json!(7)).await;
    let (is_err, mismatch_body) = parse_tool_result(&mismatch_resp);
    assert!(is_err);
    assert_eq!(mismatch_body["backend"]["running"], false);
    assert!(
        mismatch_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("2024-11-05")
    );

    // Reject replacement dropping previously advertised resources.subscribe.
    state["protocolVersion"] = json!("2025-03-26");
    state["capabilities"] = json!({
        "tools": {},
        "resources": { "subscribe": false }
    });
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, cap_resp) = client.recv_until_id(&json!(8)).await;
    let (is_err, cap_body) = parse_tool_result(&cap_resp);
    assert!(is_err);
    assert_eq!(cap_body["backend"]["running"], false);
    assert!(
        cap_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("resources.subscribe")
    );

    // Restore valid capabilities and recover cleanly from Stopped.
    state["capabilities"] = json!({
        "tools": {},
        "resources": { "subscribe": true }
    });
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, rec_resp) = client.recv_until_id(&json!(9)).await;
    let (is_err, rec_body) = parse_tool_result(&rec_resp);
    assert!(!is_err, "recovery failed: {rec_body}");
    assert_eq!(rec_body["backend"]["running"], true);

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn stateless_discover_relay_restart_and_supported_versions_regression() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["supportedVersions"] = json!(["2026-07-28", "2026-03-01"]);
    state["capabilities"] = json!({
        "tools": {},
        "resources": { "subscribe": true }
    });
    write_state(&state_file, &state);

    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "--notify-list-changed",
            "never",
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

    let mut client = TestClient::spawn(config, ambient);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28"
                }
            }
        }))
        .await;
    let (_, disc) = client.recv_until_id(&json!(1)).await;
    assert_eq!(disc["result"]["capabilities"]["tools"]["listChanged"], true);

    // Clean stateless restart with --notify-list-changed never emits zero notifs.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (notifs, ok_restart) = client.recv_until_id(&json!(2)).await;
    assert!(
        notifs.is_empty(),
        "expected no notifications under --notify-list-changed never: {notifs:?}"
    );
    let (is_err, ok_body) = parse_tool_result(&ok_restart);
    assert!(!is_err, "stateless restart failed: {ok_body}");

    // Omitting initially advertised "2026-03-01" MUST fail even though
    // preferred probe version "2026-07-28" is still present.
    state["supportedVersions"] = json!(["2026-07-28"]);
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, ver_resp) = client.recv_until_id(&json!(3)).await;
    let (is_err, ver_body) = parse_tool_result(&ver_resp);
    assert!(is_err);
    assert_eq!(ver_body["backend"]["running"], false);
    assert!(
        ver_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("2026-03-01")
    );

    // Dropping advertised "resources" capability MUST fail on stateless restart.
    state["supportedVersions"] = json!(["2026-07-28", "2026-03-01"]);
    state["capabilities"] = json!({ "tools": {} });
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, cap_resp) = client.recv_until_id(&json!(4)).await;
    let (is_err, cap_body) = parse_tool_result(&cap_resp);
    assert!(is_err);
    assert!(
        cap_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("resources")
    );

    assert_eq!(client.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn strict_sep2575_stateless_tools_list_meta_across_discover_pagination_direct_and_restart()
 {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["strictStatelessMeta"] = json!(true);
    state["supportedVersions"] = json!(["2025-11-25", "2026-07-28"]);
    state["pages"] = json!([["echo_info", "alpha"], ["beta"]]);
    state["capabilities"] = json!({
        "tools": {},
        "resources": { "subscribe": true }
    });
    write_state(&state_file, &state);

    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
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

    // Part 1: server/discover with an unsupported preferred probe version
    // ("2026-09-01") must fall back to newest supported version ("2026-07-28")
    // and attach clientCapabilities: {} on every paginated internal tools/list.
    let mut client = TestClient::spawn(config.clone(), ambient.clone());
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-09-01"
                }
            }
        }))
        .await;
    let (_, disc) = client.recv_until_id(&json!(1)).await;
    assert_eq!(disc["result"]["capabilities"]["tools"]["listChanged"], true);

    // Client sends tools/list carrying its real SEP-2575 session metadata plus
    // a per-request progressToken that must never leak into internal scans.
    let client_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {
            "roots": { "listChanged": true }
        },
        "io.modelcontextprotocol/clientInfo": {
            "name": "opencode-test",
            "version": "1.0.0"
        },
        "progressToken": "client-only-token"
    });
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": { "_meta": client_meta }
        }))
        .await;
    let (_, list_resp) = client.recv_until_id(&json!(2)).await;
    let page1_names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .expect("page1 tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        page1_names.contains(&"restart_server"),
        "expected restart_server injected on strict stateless server: {list_resp}"
    );

    // Restart must propagate cached clientCapabilities/clientInfo onto every
    // paginated candidate tools/list scan without leaking progressToken.
    state["pages"] = json!([["echo_info", "alpha"], ["gamma"]]);
    write_state(&state_file, &state);
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {
                        "roots": { "listChanged": true }
                    },
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "opencode-test",
                        "version": "1.0.0"
                    },
                    "progressToken": "restart-token"
                }
            }
        }))
        .await;
    let (_, restart_resp) = client.recv_until_id(&json!(3)).await;
    assert_eq!(
        restart_resp["result"]["resultType"], "complete",
        "2026-07-28 restart_server success must include resultType complete: \
         {restart_resp}"
    );
    let (is_err, restart_body) = parse_tool_result(&restart_resp);
    assert!(!is_err, "strict stateless restart failed: {restart_body}");
    assert_eq!(restart_body["toolsAdded"], json!(["gamma"]));
    assert_eq!(restart_body["toolsRemoved"], json!(["beta"]));

    // Inspect the replacement child's observed internal tools/list log.
    let valid_call_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, info_resp) = client.recv_until_id(&json!(4)).await;
    let (_, info_body) = parse_tool_result(&info_resp);
    let internal_entries: Vec<&Value> = info_body["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .collect();
    assert_eq!(
        internal_entries.len(),
        2,
        "expected 2 paginated internal tools/list calls on candidate: \
         {internal_entries:?}"
    );
    for entry in internal_entries {
        let meta = &entry["meta"];
        assert_eq!(
            meta["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({ "roots": { "listChanged": true } })
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientInfo"],
            json!({ "name": "opencode-test", "version": "1.0.0" })
        );
        assert!(
            meta.get("progressToken").is_none(),
            "per-request progressToken must not leak into internal scans: {meta}"
        );
    }

    // Negative control 1: an unrelated rejected request carrying an unsupported
    // version ("2099-01-01") must NOT poison later proxy-owned internal scans.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2099-01-01",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .await;
    let (_, bad_ver_resp) = client.recv_until_id(&json!(5)).await;
    assert_eq!(
        bad_ver_resp["error"]["code"], -32602,
        "unsupported version request must be rejected by strict server: \
         {bad_ver_resp}"
    );

    // Negative control 2: a subsequent restart omitting clientInfo must NOT
    // inherit stale clientInfo from earlier requests, and must carry its own
    // coherent capabilities across all paginated pages.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {
                        "sampling": {}
                    }
                }
            }
        }))
        .await;
    let (_, r2_resp) = client.recv_until_id(&json!(6)).await;
    let (is_err, r2_body) = parse_tool_result(&r2_resp);
    assert!(!is_err, "restart omitting clientInfo failed: {r2_body}");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, info2_resp) = client.recv_until_id(&json!(7)).await;
    let (_, info2_body) = parse_tool_result(&info2_resp);
    let r2_internal: Vec<&Value> = info2_body["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .collect();
    assert_eq!(r2_internal.len(), 2);
    for entry in r2_internal {
        let meta = &entry["meta"];
        assert_eq!(
            meta["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({ "sampling": {} })
        );
        assert!(
            meta.get("io.modelcontextprotocol/clientInfo").is_none(),
            "stale clientInfo must not carry over when omitted: {meta}"
        );
    }

    // Negative control 3: an incomplete _meta (protocolVersion only, omitting
    // clientCapabilities and clientInfo) must fall back to empty capabilities
    // {} and never inherit stale capabilities from prior requests.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28"
                }
            }
        }))
        .await;
    let (_, r3_resp) = client.recv_until_id(&json!(8)).await;
    let (is_err, r3_body) = parse_tool_result(&r3_resp);
    assert!(!is_err, "restart with incomplete _meta failed: {r3_body}");

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, info3_resp) = client.recv_until_id(&json!(9)).await;
    let (_, info3_body) = parse_tool_result(&info3_resp);
    let r3_internal: Vec<&Value> = info3_body["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .collect();
    assert_eq!(r3_internal.len(), 2);
    for entry in r3_internal {
        let meta = &entry["meta"];
        assert_eq!(
            meta["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({})
        );
        assert!(meta.get("io.modelcontextprotocol/clientInfo").is_none());
    }

    // Negative control 4: a restart without any _meta at all (after the earlier
    // rejected 2099-01-01 request) must use the minimal discovery fallback
    // ("2026-07-28" + empty capabilities {}) and succeed cleanly.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, r4_resp) = client.recv_until_id(&json!(10)).await;
    assert_eq!(
        r4_resp["result"]["resultType"], "complete",
        "2026-07-28 no-_meta restart must include resultType complete: \
         {r4_resp}"
    );
    let (is_err, r4_body) = parse_tool_result(&r4_resp);
    assert!(
        !is_err,
        "no-_meta restart after rejected request failed: {r4_body}"
    );

    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, info4_resp) = client.recv_until_id(&json!(11)).await;
    let (_, info4_body) = parse_tool_result(&info4_resp);
    let r4_internal: Vec<&Value> = info4_body["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .collect();
    assert_eq!(r4_internal.len(), 2);
    for entry in r4_internal {
        let meta = &entry["meta"];
        assert_eq!(
            meta["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({})
        );
        assert!(meta.get("io.modelcontextprotocol/clientInfo").is_none());
    }

    // 2026-07-28 validation error (isError: true) and duplicate-key refusal
    // MUST also include resultType: "complete".
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": { "arguments": ["--disallowed"] },
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, val_err_resp) = client.recv_until_id(&json!(12)).await;
    assert_eq!(val_err_resp["result"]["resultType"], "complete");
    assert_eq!(val_err_resp["result"]["isError"], true);

    client
        .send_raw(
            r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"restart_server","arguments":{"reason":"a","reason":"b"},"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        )
        .await;
    let (_, dup_err_resp) = client.recv_until_id(&json!(13)).await;
    assert_eq!(dup_err_resp["result"]["resultType"], "complete");
    assert_eq!(dup_err_resp["result"]["isError"], true);

    // Pre-2026-07-28 per-request version ("2025-11-25") on the dual-version
    // server MUST omit resultType.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2025-11-25",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .await;
    let (_, legacy_ver_resp) = client.recv_until_id(&json!(14)).await;
    assert!(
        legacy_ver_resp["result"].get("resultType").is_none(),
        "2025-11-25 request must omit resultType: {legacy_ver_resp}"
    );
    let (is_err, legacy_ver_body) = parse_tool_result(&legacy_ver_resp);
    assert!(!is_err, "2025-11-25 restart failed: {legacy_ver_body}");
    let live_pid = legacy_ver_body["backend"]["pid"].as_i64().expect("pid");

    // Explicit known-unsupported version ("2024-11-05") MUST be rejected with
    // UnsupportedProtocolVersionError (-32022) before restart side effects,
    // leaving the same child PID alive and responsive.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2024-11-05",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .await;
    let (_, unsup_ver_resp) = client.recv_until_id(&json!(15)).await;
    assert!(unsup_ver_resp.get("result").is_none());
    assert_eq!(unsup_ver_resp["error"]["code"], -32022);
    assert_eq!(unsup_ver_resp["error"]["data"]["requested"], "2024-11-05");
    assert_eq!(
        unsup_ver_resp["error"]["data"]["supported"],
        json!(["2026-07-28", "2025-11-25"])
    );
    client
        .send(&json!({
            "jsonrpc": "2.0", "id": 16, "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {}, "_meta": valid_call_meta }
        }))
        .await;
    let (_, after_unsup) = client.recv_until_id(&json!(16)).await;
    let (is_err, after_body) = parse_tool_result(&after_unsup);
    assert!(!is_err);
    assert_eq!(after_body["pid"].as_i64(), Some(live_pid));
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    // Part 2: Direct stateless client calling tools/list WITHOUT server/discover
    // establishes child-confirmed version from accepted requests, ignores a
    // rejected unsupported-version request, and succeeds on a later no-_meta
    // restart with minimal empty capabilities and no stale clientInfo.
    let mut direct = TestClient::spawn(config, ambient);
    direct
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {
                        "roots": {}
                    },
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "direct-client",
                        "version": "0.1"
                    },
                    "progressToken": "direct-tok"
                }
            }
        }))
        .await;
    let (_, direct_list) = direct.recv_until_id(&json!(1)).await;
    assert!(
        direct_list.get("error").is_none(),
        "direct stateless tools/list failed: {direct_list}"
    );
    let direct_names: Vec<&str> = direct_list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(direct_names.contains(&"restart_server"));

    // Rejected unsupported-version request in no-discover mode must NOT poison
    // the child-confirmed version.
    direct
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2099-01-01",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .await;
    let (_, direct_bad) = direct.recv_until_id(&json!(2)).await;
    assert_eq!(direct_bad["error"]["code"], -32602);

    // Subsequent no-_meta restart uses confirmed "2026-07-28" + empty {} caps
    // (no stale roots or direct-client clientInfo).
    direct
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "restart_server", "arguments": {} }
        }))
        .await;
    let (_, direct_restart) = direct.recv_until_id(&json!(3)).await;
    assert_eq!(
        direct_restart["result"]["resultType"], "complete",
        "direct no-discover 2026-07-28 restart must include resultType \
         complete: {direct_restart}"
    );
    let (is_err, dr_body) = parse_tool_result(&direct_restart);
    assert!(!is_err, "direct no-_meta restart failed: {dr_body}");

    direct
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "echo_info",
                "arguments": {},
                "_meta": valid_call_meta
            }
        }))
        .await;
    let (_, dr_info_resp) = direct.recv_until_id(&json!(4)).await;
    let (_, dr_info) = parse_tool_result(&dr_info_resp);
    let dr_internal: Vec<&Value> = dr_info["toolsListLog"]
        .as_array()
        .expect("toolsListLog")
        .iter()
        .filter(|e| e["isInternal"] == json!(true))
        .collect();
    assert_eq!(dr_internal.len(), 2);
    for entry in dr_internal {
        let meta = &entry["meta"];
        assert_eq!(
            meta["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
        assert_eq!(
            meta["io.modelcontextprotocol/clientCapabilities"],
            json!({})
        );
        assert!(meta.get("io.modelcontextprotocol/clientInfo").is_none());
    }
    assert_eq!(direct.close_eof().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn legacy_rmcp_crash_on_discover_auto_respawn_and_reject_mode() {
    let tmp = TempDir::new().expect("tempdir");
    let state_file = tmp.path().join("state.json");
    let mut state = default_state();
    state["mode"] = json!("crash_on_discover");
    write_state(&state_file, &state);

    let script = write_fake_mcp_server(tmp.path(), "fake-mcp", &state_file);
    let script_str = script.display().to_string();
    let ambient = current_ambient_env();

    // Auto mode: child crashes on server/discover -> transparent respawn + -32601.
    let cfg_auto = build_config(
        &[
            "mcp-revolver",
            "--discover-mode",
            "auto",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(cfg_auto, ambient.clone());
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {}
        }))
        .await;
    let (_, disc_err) = client.recv_until_id(&json!(1)).await;
    assert_eq!(disc_err["error"]["code"], -32601);

    // Client falls back to initialize against transparently respawned child.
    let init_resp = client.initialize_stateful(2).await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(client.close_eof().await, ProxyExitCode::OK);

    // Reject mode: -32601 without touching child (child never crashes).
    let cfg_reject = build_config(
        &[
            "mcp-revolver",
            "--discover-mode",
            "reject",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--",
            &script_str,
        ],
        tmp.path(),
        &ambient,
    );
    let mut client2 = TestClient::spawn(cfg_reject, ambient);
    client2
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "server/discover",
            "params": {}
        }))
        .await;
    let (_, rej) = client2.recv_until_id(&json!(10)).await;
    assert_eq!(rej["error"]["code"], -32601);
    let init2 = client2.initialize_stateful(11).await;
    assert_eq!(init2["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(client2.close_eof().await, ProxyExitCode::OK);
}
