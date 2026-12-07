//! Shared hermetic fake MCP server fixture and async duplex test harness.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mcp_revolver::cli::{ProxyConfig, parse_cli_args};
use mcp_revolver::proxy::{
    ProxyExitCode, ProxyRuntime, ProxySession, SystemProxyRuntime,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Locates an absolute Python interpreter path (`python3` on Unix,
/// `python.exe` on Windows) so generated fixture scripts work cleanly across
/// platforms even when `--clear-environment` empties `PATH`.
pub fn find_python3() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for name in ["python.exe", "python3.exe"] {
                    let candidate = dir.join(name);
                    if candidate.is_file()
                        && fs::metadata(&candidate)
                            .is_ok_and(|meta| meta.len() > 0)
                    {
                        return candidate;
                    }
                }
            }
        }
        PathBuf::from("python.exe")
    }
    #[cfg(not(windows))]
    {
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("python3");
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        PathBuf::from("/usr/bin/python3")
    }
}

/// Writes an executable fake stdio MCP server script configured by a JSON
/// state file (`state_file`), returning the script path.
pub fn write_fake_mcp_server(
    dir: &Path,
    name: &str,
    state_file: &Path,
) -> PathBuf {
    let py = find_python3();
    let script_path = dir.join(name);
    let escaped_state =
        serde_json::to_string(&state_file.to_string_lossy().as_ref())
            .expect("escape state file path");
    let body = format!(
        "#!{}\n{}",
        py.display(),
        FAKE_MCP_SERVER_PY.replace("\"__STATE_FILE__\"", &escaped_state)
    );
    fs::write(&script_path, body).expect("write fake MCP script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path)
            .expect("script metadata")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod +x script");
    }
    script_path
}

/// Writes a JSON behavior configuration file read by the fake MCP server.
pub fn write_state(path: &Path, state: &Value) {
    let tmp = path.with_extension("json.tmp");
    fs::write(
        &tmp,
        serde_json::to_vec_pretty(state).expect("serialize state"),
    )
    .expect("write tmp state");
    fs::rename(&tmp, path).expect("atomic rename state");
}

/// Default valid state for a responsive stateful/stateless fake MCP server.
pub fn default_state() -> Value {
    json!({
        "mode": "normal",
        "protocolVersion": "2025-03-26",
        "supportedVersions": ["2026-07-28", "2026-03-01"],
        "serverInfo": { "name": "fake-mcp", "version": "1.0.0" },
        "capabilities": {
            "tools": {},
            "resources": { "subscribe": true }
        },
        "pages": [["echo_info", "alpha"]],
        "cursorCycle": false,
        "midScanListChanged": false,
        "marker": "default"
    })
}

/// Builds a [`ProxyConfig`] from CLI argument slices against `base_cwd` and
/// `ambient_env`.
///
/// On Windows, when the command after `--` points to a generated fake MCP
/// Python script (not ending in `.exe`), automatically prepends the native
/// `python.exe` interpreter so PE-only launching exercises the same fixture.
pub fn build_config(
    args: &[&str],
    base_cwd: &Path,
    ambient_env: &BTreeMap<String, String>,
) -> ProxyConfig {
    #[cfg(windows)]
    let owned_args: Vec<String> = {
        let mut vec: Vec<String> =
            args.iter().map(|s| (*s).to_string()).collect();
        if let Some(sep_pos) = vec.iter().position(|a| a == "--")
            && let Some(cmd) = vec.get(sep_pos + 1)
            && !Path::new(cmd)
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            && Path::new(cmd).is_file()
        {
            let py = find_python3().to_string_lossy().into_owned();
            vec.insert(sep_pos + 1, py);
        }
        vec
    };
    #[cfg(windows)]
    let cli = parse_cli_args(owned_args).expect("parse test CLI args");
    #[cfg(not(windows))]
    let cli = parse_cli_args(args).expect("parse test CLI args");
    ProxyConfig::from_cli_with_context(cli, base_cwd, ambient_env)
        .expect("validate test ProxyConfig")
}

/// Generous per-frame and shutdown-wait timeout for integration test clients
/// (wider on Windows to absorb cold `python.exe` startup/Defender scanning on
/// freshly provisioned CI runners without slowing passing tests).
pub const TEST_IO_TIMEOUT: Duration = if cfg!(windows) {
    Duration::from_secs(25)
} else {
    Duration::from_secs(10)
};

/// Default `--shutdown-timeout-ms` budget for integration tests (wider on
/// Windows so the 20% reserved post-`TerminateJobObject` confirmation floor
/// has headroom under CI VM contention while clean EOF exits stay immediate).
pub const TEST_SHUTDOWN_TIMEOUT_MS: &str =
    if cfg!(windows) { "2000" } else { "500" };

/// Default `--startup-timeout-ms` budget for normal readiness integration
/// tests (wider on Windows to absorb cold `python.exe` launches).
pub const TEST_STARTUP_TIMEOUT_MS: &str =
    if cfg!(windows) { "15000" } else { "5000" };

/// Async in-process MCP client attached to a [`ProxySession`] over duplex
/// pipes.
pub struct TestClient {
    writer: tokio::io::WriteHalf<DuplexStream>,
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    shutdown_tx: watch::Sender<bool>,
    session_task: JoinHandle<ProxyExitCode>,
}

impl TestClient {
    /// Launches a production [`ProxySession`] over duplex streams.
    pub fn spawn(
        config: ProxyConfig,
        ambient_env: BTreeMap<String, String>,
    ) -> Self {
        Self::spawn_with_runtime(
            config,
            ambient_env,
            Arc::new(SystemProxyRuntime),
        )
    }

    /// Launches a [`ProxySession`] backed by a custom [`ProxyRuntime`] seam.
    pub fn spawn_with_runtime<R: ProxyRuntime + 'static>(
        config: ProxyConfig,
        ambient_env: BTreeMap<String, String>,
        runtime: Arc<R>,
    ) -> Self {
        let (client_to_proxy, proxy_stdin) = tokio::io::duplex(256 * 1024);
        let (proxy_stdout, proxy_to_client) = tokio::io::duplex(256 * 1024);
        let (_, writer) = tokio::io::split(client_to_proxy);
        let (reader, _) = tokio::io::split(proxy_to_client);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let session = ProxySession::with_runtime(config, ambient_env, runtime);
        let session_task = tokio::spawn(async move {
            session
                .run(BufReader::new(proxy_stdin), proxy_stdout, shutdown_rx)
                .await
        });

        Self {
            writer,
            reader: BufReader::new(reader),
            shutdown_tx,
            session_task,
        }
    }

    /// Sends one newline-delimited JSON-RPC frame to proxy stdin.
    pub async fn send(&mut self, msg: &Value) {
        let mut bytes = serde_json::to_vec(msg).expect("encode json");
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await.expect("write frame");
        self.writer.flush().await.expect("flush frame");
    }

    /// Sends one raw newline-delimited JSON line verbatim to proxy stdin (for
    /// testing raw-frame duplicate JSON keys and escape sequences).
    pub async fn send_raw(&mut self, raw_line: &str) {
        let mut bytes = raw_line.as_bytes().to_vec();
        bytes.push(b'\n');
        self.writer
            .write_all(&bytes)
            .await
            .expect("write raw frame");
        self.writer.flush().await.expect("flush raw frame");
    }

    /// Reads one JSON-RPC frame from proxy stdout under a generous timeout.
    pub async fn recv(&mut self) -> Value {
        self.recv_timeout(TEST_IO_TIMEOUT)
            .await
            .expect("expected JSON-RPC frame before timeout")
    }

    /// Reads one JSON-RPC frame with an explicit timeout.
    pub async fn recv_timeout(&mut self, timeout: Duration) -> Option<Value> {
        let mut line = String::new();
        match tokio::time::timeout(timeout, self.reader.read_line(&mut line))
            .await
        {
            Ok(Ok(0)) | Err(_) => None,
            Ok(Ok(_)) => Some(
                serde_json::from_str(&line).expect("valid JSON on stdout"),
            ),
            Ok(Err(err)) => panic!("stdout read error: {err}"),
        }
    }

    /// Reads frames until a response matching `target_id` arrives, returning
    /// `(preceding_frames, matching_response)`.
    pub async fn recv_until_id(
        &mut self,
        target_id: &Value,
    ) -> (Vec<Value>, Value) {
        let mut others = Vec::new();
        loop {
            let msg = self.recv().await;
            if msg.get("id") == Some(target_id) && msg.get("method").is_none()
            {
                return (others, msg);
            }
            others.push(msg);
        }
    }

    /// Performs a standard stateful `initialize` + `notifications/initialized`
    /// handshake, returning the `initialize` response.
    pub async fn initialize_stateful(&mut self, id: i64) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1" }
            }
        }))
        .await;
        let (_, resp) = self.recv_until_id(&json!(id)).await;
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .await;
        resp
    }

    /// Triggers proxy shutdown via the watch signal and returns the exit code.
    pub async fn shutdown(self) -> ProxyExitCode {
        let _ = self.shutdown_tx.send(true);
        drop(self.writer);
        tokio::time::timeout(TEST_IO_TIMEOUT, self.session_task)
            .await
            .expect("session task timed out on shutdown")
            .expect("session task panicked")
    }

    /// Closes upstream stdin (EOF) and waits for the session exit code.
    pub async fn close_eof(self) -> ProxyExitCode {
        drop(self.writer);
        tokio::time::timeout(TEST_IO_TIMEOUT, self.session_task)
            .await
            .expect("session task timed out on EOF")
            .expect("session task panicked")
    }
}

/// Parses an MCP `tools/call` text-JSON response into `(is_error, json_body)`.
pub fn parse_tool_result(resp: &Value) -> (bool, Value) {
    let result = resp.get("result").expect("tools/call missing result");
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .expect("tools/call missing text content");
    let parsed: Value =
        serde_json::from_str(text).expect("tool content is JSON");
    (is_error, parsed)
}

/// Returns the ambient process environment as a `BTreeMap` without panicking
/// on non-UTF-8 entries.
pub fn current_ambient_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            Some((k.into_string().ok()?, v.into_string().ok()?))
        })
        .collect()
}

const FAKE_MCP_SERVER_PY: &str = r#"
import json
import os
import signal
import subprocess
import sys
import time

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8")

STATE_FILE = "__STATE_FILE__"

def load_state():
    try:
        with open(STATE_FILE, "r", encoding="utf-8") as fh:
            return json.load(fh)
    except Exception:
        return {}

state = load_state()
mode = state.get("mode", "normal")

if mode == "ignore_sigterm" and hasattr(signal, "SIGTERM") and os.name != "nt":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)

pid_out = state.get("pidFile")
if pid_out:
    with open(pid_out, "w", encoding="utf-8") as fh:
        fh.write(str(os.getpid()))

if mode == "never_read_stdin":
    time.sleep(30)
    sys.exit(0)

if mode == "flood_stdout":
    pad = "x" * 1024
    for i in range(400):
        sys.stdout.write(
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"seq": i, "pad": pad},
                },
                separators=(",", ":"),
            )
            + "\n"
        )
        sys.stdout.flush()
    time.sleep(30)
    sys.exit(0)

if mode == "leader_exits_grandchild":
    pid_file = state.get("grandchildPidFile")
    p = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(30)"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if pid_file:
        with open(pid_file, "w", encoding="utf-8") as fh:
            fh.write(str(p.pid))

def emit(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

init_params = None
initialized_received = False
discover_count = 0
tools_list_log = []
dynamic_collision = False
mid_scan_triggered = False
stderr_msg = state.get("startupStderr")
if stderr_msg:
    sys.stderr.write(stderr_msg + "\n")
    sys.stderr.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "notifications/initialized":
        initialized_received = True
        continue

    if method == "notifications/flood_stderr":
        sys.stderr.write("E" * (80 * 1024) + "\n")
        sys.stderr.flush()
        continue

    if method == "server/discover":
        discover_count += 1
        if mode == "crash_on_discover":
            sys.exit(1)
        if mode == "discover_not_found":
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "Method not found"},
            })
            continue
        emit({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "supportedVersions": state.get(
                    "supportedVersions", ["2026-07-28"]
                ),
                "serverInfo": state.get(
                    "serverInfo", {"name": "fake-mcp", "version": "1.0.0"}
                ),
                "capabilities": state.get("capabilities", {"tools": {}}),
            },
        })
        continue

    if method == "initialize":
        if mode == "hang_on_init":
            time.sleep(60)
            continue
        init_params = params
        emit({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": state.get("protocolVersion", "2025-03-26"),
                "serverInfo": state.get(
                    "serverInfo", {"name": "fake-mcp", "version": "1.0.0"}
                ),
                "capabilities": state.get("capabilities", {"tools": {}}),
            },
        })
        continue

    if method == "tools/list":
        meta = params.get("_meta")
        tools_list_log.append({
            "cursor": params.get("cursor"),
            "meta": meta,
            "isInternal": isinstance(req_id, str)
            and req_id.startswith("__mcp_revolver_"),
        })
        if state.get("strictStatelessMeta"):
            missing = []
            ver = (
                meta.get("io.modelcontextprotocol/protocolVersion")
                if isinstance(meta, dict)
                else None
            )
            caps = (
                meta.get("io.modelcontextprotocol/clientCapabilities")
                if isinstance(meta, dict)
                else None
            )
            supported = state.get("supportedVersions", [])
            if not isinstance(ver, str) or not ver or (
                supported and ver not in supported
            ):
                missing.append("io.modelcontextprotocol/protocolVersion")
            if not isinstance(caps, dict):
                missing.append("io.modelcontextprotocol/clientCapabilities")
            if missing:
                emit({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32602,
                        "message": "request _meta is missing or has malformed required fields: "
                        + ", ".join(missing),
                    },
                })
                continue
        pages = state.get("pages", [["echo_info"]])
        if dynamic_collision:
            pages = [["echo_info", state.get("collisionName", "restart_server")]]
        cursor = params.get("cursor")
        if state.get("cursorCycle"):
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "tools": [{"name": "alpha", "inputSchema": {"type": "object"}}],
                    "nextCursor": "loop-cursor",
                },
            })
            continue
        idx = 0
        if cursor is not None:
            try:
                idx = int(str(cursor).lstrip("p"))
            except ValueError:
                idx = 0
        page_names = pages[idx] if idx < len(pages) else []
        res = {
            "tools": [
                {"name": n, "inputSchema": {"type": "object"}}
                for n in page_names
            ]
        }
        if idx + 1 < len(pages):
            res["nextCursor"] = f"p{idx + 1}"
        emit({"jsonrpc": "2.0", "id": req_id, "result": res})
        if (
            idx == 0
            and state.get("midScanListChanged")
            and not mid_scan_triggered
        ):
            mid_scan_triggered = True
            dynamic_collision = True
            emit({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            })
        continue

    if method == "tools/call":
        if state.get("strictStatelessMeta"):
            meta = params.get("_meta")
            missing = []
            ver = (
                meta.get("io.modelcontextprotocol/protocolVersion")
                if isinstance(meta, dict)
                else None
            )
            caps = (
                meta.get("io.modelcontextprotocol/clientCapabilities")
                if isinstance(meta, dict)
                else None
            )
            supported = state.get("supportedVersions", [])
            if not isinstance(ver, str) or not ver or (
                supported and ver not in supported
            ):
                missing.append("io.modelcontextprotocol/protocolVersion")
            if not isinstance(caps, dict):
                missing.append("io.modelcontextprotocol/clientCapabilities")
            if missing:
                emit({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32602,
                        "message": "request _meta is missing or has malformed required fields: "
                        + ", ".join(missing),
                    },
                })
                continue
        name = params.get("name")
        if name == "echo_info":
            payload = {
                "pid": os.getpid(),
                "argv": sys.argv[1:],
                "env": dict(os.environ),
                "cwd": os.getcwd(),
                "initParams": init_params,
                "initializedReceived": initialized_received,
                "discoverCount": discover_count,
                "toolsListLog": tools_list_log,
                "marker": state.get("marker", "default"),
            }
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps(payload)}],
                    "isError": False,
                },
            })
            continue
        if name == "trigger_collision_notification":
            dynamic_collision = True
            emit({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
            })
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps({"ok": True})}],
                    "isError": False,
                },
            })
            continue
        if name == "reply_then_crash":
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps({"replied": True})}],
                    "isError": False,
                },
            })
            sys.exit(1)
        if name == "hang_forever":
            continue
        if name == "exit_immediately":
            sys.exit(0)
        if name == "emit_oversized":
            huge = "A" * (16 * 1024 * 1024 + 1024)
            emit({"jsonrpc": "2.0", "id": req_id, "result": {"blob": huge}})
            continue
        if name == "ask_client_roots":
            emit({
                "jsonrpc": "2.0",
                "id": "srv-roots-1",
                "method": "roots/list",
                "params": {},
            })
            reply_line = sys.stdin.readline()
            reply = json.loads(reply_line)
            emit({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps({"rootsReply": reply})}],
                    "isError": False,
                },
            })
            continue

    if req_id is not None:
        emit({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "echoMethod": method,
                "echoParams": params,
            },
        })

if mode == "ignore_stdin_eof":
    time.sleep(30)
"#;
