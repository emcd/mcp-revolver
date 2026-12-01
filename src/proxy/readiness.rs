//! Post-spawn readiness and protocol-version / capability compatibility
//! verification for stateful (`initialize`) and stateless (`server/discover`)
//! replacement child generations.

use std::time::Instant;

use serde_json::{Value, json};

use super::inventory::WaitInternal;
use super::{
    ActiveChild, ProxyCoordinator, ProxyRuntime, SessionProtocol,
    WriteOutcome, raw_capabilities_has_tools,
};
use crate::protocol::{
    augment_response_capabilities, build_notification,
    extract_protocol_version, extract_supported_versions,
    verify_capabilities_compatible, verify_supported_versions_superset,
};

impl<R: ProxyRuntime> ProxyCoordinator<R> {
    pub(super) async fn verify_candidate_readiness(
        &mut self,
        candidate: &mut ActiveChild,
        deadline: Instant,
    ) -> std::result::Result<(Option<bool>, Option<Value>), String> {
        match self.handshake.protocol {
            SessionProtocol::Unknown => Ok((None, None)),
            SessionProtocol::Stateful => {
                self.verify_stateful_readiness(candidate, deadline).await
            },
            SessionProtocol::Stateless => {
                self.verify_stateless_readiness(candidate, deadline).await
            },
        }
    }

    async fn verify_stateful_readiness(
        &mut self,
        candidate: &mut ActiveChild,
        deadline: Instant,
    ) -> std::result::Result<(Option<bool>, Option<Value>), String> {
        let active_ids = self.active_client_id_set();
        let (key, internal_id) = self.internal_ids.allocate(&active_ids);
        let params = self
            .handshake
            .initialize_params
            .clone()
            .unwrap_or_else(|| json!({}));
        let req = json!({
            "jsonrpc": "2.0",
            "id": internal_id,
            "method": "initialize",
            "params": params,
        });
        match candidate
            .write_frame_until(&req, deadline, &mut self.shutdown_rx)
            .await
        {
            WriteOutcome::Ok => {},
            WriteOutcome::Shutdown => {
                return Err(
                    "proxy shutting down during initialize replay".to_string()
                );
            },
            WriteOutcome::TimedOut => {
                return Err(format!(
                    "replacement child timed out writing initialize after \
                     {} ms",
                    self.config.startup_timeout.as_millis()
                ));
            },
            WriteOutcome::Broken(e) => {
                return Err(format!("failed sending initialize: {e}"));
            },
        }

        let mut resp = match self
            .wait_candidate_internal_response(candidate, &key, None, deadline)
            .await
        {
            WaitInternal::Response(val) => val,
            WaitInternal::Timeout => {
                return Err(format!(
                    "replacement child timed out on initialize replay after \
                     {} ms",
                    self.config.startup_timeout.as_millis()
                ));
            },
            WaitInternal::ChildExited => {
                return Err(
                    "replacement child exited before replying to initialize"
                        .to_string(),
                );
            },
            WaitInternal::Shutdown => {
                return Err(
                    "proxy shutting down during initialize replay".to_string()
                );
            },
            WaitInternal::EpochChanged => {
                return Err(
                    "unexpected epoch change during initialize replay"
                        .to_string(),
                );
            },
        };

        if let Some(err) = resp.get("error") {
            return Err(format!(
                "replacement child rejected replayed initialize: {err}"
            ));
        }
        if let Some(expected_ver) =
            self.handshake.negotiated_protocol_version.as_deref()
        {
            let got_ver = extract_protocol_version(&resp);
            if got_ver.as_deref() != Some(expected_ver) {
                return Err(format!(
                    "protocolVersion mismatch on restart: negotiated \
                     '{expected_ver}', replacement returned '{}'",
                    got_ver.as_deref().unwrap_or("<missing>")
                ));
            }
        }
        let has_tools = raw_capabilities_has_tools(&resp);
        let effective_caps = augment_response_capabilities(&mut resp)
            .ok_or_else(|| {
                "replacement initialize response missing result object"
                    .to_string()
            })?;
        if let Some(baseline) = self.handshake.advertised_capabilities.as_ref()
        {
            verify_capabilities_compatible(baseline, &effective_caps)
                .map_err(|detail| {
                    format!(
                        "capability regression on stateful restart: {detail}"
                    )
                })?;
        }
        if self.handshake.initialized_notification {
            let notif = build_notification("notifications/initialized");
            match candidate
                .write_frame_until(&notif, deadline, &mut self.shutdown_rx)
                .await
            {
                WriteOutcome::Ok => {},
                WriteOutcome::Shutdown => {
                    return Err(
                        "proxy shutting down during notifications/initialized"
                            .to_string(),
                    );
                },
                WriteOutcome::TimedOut => {
                    return Err(format!(
                        "replacement child timed out writing \
                         notifications/initialized after {} ms",
                        self.config.startup_timeout.as_millis()
                    ));
                },
                WriteOutcome::Broken(e) => {
                    return Err(format!(
                        "failed sending notifications/initialized: {e}"
                    ));
                },
            }
        }
        Ok((Some(has_tools), Some(effective_caps)))
    }

    async fn verify_stateless_readiness(
        &mut self,
        candidate: &mut ActiveChild,
        deadline: Instant,
    ) -> std::result::Result<(Option<bool>, Option<Value>), String> {
        let active_ids = self.active_client_id_set();
        let (key, internal_id) = self.internal_ids.allocate(&active_ids);
        let mut req =
            self.handshake.discover_request.clone().unwrap_or_else(|| {
                json!({
                    "jsonrpc": "2.0",
                    "method": "server/discover",
                    "params": {}
                })
            });
        if let Some(obj) = req.as_object_mut() {
            obj.insert("id".to_string(), internal_id);
        }
        match candidate
            .write_frame_until(&req, deadline, &mut self.shutdown_rx)
            .await
        {
            WriteOutcome::Ok => {},
            WriteOutcome::Shutdown => {
                return Err(
                    "proxy shutting down during server/discover".to_string()
                );
            },
            WriteOutcome::TimedOut => {
                return Err(format!(
                    "replacement child timed out writing server/discover \
                     after {} ms",
                    self.config.startup_timeout.as_millis()
                ));
            },
            WriteOutcome::Broken(e) => {
                return Err(format!("failed sending server/discover: {e}"));
            },
        }

        let mut resp = match self
            .wait_candidate_internal_response(candidate, &key, None, deadline)
            .await
        {
            WaitInternal::Response(val) => val,
            WaitInternal::Timeout => {
                return Err(format!(
                    "replacement child timed out on server/discover after \
                     {} ms",
                    self.config.startup_timeout.as_millis()
                ));
            },
            WaitInternal::ChildExited => {
                return Err("replacement child exited before replying to \
                     server/discover"
                    .to_string());
            },
            WaitInternal::Shutdown => {
                return Err(
                    "proxy shutting down during server/discover".to_string()
                );
            },
            WaitInternal::EpochChanged => {
                return Err("unexpected epoch change during server/discover"
                    .to_string());
            },
        };

        if let Some(err) = resp.get("error") {
            return Err(format!(
                "replacement child rejected server/discover: {err}"
            ));
        }
        if let Some(initial_versions) =
            self.handshake.initial_supported_versions.as_ref()
        {
            let repl_versions =
                extract_supported_versions(&resp).ok_or_else(|| {
                    "replacement server/discover response missing \
                     supportedVersions array"
                        .to_string()
                })?;
            if let Err(missing) = verify_supported_versions_superset(
                initial_versions,
                &repl_versions,
            ) {
                return Err(format!(
                    "stateless server/discover version regression: \
                     replacement omitted initially advertised \
                     supportedVersions {missing:?}"
                ));
            }
        }
        let has_tools = raw_capabilities_has_tools(&resp);
        let effective_caps = augment_response_capabilities(&mut resp)
            .ok_or_else(|| {
                "replacement server/discover response missing result object"
                    .to_string()
            })?;
        if let Some(baseline) = self.handshake.advertised_capabilities.as_ref()
        {
            verify_capabilities_compatible(baseline, &effective_caps)
                .map_err(|detail| {
                    format!(
                        "capability regression on stateless restart: {detail}"
                    )
                })?;
        }
        Ok((Some(has_tools), Some(effective_caps)))
    }
}
