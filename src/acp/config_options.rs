//! ACP Session Config Options and legacy Session modes decoding (ADR-0147,
//! ticket #1597).
//!
//! `session/new`, `session/load` and `session/resume` carry initial
//! `configOptions`/`modes`; `config_option_update` replaces the complete option
//! list and `current_mode_update` updates the legacy mode. Malformed or unknown
//! entries are ignored so one bad option never hides a Session's other options.

use serde_json::Value;

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionGroup, SessionConfigOptionKind,
    SessionConfigOptionValue,
};

/// The legacy `modes` state an agent may advertise beside `configOptions`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AcpLegacyModes {
    pub(crate) current_mode_id: String,
    pub(crate) available_modes: Vec<AcpLegacyMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpLegacyMode {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
}

/// The `configOptions` field of a Session response or update, when present and
/// an array. `None` means the field is absent or malformed (the caller leaves
/// existing state intact); an empty array is `Some(vec![])` and replaces the
/// state with no options.
pub(crate) fn config_options_field(value: &Value) -> Option<Vec<SessionConfigOption>> {
    let array = value.get("configOptions")?.as_array()?;
    Some(decode_config_options(array))
}

/// Decode a `configOptions` array in agent order, dropping only malformed
/// entries.
pub(crate) fn decode_config_options(array: &[Value]) -> Vec<SessionConfigOption> {
    array.iter().filter_map(decode_option).collect()
}

fn nonempty_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn decode_option(value: &Value) -> Option<SessionConfigOption> {
    let id = nonempty_str(value, "id")?.to_string();
    let name = nonempty_str(value, "name").unwrap_or(&id).to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let category = nonempty_str(value, "category").map(str::to_string);
    match value.get("type").and_then(Value::as_str)? {
        "select" => decode_select(value, id, name, description, category),
        "boolean" => decode_boolean(value, id, name, description, category),
        _ => None,
    }
}

fn decode_select(
    value: &Value,
    id: String,
    name: String,
    description: Option<String>,
    category: Option<String>,
) -> Option<SessionConfigOption> {
    let current = nonempty_str(value, "currentValue")?.to_string();
    let raw_options = value.get("options")?.as_array()?;
    let grouped = raw_options
        .iter()
        .any(|entry| entry.get("group").is_some() || entry.get("options").is_some());
    let (kind, options, groups) = if grouped {
        let groups = raw_options.iter().filter_map(decode_group).collect::<Vec<_>>();
        (SessionConfigOptionKind::GroupedSelect, Vec::new(), groups)
    } else {
        let options = raw_options.iter().filter_map(decode_choice).collect::<Vec<_>>();
        (SessionConfigOptionKind::Select, options, Vec::new())
    };
    Some(SessionConfigOption {
        id,
        name,
        description,
        category,
        kind,
        current_value: SessionConfigOptionValue::Select(current),
        options,
        groups,
    })
}

fn decode_boolean(
    value: &Value,
    id: String,
    name: String,
    description: Option<String>,
    category: Option<String>,
) -> Option<SessionConfigOption> {
    let current = value.get("currentValue")?.as_bool()?;
    Some(SessionConfigOption {
        id,
        name,
        description,
        category,
        kind: SessionConfigOptionKind::Boolean,
        current_value: SessionConfigOptionValue::Bool(current),
        options: Vec::new(),
        groups: Vec::new(),
    })
}

fn decode_choice(value: &Value) -> Option<SessionConfigOptionChoice> {
    let choice_value = nonempty_str(value, "value")?.to_string();
    let name = nonempty_str(value, "name").unwrap_or(&choice_value).to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(SessionConfigOptionChoice {
        value: choice_value,
        name,
        description,
    })
}

fn decode_group(value: &Value) -> Option<SessionConfigOptionGroup> {
    let raw_options = value.get("options")?.as_array()?;
    let options = raw_options.iter().filter_map(decode_choice).collect::<Vec<_>>();
    let group = nonempty_str(value, "group")
        .or_else(|| nonempty_str(value, "name"))?
        .to_string();
    let name = nonempty_str(value, "name").unwrap_or(&group).to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(SessionConfigOptionGroup {
        group,
        name,
        description,
        options,
    })
}

/// Decode the legacy `modes` field of a Session response, when present.
pub(crate) fn legacy_modes_field(value: &Value) -> Option<AcpLegacyModes> {
    let modes = value.get("modes")?.as_object()?;
    let current_mode_id = modes
        .get("currentModeId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let available_modes = modes
        .get("availableModes")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(decode_legacy_mode).collect())
        .unwrap_or_default();
    Some(AcpLegacyModes {
        current_mode_id,
        available_modes,
    })
}

fn decode_legacy_mode(value: &Value) -> Option<AcpLegacyMode> {
    let id = nonempty_str(value, "id")?.to_string();
    let name = nonempty_str(value, "name").unwrap_or(&id).to_string();
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(AcpLegacyMode {
        id,
        name,
        description,
    })
}

/// The server default mode reported by `session/new`: the active mode config
/// option's `currentValue` when it exists and names a real choice, else the
/// legacy `currentModeId` when it names an available mode. `None` means the
/// default is genuinely unknown and a reset must fail closed.
pub(crate) fn default_mode_from_initial(
    options: Option<&[SessionConfigOption]>,
    modes: Option<&AcpLegacyModes>,
) -> Option<String> {
    if let Some(option) = options.and_then(|options| options.iter().find(|option| option.is_mode())) {
        let current = option.current_value.as_select()?.trim();
        if current.is_empty() || !option.choices().iter().any(|choice| choice.value == current) {
            return None;
        }
        return Some(current.to_string());
    }
    let modes = modes?;
    let current = modes.current_mode_id.trim();
    if !current.is_empty() && modes.available_modes.iter().any(|mode| mode.id == current) {
        Some(current.to_string())
    } else {
        None
    }
}

/// Update one option's current value in place when a response carries no
/// complete option list (a tolerate-extra fallback; ACP normally returns one).
pub(crate) fn apply_current_value(
    options: &mut [SessionConfigOption],
    option_id: &str,
    value: &SessionConfigOptionValue,
) -> bool {
    let Some(option) = options.iter_mut().find(|option| option.id == option_id) else {
        return false;
    };
    option.current_value = value.clone();
    true
}

/// The `config_option_update` notification's params carry `update`.
pub(crate) fn update_config_options(params: &Value) -> Option<Vec<SessionConfigOption>> {
    config_options_field(params.get("update")?)
}

/// The `current_mode_update` notification's new current mode id.
pub(crate) fn update_current_mode(params: &Value) -> Option<String> {
    params
        .get("update")
        .and_then(|update| update.get("currentModeId"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

use std::sync::Arc;

use serde_json::json;

use crate::backend::types::{
    AgentInfo, ChangeScope, ModelOption, ModelScope, ModelSelection, ModelSurface, ModelSurfaceQuery,
};
use crate::error::{BridgeError, Result as BridgeResult};

use super::client::AcpClient;
use super::request::{RpcFailure, request_classified_with_origin};
use super::transport::AcpProcess;

impl AcpClient {
    pub(crate) async fn agents_for_session(&self, session_id: Option<&str>) -> BridgeResult<Vec<AgentInfo>> {
        let Some(session_id) = session_id else {
            return Ok(Vec::new());
        };
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        if let Some(option) = self.session_mode_option(session_id) {
            return Ok(option
                .choices()
                .into_iter()
                .map(|choice| AgentInfo {
                    value: Some(choice.value.clone()),
                    name: if choice.name.is_empty() {
                        choice.value.clone()
                    } else {
                        choice.name.clone()
                    },
                    description: choice.description.clone(),
                    mode: Some("primary".to_string()),
                    hidden: Some(false),
                })
                .collect());
        }
        Ok(self
            .sessions
            .legacy_modes(session_id)
            .map(|modes| {
                modes
                    .available_modes
                    .into_iter()
                    .map(|mode| AgentInfo {
                        value: Some(mode.id),
                        name: mode.name,
                        description: mode.description,
                        mode: Some("primary".to_string()),
                        hidden: Some(false),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    pub(crate) async fn agent_for_session(&self, session_id: &str) -> BridgeResult<Option<String>> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        if let Some(option) = self.session_mode_option(session_id)
            && let Some(current) = option.current_value.as_select()
        {
            return Ok(Some(
                option
                    .choice(current)
                    .map(|choice| choice.name.clone())
                    .unwrap_or_else(|| current.to_string()),
            ));
        }
        let Some(modes) = self.sessions.legacy_modes(session_id) else {
            return Ok(None);
        };
        Ok(modes
            .available_modes
            .iter()
            .find(|mode| mode.id == modes.current_mode_id)
            .map(|mode| mode.name.clone())
            .or_else(|| (!modes.current_mode_id.is_empty()).then(|| modes.current_mode_id.clone())))
    }

    /// The recorded server default mode for `/agent --reset`, validated against
    /// the current mode surface. An unrecorded or no-longer-valid default fails
    /// closed (`None`) instead of selecting the first option.
    pub(crate) async fn default_agent_mode_for_session(
        &self,
        session_id: &str,
    ) -> BridgeResult<Option<String>> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        let Some(default) = self.sessions.default_mode(session_id) else {
            return Ok(None);
        };
        if let Some(option) = self.session_mode_option(session_id) {
            return Ok(option
                .choices()
                .into_iter()
                .any(|choice| choice.value == default)
                .then_some(default));
        }
        if let Some(modes) = self.sessions.legacy_modes(session_id) {
            return Ok(modes
                .available_modes
                .iter()
                .any(|mode| mode.id == default)
                .then_some(default));
        }
        Ok(None)
    }

    pub(crate) async fn session_model_supported(&self, session_id: Option<&str>) -> BridgeResult<bool> {
        let Some(session_id) = session_id else {
            return Ok(false);
        };
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        Ok(self
            .sessions
            .config_options(session_id)
            .is_some_and(|options| options.iter().any(|option| option.is_model())))
    }

    pub(crate) async fn session_agent_supported(&self, session_id: Option<&str>) -> BridgeResult<bool> {
        let Some(session_id) = session_id else {
            return Ok(false);
        };
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        Ok(self.session_mode_option(session_id).is_some()
            || self
                .sessions
                .legacy_modes(session_id)
                .is_some_and(|modes| !modes.available_modes.is_empty()))
    }

    pub(crate) async fn session_settings_supported(&self, session_id: Option<&str>) -> BridgeResult<bool> {
        let Some(session_id) = session_id else {
            return Ok(false);
        };
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        Ok(self
            .sessions
            .config_options(session_id)
            .is_some_and(|options| options.iter().any(|option| option.belongs_to_settings())))
    }

    pub(crate) async fn config_options_for_session(
        &self,
        session_id: &str,
    ) -> BridgeResult<Option<Vec<SessionConfigOption>>> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        Ok(self.sessions.config_options(session_id))
    }

    pub(crate) async fn write_config_option(
        &self,
        session_id: &str,
        option_id: &str,
        value: &SessionConfigOptionValue,
    ) -> BridgeResult<Option<Vec<SessionConfigOption>>> {
        if self.sessions.is_child(session_id) {
            return Err(BridgeError::Client {
                client: "acp",
                detail: "ACP child sessions are observed only; session/set_config_option is not permitted for a child".to_string(),
            });
        }
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let (process, generation) = self.ensure_session_live(session_id).await?;
        let options = self
            .sessions
            .config_options(session_id)
            .ok_or_else(|| BridgeError::Client {
                client: "acp",
                detail: "the ACP Session has no Session Config Options".to_string(),
            })?;
        let option = options
            .into_iter()
            .find(|option| option.id == option_id)
            .ok_or_else(|| BridgeError::Client {
                client: "acp",
                detail: format!("unknown ACP Session config option `{option_id}`"),
            })?;
        self.set_config_option_locked(&process, generation, session_id, &option, value)
            .await
    }

    pub(crate) async fn model_surface_for(&self, query: ModelSurfaceQuery<'_>) -> BridgeResult<ModelSurface> {
        let Some(session_id) = query.session_id else {
            return Ok(ModelSurface::default());
        };
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        let options = self.sessions.config_options(session_id).unwrap_or_default();
        let model_options = options
            .into_iter()
            .filter(|option| option.is_model())
            .collect::<Vec<_>>();
        if model_options.is_empty() {
            return Ok(ModelSurface::default());
        }
        let first = &model_options[0];
        let first_current = first.current_value.as_select().unwrap_or_default().to_string();
        let first_label = first
            .choice(&first_current)
            .map(|choice| choice.name.clone())
            .unwrap_or_else(|| first_current.clone());
        let scopes = model_options
            .iter()
            .map(|option| {
                let current_value = option.current_value.as_select().unwrap_or_default().to_string();
                let current_label = option
                    .choice(&current_value)
                    .map(|choice| choice.name.clone())
                    .unwrap_or_else(|| current_value.clone());
                let choices = option
                    .choices()
                    .into_iter()
                    .map(|choice| {
                        let group = if option.kind == SessionConfigOptionKind::GroupedSelect {
                            option
                                .groups
                                .iter()
                                .find(|group| group.options.iter().any(|entry| entry.value == choice.value))
                                .map(|group| group.name.clone())
                        } else {
                            None
                        };
                        ModelOption {
                            id: choice.value.clone(),
                            variants: Vec::new(),
                            label: Some(choice.name.clone()),
                            value: Some(choice.value.clone()),
                            group,
                            disabled: false,
                            pick: None,
                        }
                    })
                    .collect::<Vec<_>>();
                ModelScope {
                    id: option.id.clone(),
                    title: option.name.clone(),
                    changeable: ChangeScope::ThisTurn,
                    pick: crate::backend::types::PickKind::ConfigOption,
                    options: choices,
                    note: None,
                    free_text: None,
                    intro: Some(format!(
                        "**选择 {}**（立即生效）：\n当前：{}",
                        option.name, current_label
                    )),
                }
            })
            .collect::<Vec<_>>();
        Ok(ModelSurface {
            current: Some(ModelSelection {
                label: first_label,
                reference: first_current,
            }),
            scopes,
        })
    }

    pub(crate) async fn apply_agent_selection(&self, session_id: &str, agent: &str) -> BridgeResult<()> {
        if self.sessions.is_child(session_id) {
            return Err(BridgeError::Client {
                client: "acp",
                detail: "ACP child sessions are observed only; mode changes are not permitted for a child"
                    .to_string(),
            });
        }
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let (process, generation) = self.ensure_session_live(session_id).await?;
        if let Some(option) = self.session_mode_option(session_id) {
            let choice = option
                .choices()
                .into_iter()
                .find(|choice| choice.value == agent)
                .or_else(|| option.choices().into_iter().find(|choice| choice.name == agent))
                .ok_or_else(|| BridgeError::Client {
                    client: "acp",
                    detail: format!("unknown ACP session mode `{agent}`"),
                })?;
            let value = SessionConfigOptionValue::Select(choice.value.clone());
            self.set_config_option_locked(&process, generation, session_id, &option, &value)
                .await?;
            return Ok(());
        }
        let Some(modes) = self.sessions.legacy_modes(session_id) else {
            return Err(BridgeError::Client {
                client: "acp",
                detail: "the ACP Session has no mode options".to_string(),
            });
        };
        let mode = modes
            .available_modes
            .iter()
            .find(|mode| mode.id == agent)
            .or_else(|| modes.available_modes.iter().find(|mode| mode.name == agent))
            .ok_or_else(|| BridgeError::Client {
                client: "acp",
                detail: format!("unknown ACP legacy session mode `{agent}`"),
            })?;
        let (wire_session_id, _cwd) = self.sessions.require_identity(session_id)?;
        let params = json!({ "sessionId": wire_session_id, "modeId": mode.id });
        let _ = process
            .request_with_timeout_with_origin(
                "session/set_mode",
                params,
                self.timeouts.request,
                Arc::clone(&self.request_origins),
                session_id,
            )
            .await
            .map_err(AcpClient::client_error)?;
        self.sessions.apply_legacy_mode_current(session_id, &mode.id);
        Ok(())
    }

    fn session_mode_option(&self, session_id: &str) -> Option<SessionConfigOption> {
        self.sessions
            .config_options(session_id)?
            .into_iter()
            .find(|option| option.is_mode())
    }

    async fn set_config_option_locked(
        &self,
        process: &Arc<AcpProcess>,
        generation: u64,
        session_id: &str,
        option: &SessionConfigOption,
        value: &SessionConfigOptionValue,
    ) -> BridgeResult<Option<Vec<SessionConfigOption>>> {
        let (wire_session_id, _cwd) = self.sessions.require_identity(session_id)?;
        let params = match (&option.kind, value) {
            (SessionConfigOptionKind::Boolean, SessionConfigOptionValue::Bool(flag)) => json!({
                "sessionId": wire_session_id,
                "configId": option.id,
                "type": "boolean",
                "value": flag,
            }),
            (
                SessionConfigOptionKind::Select | SessionConfigOptionKind::GroupedSelect,
                SessionConfigOptionValue::Select(selected),
            ) => {
                if !option.choices().is_empty()
                    && !option.choices().iter().any(|choice| choice.value == *selected)
                {
                    return Err(BridgeError::Client {
                        client: "acp",
                        detail: format!(
                            "invalid value `{selected}` for ACP Session config option `{}`",
                            option.id
                        ),
                    });
                }
                json!({
                    "sessionId": wire_session_id,
                    "configId": option.id,
                    "value": selected,
                })
            }
            _ => {
                return Err(BridgeError::Client {
                    client: "acp",
                    detail: format!(
                        "value type does not match ACP Session config option `{}`",
                        option.id
                    ),
                });
            }
        };
        let result = match request_classified_with_origin(
            process,
            "session/set_config_option",
            params,
            Arc::clone(&self.request_origins),
            session_id,
            self.timeouts.request,
        )
        .await
        {
            Ok(result) => result,
            Err(RpcFailure::NotSent(error)) | Err(RpcFailure::Ambiguous(error)) => {
                return Err(AcpClient::client_error(error));
            }
        };
        if let Some(options) = config_options_field(&result) {
            let stored = (!options.is_empty()).then_some(options.clone());
            let _ = self
                .sessions
                .replace_config_options_for_generation(session_id, generation, stored);
            return Ok(Some(options));
        }
        self.sessions.apply_config_value(session_id, &option.id, value);
        Ok(Some(self.sessions.config_options(session_id).unwrap_or_default()))
    }
}
