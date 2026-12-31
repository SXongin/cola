//! ACP subagent child session state and neutral Agent Run projection (#1600).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::backend::runs::child_run_activity;
use crate::backend::types::SessionStatus;
use crate::backend::{
    AgentRun, ChildEvidence, MessageId, MessageRole, MessageTime, Part, Phase, RunActivity, RunStatus,
    SessionTranscript, TextPart, TranscriptMessage,
};
use crate::error::{BridgeError, Result as BridgeResult};

use super::super::plan::PlanBook;
use super::{AcpSession, AcpSessionStore, PersistedAcpSession, StoreState, allocate_neutral};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum ChildWorkState {
    Unconfirmed,
    Running,
    RequiresAction,
    Idle {
        stop_reason: Option<String>,
        error: Option<Value>,
    },
    Unknown,
}

#[derive(Debug, Clone)]
pub(super) struct ChildSession {
    pub(super) parent_id: String,
    description: Option<String>,
    cancel: bool,
    state: ChildWorkState,
    state_at: Option<i64>,
    run_started_at: Option<i64>,
    announced_at: i64,
    announced_seq: u64,
    cwd_override: Option<String>,
    additional_dirs_override: Option<Vec<String>>,
}

pub(super) fn advance_clock(state: &mut StoreState) -> i64 {
    let now = jiff::Timestamp::now().as_millisecond();
    let next = now.max(state.clock.saturating_add(1));
    state.clock = next;
    next
}

pub(super) fn effective_workspace(state: &StoreState, session_id: &str) -> Option<(String, Vec<String>)> {
    fn walk(state: &StoreState, session_id: &str, depth: usize) -> Option<(String, Vec<String>)> {
        if depth > 32 {
            return None;
        }
        let session = state.sessions.get(session_id)?;
        let Some(child) = &session.child else {
            return Some((session.cwd.clone(), Vec::new()));
        };
        let (parent_cwd, parent_dirs) =
            walk(state, &child.parent_id, depth + 1).unwrap_or_else(|| (session.cwd.clone(), Vec::new()));
        Some((
            child.cwd_override.clone().unwrap_or(parent_cwd),
            child.additional_dirs_override.clone().unwrap_or(parent_dirs),
        ))
    }
    walk(state, session_id, 0)
}

pub(super) fn session_loading(state: &StoreState, session_id: &str) -> bool {
    let mut current = Some(session_id);
    let mut depth = 0;
    while let Some(id) = current {
        if depth > 32 {
            break;
        }
        let Some(session) = state.sessions.get(id) else {
            break;
        };
        if session.loading {
            return true;
        }
        current = session.child.as_ref().map(|child| child.parent_id.as_str());
        depth += 1;
    }
    false
}

fn idle_run_status(stop_reason: Option<&str>, has_error: bool) -> RunStatus {
    if has_error {
        return RunStatus::Failed;
    }
    match stop_reason {
        Some("cancelled") => RunStatus::Cancelled,
        Some("error") | Some("refusal") => RunStatus::Failed,
        Some("end_turn" | "max_tokens" | "max_turn_requests") | None => RunStatus::Completed,
        Some(_) => RunStatus::Unknown,
    }
}

fn parse_child_state(value: &Value) -> ChildWorkState {
    let Some(object) = value.as_object() else {
        return ChildWorkState::Unknown;
    };
    let Some(state) = object.get("state").and_then(Value::as_str) else {
        return ChildWorkState::Unknown;
    };
    match state {
        "running" => ChildWorkState::Running,
        "requires_action" => ChildWorkState::RequiresAction,
        "idle" => ChildWorkState::Idle {
            stop_reason: object
                .get("stopReason")
                .and_then(Value::as_str)
                .map(str::to_string),
            error: object.get("error").cloned().filter(|error| !error.is_null()),
        },
        _ => ChildWorkState::Unknown,
    }
}

fn parse_child_capabilities(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("cancel").is_some_and(Value::is_object)
}

fn apply_child_state(child: &mut ChildSession, next: ChildWorkState, now: i64) {
    let was_live = matches!(
        child.state,
        ChildWorkState::Running | ChildWorkState::RequiresAction
    );
    let now_live = matches!(next, ChildWorkState::Running | ChildWorkState::RequiresAction);
    if now_live && !was_live {
        child.run_started_at = Some(now);
    }
    child.state = next;
    child.state_at = Some(now);
}

fn child_connected(session: &AcpSession, enforce: bool, live_generation: Option<u64>) -> bool {
    if !enforce {
        return true;
    }
    live_generation == Some(session.generation)
}

fn child_run_status(child: &ChildSession, connected: bool) -> RunStatus {
    if !connected
        && matches!(
            child.state,
            ChildWorkState::Running | ChildWorkState::RequiresAction
        )
    {
        return RunStatus::Unknown;
    }
    match &child.state {
        ChildWorkState::Unconfirmed | ChildWorkState::Unknown => RunStatus::Unknown,
        ChildWorkState::Running | ChildWorkState::RequiresAction => RunStatus::Running,
        ChildWorkState::Idle { stop_reason, error } => {
            idle_run_status(stop_reason.as_deref(), error.is_some())
        }
    }
}

fn child_run_label(child: &ChildSession, title: Option<&str>, child_id: &str) -> String {
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) {
        return title.to_string();
    }
    if let Some(description) = &child.description
        && let Some(line) = description.lines().map(str::trim).find(|line| !line.is_empty())
    {
        return line.to_string();
    }
    child_id.to_string()
}

impl ChildSession {
    pub(super) fn restored(parent_id: String, announced_at: i64) -> Self {
        Self {
            parent_id,
            description: None,
            cancel: false,
            state: ChildWorkState::Unconfirmed,
            state_at: None,
            run_started_at: None,
            announced_at,
            announced_seq: 0,
            cwd_override: None,
            additional_dirs_override: None,
        }
    }
}

impl AcpSessionStore {
    pub(crate) fn child_status(
        &self,
        session_id: &str,
        live_generation: Option<u64>,
    ) -> Option<SessionStatus> {
        let state = self.state.lock().expect("acp sessions");
        let session = state.sessions.get(session_id)?;
        let child = session.child.as_ref()?;
        let connected = live_generation == Some(session.generation);
        Some(match child.state {
            ChildWorkState::Running | ChildWorkState::RequiresAction if connected => SessionStatus::Busy,
            _ => SessionStatus::Idle,
        })
    }

    pub(crate) fn is_child(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .is_some_and(|session| session.child.is_some())
    }

    pub(crate) fn workspace_for(&self, session_id: &str) -> Option<(String, Vec<String>)> {
        let state = self.state.lock().expect("acp sessions");
        effective_workspace(&state, session_id)
    }

    pub(crate) fn child_cancel_target(&self, session_id: &str) -> Option<(String, u64, bool)> {
        let state = self.state.lock().expect("acp sessions");
        let session = state.sessions.get(session_id)?;
        let child = session.child.as_ref()?;
        Some((session.wire_id.clone(), session.generation, child.cancel))
    }

    pub(crate) fn mark_generation_disconnected(&self, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        let child_routes: Vec<(u64, String)> = state
            .routes
            .iter()
            .filter(|((route_generation, _), neutral)| {
                *route_generation == generation
                    && state
                        .sessions
                        .get(*neutral)
                        .is_some_and(|session| session.child.is_some())
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in child_routes {
            state.routes.remove(&key);
        }
        let stamp = advance_clock(&mut state);
        for session in state.sessions.values_mut() {
            if session.generation != generation {
                continue;
            }
            let Some(child) = session.child.as_mut() else {
                continue;
            };
            child.cancel = false;
            if matches!(
                child.state,
                ChildWorkState::Running | ChildWorkState::RequiresAction
            ) {
                child.state = ChildWorkState::Unconfirmed;
                child.state_at = Some(stamp);
            }
        }
    }

    pub(super) fn clear_children_state(state: &mut StoreState, parent_id: &str) {
        let mut now = None;
        let child_ids: Vec<String> = state
            .sessions
            .iter()
            .filter(|(_, session)| {
                session
                    .child
                    .as_ref()
                    .is_some_and(|child| child.parent_id == parent_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for child_id in child_ids {
            Self::clear_children_state(state, &child_id);
            let stamp = if now.is_some() {
                now
            } else {
                let stamp = advance_clock(state);
                now = Some(stamp);
                now
            };
            if let Some(session) = state.sessions.get_mut(&child_id)
                && let Some(child) = session.child.as_mut()
            {
                child.state = ChildWorkState::Unconfirmed;
                child.state_at = stamp;
                child.cancel = false;
            }
        }
    }

    pub(crate) fn clear_children_state_for_parent(&self, session_id: &str) {
        let mut state = self.state.lock().expect("acp sessions");
        Self::clear_children_state(&mut state, session_id);
    }

    pub(crate) fn finish_load(&self, session_id: &str, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id)
            && session.generation == generation
        {
            session.loading = false;
        }
    }

    pub(crate) fn child_evidence(
        &self,
        child_id: &str,
        live_generation: Option<u64>,
    ) -> BridgeResult<ChildEvidence> {
        let state = self.state.lock().expect("acp sessions");
        let session = state
            .sessions
            .get(child_id)
            .ok_or_else(|| BridgeError::SessionNotFound(child_id.to_string()))?;
        let child = session.child.as_ref().ok_or_else(|| BridgeError::Client {
            client: "acp",
            detail: format!("ACP session `{child_id}` is not a child session"),
        })?;
        let connected = live_generation == Some(session.generation);
        if !connected
            && matches!(
                child.state,
                ChildWorkState::Running | ChildWorkState::RequiresAction
            )
        {
            return Ok(ChildEvidence::Unfinished);
        }
        if let ChildWorkState::Idle { stop_reason, error } = &child.state {
            let status = idle_run_status(stop_reason.as_deref(), error.is_some());
            if status.is_terminal() {
                let completed_at = child
                    .state_at
                    .or(child.run_started_at)
                    .unwrap_or(child.announced_at);
                return Ok(ChildEvidence::Terminal {
                    completed_at,
                    started_at: child.run_started_at.or(Some(completed_at)),
                });
            }
        }
        Ok(ChildEvidence::Unfinished)
    }

    /// Register or patch one child association announced on its immediate
    /// parent (`subagent_update`, ACP v1 subagents). The first update for an
    /// unknown child creates the child session and routes its wire id; later
    /// updates patch only the fields present. A child is never reparented and
    /// cycles are refused.
    pub(super) fn handle_subagent_update(
        state: &mut StoreState,
        client_id: &str,
        parent_neutral: &str,
        generation: u64,
        update: &Value,
    ) -> bool {
        let Some(child_wire) = update
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        let Some(parent_wire) = state
            .sessions
            .get(parent_neutral)
            .map(|session| session.wire_id.clone())
        else {
            return false;
        };
        if child_wire == parent_wire {
            return false;
        }
        let historical = session_loading(state, parent_neutral);
        let Some(child_id) = resolve_child(state, parent_neutral, generation, child_wire) else {
            return false;
        };
        let stamp = advance_clock(state);
        let old_generation = state.sessions.get(&child_id).map(|session| session.generation);
        if let Some(old_generation) = old_generation
            && old_generation != generation
        {
            if old_generation != 0 {
                state.routes.remove(&(old_generation, child_wire.to_string()));
            }
            state
                .routes
                .insert((generation, child_wire.to_string()), child_id.clone());
        }
        let Some(session) = state.sessions.get_mut(&child_id) else {
            return false;
        };
        if session.generation != generation {
            session.generation = generation;
            session.lost = None;
            if let Some(child) = session.child.as_mut() {
                child.cancel = false;
                if matches!(
                    child.state,
                    ChildWorkState::Running | ChildWorkState::RequiresAction
                ) {
                    child.state = ChildWorkState::Unconfirmed;
                    child.state_at = Some(stamp);
                }
            }
        }
        apply_child_patch(session, update, historical, stamp);
        session.updated_ms = session.updated_ms.max(stamp);
        session.last_time_ms = session.last_time_ms.max(stamp);
        let Some(effective_cwd) = effective_workspace(state, &child_id).map(|(cwd, _)| cwd) else {
            return false;
        };
        let Some(session) = state.sessions.get_mut(&child_id) else {
            return false;
        };
        session.cwd = effective_cwd;
        let fresh = PersistedAcpSession::from_session(session);
        let changed = state.persisted.get(client_id, &child_id).is_none_or(|old| {
            old.wire_id != fresh.wire_id
                || old.cwd != fresh.cwd
                || old.title != fresh.title
                || old.parent_id != fresh.parent_id
                || old.created_ms != fresh.created_ms
        });
        if changed {
            state.persisted.insert(client_id, &child_id, fresh);
        }
        changed
    }
}

fn resolve_child(
    state: &mut StoreState,
    parent_neutral: &str,
    generation: u64,
    child_wire: &str,
) -> Option<String> {
    let existing = state
        .sessions
        .iter()
        .find(|(_, session)| session.wire_id == child_wire && session.child.is_some())
        .map(|(id, _)| id.clone());
    if let Some(existing) = existing {
        let session = state.sessions.get(&existing)?;
        let child = session.child.as_ref()?;
        if child.parent_id != parent_neutral {
            return None;
        }
        return Some(existing);
    }
    if state
        .sessions
        .values()
        .any(|session| session.wire_id == child_wire)
    {
        return None;
    }
    let now = advance_clock(state);
    let neutral = allocate_neutral(state, child_wire, generation);
    state.next_child_seq += 1;
    let seq = state.next_child_seq;
    let session = AcpSession::new_child(
        neutral.clone(),
        child_wire.to_string(),
        parent_neutral.to_string(),
        generation,
        now,
        seq,
    );
    state.sessions.insert(neutral.clone(), session);
    state
        .routes
        .insert((generation, child_wire.to_string()), neutral.clone());
    Some(neutral)
}

fn apply_child_patch(session: &mut AcpSession, update: &Value, historical: bool, stamp: i64) {
    if let Some(title) = update.get("title") {
        session.title = match title {
            Value::Null => None,
            Value::String(title) => Some(title.clone()),
            _ => session.title.clone(),
        };
    }
    let Some(child) = session.child.as_mut() else {
        return;
    };
    if let Some(description) = update.get("description") {
        child.description = match description {
            Value::Null => None,
            Value::String(description) => Some(description.clone()),
            _ => child.description.clone(),
        };
    }
    if let Some(capabilities) = update.get("capabilities")
        && !historical
    {
        child.cancel = match capabilities {
            Value::Null => false,
            other => parse_child_capabilities(other),
        };
    }
    if let Some(state_value) = update.get("state")
        && !historical
    {
        if state_value.is_null() {
            child.state = ChildWorkState::Unconfirmed;
            child.state_at = Some(stamp);
        } else {
            let next = parse_child_state(state_value);
            apply_child_state(child, next, stamp);
        }
    }
    if let Some(cwd) = update.get("cwd") {
        child.cwd_override = match cwd {
            Value::Null => None,
            Value::String(cwd) if !cwd.is_empty() => Some(cwd.clone()),
            _ => child.cwd_override.clone(),
        };
    }
    if let Some(directories) = update.get("additionalDirectories") {
        child.additional_dirs_override = match directories {
            Value::Null => None,
            Value::Array(entries) => Some(
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|path| !path.is_empty())
                    .map(str::to_string)
                    .collect(),
            ),
            _ => child.additional_dirs_override.clone(),
        };
    }
}

pub(super) fn descendant_ids(state: &StoreState, parent_id: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut queue = vec![parent_id.to_string()];
    let mut visited: HashSet<String> = HashSet::from([parent_id.to_string()]);
    while let Some(current) = queue.pop() {
        for (id, session) in &state.sessions {
            let Some(child) = session.child.as_ref() else {
                continue;
            };
            if child.parent_id != current || !visited.insert(id.clone()) {
                continue;
            }
            ids.push(id.clone());
            queue.push(id.clone());
        }
    }
    ids
}

pub(super) fn discard_descendants(state: &mut StoreState, client_id: &str, parent_id: &str) -> bool {
    let ids: HashSet<String> = descendant_ids(state, parent_id).into_iter().collect();
    if ids.is_empty() {
        return false;
    }
    state.sessions.retain(|id, _| !ids.contains(id));
    state.routes.retain(|_, neutral| !ids.contains(neutral));
    for id in &ids {
        state.persisted.remove(client_id, id);
    }
    true
}

pub(super) fn reset_children_for_load(state: &mut StoreState, parent_id: &str) {
    let ids = descendant_ids(state, parent_id);
    if ids.is_empty() {
        return;
    }
    let stamp = advance_clock(state);
    for id in ids {
        let Some(session) = state.sessions.get_mut(&id) else {
            continue;
        };
        session.reset_transcript();
        session.config_options = None;
        session.legacy_modes = None;
        session.status = SessionStatus::Idle;
        session.active_turn = None;
        session.cancel_tx = None;
        session.discard_updates = false;
        if let Some(child) = session.child.as_mut() {
            child.state = ChildWorkState::Unconfirmed;
            child.state_at = Some(stamp);
            child.run_started_at = None;
            child.cancel = false;
        }
    }
}

impl AcpSession {
    fn new_child(
        id: String,
        wire_id: String,
        parent_id: String,
        generation: u64,
        now_ms: i64,
        announced_seq: u64,
    ) -> Self {
        Self {
            id,
            wire_id,
            cwd: String::new(),
            title: None,
            generation,
            created_ms: now_ms,
            updated_ms: now_ms,
            last_time_ms: now_ms,
            status: SessionStatus::Idle,
            messages: Vec::new(),
            active_assistant: None,
            active_external_user: None,
            active_turn: None,
            cancel_tx: None,
            abandoned: false,
            lost: None,
            restored: false,
            discard_updates: false,
            next_turn: 0,
            next_seq: 0,
            tool_parts: HashMap::new(),
            compaction_parts: HashMap::new(),
            plans: PlanBook::default(),
            todo_lists: HashMap::new(),
            plan_anchor: None,
            usage: None,
            config_options: None,
            legacy_modes: None,
            default_mode: None,
            child: Some(ChildSession {
                parent_id,
                description: None,
                cancel: false,
                state: ChildWorkState::Unconfirmed,
                state_at: None,
                run_started_at: None,
                announced_at: now_ms,
                announced_seq,
                cwd_override: None,
                additional_dirs_override: None,
            }),
            loading: false,
        }
    }

    pub(super) fn apply_session_message(&mut self, update: &Value) {
        let Some(message_id) = update.get("messageId").and_then(Value::as_str) else {
            return;
        };
        let content = update.get("content");
        if let Some(index) = self
            .messages
            .iter()
            .position(|message| message.id.as_str() == message_id)
        {
            if let Some(content) = content {
                if content.is_null() {
                    self.messages[index].parts.clear();
                } else if let Some(parts) = session_message_parts(content) {
                    self.messages[index].parts = parts;
                }
            }
            self.touch_updated();
            return;
        }
        let created = self.next_time();
        let parts = content.and_then(session_message_parts).unwrap_or_default();
        self.messages.push(TranscriptMessage {
            id: MessageId::new(message_id.to_string()),
            role: MessageRole::Other("session_message".to_string()),
            time: Some(MessageTime {
                created,
                completed: Some(created),
            }),
            model: None,
            tokens: None,
            error: None,
            parts,
        });
        self.updated_ms = created;
    }

    pub(super) fn apply_session_message_chunk(&mut self, update: &Value) {
        let Some(message_id) = update.get("messageId").and_then(Value::as_str) else {
            return;
        };
        let Some(part) = update.get("content").and_then(session_message_part) else {
            return;
        };
        let index = match self
            .messages
            .iter()
            .position(|message| message.id.as_str() == message_id)
        {
            Some(index) => index,
            None => {
                let created = self.next_time();
                self.messages.push(TranscriptMessage {
                    id: MessageId::new(message_id.to_string()),
                    role: MessageRole::Other("session_message".to_string()),
                    time: Some(MessageTime {
                        created,
                        completed: Some(created),
                    }),
                    model: None,
                    tokens: None,
                    error: None,
                    parts: Vec::new(),
                });
                self.messages.len() - 1
            }
        };
        let message = &mut self.messages[index];
        match (part, message.parts.last_mut()) {
            (Part::Text(next), Some(Part::Text(last))) => last.text.push_str(&next.text),
            (part, _) => message.parts.push(part),
        }
        self.touch_updated();
    }
}

pub(super) fn child_runs_for(
    state: &StoreState,
    parent_id: &str,
    enforce_live: bool,
    live_generation: Option<u64>,
) -> Vec<AgentRun> {
    let mut children: Vec<(&AcpSession, &ChildSession)> = state
        .sessions
        .values()
        .filter_map(|session| {
            let child = session.child.as_ref()?;
            (child.parent_id == parent_id).then_some((session, child))
        })
        .collect();
    children.sort_by_key(|(_, child)| child.announced_seq);
    children
        .into_iter()
        .map(|(session, child)| {
            let connected = child_connected(session, enforce_live, live_generation);
            let status = child_run_status(child, connected);
            let active = connected
                && matches!(
                    child.state,
                    ChildWorkState::Running | ChildWorkState::RequiresAction
                );
            let activity = if active {
                let child_read = SessionTranscript::new(session.messages.clone());
                child_run_activity(&child_read).or_else(|| {
                    Some(RunActivity {
                        call: None,
                        phase: Some(Phase::Waiting),
                        awaiting: None,
                        since: child
                            .state_at
                            .or(child.run_started_at)
                            .or(Some(child.announced_at)),
                    })
                })
            } else {
                None
            };
            AgentRun {
                run_id: session.id.clone(),
                task_run_id: Some(session.id.clone()),
                child_id: Some(session.id.clone()),
                label: child_run_label(child, session.title.as_deref(), &session.id),
                agent: None,
                started_at: child.run_started_at.or(Some(child.announced_at)),
                status,
                activity,
                observed_at: child.state_at.or(Some(child.announced_at)),
                launched_by: Vec::new(),
                addressed_by: Vec::new(),
                reported_by: Vec::new(),
            }
        })
        .collect()
}

fn session_message_parts(content: &Value) -> Option<Vec<Part>> {
    let entries = content.as_array()?;
    Some(entries.iter().filter_map(session_message_part).collect())
}

fn session_message_part(content: &Value) -> Option<Part> {
    let object = content.as_object()?;
    match object.get("type").and_then(Value::as_str) {
        Some("text") => object.get("text").and_then(Value::as_str).map(|text| {
            Part::Text(TextPart {
                text: text.to_string(),
                started_at: None,
            })
        }),
        Some(kind) => Some(Part::Other(crate::backend::OtherPart {
            kind: format!("session_message:{kind}"),
            raw: content.clone(),
        })),
        None => None,
    }
}
