//! The generation strategy boundary (ADR-0055).
//!
//! One generation-blind adapter ([`super::client::OpenCodeBackend`]) sits in
//! front of a per-generation **strategy**. A strategy owns everything that
//! differs between OpenCode protocol generations: endpoint paths, request
//! bodies, response decoding and status semantics. The adapter, the Bridge,
//! the Turn, the pollers, the cards and the SessionStore never branch on a
//! generation; they call the adapter, which forwards to the selected strategy.
//!
//! The selection arm ([`Generation::strategy`]) is driven by attach-time
//! detection ([`super::generation`], spec #364 §2): every attach/reconnect
//! probes `GET /api/info` and selects the generation the server reported (or
//! the `[opencode] generation` override forces). Deleting [`super::v1`] is V1
//! retirement; [`super::v2`] is the V2 strategy, whose capabilities have all
//! landed.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use async_trait::async_trait;

use crate::backend::{ChildEvidence, PromptSkill, SessionTranscript, SkillInfo, TaskRuntime, TurnDiff};
use crate::error::Result;

use super::transport::Transport;
use crate::backend::types::{
    AgentInfo, FormAnswer, McpServerStatus, ModelInfo, PermissionRequest, PromptFile, ProviderModels,
    QuestionRequest, SessionInfo, SessionList, SessionListQuery, SessionSelection, SessionStatus,
};

/// One protocol generation's wire contract.
///
/// Every method is generation-specific by construction: it renders the
/// caller's neutral arguments into that generation's request shape, sends it
/// over the shared [`Transport`], and decodes that generation's response into
/// the neutral read model. The adapter implements the [`crate::backend::Backend`]
/// trait by forwarding here.
#[async_trait]
pub(crate) trait GenerationStrategy: Send + Sync {
    async fn list_sessions(&self, http: &Transport, query: SessionListQuery) -> Result<SessionList>;

    /// One lightweight readiness request (V2 `GET /api/info`, V1
    /// `GET /global/health`); any HTTP status counts, a transport error does not.
    async fn readiness_probe(&self, http: &Transport) -> Result<()>;

    /// Session locations observed on this generation's live event stream since
    /// the last drain. V1 has no such stream, so the default is empty.
    fn take_session_moves(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The live event stream's reconnect epoch. V1 has no stream, so the
    /// default is `0`.
    fn event_stream_epoch(&self) -> u64 {
        0
    }

    async fn update_session_title(&self, http: &Transport, session_id: &str, title: &str) -> Result<()>;

    /// Delete a session server-side. V2 cascades to the session's child
    /// sessions and answers 204; V1 deletes the one session and answers a
    /// boolean body. Un-mapping a chat is a separate, local act.
    async fn delete_session(&self, http: &Transport, session_id: &str) -> Result<()>;

    /// Submit a prompt: the message is persisted and a run is scheduled, then
    /// the call returns without waiting for the turn. V1 posts its native
    /// `prompt_async`; V2 durably admits through its native prompt and returns.
    /// The Turn observes completion from the transcript and run state
    /// (ADR-0056's submit+observe end state); `model` is already the effective
    /// model (the adapter resolved the configured default before dispatch).
    ///
    /// `skills` is the generation-neutral attachment ([`PromptSkill`]); the
    /// strategy owns how its generation carries it — V2's structured `skills`
    /// body array, or V1's text instruction.
    #[allow(clippy::too_many_arguments)] // prompt axes: session/text/files/skills + model/variant/agent/message-id
    async fn prompt(
        &self,
        http: &Transport,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<()>;

    /// Reply to a pending permission request with a decision (`once` /
    /// `always` / `reject`). V1 answers the global request id under the owning
    /// directory's instance; V2's reply is session-scoped, so its strategy
    /// needs the session id as well.
    async fn reply_permission(
        &self,
        http: &Transport,
        session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> Result<()>;

    async fn list_permissions(
        &self,
        http: &Transport,
        directory: Option<&str>,
    ) -> Result<Vec<PermissionRequest>>;

    async fn list_questions(&self, http: &Transport, directory: Option<&str>)
    -> Result<Vec<QuestionRequest>>;

    /// The MCP server statuses for one location (V2's `GET /api/mcp`). A
    /// generation without the full pull surface — statuses **and** Location
    /// Forms — answers `Ok(None)` without a request: V1 publishes a status
    /// read but has no elicitation-form surface, so a status-only answer would
    /// make `/mcp` pretend. See
    /// [`crate::backend::Backend::mcp_server_statuses`].
    async fn mcp_server_statuses(
        &self,
        _http: &Transport,
        _directory: Option<&str>,
    ) -> Result<Option<Vec<McpServerStatus>>> {
        Ok(None)
    }

    /// Answer a pending form (V2) / question (V1). V1 takes positional string
    /// arrays; V2 takes a keyed answer object assembled from the same neutral
    /// [`FormAnswer`] list, so the strategy owns the generation's body shape.
    async fn reply_question(
        &self,
        http: &Transport,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()>;

    /// Cancel a pending form (V2) / reject a question (V1) by request id.
    async fn reject_question(
        &self,
        http: &Transport,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()>;

    /// Answer a directory-owned **Location Form** (ADR-0103). V2 routes it
    /// through the location route with the wire's `global` session placeholder
    /// and the owning directory; a generation without elicitation forms has no
    /// such surface, so the default is an error rather than a guessed route.
    async fn reply_location_form(
        &self,
        _http: &Transport,
        _request_id: &str,
        _answers: &[FormAnswer],
        _directory: Option<&str>,
    ) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(
            "location forms are not supported by this client".into(),
        ))
    }

    /// Cancel a directory-owned **Location Form** (ADR-0103). Same capability
    /// rule as [`Self::reply_location_form`].
    async fn reject_location_form(
        &self,
        _http: &Transport,
        _request_id: &str,
        _directory: Option<&str>,
    ) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(
            "location forms are not supported by this client".into(),
        ))
    }

    async fn transcript(&self, http: &Transport, session_id: &str) -> Result<SessionTranscript>;

    /// One Turn's file diff (`GET /api/session/{id}/diff` on V2): each changed
    /// file's unified patch, line counts and status. `from` is the Turn's
    /// anchor user-message id (V2 scopes the diff to that turn's snapshot, so
    /// it does not drift with later edits); `to` and `context` are the
    /// endpoint's other axes and are omitted from the query when `None`.
    /// `Ok(None)` means the generation has no session diff endpoint (V1), not
    /// an empty diff. V1 has no Turn Diff at all (ADR-0087).
    async fn session_diff(
        &self,
        http: &Transport,
        session_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u32>,
    ) -> Result<Option<TurnDiff>>;

    /// The session's durable model/agent selection (`GET /api/session/{id}` on
    /// V2). V1 has no session-scoped selection — its picks ride each prompt —
    /// so it always answers `None` without a request.
    async fn session_selection(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionSelection>>;

    /// The model the session last actually ran with (V2: the newest assistant
    /// message's model ref, `type=assistant&order=desc&limit=1`). V1 answers
    /// `None` without a request — its effective-model ladder already reads the
    /// server-recorded session model through
    /// [`Self::session_info`](Self::session_info).
    async fn session_last_run_model(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<ModelInfo>>;

    /// Switch the session's model (`POST /api/session/{id}/model`, 204); V1 is
    /// a no-op because its model rides the next prompt.
    async fn switch_session_model(&self, http: &Transport, session_id: &str, model: &ModelInfo)
    -> Result<()>;

    /// Switch the session's agent (`POST /api/session/{id}/agent`, 204); V1 is
    /// a no-op because its agent rides the next prompt.
    async fn switch_session_agent(&self, http: &Transport, session_id: &str, agent: &str) -> Result<()>;

    /// Whether the generation keeps model/agent choices as durable session
    /// state (V2) rather than sending them per prompt (V1). Unlike
    /// [`Self::session_selection`], this answers without a wire read, so a
    /// caller can tell "this generation needs a switch" from "the read
    /// failed".
    fn keeps_session_selection(&self) -> bool;

    /// Whether a same-id re-post of an admitted user message can still
    /// continue that turn on this generation (V1's upsert-continue) or is a
    /// no-op (V2's admission key). See
    /// [`crate::backend::Backend::reuse_continues_an_admitted_turn`].
    fn reuse_continues_an_admitted_turn(&self) -> bool;

    /// Whether this generation can resume a session through [`Self::resume`]
    /// (V2's `POST /api/session/{id}/resume`): a queued steer message is
    /// promoted at the new run's start. V1 has no resume endpoint. Unlike a
    /// failed write, this answers without a wire read, so the bridge can pick
    /// its degradation (V1 resubmits the message as a new Turn) before
    /// touching the network.
    fn resume_supported(&self) -> bool;

    /// Resume the session (`POST /api/session/{id}/resume`, 204): promote the
    /// queued steer at a new run's start. Only called where
    /// [`Self::resume_supported`] is true; a generation without the endpoint
    /// errors rather than silently doing nothing.
    async fn resume(&self, http: &Transport, session_id: &str) -> Result<()>;

    /// Whether this generation serves the background write (`V2` only).
    fn background_supported(&self) -> bool;

    /// Move blocking foreground work into the background (`POST …/background`, V2).
    async fn background(&self, http: &Transport, session_id: &str) -> Result<()>;

    async fn session_status(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionStatus>>;

    /// The runtime verdict for the named Background Tasks of one session (V2:
    /// `GET /api/shell` for the location's running shells, `GET
    /// /api/shell/{id}` for the ones it no longer lists, and `GET
    /// /api/session/active` for subagent child sessions). V1 carries no
    /// Background Tasks and answers an empty read without a request.
    async fn task_runtime(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
        shells: &[String],
        children: &[String],
    ) -> Result<TaskRuntime>;

    /// This generation's explicit capability declaration (ADR-0106, spec
    /// #1057 P5). The generation is the source: each strategy names every
    /// axis with the wire fact that makes it so. The adapter forwards it to
    /// [`crate::backend::Backend::capabilities`].
    fn capabilities(&self) -> crate::backend::AgentCapabilities;

    /// One shell's captured output window (spec #588, #592): V2 reads
    /// `GET /api/shell/{id}/output` twice — once with a cursor past the end to
    /// learn the record's size, then once for its last bytes. V1 carries no
    /// shell records and answers `Ok(None)` without a request. See
    /// [`crate::backend::Backend::shell_output`].
    async fn shell_output(
        &self,
        http: &Transport,
        shell_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<crate::backend::ShellOutputWindow>>;

    /// The evidence one child session's newest assistant message carries about
    /// its run (#591, issue #464): V2 reads ONE page, newest assistant first
    /// (`GET /api/session/{id}/message?type=assistant&order=desc&limit=1`),
    /// with a 404 as the `Gone` arm. V1 carries no Background Tasks and
    /// answers `Unfinished` without a request.
    async fn child_evidence(&self, http: &Transport, session_id: &str) -> Result<ChildEvidence>;

    async fn model_context_window(
        &self,
        http: &Transport,
        provider: &str,
        model: &str,
    ) -> Result<Option<i64>>;

    async fn list_agents(&self, http: &Transport) -> Vec<AgentInfo>;

    /// The registered skills (V2's `GET /api/skill`, V1's `GET /skill`), each
    /// as a neutral `{ id, name, description? }`. `directory` selects the
    /// location the read is scoped to — V2's `location[directory]=…` deepObject
    /// query, V1's flat `directory=`; `None` keeps the server's default
    /// location. Best-effort: an unreadable failure returns an empty list, so
    /// the picker degrades to its no-skills state. The read is deliberately
    /// unfiltered — hidden and description-less skills are listed too (spec
    /// #652, ticket #656).
    async fn list_skills(&self, http: &Transport, directory: Option<&str>) -> Vec<SkillInfo>;

    async fn list_models(&self, http: &Transport) -> Vec<ProviderModels>;

    async fn session_info(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<SessionInfo>;

    async fn interrupt(&self, http: &Transport, session_id: &str) -> Result<()>;

    /// Compact a session's context. The endpoint path is the `/api` surface
    /// both generations serve, but the contract around it is not shared: V1
    /// takes no body and answers 204, V2 takes an all-optional payload and
    /// answers a `{data}` envelope. The strategy owns which body is sent (and
    /// whether one is sent at all).
    async fn compact(&self, http: &Transport, session_id: &str) -> Result<()>;
}

/// An OpenCode protocol generation cola can speak (GLOSSARY.md "Generation").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Generation {
    /// The 1.18.x unprefixed compatibility surface.
    V1,
    /// The 2.0.x `/api`-only surface.
    V2,
}

impl Generation {
    /// The log/config spelling of this generation (`v1` / `v2`).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Generation::V1 => "v1",
            Generation::V2 => "v2",
        }
    }

    /// The selection arm: the strategy that speaks this generation. Choosing
    /// the arm is the adapter's only generation-aware act; detection lives in
    /// [`super::generation`].
    pub(crate) fn strategy(self, event_stream_epoch: Arc<AtomicU64>) -> Arc<dyn GenerationStrategy> {
        match self {
            Generation::V1 => Arc::new(super::v1::V1Strategy),
            Generation::V2 => Arc::new(super::v2::V2Strategy::with_epoch(event_stream_epoch)),
        }
    }
}
