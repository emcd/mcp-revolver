//! Serialized `restart_server` state machine: validation, `--build-with`,
//! teardown, replacement spawn, version/capability compatibility gate,
//! inventory diff, and `list_changed` notification emission.

use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::Instant;

use serde_json::{Value, json};
use tracing::{error, info};

use super::inventory::{
    ScanOutcome, StatelessRequestMeta, extract_operational_stateless_meta,
};
use super::{
    ActiveChild, ClientInput, ProxyCoordinator, ProxyRuntime, ToolReservation,
    UnconfirmedRecord,
};
use crate::build::BuildOutcome;
use crate::cli::NotifyListChanged;
use crate::process::TeardownOutcome;
use crate::protocol::{
    ClientMessageKind, NOTIFY_PROMPTS_LIST_CHANGED,
    NOTIFY_RESOURCES_LIST_CHANGED, NOTIFY_TOOLS_LIST_CHANGED,
    build_notification, build_tool_call_response_with_result_type,
    classify_client_message, parse_restart_tool_input,
};

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    pub(super) async fn execute_restart_server(
        &mut self,
        id: Value,
        raw_arguments: Value,
        trigger_meta: Option<&StatelessRequestMeta>,
    ) {
        let include_result_type =
            self.tool_call_requires_result_type(trigger_meta);

        if let Some(rec) = self.active_unconfirmed().cloned() {
            let resp = self.unconfirmed_refusal_response(
                id,
                "teardown_unconfirmed",
                &rec,
                None,
                include_result_type,
            );
            let _ = self.send_upstream(&resp).await;
            return;
        }

        let input = match parse_restart_tool_input(&raw_arguments) {
            Ok(parsed) => parsed,
            Err(err) => {
                let resp = self.failure_response(
                    id,
                    "validation",
                    &err.to_string(),
                    None,
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            },
        };

        let directory_overridden = input.directory.is_some();
        let effective_cwd =
            match self.config.resolve_directory(input.directory.as_deref()) {
                Ok(dir) => dir,
                Err(err) => {
                    let resp = self.failure_response(
                        id,
                        "validation",
                        &err.to_string(),
                        None,
                        include_result_type,
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
            };

        let resolved_args =
            match self.config.resolve_arguments(input.arguments.as_deref()) {
                Ok(args) => args,
                Err(err) => {
                    let resp = self.failure_response(
                        id,
                        "validation",
                        &err.to_string(),
                        None,
                        include_result_type,
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
            };

        #[cfg(windows)]
        let resolved_env_utf16: Option<Vec<(Vec<u16>, Vec<u16>)>> =
            if let Some(ref native_env) = self.native_windows_ambient {
                let runtime_entries: Option<Vec<(String, Option<String>)>> =
                    input.environment.as_ref().map(|m| {
                        m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                    });
                match self.config.resolve_windows_environment_utf16(
                    native_env,
                    runtime_entries.as_deref(),
                ) {
                    Ok(env) => Some(env),
                    Err(err) => {
                        let resp = self.failure_response(
                            id,
                            "validation",
                            &err.to_string(),
                            None,
                            include_result_type,
                        );
                        let _ = self.send_upstream(&resp).await;
                        return;
                    },
                }
            } else {
                None
            };

        #[cfg(windows)]
        let resolved_env = if resolved_env_utf16.is_none() {
            match self.config.resolve_environment(
                &self.ambient_env,
                input.environment.as_ref(),
            ) {
                Ok(env) => Some(env),
                Err(err) => {
                    let resp = self.failure_response(
                        id,
                        "validation",
                        &err.to_string(),
                        None,
                        include_result_type,
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
            }
        } else {
            None
        };

        #[cfg(not(windows))]
        let resolved_env = match self
            .config
            .resolve_environment(&self.ambient_env, input.environment.as_ref())
        {
            Ok(env) => env,
            Err(err) => {
                let resp = self.failure_response(
                    id,
                    "validation",
                    &err.to_string(),
                    None,
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            },
        };

        if let Some(reason) = input.reason.as_deref() {
            info!(reason, "starting restart_server");
        } else {
            info!("starting restart_server");
        }

        self.restart_in_progress = true;
        self.reject_deferred_concurrent_restarts().await;

        // Step 1: Optional pre-restart --build-with (live child untouched).
        let build_outcome = if let Some(cmd) = self.config.build_with.clone() {
            let outcome = self.run_build_with_pump(&cmd, &effective_cwd).await;
            if let Some(pgid) = outcome.teardown_unconfirmed_pgid {
                let reason =
                    outcome.teardown_reason.clone().unwrap_or_else(|| {
                        "build process-group teardown unconfirmed".to_string()
                    });
                let rec = UnconfirmedRecord {
                    pgid,
                    source_kind: "build",
                    reason,
                };
                self.build_unconfirmed = Some(rec.clone());
                self.restart_in_progress = false;
                let resp = self.unconfirmed_refusal_response(
                    id,
                    "build",
                    &rec,
                    Some(&outcome),
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            }
            if !outcome.is_ok() {
                self.restart_in_progress = false;
                let err_msg = if outcome.timed_out {
                    format!(
                        "pre-restart build timed out after {} ms",
                        self.config.build_timeout.as_millis()
                    )
                } else if outcome.cancelled {
                    "pre-restart build cancelled by proxy shutdown".to_string()
                } else {
                    format!(
                        "pre-restart build failed with exit code {}",
                        outcome.exit_code
                    )
                };
                let resp = self.failure_response(
                    id,
                    "build",
                    &err_msg,
                    Some(&outcome),
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            }
            outcome
        } else {
            BuildOutcome::skipped()
        };

        // Post-build / pre-teardown executable selection and preflight:
        // verify explicit relative commands before disrupting the live child.
        let effective_command =
            match self.config.resolve_command_for_directory(
                &effective_cwd,
                directory_overridden,
            ) {
                Ok(cmd) => cmd,
                Err(err) => {
                    self.restart_in_progress = false;
                    let resp = self.failure_response(
                        id,
                        "validation",
                        &err.to_string(),
                        Some(&build_outcome),
                        include_result_type,
                    );
                    let _ = self.send_upstream(&resp).await;
                    return;
                },
            };

        // Step 2: Fail pending client requests and tear down old child.
        self.fail_pending_client_requests("wrapped MCP server is restarting")
            .await;

        if let Some(mut old_child) = self.child.take() {
            let outcome = self.teardown_child_with_pump(&mut old_child).await;
            old_child.stdout_task.abort();
            self.tool_inventory_epoch =
                self.tool_inventory_epoch.wrapping_add(1);
            self.reservation = ToolReservation::Unverified;
            if let TeardownOutcome::Unconfirmed { pgid, reason } = outcome {
                let rec = UnconfirmedRecord {
                    pgid,
                    source_kind: "child",
                    reason,
                };
                self.child_unconfirmed = Some(rec.clone());
                self.restart_in_progress = false;
                let resp = self.unconfirmed_refusal_response(
                    id,
                    "teardown",
                    &rec,
                    Some(&build_outcome),
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            }
        }

        if self.should_stop() {
            self.restart_in_progress = false;
            let resp = self.failure_response(
                id,
                "shutdown",
                "proxy shutting down during restart",
                Some(&build_outcome),
                include_result_type,
            );
            let _ = self.send_upstream(&resp).await;
            return;
        }

        // Step 3: Spawn replacement child using validated effective executable
        // and working directory.
        #[cfg(windows)]
        let spawn_result = if let Some(ref env_utf16) = resolved_env_utf16 {
            self.runtime
                .spawn_child_utf16(
                    &effective_command,
                    &resolved_args,
                    &effective_cwd,
                    env_utf16,
                    self.config.shutdown_timeout,
                )
                .await
        } else {
            self.runtime
                .spawn_child(
                    &effective_command,
                    &resolved_args,
                    &effective_cwd,
                    resolved_env.as_ref().expect("resolved_env present"),
                    self.config.shutdown_timeout,
                )
                .await
        };
        #[cfg(not(windows))]
        let spawn_result = self
            .runtime
            .spawn_child(
                &effective_command,
                &resolved_args,
                &effective_cwd,
                &resolved_env,
                self.config.shutdown_timeout,
            )
            .await;

        let process = match spawn_result {
            Ok(p) => p,
            Err(crate::error::RevolverError::TeardownUnconfirmed {
                pgid,
                source_kind,
                reason,
            }) => {
                let rec = UnconfirmedRecord {
                    pgid,
                    source_kind,
                    reason,
                };
                self.child_unconfirmed = Some(rec.clone());
                self.tool_inventory_epoch =
                    self.tool_inventory_epoch.wrapping_add(1);
                self.reservation = ToolReservation::Unverified;
                self.restart_in_progress = false;
                let resp = self.unconfirmed_refusal_response(
                    id,
                    "spawn",
                    &rec,
                    Some(&build_outcome),
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            },
            Err(err) => {
                self.tool_inventory_epoch =
                    self.tool_inventory_epoch.wrapping_add(1);
                self.reservation = ToolReservation::Unverified;
                self.restart_in_progress = false;
                let resp = self.failure_response(
                    id,
                    "spawn",
                    &err.to_string(),
                    Some(&build_outcome),
                    include_result_type,
                );
                let _ = self.send_upstream(&resp).await;
                return;
            },
        };
        let pid = process.pid();
        let mut candidate = ActiveChild::from_process(process);
        self.tool_inventory_epoch = self.tool_inventory_epoch.wrapping_add(1);
        self.reservation = ToolReservation::Unverified;

        let deadline = Instant::now() + self.config.startup_timeout;

        // Step 4: Readiness and version/capability compatibility gate.
        let (candidate_has_tools, candidate_caps) = match self
            .verify_candidate_readiness(&mut candidate, deadline)
            .await
        {
            Ok(pair) => pair,
            Err(reason) => {
                let unconfirmed =
                    self.teardown_failed_candidate(candidate).await;
                self.restart_in_progress = false;
                let resp = match unconfirmed {
                    Some(rec) => self.unconfirmed_refusal_response(
                        id,
                        "readiness",
                        &rec,
                        Some(&build_outcome),
                        include_result_type,
                    ),
                    None => self.failure_response(
                        id,
                        "readiness",
                        &reason,
                        Some(&build_outcome),
                        include_result_type,
                    ),
                };
                let _ = self.send_upstream(&resp).await;
                return;
            },
        };

        // Step 5: Full epoch-checked paginated tools/list inventory.
        let new_tools = match self
            .scan_candidate_tools(
                &mut candidate,
                candidate_has_tools,
                trigger_meta,
                deadline,
            )
            .await
        {
            ScanOutcome::Clean(tools) => tools,
            ScanOutcome::Collision => {
                let unconfirmed =
                    self.teardown_failed_candidate(candidate).await;
                self.restart_in_progress = false;
                let resp = match unconfirmed {
                    Some(rec) => self.unconfirmed_refusal_response(
                        id,
                        "inventory",
                        &rec,
                        Some(&build_outcome),
                        include_result_type,
                    ),
                    None => self.failure_response(
                        id,
                        "inventory",
                        &format!(
                            "tool name collision: replacement child exposes \
                             '{}'; pass --tool-name <other> to avoid shadowing",
                            self.config.tool_name
                        ),
                        Some(&build_outcome),
                        include_result_type,
                    ),
                };
                let _ = self.send_upstream(&resp).await;
                return;
            },
            ScanOutcome::Unverifiable(reason) => {
                let unconfirmed =
                    self.teardown_failed_candidate(candidate).await;
                self.restart_in_progress = false;
                let resp = match unconfirmed {
                    Some(rec) => self.unconfirmed_refusal_response(
                        id,
                        "inventory",
                        &rec,
                        Some(&build_outcome),
                        include_result_type,
                    ),
                    None => self.failure_response(
                        id,
                        "inventory",
                        &format!(
                            "replacement child tool inventory could not be \
                             verified: {reason}"
                        ),
                        Some(&build_outcome),
                        include_result_type,
                    ),
                };
                let _ = self.send_upstream(&resp).await;
                return;
            },
            ScanOutcome::ChildExited => {
                let unconfirmed =
                    self.teardown_failed_candidate(candidate).await;
                self.restart_in_progress = false;
                let resp = match unconfirmed {
                    Some(rec) => self.unconfirmed_refusal_response(
                        id,
                        "inventory",
                        &rec,
                        Some(&build_outcome),
                        include_result_type,
                    ),
                    None => self.failure_response(
                        id,
                        "inventory",
                        "replacement child exited during tool inventory",
                        Some(&build_outcome),
                        include_result_type,
                    ),
                };
                let _ = self.send_upstream(&resp).await;
                return;
            },
            ScanOutcome::Shutdown => {
                let _ = self.teardown_failed_candidate(candidate).await;
                self.restart_in_progress = false;
                return;
            },
        };

        // Step 6: Promote replacement, compute diff, emit notifications.
        let (baseline_available, tools_added, tools_removed) =
            compute_tool_diff(self.last_verified_tools.as_ref(), &new_tools);
        let tool_count = new_tools.len();

        self.child = Some(candidate);
        if candidate_has_tools.is_some() {
            self.handshake.child_advertised_tools = candidate_has_tools;
        }
        self.reservation = ToolReservation::Reserved {
            child_tools: new_tools.clone(),
        };
        self.last_verified_tools = Some(new_tools);
        self.restart_in_progress = false;

        let effective_caps = candidate_caps
            .or_else(|| self.handshake.advertised_capabilities.clone());
        self.emit_post_restart_notifications(effective_caps.as_ref())
            .await;

        let mut payload = json!({
            "ok": true,
            "arguments": resolved_args,
            "directory": effective_cwd.display().to_string(),
            "build": build_outcome,
            "backend": {
                "restarted": true,
                "running": true,
                "pid": pid,
            },
            "baselineAvailable": baseline_available,
            "toolsAdded": tools_added,
            "toolsRemoved": tools_removed,
            "toolCount": tool_count,
        });
        if let Some(reason) = input.reason
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("reason".to_string(), Value::String(reason));
        }
        let resp = build_tool_call_response_with_result_type(
            id,
            &payload,
            false,
            include_result_type,
        );
        let _ = self.send_upstream(&resp).await;
    }

    async fn reject_deferred_concurrent_restarts(&mut self) {
        let mut kept = VecDeque::with_capacity(self.deferred_client.len());
        while let Some(item) = self.deferred_client.pop_front() {
            if let ClientInput::Frame(ref frame) = item
                && let ClientMessageKind::ToolsCall { id, tool_name, .. } =
                    classify_client_message(&frame.value)
                && tool_name == self.config.tool_name
            {
                let trigger_meta =
                    extract_operational_stateless_meta(&frame.value);
                let resp = self
                    .unsupported_protocol_version_error(
                        &id,
                        trigger_meta.as_ref(),
                    )
                    .unwrap_or_else(|| {
                        let include_result_type = self
                            .tool_call_requires_result_type(
                                trigger_meta.as_ref(),
                            );
                        self.concurrent_restart_response(
                            id,
                            include_result_type,
                        )
                    });
                let _ = self.send_upstream(&resp).await;
                continue;
            }
            kept.push_back(item);
        }
        self.deferred_client = kept;
    }

    async fn run_build_with_pump(
        &mut self,
        command: &str,
        cwd: &Path,
    ) -> BuildOutcome {
        let (cancel_tx, mut build_shutdown_rx) =
            tokio::sync::watch::channel(*self.shutdown_rx.borrow());
        let runtime = self.runtime.clone();
        let cwd = cwd.to_path_buf();
        let ambient_env = self.ambient_env.clone();
        #[cfg(windows)]
        let use_native_ambient = self.native_windows_ambient.is_some();
        let build_timeout = self.config.build_timeout;
        let shutdown_timeout = self.config.shutdown_timeout;
        let cmd = command.to_string();

        let mut build_fut = Box::pin(async move {
            #[cfg(windows)]
            if use_native_ambient {
                return runtime
                    .run_build_native(
                        &cmd,
                        &cwd,
                        &ambient_env,
                        build_timeout,
                        shutdown_timeout,
                        &mut build_shutdown_rx,
                    )
                    .await;
            }
            runtime
                .run_build(
                    &cmd,
                    &cwd,
                    &ambient_env,
                    build_timeout,
                    shutdown_timeout,
                    &mut build_shutdown_rx,
                )
                .await
        });

        loop {
            tokio::select! {
                biased;
                outcome = &mut build_fut => {
                    return outcome;
                }
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || *self.shutdown_rx.borrow() {
                        let _ = cancel_tx.send(true);
                    }
                }
                inp = self.client_rx.recv() => {
                    let ev = inp.unwrap_or(ClientInput::Eof);
                    if self.pump_client_during_wait(ev).await {
                        let _ = cancel_tx.send(true);
                    }
                }
            }
        }
    }

    async fn teardown_child_with_pump(
        &mut self,
        child: &mut ActiveChild,
    ) -> TeardownOutcome {
        let runtime = self.runtime.clone();
        let timeout = self.config.shutdown_timeout;
        let mut td_fut = runtime.teardown_child(&mut child.process, timeout);

        loop {
            let client_ev = tokio::select! {
                biased;
                outcome = &mut td_fut => {
                    return outcome;
                }
                inp = self.client_rx.recv() => {
                    inp.unwrap_or(ClientInput::Eof)
                }
            };
            let _ = self.pump_client_during_wait(client_ev).await;
        }
    }

    async fn teardown_failed_candidate(
        &mut self,
        mut candidate: ActiveChild,
    ) -> Option<UnconfirmedRecord> {
        let outcome = self.teardown_child_with_pump(&mut candidate).await;
        candidate.stdout_task.abort();
        self.tool_inventory_epoch = self.tool_inventory_epoch.wrapping_add(1);
        self.reservation = ToolReservation::Unverified;
        match outcome {
            TeardownOutcome::Confirmed { .. } => None,
            TeardownOutcome::Unconfirmed { pgid, reason } => {
                error!(
                    pgid,
                    %reason,
                    "failed replacement teardown unconfirmed; latching \
                     terminal TeardownUnconfirmed"
                );
                let rec = UnconfirmedRecord {
                    pgid,
                    source_kind: "child",
                    reason,
                };
                self.child_unconfirmed = Some(rec.clone());
                Some(rec)
            },
        }
    }

    async fn emit_post_restart_notifications(
        &mut self,
        effective_caps: Option<&Value>,
    ) {
        match self.config.notify_list_changed {
            NotifyListChanged::Never => {},
            NotifyListChanged::Always => {
                let _ = self
                    .send_upstream(&build_notification(
                        NOTIFY_TOOLS_LIST_CHANGED,
                    ))
                    .await;
                let _ = self
                    .send_upstream(&build_notification(
                        NOTIFY_RESOURCES_LIST_CHANGED,
                    ))
                    .await;
                let _ = self
                    .send_upstream(&build_notification(
                        NOTIFY_PROMPTS_LIST_CHANGED,
                    ))
                    .await;
            },
            NotifyListChanged::Auto => {
                let _ = self
                    .send_upstream(&build_notification(
                        NOTIFY_TOOLS_LIST_CHANGED,
                    ))
                    .await;
                if capability_advertised(effective_caps, "resources") {
                    let _ = self
                        .send_upstream(&build_notification(
                            NOTIFY_RESOURCES_LIST_CHANGED,
                        ))
                        .await;
                }
                if capability_advertised(effective_caps, "prompts") {
                    let _ = self
                        .send_upstream(&build_notification(
                            NOTIFY_PROMPTS_LIST_CHANGED,
                        ))
                        .await;
                }
            },
        }
    }

    pub(super) fn failure_response(
        &self,
        id: Value,
        phase: &str,
        error: &str,
        build: Option<&BuildOutcome>,
        include_result_type: bool,
    ) -> Value {
        let mut payload = json!({
            "ok": false,
            "phase": phase,
            "error": error,
            "backend": {
                "restarted": false,
                "running": self.has_live_child(),
            }
        });
        if let Some(b) = build
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert(
                "build".to_string(),
                serde_json::to_value(b).unwrap_or(Value::Null),
            );
        }
        build_tool_call_response_with_result_type(
            id,
            &payload,
            true,
            include_result_type,
        )
    }

    fn unconfirmed_refusal_response(
        &self,
        id: Value,
        phase: &str,
        rec: &UnconfirmedRecord,
        build: Option<&BuildOutcome>,
        include_result_type: bool,
    ) -> Value {
        let mut payload = json!({
            "ok": false,
            "phase": phase,
            "teardownUnconfirmed": true,
            "unconfirmedPgid": rec.pgid,
            "unconfirmedSource": rec.source_kind,
            "error": format!(
                "terminal TeardownUnconfirmed for {} pgid {} ({}); no \
                 further builds or spawns are permitted; restart the proxy",
                rec.source_kind, rec.pgid, rec.reason
            ),
            "backend": {
                "restarted": false,
                "running": self.has_live_child(),
            }
        });
        if let Some(b) = build
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert(
                "build".to_string(),
                serde_json::to_value(b).unwrap_or(Value::Null),
            );
        }
        build_tool_call_response_with_result_type(
            id,
            &payload,
            true,
            include_result_type,
        )
    }
}

fn capability_advertised(caps: Option<&Value>, key: &str) -> bool {
    caps.and_then(|c| c.get(key))
        .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
}

fn compute_tool_diff(
    previous: Option<&BTreeSet<String>>,
    current: &BTreeSet<String>,
) -> (bool, Vec<String>, Vec<String>) {
    match previous {
        Some(prev) => {
            let added = current.difference(prev).cloned().collect();
            let removed = prev.difference(current).cloned().collect();
            (true, added, removed)
        },
        None => {
            let added = current.iter().cloned().collect();
            (false, added, Vec::new())
        },
    }
}
