//! End-to-end integration tests for stateless runtime `directory` selection,
//! `--cd-constraint` containment, explicit relative `<command>` resolution and
//! pre-teardown preflight, pinned bare commands, and native Windows `cmd.exe`
//! working-directory execution and fail-closed refusal.

use std::fs;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use mcp_revolver::proxy::ProxyExitCode;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::harness::{
    TEST_SHUTDOWN_TIMEOUT_MS, TEST_STARTUP_TIMEOUT_MS, TestClient,
    build_config, current_ambient_env, default_state, find_python3,
    parse_tool_result, write_fake_mcp_server, write_state,
};

fn canonical_eq(left: &Path, right: &Path) -> bool {
    let Ok(a) = fs::canonicalize(left) else {
        return false;
    };
    let Ok(b) = fs::canonicalize(right) else {
        return false;
    };
    a == b
}

async fn call_echo_info(client: &mut TestClient, id: i64) -> Value {
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "echo_info", "arguments": {} }
        }))
        .await;
    let (_, resp) = client.recv_until_id(&json!(id)).await;
    let (is_err, body) = parse_tool_result(&resp);
    assert!(!is_err, "echo_info failed: {body}");
    body
}

async fn call_restart(
    client: &mut TestClient,
    id: i64,
    arguments: Value,
) -> (bool, Value) {
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "restart_server",
                "arguments": arguments
            }
        }))
        .await;
    let (_, resp) = client.recv_until_id(&json!(id)).await;
    parse_tool_result(&resp)
}

#[tokio::test]
async fn runtime_cd_disabled_by_default_refuses_without_build_or_teardown() {
    let tmp = TempDir::new().expect("tempdir");
    let main_dir = tmp.path().join("main");
    let wt2_dir = tmp.path().join("wt2");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    fs::create_dir_all(&wt2_dir).expect("mkdir wt2");

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let build_marker = tmp.path().join("build-ran.txt");
    let build_cmd = if cfg!(windows) {
        format!("echo ran>\"{}\"", build_marker.display())
    } else {
        format!("printf ran > '{}'", build_marker.display())
    };

    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--build-with",
            &build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            &script.to_string_lossy(),
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(config, ambient);
    client.initialize_stateful(1).await;

    // Schema must NOT expose `directory` when disabled.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .await;
    let (_, list_resp) = client.recv_until_id(&json!(2)).await;
    let restart_tool = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "restart_server")
        .expect("restart_server injected");
    assert!(
        restart_tool["inputSchema"]["properties"]
            .get("directory")
            .is_none(),
        "directory must be absent when disabled"
    );

    let before = call_echo_info(&mut client, 3).await;
    let pid_before = before["pid"].as_i64().expect("pid");

    let (is_err, body) = call_restart(
        &mut client,
        4,
        json!({ "directory": wt2_dir.to_string_lossy().as_ref() }),
    )
    .await;
    assert!(is_err, "disabled runtime directory must fail: {body}");
    assert_eq!(body["phase"], "validation");
    assert_eq!(body["backend"]["restarted"], false);
    assert_eq!(body["backend"]["running"], true);
    assert!(
        !build_marker.exists(),
        "--build-with must not run when directory validation fails"
    );

    let after = call_echo_info(&mut client, 5).await;
    assert_eq!(after["pid"].as_i64(), Some(pid_before));
    assert!(canonical_eq(
        Path::new(after["cwd"].as_str().expect("cwd")),
        &main_dir
    ));

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn runtime_cd_stateless_worktree_switching_multi_root_and_escapes() {
    let tmp = TempDir::new().expect("tempdir");
    let root_a = tmp.path().join("root-a");
    let main_dir = root_a.join("main");
    let wt2_dir = root_a.join("nested").join("wt2");
    let root_b = tmp.path().join("root-b");
    let wt3_dir = root_b.join("wt3");
    let outside = tmp.path().join("outside");
    for d in [&main_dir, &wt2_dir, &wt3_dir, &outside] {
        fs::create_dir_all(d).expect("mkdir");
    }

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let build_marker = tmp.path().join("escape-build.txt");
    let build_cmd = if cfg!(windows) {
        format!("echo ran>>\"{}\"", build_marker.display())
    } else {
        format!("printf 'ran\\n' >> '{}'", build_marker.display())
    };

    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "--cd",
            &main_dir.to_string_lossy(),
            "--cd-constraint",
            &root_a.to_string_lossy(),
            "--cd-constraint",
            &root_b.to_string_lossy(),
            "--build-with",
            &build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            &script.to_string_lossy(),
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(config, ambient);
    client.initialize_stateful(1).await;

    // Schema exposes `directory: string`.
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .await;
    let (_, list_resp) = client.recv_until_id(&json!(2)).await;
    let restart_tool = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "restart_server")
        .expect("restart_server injected");
    assert_eq!(
        restart_tool["inputSchema"]["properties"]["directory"]["type"],
        "string"
    );

    // Relative override `../nested/wt2` resolves against fixed startup `main`.
    let (is_err, body1) =
        call_restart(&mut client, 3, json!({ "directory": "../nested/wt2" }))
            .await;
    assert!(!is_err, "first relative switch failed: {body1}");
    assert!(canonical_eq(
        Path::new(body1["directory"].as_str().expect("echoed directory")),
        &wt2_dir
    ));
    let info1 = call_echo_info(&mut client, 4).await;
    assert!(canonical_eq(
        Path::new(info1["cwd"].as_str().expect("cwd")),
        &wt2_dir
    ));

    // Repeating `../nested/wt2` STILL resolves against fixed startup `main`
    // (if it chained from `root-a/nested/wt2`, `../nested/wt2` would fail).
    let (is_err, body2) =
        call_restart(&mut client, 5, json!({ "directory": "../nested/wt2" }))
            .await;
    assert!(!is_err, "repeated relative switch must not chain: {body2}");
    let info2 = call_echo_info(&mut client, 6).await;
    assert!(canonical_eq(
        Path::new(info2["cwd"].as_str().expect("cwd")),
        &wt2_dir
    ));

    // Multi-root disjunction allows `wt3` under `root-b`.
    let (is_err, body3) = call_restart(
        &mut client,
        7,
        json!({ "directory": wt3_dir.to_string_lossy().as_ref() }),
    )
    .await;
    assert!(!is_err, "second constraint root should be allowed: {body3}");
    let info3 = call_echo_info(&mut client, 8).await;
    assert!(canonical_eq(
        Path::new(info3["cwd"].as_str().expect("cwd")),
        &wt3_dir
    ));

    // Omitted `directory` reverts statelessly to startup `main`.
    let (is_err, body4) = call_restart(&mut client, 9, json!({})).await;
    assert!(!is_err, "omitted directory revert failed: {body4}");
    assert!(canonical_eq(
        Path::new(body4["directory"].as_str().expect("echoed directory")),
        &main_dir
    ));
    let info4 = call_echo_info(&mut client, 10).await;
    assert!(canonical_eq(
        Path::new(info4["cwd"].as_str().expect("cwd")),
        &main_dir
    ));

    // Explicit `directory: null` also selects startup `main`.
    let (is_err, body5) =
        call_restart(&mut client, 11, json!({ "directory": null })).await;
    assert!(!is_err, "null directory failed: {body5}");
    let info5 = call_echo_info(&mut client, 12).await;
    let live_pid = info5["pid"].as_i64().expect("pid");
    assert!(canonical_eq(
        Path::new(info5["cwd"].as_str().expect("cwd")),
        &main_dir
    ));

    // Clear marker before testing rejected escapes so we prove `--build-with`
    // is skipped on validation failure.
    let _ = fs::remove_file(&build_marker);

    // Parent-traversal escape rejected before build or teardown.
    let (is_err, esc1) =
        call_restart(&mut client, 13, json!({ "directory": "../../outside" }))
            .await;
    assert!(is_err, "traversal escape must fail: {esc1}");
    assert_eq!(esc1["phase"], "validation");
    assert_eq!(esc1["backend"]["running"], true);
    assert!(
        !build_marker.exists(),
        "--build-with must not run on escape"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let escape_link = root_a.join("escape-link");
        symlink(&outside, &escape_link).expect("create escape symlink");
        let (is_err, esc2) = call_restart(
            &mut client,
            14,
            json!({ "directory": "../escape-link" }),
        )
        .await;
        assert!(is_err, "symlink escape must fail: {esc2}");
        assert_eq!(esc2["phase"], "validation");
        assert_eq!(esc2["backend"]["running"], true);
        assert!(
            !build_marker.exists(),
            "--build-with must not run on symlink escape"
        );
    }

    let info_after = call_echo_info(&mut client, 15).await;
    assert_eq!(info_after["pid"].as_i64(), Some(live_pid));

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[tokio::test]
async fn runtime_cd_bare_path_command_stays_pinned_and_duplicate_directory_rejected()
 {
    let tmp = TempDir::new().expect("tempdir");
    let main_dir = tmp.path().join("main");
    let wt2_dir = tmp.path().join("wt2");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    fs::create_dir_all(&wt2_dir).expect("mkdir wt2");

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);

    // Resolve the bare interpreter name from startup PATH and place a decoy
    // executable with that exact filename inside `wt2`.
    let py = find_python3();
    let py_dir = py.parent().expect("python parent dir");
    let bare_name = py
        .file_name()
        .expect("python file name")
        .to_string_lossy()
        .into_owned();
    let decoy = wt2_dir.join(&bare_name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&decoy, b"#!/bin/sh\nexit 99\n").expect("write decoy");
        fs::set_permissions(&decoy, fs::Permissions::from_mode(0o755))
            .expect("chmod decoy");
    }
    #[cfg(windows)]
    {
        let mut bytes = vec![0u8; 128];
        bytes[0] = b'M';
        bytes[1] = b'Z';
        let e_lfanew: u32 = 0x40;
        bytes[60..64].copy_from_slice(&e_lfanew.to_le_bytes());
        bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
        fs::write(&decoy, bytes).expect("write decoy PE");
    }

    let mut ambient = current_ambient_env();
    let path_key = ambient
        .keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let existing_path = ambient.get(&path_key).cloned().unwrap_or_default();
    let sep = if cfg!(windows) { ";" } else { ":" };
    ambient.insert(
        path_key,
        format!("{}{sep}{existing_path}", py_dir.display()),
    );

    let cli = mcp_revolver::cli::parse_cli_args([
        "mcp-revolver",
        "-C",
        &main_dir.to_string_lossy(),
        "--allow-cd",
        "--shutdown-timeout-ms",
        TEST_SHUTDOWN_TIMEOUT_MS,
        "--startup-timeout-ms",
        TEST_STARTUP_TIMEOUT_MS,
        "--",
        &bare_name,
        &script.to_string_lossy(),
    ])
    .expect("parse bare command cli");
    let config = mcp_revolver::cli::ProxyConfig::from_cli_with_context(
        cli,
        tmp.path(),
        &ambient,
    )
    .expect("bare command config");
    assert!(config.relative_command.is_none());

    let mut client = TestClient::spawn(config, ambient);
    client.initialize_stateful(1).await;

    let (is_err, body) =
        call_restart(&mut client, 2, json!({ "directory": "../wt2" })).await;
    assert!(!is_err, "bare command switch failed: {body}");
    let info = call_echo_info(&mut client, 3).await;
    let live_pid = info["pid"].as_i64().expect("pid");
    assert!(canonical_eq(
        Path::new(info["cwd"].as_str().expect("cwd")),
        &wt2_dir
    ));

    // Duplicate `directory` JSON keys in raw frame must fail closed and leave
    // the live child untouched.
    let wt2_json = serde_json::to_string(&wt2_dir.to_string_lossy().as_ref())
        .expect("json string");
    let main_json =
        serde_json::to_string(&main_dir.to_string_lossy().as_ref())
            .expect("json string");
    let raw_dup = format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"restart_server","arguments":{{"directory":{main_json},"direct\u006fry":{wt2_json}}}}}}}"#
    );
    client.send_raw(&raw_dup).await;
    let (_, dup_resp) = client.recv_until_id(&json!(4)).await;
    assert!(
        dup_resp.get("error").is_some()
            || dup_resp["result"]["isError"] == json!(true),
        "duplicate directory key must be rejected: {dup_resp}"
    );
    let info_after = call_echo_info(&mut client, 5).await;
    assert_eq!(info_after["pid"].as_i64(), Some(live_pid));

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_cd_build_with_explicit_relative_command_and_missing_relative()
{
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let main_dir = workspace.join("main");
    let wt2_dir = workspace.join("wt2");
    let empty_dir = workspace.join("empty");
    fs::create_dir_all(main_dir.join("bin")).expect("mkdir main/bin");
    fs::create_dir_all(&wt2_dir).expect("mkdir wt2");
    fs::create_dir_all(&empty_dir).expect("mkdir empty");

    let main_state = tmp.path().join("main-state.json");
    let mut s_main = default_state();
    s_main["marker"] = json!("main-server");
    write_state(&main_state, &s_main);
    write_fake_mcp_server(&main_dir.join("bin"), "server", &main_state);

    // Pre-generate a template for wt2's binary in a staging location outside
    // wt2 so `--build-with` creates `./bin/server` inside the effective cwd.
    let staging = tmp.path().join("staging");
    fs::create_dir_all(&staging).expect("mkdir staging");
    let wt2_state = tmp.path().join("wt2-state.json");
    let mut s_wt2 = default_state();
    s_wt2["marker"] = json!("wt2-built-server");
    write_state(&wt2_state, &s_wt2);
    let staged_wt2_bin = write_fake_mcp_server(&staging, "server", &wt2_state);

    let build_cmd = format!(
        "mkdir -p ./bin && cp '{}' ./bin/server && chmod 755 ./bin/server",
        staged_wt2_bin.display()
    );
    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--cd-constraint",
            &workspace.to_string_lossy(),
            "--build-with",
            &build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            "./bin/server",
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(config, ambient.clone());
    client.initialize_stateful(1).await;

    let info0 = call_echo_info(&mut client, 2).await;
    assert_eq!(info0["marker"], "main-server");

    assert!(!wt2_dir.join("bin").join("server").exists());
    let (is_err, body) =
        call_restart(&mut client, 3, json!({ "directory": "../wt2" })).await;
    assert!(!is_err, "build + relative command switch failed: {body}");
    assert_eq!(body["build"]["ran"], true);
    assert_eq!(body["build"]["exitCode"], 0);
    assert!(canonical_eq(
        Path::new(body["directory"].as_str().expect("directory")),
        &wt2_dir
    ));

    let info1 = call_echo_info(&mut client, 4).await;
    assert_eq!(info1["marker"], "wt2-built-server");
    assert!(canonical_eq(
        Path::new(info1["cwd"].as_str().expect("cwd")),
        &wt2_dir
    ));
    assert_eq!(client.shutdown().await, ProxyExitCode::OK);

    // Without `--build-with`, switching to `../empty` where `./bin/server` is
    // absent must fail pre-teardown validation and keep the live child intact.
    let no_build_cfg = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--allow-cd",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            "./bin/server",
        ],
        tmp.path(),
        &ambient,
    );
    let mut client2 = TestClient::spawn(no_build_cfg, ambient);
    client2.initialize_stateful(1).await;
    let live0 = call_echo_info(&mut client2, 2).await;
    let pid0 = live0["pid"].as_i64().expect("pid");

    let (is_err, missing_body) =
        call_restart(&mut client2, 3, json!({ "directory": "../empty" }))
            .await;
    assert!(is_err, "missing relative command must fail: {missing_body}");
    assert_eq!(missing_body["phase"], "validation");
    assert_eq!(missing_body["backend"]["restarted"], false);
    assert_eq!(missing_body["backend"]["running"], true);

    let live1 = call_echo_info(&mut client2, 4).await;
    assert_eq!(live1["pid"].as_i64(), Some(pid0));
    assert_eq!(client2.shutdown().await, ProxyExitCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_cd_invalidated_startup_relative_command_three_arms_preserve_live_pid()
 {
    let tmp = TempDir::new().expect("tempdir");
    let main_dir = tmp.path().join("main");
    fs::create_dir_all(main_dir.join("bin")).expect("mkdir main/bin");

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let server_bin =
        write_fake_mcp_server(&main_dir.join("bin"), "server", &state_file);
    let build_log = tmp.path().join("build-count.log");
    let build_cmd = format!(
        "rm -f ./bin/server && printf 'built\\n' >> '{}'",
        build_log.display()
    );

    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--allow-cd",
            "--build-with",
            &build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            "./bin/server",
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(config, ambient);
    client.initialize_stateful(1).await;

    let initial = call_echo_info(&mut client, 2).await;
    let live_pid = initial["pid"].as_i64().expect("initial pid");

    let main_str = main_dir.to_string_lossy().into_owned();
    let arms = [
        ("omitted", json!({})),
        ("null", json!({ "directory": null })),
        ("explicit_startup", json!({ "directory": main_str })),
    ];

    let mut next_id = 10;
    for (idx, (label, args)) in arms.into_iter().enumerate() {
        // Restore a valid `./bin/server` before each arm so each arm proves
        // `--build-with` genuinely ran, invalidated the binary, and post-build
        // preflight stopped the restart before tearing down the live child.
        write_fake_mcp_server(&main_dir.join("bin"), "server", &state_file);
        assert!(
            server_bin.exists(),
            "restored server binary for arm {label}"
        );

        let (is_err, body) = call_restart(&mut client, next_id, args).await;
        next_id += 1;
        assert!(is_err, "arm {label} must fail preflight: {body}");
        assert_eq!(body["phase"], "validation", "arm {label} phase");
        assert_eq!(body["build"]["ran"], true, "arm {label} build.ran");
        assert_eq!(body["build"]["exitCode"], 0, "arm {label} build.exitCode");
        assert_eq!(
            body["backend"]["restarted"], false,
            "arm {label} backend.restarted"
        );
        assert_eq!(
            body["backend"]["running"], true,
            "arm {label} backend.running"
        );
        assert!(
            !server_bin.exists(),
            "arm {label}: build should have removed ./bin/server"
        );
        let log_lines = fs::read_to_string(&build_log)
            .expect("read build log")
            .lines()
            .count();
        assert_eq!(log_lines, idx + 1, "arm {label} build invocation count");

        let still_live = call_echo_info(&mut client, next_id).await;
        next_id += 1;
        assert_eq!(
            still_live["pid"].as_i64(),
            Some(live_pid),
            "arm {label} must preserve exact live PID"
        );
    }

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_native_runtime_cd_runs_cmd_build_and_child_in_target_directory()
 {
    let tmp = TempDir::new().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let main_dir = workspace.join("main");
    let wt2_dir = workspace.join("wt2");
    fs::create_dir_all(&main_dir).expect("mkdir main");
    fs::create_dir_all(&wt2_dir).expect("mkdir wt2");

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);

    let ambient = current_ambient_env();
    let config = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--cd-constraint",
            &workspace.to_string_lossy(),
            "--build-with",
            "cd > build_cwd.txt",
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            &script.to_string_lossy(),
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(config, ambient);
    client.initialize_stateful(1).await;

    // Switch to `..\wt2`: prove BOTH `cmd.exe` (`build_cwd.txt`) AND the
    // spawned Python child actually executed inside `wt2` (not `%SystemRoot%`).
    let (is_err, body) =
        call_restart(&mut client, 2, json!({ "directory": r"..\wt2" })).await;
    assert!(!is_err, "Windows runtime cd failed: {body}");
    assert_eq!(body["build"]["ran"], true);
    assert_eq!(body["build"]["exitCode"], 0);
    assert!(canonical_eq(
        Path::new(body["directory"].as_str().expect("echoed directory")),
        &wt2_dir
    ));

    let wt2_marker = wt2_dir.join("build_cwd.txt");
    let build_cwd_text = fs::read_to_string(&wt2_marker)
        .expect("cmd.exe should write build_cwd.txt inside wt2");
    assert!(
        canonical_eq(Path::new(build_cwd_text.trim()), &wt2_dir),
        "cmd.exe reported cwd {:?}, expected {:?}",
        build_cwd_text.trim(),
        wt2_dir
    );

    let info = call_echo_info(&mut client, 3).await;
    assert!(canonical_eq(
        Path::new(info["cwd"].as_str().expect("child cwd")),
        &wt2_dir
    ));

    // Omitting `directory` reverts both `cmd.exe` and child back to `main`.
    let (is_err, revert_body) = call_restart(&mut client, 4, json!({})).await;
    assert!(!is_err, "Windows stateless revert failed: {revert_body}");
    let main_marker = main_dir.join("build_cwd.txt");
    let main_build_cwd = fs::read_to_string(&main_marker)
        .expect("cmd.exe should write build_cwd.txt inside main");
    assert!(canonical_eq(Path::new(main_build_cwd.trim()), &main_dir));
    let info_main = call_echo_info(&mut client, 5).await;
    assert!(canonical_eq(
        Path::new(info_main["cwd"].as_str().expect("child cwd")),
        &main_dir
    ));

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_native_overlong_build_cwd_fails_closed_at_startup_and_runtime()
 {
    let tmp = TempDir::new().expect("tempdir");
    let main_dir = tmp.path().join("main");
    fs::create_dir_all(&main_dir).expect("mkdir main");

    // Create an existing nested directory whose standard drive path length
    // reaches >= 248 UTF-16 code units, using verbatim `\\?\` creation so it
    // succeeds regardless of host `LongPathsEnabled` policy.
    let canonical_tmp = fs::canonicalize(tmp.path()).expect("canon tmp");
    let mut overlong: PathBuf = canonical_tmp.clone();
    let mut depth = 0usize;
    while overlong
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .encode_utf16()
        .count()
        < 260
    {
        depth += 1;
        overlong.push(format!("longsegment_{depth:02}_0123456789abcdef"));
    }
    fs::create_dir_all(&overlong).expect("create verbatim overlong directory");
    let canonical_overlong =
        fs::canonicalize(&overlong).expect("canon overlong");
    let overlong_str = canonical_overlong.to_string_lossy().into_owned();

    let state_file = tmp.path().join("state.json");
    write_state(&state_file, &default_state());
    let script = write_fake_mcp_server(tmp.path(), "fake-mcp.py", &state_file);
    let py = find_python3();
    let marker = tmp.path().join("overlong-cmd-ran.txt");
    let build_cmd = format!("echo ran>\"{}\"", marker.display());
    let ambient = current_ambient_env();

    // 1. Startup with `--build-with` and overlong `-C` MUST fail closed.
    let startup_cli = mcp_revolver::cli::parse_cli_args([
        "mcp-revolver",
        "-C",
        &overlong_str,
        "--build-with",
        &build_cmd,
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ])
    .expect("parse startup cli");
    let startup_err = mcp_revolver::cli::ProxyConfig::from_cli_with_context(
        startup_cli,
        tmp.path(),
        &ambient,
    )
    .expect_err("overlong startup cwd with --build-with must fail closed");
    assert!(
        matches!(
            startup_err,
            mcp_revolver::error::RevolverError::InvalidWorkingDirectory { .. }
        ),
        "expected InvalidWorkingDirectory, got: {startup_err}"
    );
    assert!(
        startup_err.to_string().contains("cmd.exe"),
        "expected cmd.exe refusal diagnostic, got: {startup_err}"
    );
    assert!(
        !marker.exists(),
        "cmd.exe must never run on startup refusal"
    );

    // 2. Without `--build-with`, native PE child cwd retains verbatim path.
    let no_build_cli = mcp_revolver::cli::parse_cli_args([
        "mcp-revolver",
        "-C",
        &overlong_str,
        "--",
        &py.to_string_lossy(),
        &script.to_string_lossy(),
    ])
    .expect("parse no-build cli");
    let no_build_cfg = mcp_revolver::cli::ProxyConfig::from_cli_with_context(
        no_build_cli,
        tmp.path(),
        &ambient,
    )
    .expect("native child without --build-with should accept verbatim cwd");
    assert_eq!(no_build_cfg.cwd, canonical_overlong);

    // 3. Runtime `restart_server` with overlong `directory` when `--build-with`
    //    is configured MUST fail closed in `validation` before launching
    //    `cmd.exe` and without stopping the live child.
    let runtime_cfg = build_config(
        &[
            "mcp-revolver",
            "-C",
            &main_dir.to_string_lossy(),
            "--allow-cd",
            "--build-with",
            &build_cmd,
            "--shutdown-timeout-ms",
            TEST_SHUTDOWN_TIMEOUT_MS,
            "--startup-timeout-ms",
            TEST_STARTUP_TIMEOUT_MS,
            "--",
            &script.to_string_lossy(),
        ],
        tmp.path(),
        &ambient,
    );
    let mut client = TestClient::spawn(runtime_cfg, ambient);
    client.initialize_stateful(1).await;

    let before = call_echo_info(&mut client, 2).await;
    let live_pid = before["pid"].as_i64().expect("live pid");

    let (is_err, body) =
        call_restart(&mut client, 3, json!({ "directory": overlong_str }))
            .await;
    assert!(
        is_err,
        "overlong runtime build cwd must fail closed: {body}"
    );
    assert_eq!(body["phase"], "validation");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("cmd.exe"),
        "expected cmd.exe refusal error, got: {body}"
    );
    assert_eq!(body["backend"]["restarted"], false);
    assert_eq!(body["backend"]["running"], true);
    assert!(
        !marker.exists(),
        "cmd.exe must not run when runtime build cwd is unsupported"
    );

    let after = call_echo_info(&mut client, 4).await;
    assert_eq!(
        after["pid"].as_i64(),
        Some(live_pid),
        "live child PID must remain unchanged after overlong build cwd refusal"
    );

    assert_eq!(client.shutdown().await, ProxyExitCode::OK);

    // Explicitly clean up the deep verbatim tree so TempDir teardown is clean.
    let mut cur = canonical_overlong;
    while cur != canonical_tmp {
        let _ = fs::remove_dir(&cur);
        if !cur.pop() {
            break;
        }
    }
}
