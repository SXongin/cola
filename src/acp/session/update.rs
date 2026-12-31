//! The `session/update` notification fold (#1590, #1600).

use serde_json::Value;

use crate::acp::config_options::{update_config_options, update_current_mode};
use crate::backend::types::SessionConfigOptionValue;

use super::child::session_loading;
use super::{AcpSession, AcpSessionStore, ChunkKind, text_chunk};

impl AcpSessionStore {
    /// Fold one `session/update` params payload emitted by `generation` into
    /// the matching Session read model. An update can never reach a newer
    /// generation's Session that reuses the same wire session id.
    pub(crate) fn apply_update(&self, generation: u64, params: &Value) {
        let Some(wire_session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        let mut state = self.state.lock().expect("acp sessions");
        let Some(neutral) = state
            .routes
            .get(&(generation, wire_session_id.to_string()))
            .cloned()
        else {
            tracing::debug!(session = %wire_session_id, generation, "ACP update for unknown session");
            return;
        };
        let (valid, abandoned, historical) = match state.sessions.get(&neutral) {
            Some(session) => (
                session.generation == generation && session.wire_id == wire_session_id && !session.abandoned,
                session.abandoned,
                session_loading(&state, &neutral),
            ),
            None => {
                tracing::debug!(session = %neutral, "ACP update route has no session");
                return;
            }
        };
        if !valid {
            if abandoned {
                tracing::debug!(session = %neutral, "ignoring ACP update for an abandoned session");
            } else {
                tracing::debug!(session = %neutral, generation, "ACP update generation mismatch");
            }
            return;
        }
        if kind == "subagent_update" {
            let persist =
                Self::handle_subagent_update(&mut state, &self.client_id, &neutral, generation, update);
            if persist && let Err(error) = self.persist_records(&state.persisted) {
                tracing::warn!("could not persist ACP child session relation: {error}");
            }
            return;
        }
        let child_historical = historical
            && state
                .sessions
                .get(&neutral)
                .is_some_and(|session| session.child.is_some());
        if let Some(session) = state.sessions.get_mut(&neutral) {
            apply_session_update(session, kind, params, child_historical, &neutral);
        }
    }
}

fn apply_session_update(
    session: &mut AcpSession,
    kind: &str,
    params: &Value,
    historical: bool,
    neutral: &str,
) {
    let Some(update) = params.get("update") else {
        return;
    };
    if kind == "config_option_update" {
        if !historical && let Some(options) = update_config_options(params) {
            session.config_options = (!options.is_empty()).then_some(options);
            session.touch_updated();
        }
        return;
    }
    if kind == "current_mode_update" {
        if !historical && let Some(mode_id) = update_current_mode(params) {
            if let Some(modes) = session.legacy_modes.as_mut() {
                modes.current_mode_id = mode_id.clone();
            }
            if let Some(options) = session.config_options.as_mut()
                && let Some(option) = options.iter_mut().find(|option| option.is_mode())
            {
                option.current_value = SessionConfigOptionValue::Select(mode_id);
            }
            session.touch_updated();
        }
        return;
    }
    if session.discard_updates
        || session
            .active_turn
            .as_ref()
            .is_some_and(|active| active.timed_out)
    {
        tracing::debug!(session = %neutral, "ignoring ACP update for a timed-out turn");
        return;
    }
    apply_update_kind(session, kind, update, neutral);
}

fn apply_update_kind(session: &mut AcpSession, kind: &str, update: &Value, neutral: &str) {
    match kind {
        "agent_message_chunk" | "agent_thought_chunk" => {
            session.active_external_user = None;
            if let Some(text) = text_chunk(update) {
                let chunk = if kind == "agent_message_chunk" {
                    ChunkKind::Text
                } else {
                    ChunkKind::Reasoning
                };
                session.append_assistant_chunk(chunk, &text);
            }
        }
        "user_message_chunk" => {
            if let Some(text) = text_chunk(update) {
                session.append_external_user_chunk(&text);
            }
        }
        "session_message" => session.apply_session_message(update),
        "session_message_chunk" => session.apply_session_message_chunk(update),
        other => {
            // A non-user update ends a run of external user chunks, so two
            // chunks separated by a tool call or compaction stay two
            // distinct user messages rather than merging.
            session.active_external_user = None;
            apply_tool_or_plan_update(session, other, update, neutral);
        }
    }
}

fn apply_tool_or_plan_update(session: &mut AcpSession, kind: &str, update: &Value, neutral: &str) {
    match kind {
        "tool_call" => session.apply_tool_call(update),
        "tool_call_update" => session.apply_tool_call_update(update),
        "plan" => session.apply_plan(update),
        "plan_update" => session.apply_plan_update(update),
        "plan_removed" => session.apply_plan_removed(update),
        "compaction_update" => session.apply_compaction_update(update),
        "compaction_summary_chunk" => session.apply_compaction_summary_chunk(update),
        "usage_update" => session.apply_usage_update(update),
        other => {
            tracing::debug!(
                session = %neutral,
                update = %other,
                "ignoring ACP session update not modelled in this slice"
            );
        }
    }
}
