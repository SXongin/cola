//! ACP Session state: the adapter's in-memory transcript/status read model and
//! the `session/update` fold for text Turns (ticket #1590, ADR-0147).
//!
//! The agent speaks `session/update` notifications while a `session/prompt`
//! request is outstanding. The reader task folds each update synchronously
//! before resolving the prompt response, so a completed Turn and its streamed
//! parts are one consistent read. Sessions carry a neutral id per process
//! generation: an agent that reuses a wire session id after respawn never
//! aliases the old generation's transcript, updates or cancellation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bridge::sidecar::{self, VersionedRead};
use crate::state::ClientScoped;
use crate::state_format::STATE_FORMAT_VERSION;

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionValue, SessionInfo, SessionStatus, SessionTime,
};
use crate::backend::{
    ContentBlock, FinishReason, MessageError, MessageId, MessageRole, MessageTime, Part, ReasoningPart,
    SessionTranscript, StepFinish, TextPart, TodoList, TokenUsage, ToolCall, TranscriptMessage,
};
use crate::error::{BridgeError, Result as BridgeResult};

use super::compaction::{
    append_summary_chunk, apply_compaction_update as apply_compaction_patch, decode_compaction_update,
    in_progress_compaction, summary_chunk_text,
};
use super::config_options::{
    AcpLegacyModes, apply_current_value, update_config_options, update_current_mode,
};
use super::plan::PlanBook;
use super::tool::{apply_tool_update, decode_tool_call};
use super::usage::decode_usage_update;

/// The ACP `session/prompt` stop reasons cola models in this slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

/// Parse the `stopReason` of a `session/prompt` result object.
pub(crate) fn parse_stop_reason(value: &Value) -> Result<StopReason, String> {
    let reason = value
        .as_object()
        .and_then(|object| object.get("stopReason"))
        .and_then(Value::as_str)
        .ok_or_else(|| "ACP session/prompt result carries no stopReason".to_string())?;
    match reason {
        "end_turn" => Ok(StopReason::EndTurn),
        "max_tokens" => Ok(StopReason::MaxTokens),
        "max_turn_requests" => Ok(StopReason::MaxTurnRequests),
        "refusal" => Ok(StopReason::Refusal),
        "cancelled" => Ok(StopReason::Cancelled),
        other => Err(format!(
            "ACP session/prompt returned unknown stopReason `{other}`"
        )),
    }
}

impl StopReason {
    fn finish_reason(self) -> FinishReason {
        match self {
            Self::EndTurn => FinishReason::Stop,
            Self::MaxTokens => FinishReason::Length,
            Self::MaxTurnRequests => FinishReason::Other("max_turn_requests".to_string()),
            Self::Refusal => FinishReason::ContentFilter,
            // `cancelled` is terminal and classified by its Aborted error, so
            // the ending table renders it Interrupted rather than Done.
            Self::Cancelled => FinishReason::Other("cancelled".to_string()),
        }
    }

    fn error(self) -> Option<MessageError> {
        match self {
            Self::EndTurn | Self::MaxTokens | Self::MaxTurnRequests => None,
            Self::Refusal => Some(MessageError::unclassified("ACP agent refused the turn")),
            Self::Cancelled => Some(MessageError::aborted("ACP turn cancelled")),
        }
    }
}

/// The authoritative outcome of recording a prompt deadline against a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptTimeoutOutcome {
    /// The active turn was freshly marked timed out.
    MarkedTimeout,
    /// `/stop` already marked the same turn cancelled while the deadline raced
    /// with its cancellation signal; the waiter must keep the cancelled-grace
    /// path and settle or abandon this turn.
    AlreadyCancelled,
    /// No matching active turn exists any more; the waiter can simply release.
    NotActive,
}

/// One generation-scoped view of a Session's cancellation state.
pub(crate) struct CancelState {
    pub(crate) generation: u64,
    pub(crate) active_turn: Option<u64>,
    pub(crate) wire_id: String,
}

pub(crate) fn abandoned_session_error(session_id: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!("ACP session `{session_id}` was lost: its prompt timed out and was abandoned"),
    }
}

#[derive(Clone, Copy)]
struct ActiveTurn {
    id: u64,
    timed_out: bool,
    cancelled: bool,
}

/// One `session/list` row ready to register in the store.
pub(crate) struct ListedAcpSession {
    pub(crate) wire_id: String,
    pub(crate) cwd: String,
    pub(crate) title: Option<String>,
    pub(crate) updated_ms: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AcpSessionsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sessions: ClientScoped<PersistedAcpSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAcpSession {
    wire_id: String,
    cwd: String,
    #[serde(default)]
    title: Option<String>,
    created_ms: i64,
    updated_ms: i64,
    #[serde(default)]
    lost: Option<String>,
}

impl PersistedAcpSession {
    fn from_session(session: &AcpSession) -> Self {
        Self {
            wire_id: session.wire_id.clone(),
            cwd: session.cwd.clone(),
            title: session.title.clone(),
            created_ms: session.created_ms,
            updated_ms: session.updated_ms,
            lost: session.lost.clone(),
        }
    }
}

pub(crate) struct RemovedAcpSession {
    session: AcpSession,
    record: PersistedAcpSession,
    routes: Vec<((u64, String), String)>,
}

fn missing_session_record_error(session_id: &str) -> BridgeError {
    BridgeError::SessionLost {
        session_id: session_id.to_string(),
        detail: "no local ACP session record is available for this mapped session".to_string(),
    }
}

fn persist_error(detail: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!("could not persist ACP session metadata: {detail}"),
    }
}

fn reused_wire_detail(wire_id: &str) -> String {
    format!(
        "the ACP agent reused wire session id `{wire_id}` for another Session; this mapped Session is lost"
    )
}

fn retire_wire_siblings(
    persisted: &mut ClientScoped<PersistedAcpSession>,
    client_id: &str,
    sessions: &HashMap<String, AcpSession>,
    wire_id: &str,
    keep: Option<&str>,
) {
    let detail = reused_wire_detail(wire_id);
    for session in sessions
        .values()
        .filter(|session| session.wire_id == wire_id && Some(session.id.as_str()) != keep)
    {
        if let Some(record) = persisted.get_mut(client_id, &session.id) {
            record.lost = Some(detail.clone());
        }
    }
}

fn retire_memory_siblings(
    sessions: &mut HashMap<String, AcpSession>,
    wire_id: &str,
    keep: Option<&str>,
    detail: &str,
) {
    for session in sessions
        .values_mut()
        .filter(|session| session.wire_id == wire_id && Some(session.id.as_str()) != keep)
    {
        session.lost = Some(detail.to_string());
        session.status = SessionStatus::Idle;
        session.active_turn = None;
        session.cancel_tx = None;
        session.active_assistant = None;
        session.active_external_user = None;
    }
}

fn allocate_neutral(state: &StoreState, wire_id: &str, generation: u64) -> String {
    if !state.sessions.contains_key(wire_id) {
        return wire_id.to_string();
    }
    let base = format!("{wire_id}#{generation}");
    let mut candidate = base.clone();
    let mut suffix = 1u64;
    while state.sessions.contains_key(&candidate) {
        suffix += 1;
        candidate = format!("{base}-{suffix}");
    }
    candidate
}

/// Every ACP Session this client knows, plus the optional durable metadata
/// mirror used to reattach mapped Sessions after a cola restart.
pub(crate) struct AcpSessionStore {
    state: Mutex<StoreState>,
    path: Option<PathBuf>,
    client_id: String,
}

#[derive(Default)]
pub(crate) struct ObservedConfigCapabilities {
    pub(crate) models: bool,
    pub(crate) modes: bool,
    pub(crate) settings: bool,
}

#[derive(Default)]
struct StoreState {
    sessions: HashMap<String, AcpSession>,
    /// `(process generation, agent session id)` → the neutral Session id.
    /// Generations isolate live transcripts, updates and cancellation when a
    /// process reuses an id; the ACP `sessionId` itself is the durable
    /// identity contract for resume/load and `session/list`.
    routes: HashMap<(u64, String), String>,
    persisted: ClientScoped<PersistedAcpSession>,
}

impl AcpSessionStore {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(StoreState::default()),
            path: None,
            client_id: crate::config::DEFAULT_CLIENT_ID.to_string(),
        }
    }

    pub(crate) fn open(path: PathBuf, client_id: &str) -> anyhow::Result<Self> {
        let mut file = AcpSessionsFile::default();
        let mut migrate = false;
        match sidecar::read_versioned(&path, "ACP session record") {
            VersionedRead::Missing => {}
            VersionedRead::Unsupported(version) => anyhow::bail!(
                "{} declares unsupported format version {version} (this build writes {STATE_FORMAT_VERSION}); \
                 refusing to read it as version 0",
                path.display()
            ),
            VersionedRead::Unreadable | VersionedRead::Corrupt => {}
            VersionedRead::Legacy(raw) | VersionedRead::Previous(raw) => {
                match serde_json::from_str::<AcpSessionsFile>(&raw) {
                    Ok(parsed) => {
                        file = parsed;
                        migrate = true;
                    }
                    Err(error) => tracing::warn!(
                        "could not parse {} ({error}); starting with an empty ACP session record",
                        path.display()
                    ),
                }
            }
            VersionedRead::Current(raw) => match serde_json::from_str::<AcpSessionsFile>(&raw) {
                Ok(parsed) => file = parsed,
                Err(error) => tracing::warn!(
                    "could not parse {} ({error}); starting with an empty ACP session record",
                    path.display()
                ),
            },
        }
        let mut state = StoreState {
            persisted: file.sessions,
            ..Default::default()
        };
        let records: Vec<(String, PersistedAcpSession)> = state
            .persisted
            .iter_client(client_id)
            .map(|(id, record)| (id.clone(), record.clone()))
            .collect();
        for (id, record) in records {
            state
                .sessions
                .insert(id.clone(), AcpSession::from_persisted(id, record));
        }
        let store = Self {
            state: Mutex::new(state),
            path: Some(path),
            client_id: client_id.to_string(),
        };
        if migrate {
            let state = store.state.lock().expect("acp sessions");
            store
                .persist_records(&state.persisted)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
        }
        Ok(store)
    }

    fn persist_records(&self, persisted: &ClientScoped<PersistedAcpSession>) -> BridgeResult<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if persisted.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(persist_error(&format!(
                        "could not remove `{}`: {error}",
                        path.display()
                    )));
                }
            }
        }
        let file = AcpSessionsFile {
            version: STATE_FORMAT_VERSION,
            sessions: persisted.clone(),
        };
        let data = serde_json::to_vec(&file)
            .map_err(|error| persist_error(&format!("could not serialize the record: {error}")))?;
        sidecar::write_atomic(path, &data)
            .map_err(|error| persist_error(&format!("could not write `{}`: {error}", path.display())))
    }

    /// Register a Session `session/new` just returned and return the neutral
    /// id cola uses for it. A wire id collision gets a distinct neutral id and
    /// retires the older mapping as lost so two Chats can never share it.
    pub(crate) fn insert(
        &self,
        wire_id: String,
        cwd: String,
        generation: u64,
        now_ms: i64,
    ) -> BridgeResult<String> {
        let mut state = self.state.lock().expect("acp sessions");
        let neutral = allocate_neutral(&state, &wire_id, generation);
        let session = AcpSession::new_live(neutral.clone(), wire_id.clone(), cwd, generation, now_ms);
        let detail = reused_wire_detail(&wire_id);
        let record = PersistedAcpSession::from_session(&session);
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, &neutral, record);
        retire_wire_siblings(
            &mut persisted,
            &self.client_id,
            &state.sessions,
            &wire_id,
            Some(&neutral),
        );
        if let Err(error) = self.persist_records(&persisted) {
            retire_memory_siblings(&mut state.sessions, &wire_id, Some(&neutral), &detail);
            return Err(error);
        }
        retire_memory_siblings(&mut state.sessions, &wire_id, Some(&neutral), &detail);
        state.sessions.insert(neutral.clone(), session);
        state.routes.insert((generation, wire_id), neutral.clone());
        state.persisted = persisted;
        Ok(neutral)
    }

    /// Register or refresh one `session/list` row. ACP guarantees `sessionId`
    /// identifies the same conversation; matching rows update the existing
    /// mapping, while an unknown id gets a fresh neutral mapping persisted for
    /// restart recovery.
    pub(crate) fn upsert_listed(&self, listed: ListedAcpSession, generation: u64) -> BridgeResult<String> {
        let ListedAcpSession {
            wire_id,
            cwd,
            title,
            updated_ms,
        } = listed;
        let mut state = self.state.lock().expect("acp sessions");
        let existing = state
            .sessions
            .values()
            .find(|session| session.wire_id == wire_id && session.lost.is_none())
            .map(|session| session.id.clone());
        if let Some(neutral) = existing {
            return self.update_listed_row(&mut state, neutral, wire_id, cwd, title, updated_ms, generation);
        }
        let now = updated_ms.unwrap_or_else(|| jiff::Timestamp::now().as_millisecond());
        let neutral = allocate_neutral(&state, &wire_id, generation);
        let session = AcpSession::new_listed(neutral.clone(), wire_id.clone(), cwd, title, now);
        let record = PersistedAcpSession::from_session(&session);
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, &neutral, record);
        self.persist_records(&persisted)?;
        state.sessions.insert(neutral.clone(), session);
        state.routes.insert((generation, wire_id), neutral.clone());
        state.persisted = persisted;
        Ok(neutral)
    }

    #[allow(clippy::too_many_arguments)] // listed row fields plus generation (#1591)
    fn update_listed_row(
        &self,
        state: &mut StoreState,
        neutral: String,
        wire_id: String,
        cwd: String,
        title: Option<String>,
        updated_ms: Option<i64>,
        generation: u64,
    ) -> BridgeResult<String> {
        let Some(session) = state.sessions.get(&neutral) else {
            return Ok(neutral);
        };
        let listed_is_current = updated_ms.is_none_or(|ms| ms >= session.updated_ms);
        let next_cwd = if cwd.is_empty() || !listed_is_current {
            session.cwd.clone()
        } else {
            cwd
        };
        let next_title = if listed_is_current {
            title.or_else(|| session.title.clone())
        } else {
            session.title.clone()
        };
        let next_updated = updated_ms
            .map(|ms| session.updated_ms.max(ms))
            .unwrap_or(session.updated_ms);
        let mut record = state
            .persisted
            .get(&self.client_id, &neutral)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(session));
        record.cwd = next_cwd.clone();
        record.title = next_title.clone();
        record.updated_ms = next_updated;
        record.lost = None;
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, &neutral, record);
        self.persist_records(&persisted)?;
        if let Some(session) = state.sessions.get_mut(&neutral) {
            if listed_is_current {
                session.cwd = next_cwd;
                session.title = next_title;
            }
            session.updated_ms = next_updated;
            session.last_time_ms = session.last_time_ms.max(next_updated);
        }
        state.routes.insert((generation, wire_id), neutral.clone());
        state.persisted = persisted;
        Ok(neutral)
    }

    pub(crate) fn route_matches(&self, session_id: &str, generation: u64) -> bool {
        let state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get(session_id) else {
            return false;
        };
        state
            .routes
            .get(&(generation, session.wire_id.clone()))
            .is_some_and(|neutral| neutral == session_id)
    }

    pub(crate) fn identity(&self, session_id: &str) -> Option<(String, String)> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .map(|session| (session.wire_id.clone(), session.cwd.clone()))
    }

    /// The recorded neutral tool call an ACP `ToolCallUpdate` refers to by id,
    /// for the current generation only. A later partial permission `toolCall`
    /// must resolve against this context instead of decoding as an empty call.
    pub(crate) fn tool_call_context(
        &self,
        session_id: &str,
        generation: u64,
        call_id: &str,
    ) -> Option<ToolCall> {
        let state = self.state.lock().expect("acp sessions");
        let session = state.sessions.get(session_id)?;
        if session.generation != generation || session.lost.is_some() || session.abandoned {
            return None;
        }
        session
            .messages
            .iter()
            .rev()
            .flat_map(|message| message.parts.iter().rev())
            .find_map(|part| match part {
                Part::Tool(call) if call.identity.call_id == call_id => Some(call.clone()),
                _ => None,
            })
    }

    pub(crate) fn require_identity(&self, session_id: &str) -> BridgeResult<(String, String)> {
        let state = self.state.lock().expect("acp sessions");
        let session = state
            .sessions
            .get(session_id)
            .ok_or_else(|| missing_session_record_error(session_id))?;
        if let Some(detail) = &session.lost {
            return Err(BridgeError::SessionLost {
                session_id: session_id.to_string(),
                detail: detail.clone(),
            });
        }
        Ok((session.wire_id.clone(), session.cwd.clone()))
    }

    /// Resolve one agent-reported session id in this process generation to
    /// the neutral Session id and its workspace root. A lost, detached or
    /// foreign-generation route fails closed.
    pub(crate) fn neutral_for_wire(&self, generation: u64, wire_id: &str) -> Option<(String, String)> {
        let state = self.state.lock().expect("acp sessions");
        let neutral = state.routes.get(&(generation, wire_id.to_string()))?;
        let session = state.sessions.get(neutral)?;
        if session.generation != generation
            || session.wire_id != wire_id
            || session.lost.is_some()
            || session.abandoned
        {
            return None;
        }
        Some((neutral.clone(), session.cwd.clone()))
    }

    pub(crate) fn is_restored(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .is_some_and(|session| session.restored)
    }

    pub(crate) fn lost_detail(&self, session_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .and_then(|session| session.lost.clone())
    }

    pub(crate) fn bind_resumed(&self, session_id: &str, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        session.generation = generation;
        session.status = SessionStatus::Idle;
        session.active_turn = None;
        session.cancel_tx = None;
        session.active_assistant = None;
        session.active_external_user = None;
        session.restored = false;
        session.discard_updates = false;
        let wire_id = session.wire_id.clone();
        state.routes.insert((generation, wire_id), session_id.to_string());
    }

    pub(crate) fn begin_load(&self, session_id: &str, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        session.reset_transcript();
        session.generation = generation;
        session.status = SessionStatus::Idle;
        session.active_turn = None;
        session.cancel_tx = None;
        session.active_assistant = None;
        session.active_external_user = None;
        session.restored = false;
        session.discard_updates = false;
        let wire_id = session.wire_id.clone();
        state.routes.insert((generation, wire_id), session_id.to_string());
    }

    pub(crate) fn fail_load(&self, session_id: &str, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id)
            && session.generation == generation
        {
            session.reset_transcript();
            session.generation = 0;
            session.status = SessionStatus::Idle;
            session.active_turn = None;
            session.cancel_tx = None;
            session.restored = true;
        }
        state.routes.retain(|(route_generation, _), neutral| {
            !(*route_generation == generation && neutral == session_id)
        });
    }

    pub(crate) fn mark_detached(&self, session_id: &str, generation: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        let route_bound = state.sessions.get(session_id).is_some_and(|session| {
            session.generation == generation
                || state
                    .routes
                    .get(&(generation, session.wire_id.clone()))
                    .is_some_and(|neutral| neutral == session_id)
        });
        if !route_bound {
            return;
        }
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        session.generation = 0;
        session.status = SessionStatus::Idle;
        session.active_turn = None;
        session.cancel_tx = None;
        session.active_assistant = None;
        session.active_external_user = None;
        state.routes.retain(|(route_generation, _), neutral| {
            !(*route_generation == generation && neutral == session_id)
        });
    }

    pub(crate) fn closeable_wire(&self, session_id: &str, generation: u64) -> Option<String> {
        let state = self.state.lock().expect("acp sessions");
        let session = state.sessions.get(session_id)?;
        if generation == 0
            || session.lost.is_some()
            || session.status != SessionStatus::Idle
            || session.active_turn.is_some()
            || session.abandoned
        {
            return None;
        }
        let live_route = session.generation == generation
            || (session.generation == 0
                && !session.restored
                && state
                    .routes
                    .get(&(generation, session.wire_id.clone()))
                    .is_some_and(|neutral| neutral.as_str() == session_id));
        if !live_route {
            return None;
        }
        Some(session.wire_id.clone())
    }

    pub(crate) fn set_title(&self, session_id: &str, title: &str, now_ms: i64) -> BridgeResult<()> {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get(session_id) else {
            return Err(missing_session_record_error(session_id));
        };
        let updated_ms = session.updated_ms.max(now_ms);
        let mut record = state
            .persisted
            .get(&self.client_id, session_id)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(session));
        record.title = Some(title.to_string());
        record.updated_ms = updated_ms;
        record.lost = session.lost.clone();
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, session_id, record);
        self.persist_records(&persisted)?;
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.title = Some(title.to_string());
            session.updated_ms = updated_ms;
            session.last_time_ms = session.last_time_ms.max(now_ms);
        }
        state.persisted = persisted;
        Ok(())
    }

    pub(crate) fn prepare_remove(&self, session_id: &str) -> BridgeResult<RemovedAcpSession> {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get(session_id) else {
            return Err(missing_session_record_error(session_id));
        };
        let record = state
            .persisted
            .get(&self.client_id, session_id)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(session));
        let mut persisted = state.persisted.clone();
        persisted.remove(&self.client_id, session_id);
        self.persist_records(&persisted)?;
        let routes: Vec<((u64, String), String)> = state
            .routes
            .iter()
            .filter(|(_, neutral)| neutral.as_str() == session_id)
            .map(|(key, neutral)| (key.clone(), neutral.clone()))
            .collect();
        let session = state
            .sessions
            .remove(session_id)
            .expect("the session existed under the same lock");
        state.routes.retain(|_, neutral| neutral != session_id);
        state.persisted = persisted;
        Ok(RemovedAcpSession {
            session,
            record,
            routes,
        })
    }

    pub(crate) fn restore_removed(&self, removed: RemovedAcpSession) -> BridgeResult<()> {
        let mut state = self.state.lock().expect("acp sessions");
        let session_id = removed.session.id.clone();
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, &session_id, removed.record);
        let persist_result = self.persist_records(&persisted);
        state.sessions.insert(session_id, removed.session);
        for (key, neutral) in removed.routes {
            state.routes.insert(key, neutral);
        }
        state.persisted = persisted;
        persist_result
    }

    pub(crate) fn mark_lost(&self, session_id: &str, detail: &str) -> BridgeResult<()> {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get(session_id) else {
            return Ok(());
        };
        let mut record = state
            .persisted
            .get(&self.client_id, session_id)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(session));
        record.lost = Some(detail.to_string());
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, session_id, record);
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.lost = Some(detail.to_string());
            session.generation = 0;
            session.status = SessionStatus::Idle;
            session.active_turn = None;
            session.cancel_tx = None;
            session.active_assistant = None;
            session.active_external_user = None;
            session.discard_updates = true;
        }
        state.routes.retain(|_, neutral| neutral != session_id);
        state.persisted = persisted;
        self.persist_records(&state.persisted)
    }

    pub(crate) fn contains(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .contains_key(session_id)
    }

    pub(crate) fn generation(&self, session_id: &str) -> Option<u64> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .map(|session| session.generation)
    }

    pub(crate) fn wire_id(&self, session_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .map(|session| session.wire_id.clone())
    }

    pub(crate) fn is_abandoned(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .is_some_and(|session| session.abandoned)
    }

    /// Check that a Session exists on the live process and has no Turn running
    /// before a prompt records its authorship or mutates the transcript.
    pub(crate) fn check_prompt(&self, session_id: &str, generation: u64) -> BridgeResult<()> {
        let state = self.state.lock().expect("acp sessions");
        let session = state
            .sessions
            .get(session_id)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))?;
        if let Some(detail) = &session.lost {
            return Err(BridgeError::SessionLost {
                session_id: session_id.to_string(),
                detail: detail.clone(),
            });
        }
        if session.generation != generation {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP agent process restarted; session `{session_id}` was lost and must be started again"
                ),
            });
        }
        if session.abandoned {
            return Err(abandoned_session_error(session_id));
        }
        if let Some(active) = &session.active_turn {
            let detail = if active.timed_out {
                format!(
                    "ACP session `{session_id}` is still cancelling a timed-out turn; retry after it settles"
                )
            } else if active.cancelled {
                format!(
                    "ACP session `{session_id}` is still cancelling its previous turn; retry after it settles"
                )
            } else {
                format!("ACP session `{session_id}` already has a turn in progress")
            };
            return Err(BridgeError::Client {
                client: "acp",
                detail,
            });
        }
        Ok(())
    }

    /// Append cola's user message and mark the Session busy for its Turn.
    /// Returns the turn's unique id and its cancellation signal.
    pub(crate) fn begin_prompt(
        &self,
        session_id: &str,
        generation: u64,
        message_id: &str,
        text: &str,
    ) -> BridgeResult<(u64, tokio::sync::watch::Receiver<bool>)> {
        let mut state = self.state.lock().expect("acp sessions");
        let session = state
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))?;
        if let Some(detail) = &session.lost {
            return Err(BridgeError::SessionLost {
                session_id: session_id.to_string(),
                detail: detail.clone(),
            });
        }
        if session.generation != generation {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP agent process restarted; session `{session_id}` was lost and must be started again"
                ),
            });
        }
        if session.abandoned {
            return Err(abandoned_session_error(session_id));
        }
        if let Some(active) = &session.active_turn {
            let detail = if active.timed_out {
                format!(
                    "ACP session `{session_id}` is still cancelling a timed-out turn; retry after it settles"
                )
            } else if active.cancelled {
                format!(
                    "ACP session `{session_id}` is still cancelling its previous turn; retry after it settles"
                )
            } else {
                format!("ACP session `{session_id}` already has a turn in progress")
            };
            return Err(BridgeError::Client {
                client: "acp",
                detail,
            });
        }
        session.next_turn += 1;
        let turn_id = session.next_turn;
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let created = session.next_time();
        session.push_user_message(message_id, text, created);
        session.plan_anchor = Some(message_id.to_string());
        session.active_turn = Some(ActiveTurn {
            id: turn_id,
            timed_out: false,
            cancelled: false,
        });
        session.cancel_tx = Some(cancel_tx);
        session.discard_updates = false;
        session.status = SessionStatus::Busy;
        session.active_assistant = None;
        session.active_external_user = None;
        session.updated_ms = created;
        Ok((turn_id, cancel_rx))
    }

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
        let Some(session) = state.sessions.get_mut(&neutral) else {
            tracing::debug!(session = %neutral, "ACP update route has no session");
            return;
        };
        if session.generation != generation || session.wire_id != wire_session_id {
            tracing::debug!(session = %neutral, generation, "ACP update generation mismatch");
            return;
        }
        if session.abandoned {
            tracing::debug!(session = %neutral, "ignoring ACP update for an abandoned session");
            return;
        }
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
        match kind {
            "agent_message_chunk" => {
                session.active_external_user = None;
                if let Some(text) = text_chunk(update) {
                    session.append_assistant_chunk(ChunkKind::Text, &text);
                }
            }
            "agent_thought_chunk" => {
                session.active_external_user = None;
                if let Some(text) = text_chunk(update) {
                    session.append_assistant_chunk(ChunkKind::Reasoning, &text);
                }
            }
            "user_message_chunk" => {
                if let Some(text) = text_chunk(update) {
                    session.append_external_user_chunk(&text);
                }
            }
            other => {
                // A non-user update ends a run of external user chunks, so two
                // chunks separated by a tool call or compaction stay two
                // distinct user messages rather than merging.
                session.active_external_user = None;
                match other {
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
        }
    }

    /// Complete the outstanding Turn from its `session/prompt` stop reason.
    /// Only the matching generation, turn id and live turn are settled; a late
    /// result from another turn or generation is ignored.
    pub(crate) fn complete_prompt(&self, session_id: &str, generation: u64, turn_id: u64, stop: StopReason) {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            tracing::debug!(session = %session_id, "ACP prompt completed for unknown session");
            return;
        };
        let Some(active) = session.active_turn else {
            tracing::debug!(session = %session_id, "ignoring ACP prompt completion without a live turn");
            return;
        };
        if session.generation != generation || active.id != turn_id || active.timed_out {
            tracing::debug!(session = %session_id, generation, turn_id, "ignoring stale ACP prompt completion");
            return;
        }
        if active.cancelled {
            let ts = session.next_time();
            session.record_cancelled_outcome(ts);
            session.finish_turn(ts);
            return;
        }
        let index = session.ensure_assistant();
        let ts = session.next_time();
        let message = &mut session.messages[index];
        if let Some(time) = message.time.as_mut() {
            time.completed = Some(ts);
        }
        message.parts.push(Part::StepFinish(StepFinish {
            reason: stop.finish_reason(),
        }));
        message.error = stop.error();
        session.finish_turn(ts);
    }

    /// Fail the outstanding Turn: the agent answered with a JSON-RPC error, its
    /// response was malformed, a request timed out, or the process exited.
    /// Only the matching generation, turn id and live turn are settled.
    pub(crate) fn fail_prompt(&self, session_id: &str, generation: u64, turn_id: u64, error: MessageError) {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            tracing::debug!(session = %session_id, "ACP prompt failed for unknown session");
            return;
        };
        let Some(active) = session.active_turn else {
            tracing::debug!(session = %session_id, "ignoring ACP prompt failure without a live turn");
            return;
        };
        if session.generation != generation || active.id != turn_id || active.timed_out {
            tracing::debug!(session = %session_id, generation, turn_id, "ignoring stale ACP prompt failure");
            return;
        }
        if active.cancelled {
            let ts = session.next_time();
            session.record_cancelled_outcome(ts);
            session.finish_turn(ts);
            return;
        }
        let index = session.ensure_assistant();
        let ts = session.next_time();
        let message = &mut session.messages[index];
        if let Some(time) = message.time.as_mut() {
            time.completed = Some(ts);
        }
        message.parts.push(Part::StepFinish(StepFinish {
            reason: FinishReason::Error,
        }));
        message.error = Some(error);
        session.finish_turn(ts);
    }

    /// Record a visible timeout failure for the turn while quarantining the
    /// Session until its late response or process death settles the agent turn.
    /// If `/stop` already marked this same turn cancelled, report that instead
    /// of overwriting the cancellation outcome.
    pub(crate) fn timeout_prompt(
        &self,
        session_id: &str,
        generation: u64,
        turn_id: u64,
        error: MessageError,
    ) -> PromptTimeoutOutcome {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return PromptTimeoutOutcome::NotActive;
        };
        if session.generation != generation {
            return PromptTimeoutOutcome::NotActive;
        }
        let Some(active) = session.active_turn else {
            return PromptTimeoutOutcome::NotActive;
        };
        if active.id != turn_id {
            return PromptTimeoutOutcome::NotActive;
        }
        if active.cancelled {
            return PromptTimeoutOutcome::AlreadyCancelled;
        }
        if active.timed_out {
            return PromptTimeoutOutcome::MarkedTimeout;
        }
        if let Some(active) = session.active_turn.as_mut() {
            active.timed_out = true;
        }
        session.discard_updates = true;
        let index = session.ensure_assistant();
        let ts = session.next_time();
        let message = &mut session.messages[index];
        if let Some(time) = message.time.as_mut() {
            time.completed = Some(ts);
        }
        message.parts.push(Part::StepFinish(StepFinish {
            reason: FinishReason::Error,
        }));
        message.error = Some(error);
        session.active_assistant = None;
        session.active_external_user = None;
        session.updated_ms = ts;
        PromptTimeoutOutcome::MarkedTimeout
    }

    /// Release the timeout or cancellation quarantine once the active turn's
    /// pending request settles, making the Session idle again with its
    /// recorded outcome intact.
    pub(crate) fn settle_timed_out_prompt(&self, session_id: &str, generation: u64, turn_id: u64) {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        if session.generation != generation {
            return;
        }
        if session
            .active_turn
            .is_some_and(|active| active.id == turn_id && (active.timed_out || active.cancelled))
        {
            session.active_turn = None;
            session.cancel_tx = None;
            session.status = SessionStatus::Idle;
            session.updated_ms = session.next_time();
        }
    }

    /// Mark a Turn cancelled as soon as `/stop`'s `session/cancel` is sent:
    /// the aborted transcript state is visible immediately while the Session
    /// stays Busy until its cancelled grace settles or abandons it.
    pub(crate) fn mark_turn_cancelled(&self, session_id: &str, generation: u64, turn_id: u64) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        if session.generation != generation {
            return false;
        }
        let matched = session.active_turn.as_mut().is_some_and(|active| {
            if active.id == turn_id && !active.cancelled && !active.timed_out {
                active.cancelled = true;
                true
            } else {
                false
            }
        });
        if !matched {
            return false;
        }
        session.discard_updates = true;
        let ts = session.next_time();
        session.record_cancelled_outcome(ts);
        session.updated_ms = ts;
        if let Some(cancel_tx) = session.cancel_tx.as_ref() {
            let _ = cancel_tx.send(true);
        }
        true
    }

    /// Settle a cancelled Turn cleanly when the agent answers within cancel
    /// grace (or its prompt request settles): status returns to Idle with the
    /// aborted outcome visible.
    pub(crate) fn settle_cancelled_prompt(&self, session_id: &str, generation: u64, turn_id: u64) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        if session.generation != generation {
            return false;
        }
        let matched = session
            .active_turn
            .is_some_and(|active| active.id == turn_id && active.cancelled);
        if !matched {
            return false;
        }
        let ts = session.next_time();
        session.record_cancelled_outcome(ts);
        session.finish_turn(ts);
        true
    }

    /// Permanently abandon a timed-out or cancelled Turn after its cancel
    /// grace expired without a late response. The shared process stays up;
    /// this Session alone becomes a lost tombstone.
    pub(crate) fn abandon_active_turn(&self, session_id: &str, generation: u64, turn_id: u64) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        if session.generation != generation {
            return false;
        }
        let matched = session
            .active_turn
            .is_some_and(|active| active.id == turn_id && (active.timed_out || active.cancelled));
        if !matched {
            return false;
        }
        session.active_turn = None;
        session.cancel_tx = None;
        session.abandoned = true;
        session.discard_updates = true;
        session.status = SessionStatus::Idle;
        session.active_assistant = None;
        session.active_external_user = None;
        session.updated_ms = session.next_time();
        true
    }

    /// Whether a cancellation snapshot still names the Session's live turn.
    pub(crate) fn turn_matches(&self, session_id: &str, generation: u64, turn: Option<u64>) -> bool {
        let state = self.state.lock().expect("acp sessions");
        state.sessions.get(session_id).is_some_and(|session| {
            session.generation == generation && session.active_turn.map(|active| active.id) == turn
        })
    }

    /// Build one Session's neutral read, refreshing every embedded terminal
    /// block from the terminal service while the process generation still owns
    /// it (or from its retained post-release snapshot).
    pub(crate) fn transcript_with_terminal(
        &self,
        session_id: &str,
        terminals: &dyn Fn(&str) -> Option<(String, bool)>,
    ) -> Option<SessionTranscript> {
        let mut state = self.state.lock().expect("acp sessions");
        let session = state.sessions.get_mut(session_id)?;
        refresh_terminal_blocks(&mut session.messages, terminals);
        let mut transcript = SessionTranscript::new(session.messages.clone());
        for (message_id, todo) in &session.todo_lists {
            transcript = transcript.with_todo_list(MessageId::new(message_id.clone()), todo.clone());
        }
        Some(transcript)
    }

    pub(crate) fn status(&self, session_id: &str) -> Option<SessionStatus> {
        let state = self.state.lock().expect("acp sessions");
        state.sessions.get(session_id).map(|session| session.status)
    }

    pub(crate) fn cancel_state(&self, session_id: &str) -> Option<CancelState> {
        let state = self.state.lock().expect("acp sessions");
        state.sessions.get(session_id).map(|session| CancelState {
            generation: session.generation,
            active_turn: session.active_turn.map(|active| active.id),
            wire_id: session.wire_id.clone(),
        })
    }

    /// Replace the complete config-option list only for the live generation.
    pub(crate) fn replace_config_options_for_generation(
        &self,
        session_id: &str,
        generation: u64,
        options: Option<Vec<SessionConfigOption>>,
    ) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        if session.generation != generation || session.lost.is_some() || session.abandoned {
            return false;
        }
        session.config_options = options;
        session.touch_updated();
        true
    }

    pub(crate) fn set_initial_config_options(
        &self,
        session_id: &str,
        options: Option<Vec<SessionConfigOption>>,
    ) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.config_options = options;
        }
    }

    pub(crate) fn set_legacy_modes(&self, session_id: &str, modes: Option<AcpLegacyModes>) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id)
            && modes.is_some()
        {
            session.legacy_modes = modes;
        }
    }

    pub(crate) fn apply_config_value(
        &self,
        session_id: &str,
        option_id: &str,
        value: &SessionConfigOptionValue,
    ) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        let updated = session
            .config_options
            .as_mut()
            .is_some_and(|options| apply_current_value(options, option_id, value));
        if updated {
            session.touch_updated();
        }
        updated
    }

    pub(crate) fn apply_legacy_mode_current(&self, session_id: &str, mode_id: &str) -> bool {
        let mut state = self.state.lock().expect("acp sessions");
        let Some(session) = state.sessions.get_mut(session_id) else {
            return false;
        };
        let mut updated = false;
        if let Some(modes) = session.legacy_modes.as_mut()
            && modes.available_modes.iter().any(|mode| mode.id == mode_id)
        {
            modes.current_mode_id = mode_id.to_string();
            updated = true;
        }
        if let Some(options) = session.config_options.as_mut()
            && let Some(option) = options.iter_mut().find(|option| option.is_mode())
        {
            option.current_value = SessionConfigOptionValue::Select(mode_id.to_string());
            updated = true;
        }
        if updated {
            session.touch_updated();
        }
        updated
    }

    pub(crate) fn config_options(&self, session_id: &str) -> Option<Vec<SessionConfigOption>> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .and_then(|session| session.config_options.clone())
    }

    pub(crate) fn legacy_modes(&self, session_id: &str) -> Option<AcpLegacyModes> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .and_then(|session| session.legacy_modes.clone())
    }

    /// Whether every currently live, restored Session exposes each optional
    /// config-option surface. Per-Session commands are still the authority; a
    /// restored Session that has not resumed yet is not counted until it is
    /// live, and an abandoned Session cannot keep its flags alive.
    pub(crate) fn observed_config_capabilities(&self) -> ObservedConfigCapabilities {
        let state = self.state.lock().expect("acp sessions");
        let live: Vec<&AcpSession> = state
            .sessions
            .values()
            .filter(|session| {
                session.lost.is_none() && !session.abandoned && session.generation != 0 && !session.restored
            })
            .collect();
        if live.is_empty() {
            return ObservedConfigCapabilities::default();
        }
        let mut observed = ObservedConfigCapabilities {
            models: true,
            modes: true,
            settings: true,
        };
        for session in live {
            let mut flags = ObservedConfigCapabilities::default();
            if let Some(options) = &session.config_options {
                for option in options {
                    flags.models |= option.is_model();
                    flags.modes |= option.is_mode();
                    flags.settings |= option.belongs_to_settings();
                }
            }
            if session
                .legacy_modes
                .as_ref()
                .is_some_and(|modes| !modes.available_modes.is_empty())
            {
                flags.modes = true;
            }
            observed.models &= flags.models;
            observed.modes &= flags.modes;
            observed.settings &= flags.settings;
        }
        observed
    }

    pub(crate) fn session_info(&self, session_id: &str) -> Option<SessionInfo> {
        let state = self.state.lock().expect("acp sessions");
        state.sessions.get(session_id).map(|session| SessionInfo {
            id: session.id.clone(),
            parent_id: None,
            directory: session.cwd.clone(),
            title: session.title.clone(),
            agent: None,
            model: None,
            time: Some(SessionTime {
                created: session.created_ms,
                updated: session.updated_ms,
                archived: None,
            }),
        })
    }
}

struct AcpSession {
    id: String,
    wire_id: String,
    cwd: String,
    title: Option<String>,
    generation: u64,
    created_ms: i64,
    updated_ms: i64,
    last_time_ms: i64,
    status: SessionStatus,
    messages: Vec<TranscriptMessage>,
    active_assistant: Option<usize>,
    active_external_user: Option<usize>,
    active_turn: Option<ActiveTurn>,
    cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
    abandoned: bool,
    lost: Option<String>,
    restored: bool,
    discard_updates: bool,
    next_turn: u64,
    next_seq: u64,
    tool_parts: HashMap<String, (usize, usize)>,
    compaction_parts: HashMap<String, usize>,
    plans: PlanBook,
    todo_lists: HashMap<String, TodoList>,
    plan_anchor: Option<String>,
    /// The latest ACP `usage_update` snapshot for this Session (cumulative
    /// session context, optional cost). Session-scoped: a child Session never
    /// sums into its ancestor.
    usage: Option<TokenUsage>,
    /// The Complete Session Config Option state from `session/new`/`load`/
    /// `resume`, `config_option_update` or a set response.
    config_options: Option<Vec<SessionConfigOption>>,
    /// The legacy `modes` state, used only when no mode config option exists.
    legacy_modes: Option<AcpLegacyModes>,
}

impl AcpSession {
    fn new_live(id: String, wire_id: String, cwd: String, generation: u64, now_ms: i64) -> Self {
        Self {
            id,
            wire_id,
            cwd,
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
        }
    }

    fn new_listed(id: String, wire_id: String, cwd: String, title: Option<String>, now_ms: i64) -> Self {
        Self {
            id,
            wire_id,
            cwd,
            title,
            generation: 0,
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
        }
    }

    fn from_persisted(id: String, record: PersistedAcpSession) -> Self {
        let last_time_ms = record.updated_ms.max(record.created_ms);
        Self {
            id,
            wire_id: record.wire_id,
            cwd: record.cwd,
            title: record.title,
            generation: 0,
            created_ms: record.created_ms,
            updated_ms: record.updated_ms,
            last_time_ms,
            status: SessionStatus::Idle,
            messages: Vec::new(),
            active_assistant: None,
            active_external_user: None,
            active_turn: None,
            cancel_tx: None,
            abandoned: false,
            lost: record.lost,
            restored: true,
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
        }
    }

    /// Strictly increasing logical server time so one Turn's assistant message
    /// can never collide with the previous Turn's completion stamp.
    fn next_time(&mut self) -> i64 {
        let now = jiff::Timestamp::now().as_millisecond();
        let stamp = now.max(self.last_time_ms.saturating_add(1));
        self.last_time_ms = stamp;
        stamp
    }

    fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    fn push_user_message(&mut self, message_id: &str, text: &str, created: i64) {
        self.messages.push(TranscriptMessage {
            id: MessageId::new(message_id),
            role: MessageRole::User,
            time: Some(MessageTime {
                created,
                completed: Some(created),
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![Part::Text(TextPart {
                text: text.to_string(),
                started_at: Some(created),
            })],
        });
    }

    fn ensure_assistant(&mut self) -> usize {
        if let Some(index) = self.active_assistant
            && index < self.messages.len()
            && index + 1 == self.messages.len()
        {
            return index;
        }
        let created = self.next_time();
        let seq = self.next_seq();
        self.messages.push(TranscriptMessage {
            id: MessageId::new(format!("acp-assistant-{}-{seq}", self.id)),
            role: MessageRole::Assistant,
            time: Some(MessageTime {
                created,
                completed: None,
            }),
            model: None,
            tokens: self.usage.clone(),
            error: None,
            parts: Vec::new(),
        });
        let index = self.messages.len() - 1;
        self.active_assistant = Some(index);
        self.updated_ms = created;
        index
    }

    fn append_assistant_chunk(&mut self, kind: ChunkKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let index = self.ensure_assistant();
        let needs_new_part = !matches!(
            (kind, self.messages[index].parts.last()),
            (ChunkKind::Text, Some(Part::Text(_))) | (ChunkKind::Reasoning, Some(Part::Reasoning(_)))
        );
        let started = needs_new_part.then(|| self.next_time());
        let message = &mut self.messages[index];
        match kind {
            ChunkKind::Text => match message.parts.last_mut() {
                Some(Part::Text(part)) if !needs_new_part => part.text.push_str(text),
                _ => message.parts.push(Part::Text(TextPart {
                    text: text.to_string(),
                    started_at: started,
                })),
            },
            ChunkKind::Reasoning => match message.parts.last_mut() {
                Some(Part::Reasoning(part)) if !needs_new_part => part.text.push_str(text),
                _ => message.parts.push(Part::Reasoning(ReasoningPart {
                    text: text.to_string(),
                    started_at: started,
                })),
            },
        }
    }

    fn append_external_user_chunk(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let index = match self.active_external_user {
            Some(index) if index < self.messages.len() => index,
            _ => {
                let created = self.next_time();
                let seq = self.next_seq();
                self.messages.push(TranscriptMessage {
                    id: MessageId::new(format!("acp-user-{}-{seq}", self.id)),
                    role: MessageRole::User,
                    time: Some(MessageTime {
                        created,
                        completed: Some(created),
                    }),
                    model: None,
                    tokens: None,
                    error: None,
                    parts: Vec::new(),
                });
                let index = self.messages.len() - 1;
                self.active_external_user = Some(index);
                self.updated_ms = created;
                index
            }
        };
        let message = &mut self.messages[index];
        if let Some(Part::Text(part)) = message.parts.last_mut() {
            part.text.push_str(text);
        } else {
            let started = message.time.map(|time| time.created);
            message.parts.push(Part::Text(TextPart {
                text: text.to_string(),
                started_at: started,
            }));
        }
        self.plan_anchor = Some(self.messages[index].id.as_str().to_string());
    }

    fn reset_transcript(&mut self) {
        self.messages.clear();
        self.active_assistant = None;
        self.active_external_user = None;
        self.tool_parts.clear();
        self.compaction_parts.clear();
        self.plans = PlanBook::default();
        self.todo_lists.clear();
        self.plan_anchor = None;
        self.usage = None;
    }

    fn apply_tool_call(&mut self, update: &Value) {
        let Some(mut call) = decode_tool_call(update, 0) else {
            return;
        };
        let started = self.next_time();
        call.started_at = Some(started);
        let call_id = call.identity.call_id.clone();
        if let Some((message_index, part_index)) = self.tool_parts.get(&call_id).copied()
            && let Some(Part::Tool(existing)) = self
                .messages
                .get_mut(message_index)
                .and_then(|message| message.parts.get_mut(part_index))
        {
            *existing = call;
            self.touch_updated();
            return;
        }
        let index = self.ensure_assistant();
        let part_index = self.messages[index].parts.len();
        self.messages[index].parts.push(Part::Tool(call));
        self.tool_parts.insert(call_id, (index, part_index));
        self.updated_ms = started;
    }

    fn apply_tool_call_update(&mut self, update: &Value) {
        let Some(call_id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let Some((message_index, part_index)) = self.tool_parts.get(call_id).copied() else {
            tracing::debug!(call_id, "ignoring ACP tool_call_update for an unknown call");
            return;
        };
        if let Some(Part::Tool(call)) = self
            .messages
            .get_mut(message_index)
            .and_then(|message| message.parts.get_mut(part_index))
        {
            apply_tool_update(call, update);
            self.touch_updated();
        }
    }

    fn apply_plan(&mut self, update: &Value) {
        if self.plans.apply_plan(update) {
            self.refresh_todo();
            self.touch_updated();
        }
    }

    fn apply_plan_update(&mut self, update: &Value) {
        if self.plans.apply_plan_update(update) {
            self.refresh_todo();
            self.touch_updated();
        }
    }

    fn apply_plan_removed(&mut self, update: &Value) {
        if self.plans.remove(update) {
            self.refresh_todo();
            self.touch_updated();
        }
    }

    fn touch_updated(&mut self) {
        let ts = self.next_time();
        self.updated_ms = ts;
    }

    fn refresh_todo(&mut self) {
        let Some(anchor) = self.plan_anchor.clone().or_else(|| self.last_user_message_id()) else {
            return;
        };
        let todo = self.plans.visible().unwrap_or_default();
        self.todo_lists.insert(anchor, todo);
    }

    fn last_user_message_id(&self) -> Option<String> {
        self.messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User)
            .map(|message| message.id.as_str().to_string())
    }

    fn ensure_compaction(&mut self, compaction_id: &str) -> usize {
        if let Some(index) = self.compaction_parts.get(compaction_id) {
            return *index;
        }
        let created = self.next_time();
        let seq = self.next_seq();
        let index = self.messages.len();
        self.messages.push(TranscriptMessage {
            id: MessageId::new(format!("acp-compaction-{}-{seq}", self.id)),
            role: MessageRole::Other("compaction".to_string()),
            time: Some(MessageTime {
                created,
                completed: Some(created),
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![Part::Compaction(in_progress_compaction())],
        });
        self.compaction_parts.insert(compaction_id.to_string(), index);
        self.updated_ms = created;
        index
    }

    fn apply_compaction_update(&mut self, update: &Value) {
        let Some(compaction_id) = update.get("compactionId").and_then(Value::as_str) else {
            return;
        };
        let Some(patch) = decode_compaction_update(update) else {
            tracing::debug!(compaction_id, "ignoring malformed or no-op ACP compaction_update");
            return;
        };
        let existed = self.compaction_parts.contains_key(compaction_id);
        let index = self.ensure_compaction(compaction_id);
        if let Some(Part::Compaction(fact)) = self
            .messages
            .get_mut(index)
            .and_then(|message| message.parts.first_mut())
        {
            apply_compaction_patch(fact, &patch);
        }
        if existed {
            self.touch_updated();
        }
    }

    fn apply_compaction_summary_chunk(&mut self, update: &Value) {
        let Some(compaction_id) = update.get("compactionId").and_then(Value::as_str) else {
            return;
        };
        if summary_chunk_text(update).is_none() {
            return;
        }
        let existed = self.compaction_parts.contains_key(compaction_id);
        let index = self.ensure_compaction(compaction_id);
        if let Some(Part::Compaction(fact)) = self
            .messages
            .get_mut(index)
            .and_then(|message| message.parts.first_mut())
        {
            append_summary_chunk(fact, update);
        }
        if existed {
            self.touch_updated();
        }
    }

    fn apply_usage_update(&mut self, update: &Value) {
        let Some(usage) = decode_usage_update(update) else {
            tracing::debug!("ignoring malformed ACP usage_update");
            return;
        };
        self.usage = Some(usage.clone());
        let target = if let Some(index) = self.active_assistant
            && index < self.messages.len()
            && index + 1 == self.messages.len()
        {
            Some(index)
        } else if self.active_turn.is_some() {
            Some(self.ensure_assistant())
        } else {
            self.messages
                .iter()
                .rposition(|message| message.role == MessageRole::Assistant)
        };
        if let Some(index) = target {
            self.messages[index].tokens = Some(usage);
        }
        self.touch_updated();
    }

    fn record_cancelled_outcome(&mut self, ts: i64) {
        let index = self.ensure_assistant();
        let message = &mut self.messages[index];
        if let Some(time) = message.time.as_mut() {
            time.completed = Some(ts);
        }
        if !message
            .parts
            .iter()
            .any(|part| matches!(part, Part::StepFinish(_)))
        {
            message.parts.push(Part::StepFinish(StepFinish {
                reason: FinishReason::Other("cancelled".to_string()),
            }));
        }
        message.error = Some(MessageError::aborted("ACP turn cancelled"));
    }

    fn finish_turn(&mut self, ts: i64) {
        self.status = SessionStatus::Idle;
        self.active_turn = None;
        self.cancel_tx = None;
        self.active_assistant = None;
        self.active_external_user = None;
        self.updated_ms = ts;
    }
}

#[derive(Clone, Copy)]
enum ChunkKind {
    Text,
    Reasoning,
}

fn text_chunk(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if content.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    content.get("text").and_then(Value::as_str).map(str::to_string)
}

fn refresh_terminal_blocks(
    messages: &mut [TranscriptMessage],
    terminals: &dyn Fn(&str) -> Option<(String, bool)>,
) {
    for message in messages {
        for part in &mut message.parts {
            let Part::Tool(call) = part else {
                continue;
            };
            for block in &mut call.output.blocks {
                let ContentBlock::Terminal {
                    terminal_id,
                    output,
                    truncated,
                } = block
                else {
                    continue;
                };
                if let Some((next, cut)) = terminals(terminal_id) {
                    *output = next;
                    *truncated = cut;
                }
            }
        }
    }
}
