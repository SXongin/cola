//! ACP Session state: the adapter's in-memory transcript/status read model and
//! the `session/update` fold for text Turns (ticket #1590, ADR-0147).
//!
//! The agent speaks `session/update` notifications while a `session/prompt`
//! request is outstanding. The reader task folds each update synchronously
//! before resolving the prompt response, so a completed Turn and its streamed
//! parts are one consistent read. The store is keyed by ACP session id and is
//! process-wide: every Session on the one ACP agent shares it.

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

/// Every ACP Session this client knows, in creation order irrelevant to reads.
#[derive(Default)]
pub(crate) struct AcpSessionStore {
    sessions: Mutex<HashMap<String, AcpSession>>,
}

impl AcpSessionStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register a Session `session/new` just returned.
    pub(crate) fn insert(&self, id: String, cwd: String, generation: u64, now_ms: i64) {
        let mut sessions = self.sessions.lock().expect("acp sessions");
        sessions.insert(
            id.clone(),
            AcpSession {
                id,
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
                in_flight: false,
                next_seq: 0,
            },
        );
    }

    pub(crate) fn contains(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("acp sessions")
            .contains_key(session_id)
    }

    pub(crate) fn generation(&self, session_id: &str) -> Option<u64> {
        self.sessions
            .lock()
            .expect("acp sessions")
            .get(session_id)
            .map(|session| session.generation)
    }

    /// Check that a Session exists on the live process and has no Turn running
    /// before a prompt records its authorship or mutates the transcript.
    pub(crate) fn check_prompt(&self, session_id: &str, generation: u64) -> BridgeResult<()> {
        let sessions = self.sessions.lock().expect("acp sessions");
        let session = sessions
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
        if session.in_flight {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!("ACP session `{session_id}` already has a turn in progress"),
            });
        }
        Ok(())
    }

    /// Append cola's user message and mark the Session busy for its Turn.
    pub(crate) fn begin_prompt(
        &self,
        session_id: &str,
        generation: u64,
        message_id: &str,
        text: &str,
    ) -> BridgeResult<()> {
        let mut sessions = self.sessions.lock().expect("acp sessions");
        let session = sessions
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
        if session.in_flight {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!("ACP session `{session_id}` already has a turn in progress"),
            });
        }
        let created = session.next_time();
        session.push_user_message(message_id, text, created);
        session.in_flight = true;
        session.status = SessionStatus::Busy;
        session.active_assistant = None;
        session.active_external_user = None;
        session.updated_ms = created;
        Ok(())
    }

    /// Fold one `session/update` params payload into the Session read model.
    pub(crate) fn apply_update(&self, params: &Value) {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let Some(update) = params.get("update") else {
            return;
        };
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        let mut sessions = self.sessions.lock().expect("acp sessions");
        let Some(session) = sessions.get_mut(session_id) else {
            tracing::debug!(session = %session_id, "ACP update for unknown session");
            return;
        };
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
                    session = %session_id,
                    update = %other,
                    "ignoring ACP session update not modelled in this slice"
                );
            }
        }
    }

    /// Complete the outstanding Turn from its `session/prompt` stop reason.
    pub(crate) fn complete_prompt(&self, session_id: &str, stop: StopReason) {
        let mut sessions = self.sessions.lock().expect("acp sessions");
        let Some(session) = sessions.get_mut(session_id) else {
            tracing::debug!(session = %session_id, "ACP prompt completed for unknown session");
            return;
        };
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
    /// response was malformed, or the process exited.
    pub(crate) fn fail_prompt(&self, session_id: &str, error: MessageError) {
        let mut sessions = self.sessions.lock().expect("acp sessions");
        let Some(session) = sessions.get_mut(session_id) else {
            tracing::debug!(session = %session_id, "ACP prompt failed for unknown session");
            return;
        };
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

    pub(crate) fn transcript(&self, session_id: &str) -> Option<SessionTranscript> {
        let sessions = self.sessions.lock().expect("acp sessions");
        sessions
            .get(session_id)
            .map(|session| SessionTranscript::new(session.messages.clone()))
    }

    pub(crate) fn status(&self, session_id: &str) -> Option<SessionStatus> {
        let sessions = self.sessions.lock().expect("acp sessions");
        sessions.get(session_id).map(|session| session.status)
    }

    pub(crate) fn cancel_state(&self, session_id: &str) -> Option<(u64, bool)> {
        let sessions = self.sessions.lock().expect("acp sessions");
        sessions
            .get(session_id)
            .map(|session| (session.generation, session.in_flight))
    }

    pub(crate) fn session_info(&self, session_id: &str) -> Option<SessionInfo> {
        let sessions = self.sessions.lock().expect("acp sessions");
        sessions.get(session_id).map(|session| SessionInfo {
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
    in_flight: bool,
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

    fn finish_turn(&mut self, ts: i64) {
        self.status = SessionStatus::Idle;
        self.in_flight = false;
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
