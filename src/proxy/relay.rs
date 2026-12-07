//! Client/child message relay, `server/discover` and `initialize` caching,
//! `tools/list` injection, and unexpected child exit draining.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use super::inventory::{
    StatelessRequestMeta, extract_operational_stateless_meta,
    record_confirmed_stateless_version, select_stateless_protocol_version,
};
use super::{
    ActiveChild, ChildStdoutEvent, ClientInput, PendingClientEntry,
    PendingClientKind, ProxyCoordinator, ProxyRuntime, SessionProtocol,
    ToolReservation, UnconfirmedRecord, WriteOutcome,
    raw_capabilities_has_tools,
};
use crate::cli::DiscoverMode;
use crate::process::TeardownOutcome;
use crate::protocol::{
    ChildMessageKind, ClientMessageKind, ERR_INTERNAL, ERR_METHOD_NOT_FOUND,
    ERR_SERVER, MAX_FRAME_BYTES, MAX_IN_FLIGHT_REQUESTS, ParsedClientFrame,
    RequestIdKey, augment_response_capabilities, build_error_response,
    build_tool_call_response_with_result_type,
    build_unsupported_protocol_version_error, classify_child_message,
    classify_client_message, extract_protocol_version,
    extract_supported_versions, inject_restart_tool, is_iso_protocol_version,
    is_method_not_found_error, parse_frame,
    protocol_version_requires_tool_result_type,
};

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    pub(super) async fn handle_live_child_event(
        &mut self,
        event: ChildStdoutEvent,
    ) {
        match event {
            ChildStdoutEvent::Line(line) => {
                if line.trim().is_empty() {
                    return;
                }
                match parse_frame(&line) {
                    Ok(value) => {
                        let needs_scan =
                            self.handle_live_child_message(value).await;
                        if needs_scan
                            && self.has_live_child()
                            && matches!(
                                self.reservation,
                                ToolReservation::Unverified
                            )
                        {
                            let _ =
                                self.ensure_live_tool_reservation(None).await;
                        }
                    },
                    Err(err) => {
                        warn!(%err, "ignoring non-JSON line from child stdout");
                    },
                }
            },
            ChildStdoutEvent::Oversized => {
                error!(
                    max_bytes = MAX_FRAME_BYTES,
                    "child stdout frame exceeded limit; tearing down child"
                );
                self.handle_unexpected_child_exit(true).await;
            },
            ChildStdoutEvent::Eof => {
                if let Some(child) = self.child.as_mut() {
                    child.stdout_eof = true;
                }
                self.handle_unexpected_child_exit(false).await;
            },
            ChildStdoutEvent::IoError(err) => {
                warn!(%err, "child stdout I/O error; tearing down child");
                self.handle_unexpected_child_exit(false).await;
            },
        }
    }

    /// Handles a parsed JSON-RPC message from the live child without
    /// recursively starting an inventory scan. Returns `true` when the caller
    /// should trigger an initial reservation scan if still `Unverified`.
    pub(super) async fn handle_live_child_message(
        &mut self,
        mut msg: Value,
    ) -> bool {
        match classify_child_message(&msg) {
            ChildMessageKind::Response { id } => {
                let Some(key) = RequestIdKey::from_value(&id) else {
                    let _ = self.send_upstream(&msg).await;
                    return false;
                };
                let Some(entry) = self.pending_client.remove(&key) else {
                    debug!(?id, "dropping response for untracked request id");
                    return false;
                };
                if msg.get("result").is_some()
                    && let Some(ver) = entry.stateless_version.as_deref()
                {
                    record_confirmed_stateless_version(
                        &mut self.handshake,
                        ver,
                    );
                }
                match entry.kind {
                    PendingClientKind::Discover { raw_request } => {
                        self.handle_discover_response(raw_request, msg).await
                    },
                    PendingClientKind::Initialize => {
                        self.handle_initialize_response(msg).await;
                        false
                    },
                    PendingClientKind::ToolsList { has_cursor } => {
                        self.handle_client_tools_list_response(
                            entry.id, has_cursor, &mut msg,
                        )
                        .await;
                        false
                    },
                    PendingClientKind::Passthrough => {
                        let _ = self.send_upstream(&msg).await;
                        false
                    },
                }
            },
            ChildMessageKind::ToolsListChangedNotification => {
                self.on_tools_list_changed();
                let _ = self.send_upstream(&msg).await;
                false
            },
            ChildMessageKind::ServerRequest { .. }
            | ChildMessageKind::Notification { .. }
            | ChildMessageKind::Raw => {
                let _ = self.send_upstream(&msg).await;
                false
            },
        }
    }

    pub(super) fn on_tools_list_changed(&mut self) {
        self.tool_inventory_epoch = self.tool_inventory_epoch.wrapping_add(1);
        self.reservation = ToolReservation::Unverified;
    }

    async fn handle_discover_response(
        &mut self,
        raw_request: Value,
        mut msg: Value,
    ) -> bool {
        if msg.get("result").is_some() {
            let child_has_tools = raw_capabilities_has_tools(&msg);
            let supported = extract_supported_versions(&msg);
            let preferred_version = select_stateless_protocol_version(
                &raw_request,
                supported.as_ref(),
            );
            let effective_caps = augment_response_capabilities(&mut msg);
            self.handshake.protocol = SessionProtocol::Stateless;
            self.handshake.discover_request = Some(raw_request);
            self.handshake.initial_supported_versions = supported;
            self.handshake.preferred_stateless_version = preferred_version;
            self.handshake.advertised_capabilities = effective_caps;
            self.handshake.child_advertised_tools = Some(child_has_tools);
            let _ = self.send_upstream(&msg).await;
            true
        } else {
            let _ = self.send_upstream(&msg).await;
            false
        }
    }

    async fn handle_initialize_response(&mut self, mut msg: Value) {
        if msg.get("result").is_some() {
            let child_has_tools = raw_capabilities_has_tools(&msg);
            let version = extract_protocol_version(&msg);
            let effective_caps = augment_response_capabilities(&mut msg);
            self.handshake.protocol = SessionProtocol::Stateful;
            self.handshake.negotiated_protocol_version = version;
            self.handshake.advertised_capabilities = effective_caps;
            self.handshake.child_advertised_tools = Some(child_has_tools);
        }
        let _ = self.send_upstream(&msg).await;
    }

    async fn handle_client_tools_list_response(
        &mut self,
        id: Value,
        has_cursor: bool,
        msg: &mut Value,
    ) {
        if is_method_not_found_error(msg) {
            if !has_cursor
                && matches!(self.reservation, ToolReservation::Reserved { .. })
            {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [self.restart_tool_descriptor()]
                    }
                });
                let _ = self.send_upstream(&resp).await;
            } else {
                let _ = self.send_upstream(msg).await;
            }
            return;
        }

        if let Some(tools) = msg
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(Value::as_array)
        {
            let collides = tools.iter().any(|t| {
                t.get("name").and_then(Value::as_str)
                    == Some(self.config.tool_name.as_str())
            });
            if collides {
                self.reservation = ToolReservation::Collision {
                    tool_name: self.config.tool_name.clone(),
                };
                let err = build_error_response(
                    id,
                    ERR_INTERNAL,
                    format!(
                        "tool name collision: child server already exposes \
                         '{}'; pass --tool-name <other> to avoid shadowing",
                        self.config.tool_name
                    ),
                );
                let _ = self.send_upstream(&err).await;
                return;
            }
        }

        if !has_cursor {
            match &self.reservation {
                ToolReservation::Reserved { .. } => {
                    let tool = self.restart_tool_descriptor();
                    if let Err(err) =
                        inject_restart_tool(msg, &tool, &self.config.tool_name)
                    {
                        let resp = build_error_response(
                            id,
                            ERR_INTERNAL,
                            err.to_string(),
                        );
                        let _ = self.send_upstream(&resp).await;
                        return;
                    }
                },
                ToolReservation::Collision { tool_name } => {
                    let resp = build_error_response(
                        id,
                        ERR_INTERNAL,
                        format!(
                            "tool name collision: child server already \
                             exposes '{tool_name}'; pass --tool-name <other> \
                             to avoid shadowing"
                        ),
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
                ToolReservation::Unverified => {
                    let resp = build_error_response(
                        id,
                        ERR_INTERNAL,
                        format!(
                            "tool inventory became unverified before \
                             injecting '{}'",
                            self.config.tool_name
                        ),
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
            }
        }
        let _ = self.send_upstream(msg).await;
    }

    pub(super) async fn handle_client_input(&mut self, input: ClientInput) {
        match input {
            ClientInput::Eof => {
                self.upstream_eof = true;
            },
            ClientInput::Oversized => {
                error!(
                    max_bytes = MAX_FRAME_BYTES,
                    "upstream stdin frame exceeded limit; shutting down"
                );
                self.upstream_oversized = true;
            },
            ClientInput::InvalidJson(err) => {
                warn!(%err, "ignoring invalid JSON line from upstream stdin");
            },
            ClientInput::Frame(frame) => {
                self.handle_client_frame(frame).await;
            },
        }
    }

    async fn handle_client_frame(&mut self, frame: ParsedClientFrame) {
        if let Some(dup_err) = frame.duplicate_key_error.as_deref()
            && frame.targets_tool(&self.config.tool_name)
        {
            if let Some(id) = frame.value.get("id").cloned() {
                let trigger_meta =
                    extract_operational_stateless_meta(&frame.value);
                if let Some(err) = self.unsupported_protocol_version_error(
                    &id,
                    trigger_meta.as_ref(),
                ) {
                    let _ = self.send_upstream(&err).await;
                    return;
                }
                let include_result_type =
                    self.tool_call_requires_result_type(trigger_meta.as_ref());
                let resp = self.failure_response(
                    id,
                    "validation",
                    dup_err,
                    None,
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
            }
            return;
        }
        let msg = frame.value;
        match classify_client_message(&msg) {
            ClientMessageKind::Discover { id } => {
                self.handle_client_discover(id, msg).await;
            },
            ClientMessageKind::Initialize { id, params } => {
                self.handshake.initialize_params = Some(params);
                self.forward_client_request(
                    id,
                    msg,
                    PendingClientKind::Initialize,
                )
                .await;
            },
            ClientMessageKind::InitializedNotification => {
                self.handshake.initialized_notification = true;
                self.forward_client_fire_and_forget(&msg).await;
                if self.has_live_child()
                    && matches!(self.reservation, ToolReservation::Unverified)
                {
                    let _ = self.ensure_live_tool_reservation(None).await;
                }
            },
            ClientMessageKind::ToolsList { id, has_cursor } => {
                self.handle_client_tools_list(id, has_cursor, msg).await;
            },
            ClientMessageKind::ToolsCall {
                id,
                tool_name,
                arguments,
            } => {
                if tool_name == self.config.tool_name {
                    let trigger_meta =
                        extract_operational_stateless_meta(&msg);
                    self.handle_restart_tool_call(
                        id,
                        arguments,
                        trigger_meta.as_ref(),
                    )
                    .await;
                } else {
                    self.forward_client_request(
                        id,
                        msg,
                        PendingClientKind::Passthrough,
                    )
                    .await;
                }
            },
            ClientMessageKind::Request { id, .. } => {
                self.forward_client_request(
                    id,
                    msg,
                    PendingClientKind::Passthrough,
                )
                .await;
            },
            ClientMessageKind::Notification { .. }
            | ClientMessageKind::Response { .. }
            | ClientMessageKind::Raw => {
                self.forward_client_fire_and_forget(&msg).await;
            },
        }
    }

    async fn handle_client_discover(&mut self, id: Value, msg: Value) {
        if self.config.discover_mode == DiscoverMode::Reject {
            let err = build_error_response(
                id,
                ERR_METHOD_NOT_FOUND,
                "Method not found",
            );
            let _ = self.send_upstream(&err).await;
            return;
        }
        let raw_request = msg.clone();
        self.forward_client_request(
            id,
            msg,
            PendingClientKind::Discover { raw_request },
        )
        .await;
    }

    async fn handle_client_tools_list(
        &mut self,
        id: Value,
        has_cursor: bool,
        msg: Value,
    ) {
        if !self.has_live_child() {
            if has_cursor {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "tools": [] }
                });
                let _ = self.send_upstream(&resp).await;
                return;
            }
            if let ToolReservation::Collision { tool_name } = &self.reservation
            {
                let err = build_error_response(
                    id,
                    ERR_INTERNAL,
                    format!(
                        "tool name collision: child server already exposes \
                         '{tool_name}'; pass --tool-name <other> to avoid \
                         shadowing"
                    ),
                );
                let _ = self.send_upstream(&err).await;
                return;
            }
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [self.restart_tool_descriptor()]
                }
            });
            let _ = self.send_upstream(&resp).await;
            return;
        }

        if let ToolReservation::Collision { tool_name } = &self.reservation {
            let err = build_error_response(
                id,
                ERR_INTERNAL,
                format!(
                    "tool name collision: child server already exposes \
                     '{tool_name}'; pass --tool-name <other> to avoid \
                     shadowing"
                ),
            );
            let _ = self.send_upstream(&err).await;
            return;
        }

        if !has_cursor
            && matches!(self.reservation, ToolReservation::Unverified)
        {
            let trigger_meta = extract_operational_stateless_meta(&msg);
            if let Err(reason) = self
                .ensure_live_tool_reservation(trigger_meta.as_ref())
                .await
            {
                let code = if self.has_live_child() {
                    ERR_INTERNAL
                } else {
                    ERR_SERVER
                };
                let err = build_error_response(id, code, reason);
                let _ = self.send_upstream(&err).await;
                return;
            }
        }

        self.forward_client_request(
            id,
            msg,
            PendingClientKind::ToolsList { has_cursor },
        )
        .await;
    }

    async fn handle_restart_tool_call(
        &mut self,
        id: Value,
        arguments: Value,
        trigger_meta: Option<&StatelessRequestMeta>,
    ) {
        if let Some(err) =
            self.unsupported_protocol_version_error(&id, trigger_meta)
        {
            let _ = self.send_upstream(&err).await;
            return;
        }
        let include_result_type =
            self.tool_call_requires_result_type(trigger_meta);
        if self.restart_in_progress {
            let resp =
                self.concurrent_restart_response(id, include_result_type);
            let _ = self.send_upstream(&resp).await;
            return;
        }
        if let ToolReservation::Collision { tool_name } = &self.reservation {
            let err = build_error_response(
                id,
                ERR_INTERNAL,
                format!(
                    "tool name collision: child server already exposes \
                     '{tool_name}'; pass --tool-name <other> to avoid \
                     shadowing"
                ),
            );
            let _ = self.send_upstream(&err).await;
            return;
        }
        if self.has_live_child()
            && matches!(self.reservation, ToolReservation::Unverified)
            && let Err(reason) =
                self.ensure_live_tool_reservation(trigger_meta).await
        {
            let err = build_error_response(id, ERR_INTERNAL, reason);
            let _ = self.send_upstream(&err).await;
            return;
        }
        self.execute_restart_server(id, arguments, trigger_meta)
            .await;
    }

    pub(super) fn unsupported_protocol_version_error(
        &self,
        id: &Value,
        trigger_meta: Option<&StatelessRequestMeta>,
    ) -> Option<Value> {
        if self.handshake.protocol == SessionProtocol::Stateful {
            return None;
        }
        let req_meta = trigger_meta?;
        let supported = self.handshake.initial_supported_versions.as_ref()?;
        if supported.contains(&req_meta.protocol_version) {
            return None;
        }
        Some(build_unsupported_protocol_version_error(
            id.clone(),
            &req_meta.protocol_version,
            supported,
        ))
    }

    pub(super) fn tool_call_requires_result_type(
        &self,
        trigger_meta: Option<&StatelessRequestMeta>,
    ) -> bool {
        let trigger_ver = trigger_meta
            .map(|m| m.protocol_version.as_str())
            .filter(|v| is_iso_protocol_version(v));
        let effective_version = match self.handshake.protocol {
            SessionProtocol::Stateful => {
                self.handshake.negotiated_protocol_version.as_deref()
            },
            SessionProtocol::Stateless => trigger_ver
                .or(self.handshake.preferred_stateless_version.as_deref())
                .or(self.handshake.confirmed_stateless_version.as_deref()),
            SessionProtocol::Unknown => trigger_ver
                .or(self.handshake.confirmed_stateless_version.as_deref()),
        };
        effective_version
            .is_some_and(protocol_version_requires_tool_result_type)
    }

    pub(super) fn concurrent_restart_response(
        &self,
        id: Value,
        include_result_type: bool,
    ) -> Value {
        build_tool_call_response_with_result_type(
            id,
            &json!({
                "ok": false,
                "phase": "concurrent",
                "error": "a restart is already in progress",
                "backend": {
                    "restarted": false,
                    "running": self.has_live_child(),
                }
            }),
            true,
            include_result_type,
        )
    }

    async fn forward_client_request(
        &mut self,
        id: Value,
        msg: Value,
        kind: PendingClientKind,
    ) {
        if !self.has_live_child() {
            let message = if let Some(rec) = self.child_unconfirmed.as_ref() {
                format!(
                    "wrapped MCP server is unavailable (terminal teardown \
                     unconfirmed for {} pgid {}: {})",
                    rec.source_kind, rec.pgid, rec.reason
                )
            } else {
                format!(
                    "wrapped MCP server is stopped; call '{}' to recover",
                    self.config.tool_name
                )
            };
            let err = build_error_response(id, ERR_SERVER, message);
            let _ = self.send_upstream(&err).await;
            return;
        }

        if self.pending_client.len() >= MAX_IN_FLIGHT_REQUESTS {
            let err = build_error_response(
                id,
                ERR_SERVER,
                "too many in-flight requests (limit 1024)",
            );
            let _ = self.send_upstream(&err).await;
            return;
        }

        let Some(key) = RequestIdKey::from_value(&id) else {
            let err = build_error_response(
                id,
                ERR_SERVER,
                "unsupported JSON-RPC request id type",
            );
            let _ = self.send_upstream(&err).await;
            return;
        };

        let stateless_version = extract_operational_stateless_meta(&msg)
            .map(|m| m.protocol_version);
        let deadline = Instant::now() + self.config.shutdown_timeout;
        match self.write_live_child_frame(&msg, deadline).await {
            WriteOutcome::Ok => {
                self.pending_client.insert(
                    key,
                    PendingClientEntry {
                        id,
                        kind,
                        stateless_version,
                    },
                );
            },
            WriteOutcome::Shutdown => {},
            WriteOutcome::TimedOut => {
                warn!(
                    "child stdin write timed out; tearing down wedged child"
                );
                self.pending_client.insert(
                    key,
                    PendingClientEntry {
                        id,
                        kind,
                        stateless_version,
                    },
                );
                self.handle_unexpected_child_exit(false).await;
            },
            WriteOutcome::Broken(err) => {
                warn!(%err, "failed writing request to child stdin");
                self.pending_client.insert(
                    key,
                    PendingClientEntry {
                        id,
                        kind,
                        stateless_version,
                    },
                );
                self.handle_unexpected_child_exit(false).await;
            },
        }
    }

    async fn forward_client_fire_and_forget(&mut self, msg: &Value) {
        if self.child.is_none() {
            return;
        }
        let deadline = Instant::now() + self.config.shutdown_timeout;
        match self.write_live_child_frame(msg, deadline).await {
            WriteOutcome::Ok | WriteOutcome::Shutdown => {},
            WriteOutcome::TimedOut => {
                warn!(
                    "child stdin notification write timed out; tearing down"
                );
                self.handle_unexpected_child_exit(false).await;
            },
            WriteOutcome::Broken(err) => {
                warn!(%err, "failed writing notification/response to child stdin");
                self.handle_unexpected_child_exit(false).await;
            },
        }
    }

    pub(super) async fn handle_unexpected_child_exit(
        &mut self,
        oversized_frame: bool,
    ) {
        let Some(mut active) = self.child.take() else {
            return;
        };

        if !oversized_frame && !active.stdout_eof {
            self.drain_child_stdout_briefly(
                &mut active,
                Duration::from_millis(50),
            )
            .await;
        }

        let outcome = self
            .runtime
            .teardown_child(&mut active.process, self.config.shutdown_timeout)
            .await;

        if !oversized_frame && !active.stdout_eof {
            self.drain_child_stdout_briefly(
                &mut active,
                Duration::from_millis(50),
            )
            .await;
        }
        active.stdout_task.abort();

        let confirmed = match outcome {
            TeardownOutcome::Confirmed { .. } => true,
            TeardownOutcome::Unconfirmed { pgid, reason } => {
                self.child_unconfirmed = Some(UnconfirmedRecord {
                    pgid,
                    source_kind: "child",
                    reason,
                });
                false
            },
        };

        self.tool_inventory_epoch = self.tool_inventory_epoch.wrapping_add(1);
        self.reservation = ToolReservation::Unverified;

        let mut discover_ids = Vec::new();
        let mut other_entries = Vec::new();
        for (_, entry) in self.pending_client.drain() {
            if matches!(entry.kind, PendingClientKind::Discover { .. })
                && self.config.discover_mode == DiscoverMode::Auto
                && !oversized_frame
            {
                discover_ids.push(entry.id);
            } else {
                other_entries.push(entry);
            }
        }

        if !discover_ids.is_empty() && confirmed && !self.has_any_unconfirmed()
        {
            info!(
                "legacy child exited on server/discover; transparently \
                 respawning clean child and replying -32601"
            );
            self.spawn_initial_child().await;
            for id in discover_ids {
                let resp = build_error_response(
                    id,
                    ERR_METHOD_NOT_FOUND,
                    "Method not found",
                );
                let _ = self.send_upstream(&resp).await;
            }
        } else {
            for id in discover_ids {
                other_entries.push(PendingClientEntry {
                    id,
                    kind: PendingClientKind::Passthrough,
                    stateless_version: None,
                });
            }
        }

        let err_msg = if oversized_frame {
            "child MCP server emitted a frame exceeding 16 MiB and was stopped"
        } else if !confirmed {
            "child MCP server exited and process-group teardown was unconfirmed"
        } else {
            "child MCP server exited unexpectedly"
        };
        for entry in other_entries {
            let err = build_error_response(entry.id, ERR_SERVER, err_msg);
            let _ = self.send_upstream(&err).await;
        }
    }

    async fn drain_child_stdout_briefly(
        &mut self,
        active: &mut ActiveChild,
        idle_budget: Duration,
    ) {
        let total_deadline = Instant::now() + self.config.shutdown_timeout;
        self.outbound_deadline_override = Some(total_deadline);
        loop {
            if self.should_stop() {
                break;
            }
            let now = Instant::now();
            if now >= total_deadline {
                break;
            }
            let step = idle_budget.min(total_deadline - now);
            let recv_ev = tokio::select! {
                biased;
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = tokio::time::timeout(step, active.stdout_rx.recv()) => res,
            };
            match recv_ev {
                Ok(Some(ChildStdoutEvent::Line(line))) => {
                    if !line.trim().is_empty()
                        && let Ok(value) = parse_frame(&line)
                    {
                        let _ = self.handle_live_child_message(value).await;
                    }
                },
                Ok(Some(ChildStdoutEvent::Eof)) | Ok(None) => {
                    active.stdout_eof = true;
                    break;
                },
                Ok(Some(
                    ChildStdoutEvent::Oversized | ChildStdoutEvent::IoError(_),
                ))
                | Err(_) => break,
            }
        }
        self.outbound_deadline_override = None;
    }

    pub(super) async fn fail_pending_client_requests(&mut self, reason: &str) {
        let entries: Vec<PendingClientEntry> =
            self.pending_client.drain().map(|(_, e)| e).collect();
        for entry in entries {
            let err = build_error_response(entry.id, ERR_SERVER, reason);
            let _ = self.send_upstream(&err).await;
        }
    }
}
