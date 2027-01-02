//! The `session/update` notification fold (#1590, #1600).

use serde_json::Value;

use crate::acp::config_options::{update_config_options, update_current_mode};
use crate::backend::types::SessionConfigOptionValue;

use super::{AcpSession, AcpSessionStore, ChunkKind, PersistedAcpSession, text_chunk};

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
        let (valid, abandoned) = match state.sessions.get(&neutral) {
            Some(session) => (
                session.generation == generation && session.wire_id == wire_session_id && !session.abandoned,
                session.abandoned,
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
            let update =
                Self::handle_subagent_update(&mut state, &self.client_id, &neutral, generation, update);
            if update.changed
                && let Err(error) = self.persist_records(&state.persisted)
            {
                update.rollback(&mut state, &self.client_id);
                tracing::warn!(
                    "ACP child registration rolled back because sidecar persistence failed: {error}"
                );
            }
            return;
        }
        let mut target = neutral.clone();
        if matches!(kind, "session_message" | "session_message_chunk") {
            match route_session_message(
                &state,
                &neutral,
                generation,
                wire_session_id,
                kind,
                params,
                update,
            ) {
                MessageRoute::Outer => {}
                MessageRoute::Child(child_id) => target = child_id,
                MessageRoute::Ignore => {
                    tracing::debug!(
                        session = %neutral,
                        wire = %wire_session_id,
                        update = kind,
                        "ignoring ACP session message whose recipient is not a known child"
                    );
                    return;
                }
            }
        }
        if kind == "session_info_update" {
            self.apply_session_info_update(&mut state, &target, update);
            return;
        }
        if let Some(session) = state.sessions.get_mut(&target) {
            apply_session_update(session, kind, params, &target);
        }
    }

    fn apply_session_info_update(&self, state: &mut super::StoreState, target: &str, update: &Value) {
        let previous = state.sessions.get(target).map(|session| {
            (
                session.title.clone(),
                session.title_updated_ms,
                session.updated_ms,
                session.last_time_ms,
            )
        });
        let changed = state
            .sessions
            .get_mut(target)
            .is_some_and(|session| session.apply_session_info_update(update));
        if !changed {
            return;
        }
        let Some(session) = state.sessions.get(target) else {
            return;
        };
        let mut persisted = state.persisted.clone();
        let mut record = persisted
            .get(&self.client_id, target)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(session));
        record.title = session.title.clone();
        record.title_updated_ms = session.title_updated_ms;
        record.updated_ms = session.updated_ms;
        record.lost = session.lost.clone();
        persisted.insert(&self.client_id, target, record);
        if let Err(error) = self.persist_records(&persisted) {
            if let (Some((title, title_updated_ms, updated_ms, last_time_ms)), Some(session)) =
                (previous, state.sessions.get_mut(target))
            {
                session.title = title;
                session.title_updated_ms = title_updated_ms;
                session.updated_ms = updated_ms;
                session.last_time_ms = last_time_ms;
            }
            tracing::warn!(
                session = %target,
                "ACP session_info_update could not be persisted: {error}"
            );
        } else {
            state.persisted = persisted;
        }
    }
}

enum MessageRoute {
    Outer,
    Child(String),
    Ignore,
}

fn route_session_message(
    state: &super::StoreState,
    outer_id: &str,
    generation: u64,
    outer_wire: &str,
    kind: &str,
    params: &Value,
    update: &Value,
) -> MessageRoute {
    let recipient = update
        .get("recipientSessionId")
        .or_else(|| params.get("recipientSessionId"));
    let Some(recipient) = recipient else {
        if kind == "session_message_chunk" {
            return route_chunk_by_message_id(state, outer_id, generation, update);
        }
        return MessageRoute::Outer;
    };
    let Some(recipient_wire) = recipient.as_str() else {
        return MessageRoute::Ignore;
    };
    if recipient_wire == outer_wire {
        return MessageRoute::Outer;
    }
    let Some(outer) = state.sessions.get(outer_id) else {
        return MessageRoute::Ignore;
    };
    let mut matches = state.sessions.values().filter(|session| {
        session.generation == generation
            && session.lost.is_none()
            && !session.abandoned
            && session.wire_id == recipient_wire
            && session
                .child
                .as_ref()
                .is_some_and(|child| child.parent_id == outer_id)
    });
    if let Some(child) = matches.next() {
        if matches.next().is_some() {
            return MessageRoute::Ignore;
        }
        return MessageRoute::Child(child.id.clone());
    }
    if let Some(parent_id) = outer.child.as_ref().map(|child| child.parent_id.as_str())
        && let Some(parent) = state.sessions.get(parent_id)
        && parent.generation == generation
        && parent.wire_id == recipient_wire
        && parent.lost.is_none()
        && !parent.abandoned
    {
        return MessageRoute::Outer;
    }
    MessageRoute::Ignore
}

fn route_chunk_by_message_id(
    state: &super::StoreState,
    outer_id: &str,
    generation: u64,
    update: &Value,
) -> MessageRoute {
    let Some(message_id) = update.get("messageId").and_then(Value::as_str) else {
        return MessageRoute::Outer;
    };
    if state.sessions.get(outer_id).is_some_and(|session| {
        session
            .messages
            .iter()
            .any(|message| message.id.as_str() == message_id)
    }) {
        return MessageRoute::Outer;
    }
    let holders: Vec<&AcpSession> = state
        .sessions
        .values()
        .filter(|session| {
            session
                .messages
                .iter()
                .any(|message| message.id.as_str() == message_id)
        })
        .collect();
    match holders.as_slice() {
        [] => MessageRoute::Outer,
        [holder]
            if holder.generation == generation
                && holder.lost.is_none()
                && !holder.abandoned
                && holder
                    .child
                    .as_ref()
                    .is_some_and(|child| child.parent_id == outer_id) =>
        {
            MessageRoute::Child(holder.id.clone())
        }
        _ => MessageRoute::Ignore,
    }
}

fn apply_session_update(session: &mut AcpSession, kind: &str, params: &Value, neutral: &str) {
    let Some(update) = params.get("update") else {
        return;
    };
    if kind == "config_option_update" {
        if let Some(options) = update_config_options(params) {
            session.config_options = (!options.is_empty()).then_some(options);
            session.touch_updated();
        }
        return;
    }
    if kind == "current_mode_update" {
        if let Some(mode_id) = update_current_mode(params) {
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
