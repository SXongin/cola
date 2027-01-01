//! Restoring a mapped ACP Session across process respawn or cola restart.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::backend::types::{SessionConfigOption, SessionConfigOptionValue};
use crate::error::{BridgeError, Result as BridgeResult};

use super::initialize::AcpSessionSurfaces;
use crate::acp::client::{AcpClient, lost_no_restore_error, lost_restore_error};
use crate::acp::config_options::{config_options_field, legacy_modes_field};
use crate::acp::transport::AcpProcess;

fn restore_config_entries(options: &[SessionConfigOption]) -> Vec<Value> {
    options
        .iter()
        .filter_map(|option| match &option.current_value {
            SessionConfigOptionValue::Select(value) if !value.is_empty() => Some(json!({
                "configId": option.id,
                "value": value,
            })),
            SessionConfigOptionValue::Bool(value) => Some(json!({
                "configId": option.id,
                "type": "boolean",
                "value": value,
            })),
            SessionConfigOptionValue::Select(_) => None,
        })
        .collect()
}

impl AcpClient {
    /// Resume or load one mapped Session on the live agent process. Children
    /// start unconfirmed with empty capabilities around the restore request;
    /// `session/load` replay state/capabilities before its response are
    /// historical and ignored by the update fold.
    pub(super) async fn restore_session_live(
        &self,
        session_id: &str,
        session_generation: u64,
    ) -> BridgeResult<(Arc<AcpProcess>, u64)> {
        if let Some(result) = self
            .restore_on_attached_live(session_id, session_generation)
            .await?
        {
            return Ok(result);
        }
        let (process, generation, initialize) = self.attached_with_initialize().await?;
        let surfaces = initialize.session_surfaces();
        if !surfaces.resume && !surfaces.load_session {
            return Err(lost_no_restore_error(session_id, "is not running"));
        }
        let Some((wire_id, cwd)) = self.sessions.identity(session_id) else {
            return Err(BridgeError::SessionNotFound(session_id.to_string()));
        };
        let mut params = json!({ "sessionId": wire_id, "cwd": cwd, "mcpServers": [] });
        if surfaces.options {
            let entries = self
                .sessions
                .config_options(session_id)
                .map(|options| restore_config_entries(&options))
                .unwrap_or_default();
            if !entries.is_empty() {
                params["configOptions"] = Value::Array(entries);
            }
        }
        let restored = self
            .send_restore_request(session_id, generation, &process, surfaces, params)
            .await?;
        if let Some(options) = config_options_field(&restored) {
            self.sessions.replace_config_options_for_generation(
                session_id,
                generation,
                (!options.is_empty()).then_some(options),
            );
        }
        if let Some(modes) = legacy_modes_field(&restored) {
            self.sessions.set_legacy_modes(session_id, Some(modes));
        }
        Ok((process, generation))
    }

    async fn restore_on_attached_live(
        &self,
        session_id: &str,
        session_generation: u64,
    ) -> BridgeResult<Option<(Arc<AcpProcess>, u64)>> {
        let known = {
            let slot = self.attached.lock().await;
            match slot.as_ref() {
                Some(attached) => {
                    let alive = attached.process.is_alive().await;
                    if session_generation != 0 && attached.generation == session_generation && alive {
                        return Ok(Some((Arc::clone(&attached.process), attached.generation)));
                    }
                    let surfaces = attached.initialize.session_surfaces();
                    if alive
                        && !surfaces.resume
                        && !surfaces.load_session
                        && !self.sessions.is_restored(session_id)
                        && self.sessions.route_matches(session_id, attached.generation)
                    {
                        let generation = attached.generation;
                        self.sessions.bind_resumed(session_id, generation);
                        return Ok(Some((Arc::clone(&attached.process), generation)));
                    }
                    Some((surfaces, alive, attached.generation))
                }
                None => None,
            }
        };
        if let Some((surfaces, alive, attached_generation)) = known
            && !surfaces.resume
            && !surfaces.load_session
        {
            let cause = if !alive {
                "process exited"
            } else if session_generation == 0 {
                "is not active on the process"
            } else if attached_generation != session_generation {
                "process restarted"
            } else {
                "is not running"
            };
            return Err(lost_no_restore_error(session_id, cause));
        }
        Ok(None)
    }

    async fn send_restore_request(
        &self,
        session_id: &str,
        generation: u64,
        process: &AcpProcess,
        surfaces: AcpSessionSurfaces,
        params: Value,
    ) -> BridgeResult<Value> {
        if surfaces.resume {
            self.sessions.clear_children_state_for_parent(session_id);
            let result = match process
                .request_with_timeout_with_origin(
                    "session/resume",
                    params,
                    self.timeouts.request,
                    Arc::clone(&self.request_origins),
                    session_id,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    self.sessions.clear_children_state_for_parent(session_id);
                    return Err(lost_restore_error(
                        session_id,
                        format!("session/resume failed: {error}"),
                    ));
                }
            };
            self.sessions.bind_resumed(session_id, generation);
            return Ok(result);
        }
        self.sessions.begin_load(session_id, generation);
        match process
            .request_with_timeout_with_origin(
                "session/load",
                params,
                self.timeouts.request,
                Arc::clone(&self.request_origins),
                session_id,
            )
            .await
        {
            Ok(result) => {
                self.sessions.finish_load(session_id, generation);
                Ok(result)
            }
            Err(error) => match self.sessions.fail_load(session_id, generation) {
                Ok(()) => Err(lost_restore_error(
                    session_id,
                    format!("session/load failed: {error}"),
                )),
                Err(cleanup) => Err(lost_restore_error(
                    session_id,
                    format!("session/load failed: {error}; child cleanup failed: {cleanup}"),
                )),
            },
        }
    }
}
