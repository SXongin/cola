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
use std::sync::Mutex;

use serde_json::Value;

use crate::backend::types::{SessionInfo, SessionStatus, SessionTime};
use crate::backend::{
    FinishReason, MessageError, MessageId, MessageRole, MessageTime, Part, ReasoningPart, SessionTranscript,
    StepFinish, TextPart, TranscriptMessage,
};
use crate::error::{BridgeError, Result as BridgeResult};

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

/// Every ACP Session this client knows, in creation order irrelevant to reads.
#[derive(Default)]
pub(crate) struct AcpSessionStore {
    state: Mutex<StoreState>,
}

#[derive(Default)]
struct StoreState {
    sessions: HashMap<String, AcpSession>,
    /// `(process generation, agent session id)` → the neutral Session id. A
    /// replacement process may reuse an agent session id; the old generation's
    /// Session must stay addressable by its own neutral id.
    routes: HashMap<(u64, String), String>,
}

impl AcpSessionStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register a Session `session/new` just returned and return the neutral
    /// id cola uses for it. The first generation keeps the agent's own id; a
    /// later generation reusing that wire id gets a distinct neutral id so an
    /// old mapped Session cannot alias the new one.
    pub(crate) fn insert(&self, wire_id: String, cwd: String, generation: u64, now_ms: i64) -> String {
        let mut state = self.state.lock().expect("acp sessions");
        let neutral = if state.sessions.contains_key(&wire_id) {
            let base = format!("{wire_id}#{generation}");
            let mut candidate = base.clone();
            let mut suffix = 1u64;
            while state.sessions.contains_key(&candidate) {
                suffix += 1;
                candidate = format!("{base}-{suffix}");
            }
            candidate
        } else {
            wire_id.clone()
        };
        state.sessions.insert(
            neutral.clone(),
            AcpSession {
                id: neutral.clone(),
                wire_id: wire_id.clone(),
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
                discard_updates: false,
                next_turn: 0,
                next_seq: 0,
            },
        );
        state.routes.insert((generation, wire_id), neutral.clone());
        neutral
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
                tracing::debug!(
                    session = %neutral,
                    update = %other,
                    "ignoring ACP session update not modelled in this slice"
                );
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

    pub(crate) fn transcript(&self, session_id: &str) -> Option<SessionTranscript> {
        let state = self.state.lock().expect("acp sessions");
        state
            .sessions
            .get(session_id)
            .map(|session| SessionTranscript::new(session.messages.clone()))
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
    discard_updates: bool,
    next_turn: u64,
    next_seq: u64,
}

impl AcpSession {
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
            tokens: None,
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
