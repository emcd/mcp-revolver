//! Epoch-checked paginated internal `tools/list` inventory and reservation
//! verification for live and replacement child generations.

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use serde_json::{Value, json};
use tracing::warn;

use super::{
    ActiveChild, ChildStdoutEvent, ClientInput, ProxyCoordinator,
    ProxyRuntime, ToolReservation, WriteOutcome,
};
use crate::protocol::{
    CHANNEL_CAPACITY, ChildMessageKind, ClientMessageKind, ERR_SERVER,
    MAX_TOOL_PAGES, MAX_TOOLS, RequestIdKey, build_error_response,
    classify_child_message, classify_client_message, extract_tools_page,
    is_method_not_found_error, parse_frame,
};

const MAX_SCAN_ATTEMPTS: usize = 3;

pub(super) enum ScanOutcome {
    Clean(BTreeSet<String>),
    Collision,
    Unverifiable(String),
    ChildExited,
    Shutdown,
}

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    /// Runs an epoch-checked paginated `tools/list` scan on the currently live
    /// child under `--startup-timeout-ms`, updating `self.reservation` and
    /// `self.last_verified_tools` only on an un-invalidated scan.
    pub(super) async fn ensure_live_tool_reservation(
        &mut self,
    ) -> std::result::Result<(), String> {
        if self.handshake.child_advertised_tools == Some(false) {
            let empty = BTreeSet::new();
            self.reservation = ToolReservation::Reserved {
                child_tools: empty.clone(),
            };
            self.last_verified_tools = Some(empty);
            return Ok(());
        }

        let deadline = Instant::now() + self.config.startup_timeout;
        match self.scan_live_child_tools(deadline).await {
            ScanOutcome::Clean(tools) => {
                self.reservation = ToolReservation::Reserved {
                    child_tools: tools.clone(),
                };
                self.last_verified_tools = Some(tools);
                Ok(())
            },
            ScanOutcome::Collision => {
                self.reservation = ToolReservation::Collision {
                    tool_name: self.config.tool_name.clone(),
                };
                Err(format!(
                    "tool name collision: child server already exposes '{}'; \
                     pass --tool-name <other> to avoid shadowing",
                    self.config.tool_name
                ))
            },
            ScanOutcome::Unverifiable(reason) => {
                self.reservation = ToolReservation::Unverified;
                Err(format!(
                    "unable to verify full child tool inventory for '{}': \
                     {reason}",
                    self.config.tool_name
                ))
            },
            ScanOutcome::ChildExited => {
                self.reservation = ToolReservation::Unverified;
                Err(
                    "child MCP server exited during tool inventory verification"
                        .to_string(),
                )
            },
            ScanOutcome::Shutdown => {
                self.reservation = ToolReservation::Unverified;
                Err("proxy shutting down".to_string())
            },
        }
    }

    /// Runs an epoch-checked paginated `tools/list` scan on an unpromoted
    /// replacement child within `deadline`.
    pub(super) async fn scan_candidate_tools(
        &mut self,
        candidate: &mut ActiveChild,
        candidate_advertised_tools: Option<bool>,
        deadline: Instant,
    ) -> ScanOutcome {
        if candidate_advertised_tools == Some(false) {
            return ScanOutcome::Clean(BTreeSet::new());
        }
        for _attempt in 0..MAX_SCAN_ATTEMPTS {
            let scan_epoch = self.tool_inventory_epoch;
            match self
                .scan_candidate_once(candidate, scan_epoch, deadline)
                .await
            {
                SingleScan::Retry => {
                    if Instant::now() >= deadline {
                        return ScanOutcome::Unverifiable(
                            "tool inventory invalidated repeatedly before \
                             startup timeout"
                                .to_string(),
                        );
                    }
                },
                SingleScan::Done(outcome) => return outcome,
            }
        }
        ScanOutcome::Unverifiable(
            "tool inventory invalidated on every retry attempt".to_string(),
        )
    }

    async fn scan_live_child_tools(
        &mut self,
        deadline: Instant,
    ) -> ScanOutcome {
        for _attempt in 0..MAX_SCAN_ATTEMPTS {
            let scan_epoch = self.tool_inventory_epoch;
            match self.scan_live_once(scan_epoch, deadline).await {
                SingleScan::Retry => {
                    if Instant::now() >= deadline {
                        return ScanOutcome::Unverifiable(
                            "tool inventory invalidated repeatedly before \
                             startup timeout"
                                .to_string(),
                        );
                    }
                },
                SingleScan::Done(outcome) => return outcome,
            }
        }
        ScanOutcome::Unverifiable(
            "tool inventory invalidated on every retry attempt".to_string(),
        )
    }

    async fn scan_live_once(
        &mut self,
        scan_epoch: u64,
        deadline: Instant,
    ) -> SingleScan {
        let mut seen_cursors = HashSet::<String>::new();
        let mut collected = BTreeSet::<String>::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;

        loop {
            if self.tool_inventory_epoch != scan_epoch {
                return SingleScan::Retry;
            }
            if pages >= MAX_TOOL_PAGES {
                return SingleScan::Done(ScanOutcome::Unverifiable(format!(
                    "tools/list exceeded maximum page cap ({MAX_TOOL_PAGES})"
                )));
            }
            let active_ids = self.active_client_id_set();
            let (internal_key, internal_id) =
                self.internal_ids.allocate(&active_ids);
            let req = build_tools_list_request(internal_id, cursor.as_deref());

            match self.write_live_child_frame(&req, deadline).await {
                WriteOutcome::Ok => {},
                WriteOutcome::Shutdown => {
                    return SingleScan::Done(ScanOutcome::Shutdown);
                },
                WriteOutcome::TimedOut => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        "tools/list write timed out".to_string(),
                    ));
                },
                WriteOutcome::Broken(_) => {
                    self.handle_unexpected_child_exit(false).await;
                    return SingleScan::Done(ScanOutcome::ChildExited);
                },
            }

            let response = match self
                .wait_live_internal_response(
                    &internal_key,
                    scan_epoch,
                    deadline,
                )
                .await
            {
                WaitInternal::Response(val) => val,
                WaitInternal::EpochChanged => return SingleScan::Retry,
                WaitInternal::Timeout => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        "tools/list timed out".to_string(),
                    ));
                },
                WaitInternal::ChildExited => {
                    return SingleScan::Done(ScanOutcome::ChildExited);
                },
                WaitInternal::Shutdown => {
                    return SingleScan::Done(ScanOutcome::Shutdown);
                },
            };

            if self.tool_inventory_epoch != scan_epoch {
                return SingleScan::Retry;
            }
            match process_tools_page(
                &response,
                &self.config.tool_name,
                &mut collected,
                &mut seen_cursors,
            ) {
                PageStep::Next(next_cursor) => {
                    pages += 1;
                    cursor = Some(next_cursor);
                },
                PageStep::Finished => {
                    if self.tool_inventory_epoch != scan_epoch {
                        return SingleScan::Retry;
                    }
                    return SingleScan::Done(ScanOutcome::Clean(collected));
                },
                PageStep::Collision => {
                    if self.tool_inventory_epoch != scan_epoch {
                        return SingleScan::Retry;
                    }
                    return SingleScan::Done(ScanOutcome::Collision);
                },
                PageStep::Error(reason) => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        reason,
                    ));
                },
            }
        }
    }

    async fn scan_candidate_once(
        &mut self,
        candidate: &mut ActiveChild,
        scan_epoch: u64,
        deadline: Instant,
    ) -> SingleScan {
        let mut seen_cursors = HashSet::<String>::new();
        let mut collected = BTreeSet::<String>::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;

        loop {
            if self.tool_inventory_epoch != scan_epoch {
                return SingleScan::Retry;
            }
            if pages >= MAX_TOOL_PAGES {
                return SingleScan::Done(ScanOutcome::Unverifiable(format!(
                    "tools/list exceeded maximum page cap ({MAX_TOOL_PAGES})"
                )));
            }
            let active_ids = self.active_client_id_set();
            let (internal_key, internal_id) =
                self.internal_ids.allocate(&active_ids);
            let req = build_tools_list_request(internal_id, cursor.as_deref());
            match candidate
                .write_frame_until(&req, deadline, &mut self.shutdown_rx)
                .await
            {
                WriteOutcome::Ok => {},
                WriteOutcome::Shutdown => {
                    return SingleScan::Done(ScanOutcome::Shutdown);
                },
                WriteOutcome::TimedOut => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        "tools/list write timed out".to_string(),
                    ));
                },
                WriteOutcome::Broken(_) => {
                    return SingleScan::Done(ScanOutcome::ChildExited);
                },
            }

            let response = match self
                .wait_candidate_internal_response(
                    candidate,
                    &internal_key,
                    Some(scan_epoch),
                    deadline,
                )
                .await
            {
                WaitInternal::Response(val) => val,
                WaitInternal::EpochChanged => return SingleScan::Retry,
                WaitInternal::Timeout => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        "tools/list timed out".to_string(),
                    ));
                },
                WaitInternal::ChildExited => {
                    return SingleScan::Done(ScanOutcome::ChildExited);
                },
                WaitInternal::Shutdown => {
                    return SingleScan::Done(ScanOutcome::Shutdown);
                },
            };

            if self.tool_inventory_epoch != scan_epoch {
                return SingleScan::Retry;
            }
            match process_tools_page(
                &response,
                &self.config.tool_name,
                &mut collected,
                &mut seen_cursors,
            ) {
                PageStep::Next(next_cursor) => {
                    pages += 1;
                    cursor = Some(next_cursor);
                },
                PageStep::Finished => {
                    if self.tool_inventory_epoch != scan_epoch {
                        return SingleScan::Retry;
                    }
                    return SingleScan::Done(ScanOutcome::Clean(collected));
                },
                PageStep::Collision => {
                    if self.tool_inventory_epoch != scan_epoch {
                        return SingleScan::Retry;
                    }
                    return SingleScan::Done(ScanOutcome::Collision);
                },
                PageStep::Error(reason) => {
                    return SingleScan::Done(ScanOutcome::Unverifiable(
                        reason,
                    ));
                },
            }
        }
    }

    async fn wait_live_internal_response(
        &mut self,
        target_id: &RequestIdKey,
        scan_epoch: u64,
        deadline: Instant,
    ) -> WaitInternal {
        loop {
            if self.should_stop() {
                return WaitInternal::Shutdown;
            }
            if self.tool_inventory_epoch != scan_epoch {
                return WaitInternal::EpochChanged;
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitInternal::Timeout;
            }
            let remaining = deadline - now;

            let mut child_ev: Option<ChildStdoutEvent> = None;
            let mut client_ev: Option<ClientInput> = None;
            let mut timed_out = false;
            {
                let Some(child) = self.child.as_mut() else {
                    return WaitInternal::ChildExited;
                };
                tokio::select! {
                    biased;
                    changed = self.shutdown_rx.changed() => {
                        if changed.is_err() || *self.shutdown_rx.borrow() {
                            return WaitInternal::Shutdown;
                        }
                    }
                    ev = child.stdout_rx.recv() => {
                        child_ev = Some(ev.unwrap_or(ChildStdoutEvent::Eof));
                    }
                    inp = self.client_rx.recv() => {
                        client_ev = Some(inp.unwrap_or(ClientInput::Eof));
                    }
                    _ = tokio::time::sleep(remaining) => {
                        timed_out = true;
                    }
                }
            }

            if timed_out {
                return WaitInternal::Timeout;
            }
            if let Some(inp) = client_ev {
                if self.pump_client_during_wait(inp).await {
                    return WaitInternal::Shutdown;
                }
                continue;
            }
            if let Some(ev) = child_ev {
                match ev {
                    ChildStdoutEvent::Line(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        match parse_frame(&line) {
                            Ok(val) => {
                                if let ChildMessageKind::Response { ref id } =
                                    classify_child_message(&val)
                                    && RequestIdKey::from_value(id).as_ref()
                                        == Some(target_id)
                                {
                                    return WaitInternal::Response(val);
                                }
                                let _ =
                                    self.handle_live_child_message(val).await;
                                if self.tool_inventory_epoch != scan_epoch {
                                    return WaitInternal::EpochChanged;
                                }
                            },
                            Err(err) => {
                                warn!(
                                    %err,
                                    "ignoring non-JSON line from child stdout \
                                     during inventory scan"
                                );
                            },
                        }
                    },
                    ChildStdoutEvent::Oversized => {
                        self.handle_unexpected_child_exit(true).await;
                        return WaitInternal::ChildExited;
                    },
                    ChildStdoutEvent::Eof | ChildStdoutEvent::IoError(_) => {
                        self.handle_unexpected_child_exit(false).await;
                        return WaitInternal::ChildExited;
                    },
                }
            }
        }
    }

    pub(super) async fn wait_candidate_internal_response(
        &mut self,
        candidate: &mut ActiveChild,
        target_id: &RequestIdKey,
        watch_epoch: Option<u64>,
        deadline: Instant,
    ) -> WaitInternal {
        loop {
            if self.should_stop() {
                return WaitInternal::Shutdown;
            }
            if let Some(expected) = watch_epoch
                && self.tool_inventory_epoch != expected
            {
                return WaitInternal::EpochChanged;
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitInternal::Timeout;
            }
            let remaining = deadline - now;

            let mut child_ev: Option<ChildStdoutEvent> = None;
            let mut client_ev: Option<ClientInput> = None;
            let mut timed_out = false;
            tokio::select! {
                biased;
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        return WaitInternal::Shutdown;
                    }
                }
                ev = candidate.stdout_rx.recv() => {
                    child_ev = Some(ev.unwrap_or(ChildStdoutEvent::Eof));
                }
                inp = self.client_rx.recv() => {
                    client_ev = Some(inp.unwrap_or(ClientInput::Eof));
                }
                _ = tokio::time::sleep(remaining) => {
                    timed_out = true;
                }
            }

            if timed_out {
                return WaitInternal::Timeout;
            }
            if let Some(inp) = client_ev {
                if self.pump_client_during_wait(inp).await {
                    return WaitInternal::Shutdown;
                }
                continue;
            }
            if let Some(ev) = child_ev {
                match ev {
                    ChildStdoutEvent::Line(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        match parse_frame(&line) {
                            Ok(val) => match classify_child_message(&val) {
                                ChildMessageKind::Response { ref id }
                                    if RequestIdKey::from_value(id).as_ref()
                                        == Some(target_id) =>
                                {
                                    return WaitInternal::Response(val);
                                },
                                ChildMessageKind::ToolsListChangedNotification =>
                                {
                                    self.tool_inventory_epoch = self
                                        .tool_inventory_epoch
                                        .wrapping_add(1);
                                    if watch_epoch.is_some() {
                                        return WaitInternal::EpochChanged;
                                    }
                                },
                                _ => {},
                            },
                            Err(err) => {
                                warn!(
                                    %err,
                                    "ignoring non-JSON line from candidate \
                                     child stdout"
                                );
                            },
                        }
                    },
                    ChildStdoutEvent::Oversized
                    | ChildStdoutEvent::Eof
                    | ChildStdoutEvent::IoError(_) => {
                        return WaitInternal::ChildExited;
                    },
                }
            }
        }
    }

    /// Pumps an inbound client message arriving while an internal scan or
    /// restart phase is awaiting I/O. Returns `true` if shutdown was triggered.
    pub(super) async fn pump_client_during_wait(
        &mut self,
        input: ClientInput,
    ) -> bool {
        match input {
            ClientInput::Eof => {
                self.upstream_eof = true;
                true
            },
            ClientInput::Oversized => {
                self.upstream_oversized = true;
                true
            },
            ClientInput::InvalidJson(err) => {
                warn!(%err, "ignoring invalid JSON line during wait");
                false
            },
            ClientInput::Frame(frame) => {
                if self.restart_in_progress
                    && let ClientMessageKind::ToolsCall {
                        id, tool_name, ..
                    } = classify_client_message(&frame.value)
                    && tool_name == self.config.tool_name
                {
                    let resp = self.concurrent_restart_response(id);
                    let _ = self.send_upstream(&resp).await;
                    return false;
                }
                if self.deferred_client.len() < CHANNEL_CAPACITY {
                    self.deferred_client.push_back(ClientInput::Frame(frame));
                } else if let Some(id) = frame.value.get("id").cloned()
                    && frame.value.get("method").is_some()
                {
                    let err = build_error_response(
                        id,
                        ERR_SERVER,
                        "proxy request queue is full during internal \
                             operation",
                    );
                    let _ = self.send_upstream(&err).await;
                }
                false
            },
        }
    }
}

pub(super) enum WaitInternal {
    Response(Value),
    EpochChanged,
    Timeout,
    ChildExited,
    Shutdown,
}

enum SingleScan {
    Retry,
    Done(ScanOutcome),
}

enum PageStep {
    Next(String),
    Finished,
    Collision,
    Error(String),
}

fn build_tools_list_request(id: Value, cursor: Option<&str>) -> Value {
    match cursor {
        Some(c) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": { "cursor": c }
        }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": {}
        }),
    }
}

fn process_tools_page(
    response: &Value,
    reserved_tool_name: &str,
    collected: &mut BTreeSet<String>,
    seen_cursors: &mut HashSet<String>,
) -> PageStep {
    if is_method_not_found_error(response) {
        return PageStep::Finished;
    }
    let page = match extract_tools_page(response) {
        Ok(page) => page,
        Err(err) => return PageStep::Error(err.to_string()),
    };
    for name in page.names {
        if name == reserved_tool_name {
            return PageStep::Collision;
        }
        collected.insert(name);
        if collected.len() > MAX_TOOLS {
            return PageStep::Error(format!(
                "tools/list exceeded maximum tool cap ({MAX_TOOLS})"
            ));
        }
    }
    if let Some(next) = page.next_cursor {
        if !seen_cursors.insert(next.clone()) {
            return PageStep::Error(format!(
                "tools/list repeated pagination cursor '{next}'"
            ));
        }
        PageStep::Next(next)
    } else {
        PageStep::Finished
    }
}
