//! Raw JSON-RPC 2.0 newline-delimited framing, message classification,
//! capability augmentation/compatibility, and restart tool builders.

mod intake;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub use self::intake::{ParsedClientFrame, parse_client_frame};
use crate::error::{Result, RevolverError};

/// Maximum permitted JSON-RPC frame size in bytes (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Bounded capacity for internal frame channels.
pub const CHANNEL_CAPACITY: usize = 256;

/// Maximum concurrent pending client-to-child requests.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 1024;

/// Maximum pages followed during internal paginated `tools/list` scans.
pub const MAX_TOOL_PAGES: usize = 64;

/// Maximum total tools accumulated during internal paginated `tools/list`.
pub const MAX_TOOLS: usize = 4096;

/// Standard JSON-RPC method-not-found error code.
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;

/// Standard JSON-RPC invalid-params error code.
pub const ERR_INVALID_PARAMS: i64 = -32602;

/// Standard JSON-RPC internal-error code.
pub const ERR_INTERNAL: i64 = -32603;

/// Implementation-defined JSON-RPC server error code for proxy lifecycle errors.
pub const ERR_SERVER: i64 = -32000;

/// MCP JSON-RPC error code for `UnsupportedProtocolVersionError` (`2026-07-28`+).
pub const ERR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// MCP notification method for tool list changes.
pub const NOTIFY_TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";

/// MCP notification method for resource list changes.
pub const NOTIFY_RESOURCES_LIST_CHANGED: &str =
    "notifications/resources/list_changed";

/// MCP notification method for prompt list changes.
pub const NOTIFY_PROMPTS_LIST_CHANGED: &str =
    "notifications/prompts/list_changed";

/// Outcome of reading a single newline-delimited line under a hard byte cap.
#[derive(Debug, PartialEq, Eq)]
pub enum BoundedLine {
    /// Clean end-of-file with no partial bytes remaining.
    Eof,
    /// Complete UTF-8 line (newline stripped) within the byte cap.
    Line(String),
    /// Line exceeded the maximum permitted byte size.
    Oversized,
}

/// Reads one newline-delimited UTF-8 line without buffering more than
/// `max_bytes`.
///
/// # Errors
///
/// Returns `io::Error` if the underlying stream fails or yields invalid UTF-8.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            let text = String::from_utf8(buf).map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, err)
            })?;
            return Ok(BoundedLine::Line(trim_line_ending(text)));
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos + 1 > max_bytes {
                reader.consume(pos + 1);
                return Ok(BoundedLine::Oversized);
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            let text = String::from_utf8(buf).map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, err)
            })?;
            return Ok(BoundedLine::Line(trim_line_ending(text)));
        }
        if buf.len() + available.len() > max_bytes {
            let to_consume = available.len();
            reader.consume(to_consume);
            return Ok(BoundedLine::Oversized);
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}

fn trim_line_ending(mut line: String) -> String {
    if line.ends_with('\r') {
        line.pop();
    }
    line
}

/// Parses a single JSON-RPC frame line into a [`serde_json::Value`].
///
/// # Errors
///
/// Returns [`RevolverError::Protocol`] if the line is not valid JSON.
pub fn parse_frame(line: &str) -> Result<Value> {
    serde_json::from_str(line)
        .map_err(|err| RevolverError::Protocol(format!("invalid JSON: {err}")))
}

/// Serializes a JSON-RPC frame to compact single-line UTF-8 with trailing `\n`.
///
/// # Errors
///
/// Returns [`RevolverError::Protocol`] if serialization fails or exceeds
/// [`MAX_FRAME_BYTES`].
pub fn encode_frame(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(|err| {
        RevolverError::Protocol(format!("JSON encode failed: {err}"))
    })?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(RevolverError::Protocol(format!(
            "encoded frame size {} exceeds {MAX_FRAME_BYTES} bytes",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Canonical map key for JSON-RPC request IDs preserving string/number
/// type distinction.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RequestIdKey {
    /// JSON string ID.
    String(String),
    /// JSON numeric ID (canonical JSON representation).
    Number(String),
    /// JSON `null` ID.
    Null,
}

impl RequestIdKey {
    /// Converts a JSON-RPC `id` value into a canonical key, if valid.
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::String(s) => Some(Self::String(s.clone())),
            Value::Number(n) => Some(Self::Number(n.to_string())),
            Value::Null => Some(Self::Null),
            _ => None,
        }
    }
}

/// Allocates proxy-internal JSON-RPC request IDs guaranteed disjoint from all
/// currently active client request IDs.
#[derive(Debug, Default)]
pub struct InternalIdAllocator {
    next_seq: u64,
}

impl InternalIdAllocator {
    /// Creates a new internal request ID allocator.
    #[must_use]
    pub const fn new() -> Self {
        Self { next_seq: 1 }
    }

    /// Allocates the next internal string ID disjoint from `active_client_ids`.
    pub fn allocate(
        &mut self,
        active_client_ids: &HashSet<RequestIdKey>,
    ) -> (RequestIdKey, Value) {
        loop {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            let raw = format!("__mcp_revolver_internal_{seq}");
            let key = RequestIdKey::String(raw.clone());
            if !active_client_ids.contains(&key) {
                return (key, Value::String(raw));
            }
        }
    }
}

/// Classification of an inbound JSON-RPC message from the upstream client.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessageKind {
    /// SEP-2575 `server/discover` request.
    Discover {
        /// Request identifier.
        id: Value,
    },
    /// Legacy MCP `initialize` request.
    Initialize {
        /// Request identifier.
        id: Value,
        /// Exact `params` object (or empty object if omitted).
        params: Value,
    },
    /// Legacy MCP `notifications/initialized` notification.
    InitializedNotification,
    /// `tools/list` request, tracking whether a non-null pagination cursor was
    /// provided.
    ToolsList {
        /// Request identifier.
        id: Value,
        /// `true` when `params.cursor` is present and not `null`.
        has_cursor: bool,
    },
    /// `tools/call` request.
    ToolsCall {
        /// Request identifier.
        id: Value,
        /// Target tool name.
        tool_name: String,
        /// Tool `arguments` object (defaults to empty JSON object).
        arguments: Value,
    },
    /// Any other client-to-server request carrying both `method` and `id`.
    Request {
        /// Request identifier.
        id: Value,
        /// JSON-RPC method name.
        method: String,
    },
    /// Client-to-server notification (has `method`, no `id`).
    Notification {
        /// JSON-RPC method name.
        method: String,
    },
    /// Client response to a server-initiated request (has `id`, no `method`).
    Response {
        /// Response identifier matching the server-initiated request.
        id: Value,
    },
    /// Unrecognized JSON value forwarded verbatim.
    Raw,
}

/// Classifies an inbound JSON-RPC value arriving from the upstream client.
#[must_use]
pub fn classify_client_message(message: &Value) -> ClientMessageKind {
    let Some(obj) = message.as_object() else {
        return ClientMessageKind::Raw;
    };
    let id = obj.get("id").cloned();
    let method = obj.get("method").and_then(Value::as_str);
    match (method, id) {
        (Some("server/discover"), Some(id)) => {
            ClientMessageKind::Discover { id }
        },
        (Some("initialize"), Some(id)) => {
            let params =
                obj.get("params").cloned().unwrap_or_else(|| json!({}));
            ClientMessageKind::Initialize { id, params }
        },
        (Some("notifications/initialized"), None) => {
            ClientMessageKind::InitializedNotification
        },
        (Some("tools/list"), Some(id)) => {
            let has_cursor = obj
                .get("params")
                .and_then(Value::as_object)
                .and_then(|p| p.get("cursor"))
                .is_some_and(|c| !c.is_null());
            ClientMessageKind::ToolsList { id, has_cursor }
        },
        (Some("tools/call"), Some(id)) => {
            let params = obj.get("params").and_then(Value::as_object);
            let tool_name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = params
                .and_then(|p| p.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            ClientMessageKind::ToolsCall {
                id,
                tool_name,
                arguments,
            }
        },
        (Some(method), Some(id)) => ClientMessageKind::Request {
            id,
            method: method.to_string(),
        },
        (Some(method), None) => ClientMessageKind::Notification {
            method: method.to_string(),
        },
        (None, Some(id)) => ClientMessageKind::Response { id },
        (None, None) => ClientMessageKind::Raw,
    }
}

/// Classification of a JSON-RPC message arriving from the child server.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildMessageKind {
    /// Response to a client or internal request (has `id`, no `method`).
    Response {
        /// Response identifier.
        id: Value,
    },
    /// Child-originated `notifications/tools/list_changed` notification.
    ToolsListChangedNotification,
    /// Server-initiated request to the client (has both `method` and `id`).
    ServerRequest {
        /// Request identifier.
        id: Value,
        /// Method name.
        method: String,
    },
    /// Any other server-to-client notification.
    Notification {
        /// Method name.
        method: String,
    },
    /// Unrecognized JSON value forwarded verbatim.
    Raw,
}

/// Classifies an outbound JSON-RPC value arriving from the child server.
#[must_use]
pub fn classify_child_message(message: &Value) -> ChildMessageKind {
    let Some(obj) = message.as_object() else {
        return ChildMessageKind::Raw;
    };
    let id = obj.get("id").cloned();
    let method = obj.get("method").and_then(Value::as_str);
    match (method, id) {
        (None, Some(id)) => ChildMessageKind::Response { id },
        (Some(NOTIFY_TOOLS_LIST_CHANGED), None) => {
            ChildMessageKind::ToolsListChangedNotification
        },
        (Some(method), Some(id)) => ChildMessageKind::ServerRequest {
            id,
            method: method.to_string(),
        },
        (Some(method), None) => ChildMessageKind::Notification {
            method: method.to_string(),
        },
        (None, None) => ChildMessageKind::Raw,
    }
}

/// Augments an `initialize` or `server/discover` JSON-RPC response `result`
/// so `capabilities.tools.listChanged` is `true`, preserving `serverInfo` and
/// all other fields unchanged. Returns a clone of the effective capabilities
/// object.
#[must_use]
pub fn augment_response_capabilities(response: &mut Value) -> Option<Value> {
    let result = response.get_mut("result")?.as_object_mut()?;
    let caps_entry = result
        .entry("capabilities".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !caps_entry.is_object() {
        *caps_entry = Value::Object(Map::new());
    }
    let caps = caps_entry.as_object_mut()?;
    let tools_entry = caps
        .entry("tools".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !tools_entry.is_object() {
        *tools_entry = Value::Object(Map::new());
    }
    if let Some(tools_obj) = tools_entry.as_object_mut() {
        tools_obj.insert("listChanged".to_string(), Value::Bool(true));
    }
    Some(Value::Object(caps.clone()))
}

/// Extracts `result.protocolVersion` from an `initialize` response.
#[must_use]
pub fn extract_protocol_version(response: &Value) -> Option<String> {
    response
        .get("result")?
        .get("protocolVersion")?
        .as_str()
        .map(ToString::to_string)
}

/// Extracts the `result.supportedVersions` set from a `server/discover`
/// response.
#[must_use]
pub fn extract_supported_versions(
    response: &Value,
) -> Option<BTreeSet<String>> {
    let items = response
        .get("result")?
        .get("supportedVersions")?
        .as_array()?;
    let mut versions = BTreeSet::new();
    for item in items {
        versions.insert(item.as_str()?.to_string());
    }
    Some(versions)
}

/// Verifies that every version in `initial` is still present in `replacement`.
///
/// # Errors
///
/// Returns the sorted list of missing versions if any initially advertised
/// version was omitted.
pub fn verify_supported_versions_superset(
    initial: &BTreeSet<String>,
    replacement: &BTreeSet<String>,
) -> std::result::Result<(), Vec<String>> {
    let missing: Vec<String> = initial
        .iter()
        .filter(|v| !replacement.contains(*v))
        .cloned()
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// Verifies that `replacement` retains every top-level capability key and
/// enabled boolean sub-flag (`true`) previously advertised in `baseline`.
///
/// # Errors
///
/// Returns a human-readable description naming the first dropped or downgraded
/// capability.
pub fn verify_capabilities_compatible(
    baseline: &Value,
    replacement: &Value,
) -> std::result::Result<(), String> {
    let Some(base_obj) = baseline.as_object() else {
        return Ok(());
    };
    let Some(repl_obj) = replacement.as_object() else {
        return Err(
            "replacement capabilities is not a JSON object".to_string()
        );
    };
    verify_capability_subtree("", base_obj, repl_obj)
}

fn verify_capability_subtree(
    prefix: &str,
    base_obj: &Map<String, Value>,
    repl_obj: &Map<String, Value>,
) -> std::result::Result<(), String> {
    for (key, base_val) in base_obj {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let Some(repl_val) = repl_obj.get(key) else {
            return Err(format!("dropped advertised capability '{path}'"));
        };
        match (base_val, repl_val) {
            (Value::Bool(true), Value::Bool(true)) => {},
            (Value::Bool(true), _) => {
                return Err(format!(
                    "downgraded advertised capability '{path}' from true"
                ));
            },
            (Value::Object(base_sub), Value::Object(repl_sub)) => {
                verify_capability_subtree(&path, base_sub, repl_sub)?;
            },
            (Value::Object(_), _) => {
                return Err(format!(
                    "changed advertised capability '{path}' from object"
                ));
            },
            _ => {},
        }
    }
    Ok(())
}

/// Parsed page from a `tools/list` JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolsPage {
    /// Tool names declared on this page.
    pub names: Vec<String>,
    /// Optional opaque pagination cursor for the next page.
    pub next_cursor: Option<String>,
}

/// Extracts tool names and optional `nextCursor` from a `tools/list` response.
///
/// # Errors
///
/// Returns [`RevolverError::Protocol`] if the response is an error or malformed.
pub fn extract_tools_page(response: &Value) -> Result<ToolsPage> {
    if let Some(error) = response.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(RevolverError::Protocol(format!(
            "tools/list returned JSON-RPC error {code}: {msg}"
        )));
    }
    let result = response
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RevolverError::Protocol(
                "tools/list response missing 'result' object".to_string(),
            )
        })?;
    let tools =
        result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RevolverError::Protocol(
                    "tools/list result missing 'tools' array".to_string(),
                )
            })?;
    let mut names = Vec::with_capacity(tools.len());
    for tool in tools {
        let name =
            tool.get("name").and_then(Value::as_str).ok_or_else(|| {
                RevolverError::Protocol(
                    "tool entry missing string 'name'".to_string(),
                )
            })?;
        names.push(name.to_string());
    }
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    Ok(ToolsPage { names, next_cursor })
}

/// Reports whether a JSON-RPC response is a `-32601 Method not found` error.
#[must_use]
pub fn is_method_not_found_error(response: &Value) -> bool {
    response
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_i64)
        == Some(ERR_METHOD_NOT_FOUND)
}

/// Builds the injected restart MCP tool descriptor.
#[must_use]
pub fn build_restart_tool(
    tool_name: &str,
    allow_arguments: bool,
    allow_environment: bool,
    allow_directory: bool,
    raw_command: &str,
) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "reason".to_string(),
        json!({
            "type": "string",
            "description": "Optional reason for restarting the wrapped MCP server."
        }),
    );
    if allow_arguments {
        properties.insert(
            "arguments".to_string(),
            json!({
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional replacement argument vector for this launch only; omit to use startup defaults."
            }),
        );
    }
    if allow_environment {
        properties.insert(
            "environment".to_string(),
            json!({
                "type": "object",
                "additionalProperties": { "type": ["string", "null"] },
                "description": "Optional environment overrides (string assigns, null deletes) for this launch only; omit to use startup defaults."
            }),
        );
    }
    if allow_directory {
        properties.insert(
            "directory".to_string(),
            json!({
                "type": "string",
                "description": "Optional working directory (relative to startup working directory or absolute) for this build and launch only; omit to use the startup working directory."
            }),
        );
    }
    json!({
        "name": tool_name,
        "description": format!(
            "Restart the wrapped MCP server ({raw_command}) without dropping \
             the upstream client connection."
        ),
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        }
    })
}

/// Appends the injected restart tool onto a `tools/list` response, refusing
/// if a tool with the same name already exists.
///
/// # Errors
///
/// Returns [`RevolverError::Protocol`] if the response is malformed or
/// contains a colliding tool name.
pub fn inject_restart_tool(
    response: &mut Value,
    restart_tool: &Value,
    tool_name: &str,
) -> Result<()> {
    let tools = response
        .get_mut("result")
        .and_then(Value::as_object_mut)
        .and_then(|r| r.get_mut("tools"))
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            RevolverError::Protocol(
                "tools/list response missing 'result.tools' array".to_string(),
            )
        })?;
    if tools
        .iter()
        .any(|t| t.get("name").and_then(Value::as_str) == Some(tool_name))
    {
        return Err(RevolverError::Protocol(format!(
            "tool name collision: child server already exposes '{tool_name}'; \
             pass --tool-name <other> to avoid shadowing"
        )));
    }
    tools.push(restart_tool.clone());
    Ok(())
}

/// Parsed input parameters supplied to a `restart_server` tool invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestartToolInput {
    /// Optional human-readable reason for logging.
    pub reason: Option<String>,
    /// Optional replacement argument vector for this launch only.
    pub arguments: Option<Vec<String>>,
    /// Optional environment override/deletion map for this launch only.
    pub environment: Option<BTreeMap<String, Option<String>>>,
    /// Optional working directory override for this build and launch only.
    pub directory: Option<String>,
}

/// Parses and type-checks the `arguments` object of a `tools/call` targeting
/// the restart tool.
///
/// # Errors
///
/// Returns [`RevolverError::PolicyViolation`] if parameter types or unknown
/// fields are invalid.
pub fn parse_restart_tool_input(raw: &Value) -> Result<RestartToolInput> {
    if raw.is_null() {
        return Ok(RestartToolInput::default());
    }
    let Some(obj) = raw.as_object() else {
        return Err(RevolverError::PolicyViolation(
            "restart tool arguments must be a JSON object".to_string(),
        ));
    };
    let mut input = RestartToolInput::default();
    for (key, value) in obj {
        match key.as_str() {
            "reason" => {
                if !value.is_null() {
                    let text = value.as_str().ok_or_else(|| {
                        RevolverError::PolicyViolation(
                            "'reason' must be a string".to_string(),
                        )
                    })?;
                    input.reason = Some(text.to_string());
                }
            },
            "arguments" => {
                if !value.is_null() {
                    let arr = value.as_array().ok_or_else(|| {
                        RevolverError::PolicyViolation(
                            "'arguments' must be an array of strings"
                                .to_string(),
                        )
                    })?;
                    let mut parsed = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item.as_str().ok_or_else(|| {
                            RevolverError::PolicyViolation(
                                "every element of 'arguments' must be a string"
                                    .to_string(),
                            )
                        })?;
                        parsed.push(s.to_string());
                    }
                    input.arguments = Some(parsed);
                }
            },
            "environment" => {
                if !value.is_null() {
                    let env_obj = value.as_object().ok_or_else(|| {
                        RevolverError::PolicyViolation(
                            "'environment' must be a JSON object mapping \
                             variable names to strings or null"
                                .to_string(),
                        )
                    })?;
                    let mut map = BTreeMap::new();
                    for (env_k, env_v) in env_obj {
                        match env_v {
                            Value::String(s) => {
                                map.insert(env_k.clone(), Some(s.clone()));
                            },
                            Value::Null => {
                                map.insert(env_k.clone(), None);
                            },
                            _ => {
                                return Err(RevolverError::PolicyViolation(
                                    format!(
                                        "'environment.{env_k}' must be a \
                                         string or null"
                                    ),
                                ));
                            },
                        }
                    }
                    input.environment = Some(map);
                }
            },
            "directory" => {
                if !value.is_null() {
                    let text = value.as_str().ok_or_else(|| {
                        RevolverError::PolicyViolation(
                            "'directory' must be a string".to_string(),
                        )
                    })?;
                    input.directory = Some(text.to_string());
                }
            },
            other => {
                return Err(RevolverError::PolicyViolation(format!(
                    "unknown parameter '{other}' for restart tool"
                )));
            },
        }
    }
    Ok(input)
}

/// Builds a JSON-RPC 2.0 error response frame.
#[must_use]
pub fn build_error_response(
    id: Value,
    code: i64,
    message: impl Into<String>,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

/// Builds an MCP `UnsupportedProtocolVersionError` JSON-RPC 2.0 error response
/// (`-32022`) advertising `supported` revisions (newest-first) and echoing
/// `requested`.
#[must_use]
pub fn build_unsupported_protocol_version_error(
    id: Value,
    requested: &str,
    supported: &BTreeSet<String>,
) -> Value {
    let supported_list: Vec<&str> =
        supported.iter().rev().map(String::as_str).collect();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": ERR_UNSUPPORTED_PROTOCOL_VERSION,
            "message": "Unsupported protocol version",
            "data": {
                "supported": supported_list,
                "requested": requested,
            }
        }
    })
}

/// Minimum MCP protocol revision requiring `resultType: "complete"` on
/// `tools/call` (`CallToolResult`) responses.
pub const MCP_RESULT_TYPE_PROTOCOL_VERSION: &str = "2026-07-28";

/// Reports whether `version` is a well-formed ISO `YYYY-MM-DD` MCP protocol
/// revision string.
#[must_use]
pub fn is_iso_protocol_version(version: &str) -> bool {
    let bytes = version.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let month = (bytes[5] - b'0') * 10 + (bytes[6] - b'0');
    let day = (bytes[8] - b'0') * 10 + (bytes[9] - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// Reports whether an MCP protocol revision string requires
/// `"resultType": "complete"` on `tools/call` (`CallToolResult`) responses.
#[must_use]
pub fn protocol_version_requires_tool_result_type(version: &str) -> bool {
    is_iso_protocol_version(version)
        && version >= MCP_RESULT_TYPE_PROTOCOL_VERSION
}

/// Builds an MCP `tools/call` JSON-RPC 2.0 response wrapping a JSON payload
/// in a single text content item (pre-`2026-07-28` wire shape without
/// `resultType`).
#[must_use]
pub fn build_tool_call_response(
    id: Value,
    payload: &Value,
    is_error: bool,
) -> Value {
    build_tool_call_response_with_result_type(id, payload, is_error, false)
}

/// Builds an MCP `tools/call` JSON-RPC 2.0 response wrapping a JSON payload
/// in a single text content item, including `"resultType": "complete"` when
/// `include_result_type` is `true` (required for MCP revision `2026-07-28`
/// and later) and omitting it otherwise.
#[must_use]
pub fn build_tool_call_response_with_result_type(
    id: Value,
    payload: &Value,
    is_error: bool,
    include_result_type: bool,
) -> Value {
    let text = serde_json::to_string_pretty(payload)
        .unwrap_or_else(|_| payload.to_string());
    let mut result = Map::new();
    if include_result_type {
        result.insert(
            "resultType".to_string(),
            Value::String("complete".to_string()),
        );
    }
    result.insert(
        "content".to_string(),
        json!([
            {
                "type": "text",
                "text": text
            }
        ]),
    );
    result.insert("isError".to_string(), Value::Bool(is_error));
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": Value::Object(result)
    })
}

/// Builds an MCP JSON-RPC 2.0 notification with no `id` or `params`.
#[must_use]
pub fn build_notification(method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method
    })
}
