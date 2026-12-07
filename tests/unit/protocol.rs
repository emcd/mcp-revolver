//! Unit tests for JSON-RPC 2.0 framing, classification, compatibility,
//! internal ID disjointness, and restart tool builders.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use mcp_revolver::protocol::{
    BoundedLine, ChildMessageKind, ClientMessageKind,
    ERR_UNSUPPORTED_PROTOCOL_VERSION, InternalIdAllocator, RequestIdKey,
    augment_response_capabilities, build_restart_tool,
    build_tool_call_response, build_tool_call_response_with_result_type,
    build_unsupported_protocol_version_error, classify_child_message,
    classify_client_message, encode_frame, extract_tools_page,
    inject_restart_tool, is_iso_protocol_version, parse_frame,
    parse_restart_tool_input, protocol_version_requires_tool_result_type,
    read_bounded_line, verify_capabilities_compatible,
    verify_supported_versions_superset,
};
use serde_json::json;
use tokio::io::BufReader;

#[tokio::test]
async fn reads_bounded_lines_and_rejects_oversized_frames() {
    let input = b"{\"jsonrpc\":\"2.0\"}\r\nsecond\n0123456789abcdef\n";
    let mut reader = BufReader::new(&input[..]);

    assert_eq!(
        read_bounded_line(&mut reader, 64).await.expect("line 1"),
        BoundedLine::Line("{\"jsonrpc\":\"2.0\"}".to_string())
    );
    assert_eq!(
        read_bounded_line(&mut reader, 64).await.expect("line 2"),
        BoundedLine::Line("second".to_string())
    );
    assert_eq!(
        read_bounded_line(&mut reader, 8).await.expect("oversized"),
        BoundedLine::Oversized
    );
}

#[test]
fn classifies_client_and_child_messages_accurately() {
    assert_eq!(
        classify_client_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover"
        })),
        ClientMessageKind::Discover { id: json!(1) }
    );
    assert_eq!(
        classify_client_message(&json!({
            "jsonrpc": "2.0",
            "id": "p1",
            "method": "tools/list"
        })),
        ClientMessageKind::ToolsList {
            id: json!("p1"),
            has_cursor: false,
        }
    );
    assert_eq!(
        classify_client_message(&json!({
            "jsonrpc": "2.0",
            "id": "p2",
            "method": "tools/list",
            "params": { "cursor": "opaque-2" }
        })),
        ClientMessageKind::ToolsList {
            id: json!("p2"),
            has_cursor: true,
        }
    );
    // Client response to server-initiated request has id and no method.
    assert_eq!(
        classify_client_message(&json!({
            "jsonrpc": "2.0",
            "id": "srv-req-1",
            "result": { "roots": [] }
        })),
        ClientMessageKind::Response {
            id: json!("srv-req-1"),
        }
    );
    assert_eq!(
        classify_child_message(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        })),
        ChildMessageKind::ToolsListChangedNotification
    );
    assert_eq!(
        classify_child_message(&json!({
            "jsonrpc": "2.0",
            "id": "srv-req-1",
            "method": "roots/list"
        })),
        ChildMessageKind::ServerRequest {
            id: json!("srv-req-1"),
            method: "roots/list".to_string(),
        }
    );
}

#[test]
fn allocates_internal_ids_disjoint_from_active_client_ids() {
    let mut active = HashSet::new();
    active.insert(RequestIdKey::String(
        "__mcp_revolver_internal_1".to_string(),
    ));
    let mut alloc = InternalIdAllocator::new();
    let (key, val) = alloc.allocate(&active);
    assert_eq!(
        key,
        RequestIdKey::String("__mcp_revolver_internal_2".to_string())
    );
    assert_eq!(val, json!("__mcp_revolver_internal_2"));
}

#[test]
fn augments_capabilities_and_checks_compatibility() {
    let mut init_resp = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "protocolVersion": "2025-11-25",
            "serverInfo": { "name": "demo", "version": "1.2.3" },
            "capabilities": {
                "resources": { "subscribe": true, "listChanged": true }
            }
        }
    });
    let baseline =
        augment_response_capabilities(&mut init_resp).expect("effective caps");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "demo");
    assert_eq!(
        init_resp["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    assert_eq!(
        init_resp["result"]["capabilities"]["resources"]["subscribe"],
        true
    );

    // Same + extra capability is compatible.
    let expanded = json!({
        "tools": { "listChanged": true },
        "resources": { "subscribe": true, "listChanged": true },
        "prompts": { "listChanged": true }
    });
    assert!(verify_capabilities_compatible(&baseline, &expanded).is_ok());

    // Dropping resources or downgrading subscribe -> false fails.
    let dropped = json!({ "tools": { "listChanged": true } });
    assert!(verify_capabilities_compatible(&baseline, &dropped).is_err());

    let downgraded = json!({
        "tools": { "listChanged": true },
        "resources": { "subscribe": false, "listChanged": true }
    });
    assert!(verify_capabilities_compatible(&baseline, &downgraded).is_err());

    let initial_versions: BTreeSet<String> = ["2026-07-28", "2026-03-01"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let reduced: BTreeSet<String> =
        ["2026-07-28"].into_iter().map(str::to_string).collect();
    assert_eq!(
        verify_supported_versions_superset(&initial_versions, &reduced),
        Err(vec!["2026-03-01".to_string()])
    );
}

#[test]
fn builds_restart_tool_schema_and_detects_collisions() {
    let minimal =
        build_restart_tool("restart_server", false, false, false, "srv");
    let props = minimal["inputSchema"]["properties"]
        .as_object()
        .expect("properties");
    assert!(props.contains_key("reason"));
    assert!(!props.contains_key("arguments"));
    assert!(!props.contains_key("environment"));
    assert!(!props.contains_key("directory"));

    let full = build_restart_tool("restart_server", true, true, true, "srv");
    let full_props = full["inputSchema"]["properties"]
        .as_object()
        .expect("properties");
    assert!(full_props.contains_key("arguments"));
    assert!(full_props.contains_key("environment"));
    assert_eq!(full_props["directory"]["type"], "string");

    let dir_only =
        build_restart_tool("restart_server", false, false, true, "srv");
    let dir_props = dir_only["inputSchema"]["properties"]
        .as_object()
        .expect("properties");
    assert!(!dir_props.contains_key("arguments"));
    assert!(!dir_props.contains_key("environment"));
    assert_eq!(dir_props["directory"]["type"], "string");

    let mut clean_page = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "tools": [ { "name": "alpha", "inputSchema": { "type": "object" } } ],
            "nextCursor": "c2"
        }
    });
    let page = extract_tools_page(&clean_page).expect("extract page");
    assert_eq!(page.names, vec!["alpha"]);
    assert_eq!(page.next_cursor.as_deref(), Some("c2"));
    inject_restart_tool(&mut clean_page, &minimal, "restart_server")
        .expect("inject succeeds");
    assert_eq!(
        clean_page["result"]["tools"]
            .as_array()
            .expect("tools")
            .len(),
        2
    );

    // Collision rejected.
    let mut colliding = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "tools": [ { "name": "restart_server", "inputSchema": { "type": "object" } } ]
        }
    });
    assert!(
        inject_restart_tool(&mut colliding, &minimal, "restart_server")
            .is_err()
    );
}

#[test]
fn parses_restart_tool_input_and_roundtrips_frames() {
    let parsed = parse_restart_tool_input(&json!({
        "reason": "rebuilt binary",
        "arguments": ["--log-level", "debug"],
        "environment": { "AGENTMUX_BUNDLE": "qa", "OLD_VAR": null },
        "directory": "../wt2"
    }))
    .expect("valid input");
    assert_eq!(parsed.reason.as_deref(), Some("rebuilt binary"));
    assert_eq!(
        parsed.arguments,
        Some(vec!["--log-level".to_string(), "debug".to_string()])
    );
    assert_eq!(parsed.directory.as_deref(), Some("../wt2"));
    let mut expected_env = BTreeMap::new();
    expected_env.insert("AGENTMUX_BUNDLE".to_string(), Some("qa".to_string()));
    expected_env.insert("OLD_VAR".to_string(), None);
    assert_eq!(parsed.environment, Some(expected_env));

    let null_dir = parse_restart_tool_input(&json!({ "directory": null }))
        .expect("null directory treated as omitted");
    assert_eq!(null_dir.directory, None);

    assert!(parse_restart_tool_input(&json!({ "unknown": 1 })).is_err());
    assert!(parse_restart_tool_input(&json!({ "arguments": [123] })).is_err());
    assert!(parse_restart_tool_input(&json!({ "directory": 123 })).is_err());
    assert!(parse_restart_tool_input(&json!({ "directory": ["a"] })).is_err());

    let frame = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    let encoded = encode_frame(&frame).expect("encode");
    assert!(encoded.ends_with(b"\n"));
    let decoded =
        parse_frame(std::str::from_utf8(&encoded).expect("utf8").trim())
            .expect("decode");
    assert_eq!(decoded, frame);
}

#[test]
fn sets_result_type_complete_only_for_mcp_2026_07_28_and_later() {
    for v in ["2026-07-28", "2026-09-01", "2027-01-01"] {
        assert!(is_iso_protocol_version(v), "expected valid ISO date: {v}");
        assert!(
            protocol_version_requires_tool_result_type(v),
            "expected resultType required for {v}"
        );
    }
    for v in [
        "2026-07-27",
        "2026-03-01",
        "2025-11-25",
        "2025-03-26",
        "2024-11-05",
        "",
        "invalid",
        "2026-7-28",
        "2026/07/28",
        "2026-00-15",
        "2026-13-01",
        "2026-07-00",
        "2026-07-32",
    ] {
        assert!(
            !protocol_version_requires_tool_result_type(v),
            "expected resultType NOT required for {v}"
        );
    }

    let payload = json!({ "ok": true });
    let legacy = build_tool_call_response(json!(1), &payload, false);
    assert!(legacy["result"].get("resultType").is_none());
    assert_eq!(legacy["result"]["isError"], false);

    let pre = build_tool_call_response_with_result_type(
        json!(2),
        &payload,
        true,
        false,
    );
    assert!(pre["result"].get("resultType").is_none());
    assert_eq!(pre["result"]["isError"], true);

    let modern_ok = build_tool_call_response_with_result_type(
        json!(3),
        &payload,
        false,
        true,
    );
    assert_eq!(modern_ok["result"]["resultType"], "complete");
    assert_eq!(modern_ok["result"]["isError"], false);

    let modern_err = build_tool_call_response_with_result_type(
        json!(4),
        &payload,
        true,
        true,
    );
    assert_eq!(modern_err["result"]["resultType"], "complete");
    assert_eq!(modern_err["result"]["isError"], true);

    let supported: BTreeSet<String> = ["2025-11-25", "2026-07-28"]
        .into_iter()
        .map(String::from)
        .collect();
    let unsup = build_unsupported_protocol_version_error(
        json!(5),
        "2024-11-05",
        &supported,
    );
    assert_eq!(unsup["error"]["code"], ERR_UNSUPPORTED_PROTOCOL_VERSION);
    assert_eq!(unsup["error"]["data"]["requested"], "2024-11-05");
    assert_eq!(
        unsup["error"]["data"]["supported"],
        json!(["2026-07-28", "2025-11-25"])
    );
}
