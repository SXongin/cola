//! The V1 generation strategy (ADR-0055): OpenCode 1.18.x's unprefixed
//! compatibility surface.
//!
//! Everything V1 lives here — route constants, request bodies, response
//! decoding and status fan-out — together with the legacy wire decoder under
//! [`wire`]. The adapter ([`super::client::OpenCodeBackend`]) is
//! generation-blind and reaches this module only through the
//! [`GenerationStrategy`] trait, so **deleting this module is V1 retirement**.
//!
//! Session creation is not here: `POST /api/session` is served identically by
//! both generations and lives on the generation-blind adapter instead
//! (`OpenCodeBackend::create_session`). Compaction is here despite its `/api`
//! path — V1's bodyless/204 contract is this generation's own shape.

mod wire;

/// Decode one V1 tool call for the cross-adapter conformance suite (spec
/// #1057 P1): the caller names the tool and its raw state, and this strategy
/// builds the V1 *envelope* (`type`/`tool`/`callID`/`state`), so that half of
/// the wire shape stays inside the strategy; the shared semantic reads
/// (`workdir`, `metadata.diff`, …) live in `tool_semantics` beside the two
/// decoders.
#[cfg(test)]
pub(crate) fn decode_tool_for_conformance(
    name: &str,
    input: serde_json::Value,
    metadata: serde_json::Value,
    title: Option<&str>,
    output: Option<&str>,
) -> crate::backend::ToolCall {
    wire::legacy::decode_tool_part(&serde_json::json!({
        "type": "tool",
        "tool": name,
        "callID": format!("call_{name}"),
        "state": {
            "status": "completed",
            "input": input,
            "metadata": metadata,
            "title": title,
            "output": output,
        },
    }))
}

#[cfg(test)]
pub(crate) mod conformance;
#[cfg(test)]
mod tests;

use async_trait::async_trait;

use crate::backend::{ChildEvidence, PromptSkill, SessionTranscript, SkillInfo, TaskRuntime};
use crate::error::Result;

use super::strategy::GenerationStrategy;
use super::transport::{REPLY_TIMEOUT, Transport, read_failure, read_failure_quiet};
use crate::backend::types::{
    AgentInfo, FormAnswer, FormFieldKind, ModelInfo, ModelOption, PermissionRequest, PromptFile,
    ProviderModels, QuestionInfo, QuestionOption, QuestionRequest, SessionInfo, SessionList, SessionListInfo,
    SessionListQuery, SessionSelection, SessionStatus,
};

/// Hard stop for the `x-next-cursor` follow in [`V1Strategy::list_sessions`]: a
/// misbehaving server must not spin the client forever. 100 pages of the
/// server's 100-row default is 10k sessions, far past any real store.
const MAX_SESSION_PAGES: usize = 100;

/// The cross-project session list (the experimental V1 read).
const SESSION_LIST: &str = "/experimental/session";
/// The project-scoped session list, the fallback for servers too old to expose
/// the experimental route.
const SESSION_LIST_FALLBACK: &str = "/session";
/// The session root (info, message read, prompt, abort).
const SESSION: &str = "/session";
/// The `/api` session root, shared with V2 for the calls V1 itself serves
/// there (session creation on the adapter, compaction here).
const API_SESSION: &str = "/api/session";
/// The per-session run-state map.
const SESSION_STATUS: &str = "/session/status";
/// The global permission list / reply root.
const PERMISSION: &str = "/permission";
/// The global question list / reply / reject root.
const QUESTION: &str = "/question";
/// The provider catalog (models, context windows).
const PROVIDER: &str = "/provider";
/// The lightweight readiness probe (one request; no session-list walk).
const HEALTH: &str = "/global/health";

/// The provider route, named for the adapter-level wire tests so they do not
/// spell a V1 path outside this strategy (the generation guard's rule,
/// ADR-0055).
#[cfg(test)]
pub(crate) const PROVIDER_ROUTE_FOR_TESTS: &str = PROVIDER;
/// The agent catalog.
const AGENT: &str = "/agent";
/// The skill catalog (spec #652, ticket #656). V1's `Skill.Info` carries no id
/// — its identity is the name — so the neutral read uses the name as the id.
const SKILL: &str = "/skill";

/// The strategy that speaks the V1 generation.
pub(crate) struct V1Strategy;

#[async_trait]
impl GenerationStrategy for V1Strategy {
    /// V1's explicit capability declaration (ADR-0106). Every axis names the
    /// wire fact:
    ///
    /// - `background_runs = false`: V1 publishes no live shell/session runtime
    ///   (`task_runtime` answers empty without a request) and no shell records.
    /// - `child_agents = ChildSessions`: its `task`/`subagent` tool call runs
    ///   the child as its own session, whose transcript the panel can read.
    /// - `child_evidence = false`: V1 has no child-evidence read (`Unfinished`
    ///   without a request), so a run could outlive its exit — `reports_live_runs`
    ///   stays false and the ledger never opens. **V1's ledger waits for this
    ///   read**: ADR-0106's Consequences and spec #1057's P4 defer it, even
    ///   though ticket #1062's acceptance listing names V1 beside Codex; there
    ///   is no live-run surface to show until the evidence read lands.
    /// - `plan = TodoTool`: `todowrite` replaces the card-tail list.
    /// - `compaction = true`: a `compaction` part plus its paired summary
    ///   message (ADR-0082).
    /// - `usage = PerTurn`: each assistant message carries its own token
    ///   counters (`tokens.total`).
    /// - `questions = Session`: `GET /question` serves session-backed questions
    ///   only; V1 has no elicitation-form/Location Form surface.
    /// - `modes = true`: `GET /agent` serves the agent picker, and a per-prompt
    ///   `agent` rides each prompt.
    /// - `diffs = false`: V1 has no `session.diff` endpoint.
    /// - `mcp = false`: V1 publishes a status read but no Location Form
    ///   surface, so the full `/mcp` pair is not applicable (ADR-0103).
    fn capabilities(&self) -> crate::backend::AgentCapabilities {
        crate::backend::AgentCapabilities {
            background_runs: false,
            child_agents: crate::backend::ChildAgentMode::ChildSessions,
            child_evidence: false,
            plan: crate::backend::PlanMode::TodoTool,
            compaction: true,
            usage: crate::backend::UsageMode::PerTurn,
            questions: crate::backend::QuestionMode::Session,
            modes: true,

            models: true,

            settings: false,

            diffs: false,
            mcp: false,
        }
    }

    /// List sessions across the shared store, most recently active first.
    ///
    /// Uses the cross-project list `GET /experimental/session`
    /// (`Session.GlobalInfo` — camelCase: `id`, `title`, `directory`,
    /// `parentID`, `time.created/updated`, `agent`, `model`; archived sessions
    /// excluded server-side by default). The server caps a response at its page
    /// limit (default 100) and reports the cutoff in `x-next-cursor`; the
    /// cursor is followed to the end, so the limit can never hide rows —
    /// recently updated sub-task children used to fill the newest page and
    /// crowd roots out of the window (issue #325). Children stay in the
    /// returned set — the child policy belongs to each caller (ADR-0008); the
    /// structural query's parent, directory and limit are applied locally
    /// after this read because V1 has no native query parameters (spec #1429).
    ///
    /// The plain `GET /session` is PROJECT-scoped: it only returns the server's
    /// *own* directory's project (the instance's cwd), so cola's sessions in
    /// another project never appear — the "recent" list instead shows stale
    /// sessions from the server's project. We fall back to it only for servers
    /// too old to expose the experimental route.
    async fn list_sessions(&self, http: &Transport, query: SessionListQuery) -> Result<SessionList> {
        let mut sessions = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_SESSION_PAGES {
            let mut url = reqwest::Url::parse(&http.url(SESSION_LIST))?;
            if let Some(cursor) = &cursor {
                url.query_pairs_mut().append_pair("cursor", cursor);
            }
            let resp = http.client().get(url).send().await?;
            if resp.status() == reqwest::StatusCode::NOT_FOUND && cursor.is_none() {
                tracing::warn!(
                    "server lacks GET /experimental/session; falling back to project-scoped GET /session"
                );
                let resp = http
                    .client()
                    .get(http.url(SESSION_LIST_FALLBACK))
                    .send()
                    .await?
                    .error_for_status()?;
                let list = SessionList::new(resp.json().await?, false);
                return Ok(query.apply_locally(list));
            }
            let next = resp
                .headers()
                .get("x-next-cursor")
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let page: Vec<SessionListInfo> = resp.error_for_status()?.json().await?;
            let empty = page.is_empty();
            sessions.extend(page);
            match next {
                Some(next) if !empty => cursor = Some(next),
                _ => return Ok(query.apply_locally(SessionList::new(sessions, false))),
            }
        }
        tracing::warn!(
            "session list: x-next-cursor still present after {MAX_SESSION_PAGES} pages; \
             returning the {} sessions fetched so far",
            sessions.len()
        );
        Ok(query.apply_locally(SessionList::new(sessions, true)))
    }

    async fn readiness_probe(&self, http: &Transport) -> Result<()> {
        let _response = http.client().get(http.url(HEALTH)).send().await?;
        Ok(())
    }

    /// Rename a session server-side (canonical: `PATCH /session/{id}` with
    /// `{"title": ...}`). The change is visible to every client sharing the
    /// store (OpenChamber, CLI).
    async fn update_session_title(&self, http: &Transport, session_id: &str, title: &str) -> Result<()> {
        let body = serde_json::json!({ "title": title });
        http.client()
            .patch(http.url(&format!("{SESSION}/{session_id}")))
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Delete a session server-side (canonical: `DELETE /session/{id}`, which
    /// answers a boolean body on this generation). V1 deletes only the one
    /// session; children keep their `parentID` and are not cascaded.
    async fn delete_session(&self, http: &Transport, session_id: &str) -> Result<()> {
        http.client()
            .delete(http.url(&format!("{SESSION}/{session_id}")))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Submit a prompt: `POST /session/{id}/prompt_async`. OpenCode immediately
    /// persists the user message (`createUserMessage`) and forks a run
    /// (`Effect.forkIn`), returning 204 — the caller doesn't block until the
    /// turn finishes (ADR-0056's submit+observe end state). Both the main
    /// dispatch and a mid-turn Supplement go through here: while a turn is in
    /// flight the running loop picks the message up at the next tool boundary
    /// (merged into the current turn), without a second submit blocking the WS
    /// read loop.
    ///
    /// `model` is the effective model (the per-session override or the
    /// configured default, already resolved by the adapter); when None the
    /// server uses its own default.
    ///
    /// `agent` is a per-session override from `/agent`; when Some the server
    /// uses that agent for this turn (the session's own/default agent
    /// otherwise).
    ///
    /// `variant` is the per-session `/think` override; when Some the server
    /// applies that model-declared variant (e.g. "high") to whatever model runs
    /// this turn. Independent of `model` — a variant can be set even when no
    /// model override exists (the server default model then carries it).
    ///
    /// `message_id` is the id cola chose for the user message this prompt will
    /// create (ADR-0026). The server persists it, and a retry that reuses it is
    /// idempotent — never a duplicate user message. None falls back to a
    /// server-generated id (used only by tests/other clients).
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
    ) -> Result<()> {
        let mut body = serde_json::json!({
            "parts": build_parts(&fold_skills(text, skills), files),
        });
        inject_message_id(&mut body, message_id);
        inject_model(&mut body, model, variant);
        inject_agent(&mut body, agent);
        let resp = http
            .client()
            .post(http.url(&format!("{SESSION}/{session_id}/prompt_async")))
            .json(&body)
            .send()
            .await?;
        // Canonical 404: the session doesn't exist on this server (e.g. it was
        // created before a server restart/replacement, or another client removed
        // it). Report SessionNotFound so the bridge recreates the session and
        // retries once; any other failure stays a plain OpenCode error, which
        // the error card offers to re-submit (see AGENTS.md pitfall `generations`).
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(crate::error::BridgeError::SessionNotFound(session_id.to_string()));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await?;
            return Err(crate::error::BridgeError::OpenCode(format!(
                "prompt {session_id} failed: HTTP {status} — {}",
                &body[..body.len().min(300)]
            )));
        }
        tracing::info!("prompt sent to session {session_id} (V1 prompt_async)");
        Ok(())
    }

    /// Fetch a session's info (canonical: `GET /session/{id}`), used to resolve
    /// a sub-task (child) session's parent chain so permission cards for subtask
    /// sessions can be routed to the chat the parent is mapped to.
    ///
    /// The unscoped `GET /session/{id}` is server-global for a session route:
    /// V1's workspace-routing middleware resolves the session's own directory
    /// from the id before dispatching (`getWorkspaceRouteSessionID` ->
    /// `Session.get`), so an exact-id read across projects needs no caller
    /// directory. A supplied `directory` is an explicit instance scope.
    async fn session_info(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<SessionInfo> {
        let mut url = reqwest::Url::parse(&http.url(&format!("{SESSION}/{session_id}")))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http.client().get(url).send().await?.error_for_status()?;
        Ok(resp.json().await?)
    }

    /// Reply to a permission request (canonical: `POST /permission/{id}/reply`).
    /// `directory` routes the request to the instance that owns the permission —
    /// without it the server checks the cwd instance and returns 404/400.
    /// `session_id` is V2's routing key; V1 resolves the instance from
    /// `directory` alone and ignores it.
    async fn reply_permission(
        &self,
        http: &Transport,
        _session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        let body = serde_json::json!({ "reply": reply });
        let mut url = reqwest::Url::parse(&http.url(&format!("{PERMISSION}/{request_id}/reply")))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http
            .client()
            .post(url)
            .json(&body)
            .timeout(REPLY_TIMEOUT)
            .send()
            .await?;
        check_reply_status(resp, "permission", request_id)?;
        Ok(())
    }

    /// List pending permissions for an instance (canonical: `GET /permission`).
    /// `directory` selects the instance; without it only the server cwd's
    /// instance is checked, so permissions for sessions in other directories
    /// would be missed.
    async fn list_permissions(
        &self,
        http: &Transport,
        directory: Option<&str>,
    ) -> Result<Vec<PermissionRequest>> {
        let mut url = reqwest::Url::parse(&http.url(PERMISSION))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http.client().get(url).send().await?;
        if !resp.status().is_success() {
            return Err(read_failure_quiet(resp, "permission list").await);
        }
        let wire: Vec<WirePermission> = resp.json().await?;
        Ok(wire.into_iter().map(WirePermission::into_neutral).collect())
    }

    /// Fetch one session's Session Transcript through the unprefixed
    /// `GET /session/{id}/message` read, decoded by the legacy wire decoder.
    /// That is the store cola's own prompts and the other mounted clients
    /// (OpenChamber) append to, so it is the one source the conversation
    /// actually flows through. A failed read surfaces; there is no silent
    /// fallback.
    async fn transcript(&self, http: &Transport, session_id: &str) -> Result<SessionTranscript> {
        let resp = http
            .client()
            .get(http.url(&format!("{SESSION}/{session_id}/message")))
            .send()
            .await?
            .error_for_status()?;
        let body: serde_json::Value = resp.json().await?;
        wire::decode_response(&body)
    }

    /// V1 has no session-scoped selection: `/model`, `/think` and `/agent`
    /// ride each prompt (`PromptInput.model`/`variant`/`agent`, ADR-0020), and
    /// the model the server records on a session is historical, not a
    /// selection. Answering `None` (without a request) is what tells the
    /// adapter's ladder to keep resolving from the caller's mirror.
    async fn session_selection(
        &self,
        _http: &Transport,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<SessionSelection>> {
        Ok(None)
    }

    /// V1 answers `None` without a request: the effective-model ladder's last
    /// rung already reads the model the server recorded on the session through
    /// [`Self::session_info`], so no message-level fallback is needed.
    async fn session_last_run_model(
        &self,
        _http: &Transport,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<ModelInfo>> {
        Ok(None)
    }

    /// V1's model selection is per prompt — deliberately a no-op, so the
    /// generation-blind Bridge may call it unconditionally.
    async fn switch_session_model(
        &self,
        _http: &Transport,
        _session_id: &str,
        _model: &ModelInfo,
    ) -> Result<()> {
        Ok(())
    }

    /// V1's agent selection is per prompt — deliberately a no-op.
    async fn switch_session_agent(&self, _http: &Transport, _session_id: &str, _agent: &str) -> Result<()> {
        Ok(())
    }

    /// V1 sends model/variant/agent with each prompt, so it keeps no durable
    /// session selection.
    fn keeps_session_selection(&self) -> bool {
        false
    }

    /// V1's `prompt_async` upserts by `messageID`: a same-id re-post of an
    /// admitted, unfinished turn continues it with a new step.
    fn reuse_continues_an_admitted_turn(&self) -> bool {
        true
    }

    /// V1 has no resume endpoint (the 1.18.x surface predates the inbox
    /// semantics): the bridge's 重新发起 action degrades to resubmitting the
    /// message as a new Turn on this generation.
    fn resume_supported(&self) -> bool {
        false
    }

    /// Unreachable by contract: [`Self::resume_supported`] is false on V1, so
    /// no caller may reach this. An Err (never a silent success) keeps a
    /// bypass from looking like the write landed.
    async fn resume(&self, _http: &Transport, session_id: &str) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(format!(
            "resume {session_id}: V1 has no resume endpoint"
        )))
    }

    /// V1 has no background endpoint (nor `jobs.block` foreground blocking
    /// tools): the bridge refuses `/background` before touching the network.
    fn background_supported(&self) -> bool {
        false
    }

    /// Unreachable by contract: [`Self::background_supported`] is false on V1,
    /// so no caller may reach this. An Err keeps a bypass from looking like the
    /// write landed.
    async fn background(&self, _http: &Transport, session_id: &str) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(format!(
            "background {session_id}: V1 has no background endpoint"
        )))
    }

    /// The server's per-session run state for ONE session (canonical:
    /// `GET /session/status`, which returns `Record<sessionID, SessionStatus>`).
    ///
    /// Semantics mirror the server's own status service: a session the server
    /// has no record for is idle (a finished run is removed from the map; the
    /// server's `get` returns `{type:"idle"}` for an absent session). So a
    /// successful read always yields a status — `Idle` for an absent session —
    /// and `Ok(None)` is reserved for a session that IS present but whose
    /// status `type` this client does not recognise (unknown → never guessed).
    ///
    /// `directory` selects the server instance (ADR-0010); without it only the
    /// cwd instance is checked.
    async fn session_status(
        &self,
        http: &Transport,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionStatus>> {
        let mut url = reqwest::Url::parse(&http.url(SESSION_STATUS))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http.client().get(url).send().await?;
        if !resp.status().is_success() {
            return Err(read_failure(resp, "session status").await);
        }
        let text = resp.text().await?;
        let map: std::collections::HashMap<String, serde_json::Value> =
            serde_json::from_str(&text).map_err(|e| {
                crate::error::BridgeError::OpenCode(format!(
                    "session status parse: {e} — body: {}",
                    &text[..text.len().min(300)]
                ))
            })?;
        Ok(match map.get(session_id) {
            None => Some(SessionStatus::Idle),
            Some(entry) => parse_session_status_entry(entry),
        })
    }

    /// V1 carries no Background Tasks (the `task` tool's calls are foreground
    /// and its completions never produce a Wake), so the reconciliation read
    /// answers an empty verdict without a request. The caller's task lists are
    /// empty there anyway; this arm exists so the trait has no unimplemented
    /// generation.
    async fn task_runtime(
        &self,
        _http: &Transport,
        _session_id: &str,
        _directory: Option<&str>,
        _shells: &[String],
        _children: &[String],
    ) -> Result<TaskRuntime> {
        Ok(TaskRuntime::default())
    }

    /// V1 has no session diff endpoint: the read answers `Ok(None)` without a
    /// request. V1 therefore has no Turn Diff — no card index and no artifact
    /// (ADR-0087).
    async fn session_diff(
        &self,
        _http: &Transport,
        _session_id: &str,
        _from: Option<&str>,
        _to: Option<&str>,
        _context: Option<u32>,
    ) -> Result<Option<crate::backend::TurnDiff>> {
        Ok(None)
    }

    /// V1 carries no shell records: no output without a request, exactly
    /// like its empty runtime verdict (spec #588, #592).
    async fn shell_output(
        &self,
        _http: &Transport,
        _shell_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<crate::backend::ShellOutputWindow>> {
        Ok(None)
    }

    /// V1 carries no Background Tasks and so no child sessions, so the
    /// child-evidence read answers no evidence without a request (#591, issue
    /// #464). The caller's suspect list is empty there anyway; this arm exists
    /// so the trait has no unimplemented generation.
    async fn child_evidence(&self, _http: &Transport, _session_id: &str) -> Result<ChildEvidence> {
        Ok(ChildEvidence::Unfinished)
    }

    /// List pending question requests for an instance (canonical:
    /// `GET /question`).
    async fn list_questions(
        &self,
        http: &Transport,
        directory: Option<&str>,
    ) -> Result<Vec<QuestionRequest>> {
        let mut url = reqwest::Url::parse(&http.url(QUESTION))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http.client().get(url).send().await?;
        if !resp.status().is_success() {
            return Err(read_failure_quiet(resp, "question list").await);
        }
        let wire: Vec<WireQuestion> = resp.json().await?;
        Ok(wire.into_iter().map(WireQuestion::into_neutral).collect())
    }

    /// The model's context-window size (tokens), from `GET /provider`. Best
    /// effort: any failure returns Ok(None) so the footer just omits the ratio.
    async fn model_context_window(
        &self,
        http: &Transport,
        provider: &str,
        model: &str,
    ) -> Result<Option<i64>> {
        let resp = http.client().get(http.url(PROVIDER)).send().await?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        let text = resp.text().await?;
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Ok(None);
        };
        let all = v.get("all").and_then(|a| a.as_array());
        let Some(all) = all else { return Ok(None) };
        for prov in all {
            if prov.get("id").and_then(|i| i.as_str()) != Some(provider) {
                continue;
            }
            let Some(models) = prov.get("models").and_then(|m| m.as_object()) else {
                continue;
            };
            if let Some(m) = models.get(model)
                && let Some(ctx) = m
                    .get("limit")
                    .and_then(|l| l.get("context"))
                    .and_then(|c| c.as_i64())
            {
                return Ok(Some(ctx));
            }
        }
        Ok(None)
    }

    /// Answer a question request (canonical: `POST /question/{id}/reply`).
    /// V1 answers are positional string arrays, one per question; the keyed
    /// neutral answers are flattened in field order. `session_id` is V2's
    /// routing key and is ignored here.
    async fn reply_question(
        &self,
        http: &Transport,
        _session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()> {
        let positional: Vec<Vec<String>> = answers
            .iter()
            .map(|answer| {
                answer
                    .value
                    .as_ref()
                    .map_or_else(Vec::new, crate::backend::types::FormValue::to_strings)
            })
            .collect();
        let body = serde_json::json!({ "answers": positional });
        let mut url = reqwest::Url::parse(&http.url(&format!("{QUESTION}/{request_id}/reply")))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http
            .client()
            .post(url)
            .json(&body)
            .timeout(REPLY_TIMEOUT)
            .send()
            .await?;
        check_reply_status(resp, "question", request_id)?;
        Ok(())
    }

    /// Available agents (`GET /agent`), each with a `name`. Best-effort: an
    /// unreadable/cached failure returns an empty list so the `/agent` card can
    /// degrade to a plain text prompt.
    async fn list_agents(&self, http: &Transport) -> Vec<AgentInfo> {
        let Ok(resp) = http.client().get(http.url(AGENT)).send().await else {
            return Vec::new();
        };
        let Ok(text) = resp.text().await else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<AgentInfo>>(&text).unwrap_or_default()
    }

    /// The registered skills (`GET /skill`), each as a neutral
    /// `{ id, name, description? }`. V1's `Skill.Info` has no id, so the name
    /// IS the identity (V1 keys skills by name and its `skill` tool loads by
    /// name). `directory` scopes the read to a project location (`directory=`
    /// on the instance route); `None` keeps the server's cwd instance.
    /// Best-effort: an unreadable/cached failure returns an empty list so the
    /// `/skill` picker can degrade to its no-skills state.
    async fn list_skills(&self, http: &Transport, directory: Option<&str>) -> Vec<SkillInfo> {
        let Ok(mut url) = reqwest::Url::parse(&http.url(SKILL)) else {
            return Vec::new();
        };
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let Ok(resp) = http.client().get(url).send().await else {
            return Vec::new();
        };
        let Ok(text) = resp.text().await else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<WireSkill>>(&text)
            .unwrap_or_default()
            .into_iter()
            .map(WireSkill::into_neutral)
            .collect()
    }

    /// Available models (`GET /provider`), grouped as `provider → models`,
    /// each with its declared variants. Best-effort: an unreadable/cached
    /// failure returns an empty map so the `/model` card can degrade to a
    /// plain text prompt.
    ///
    /// Only providers the server reports as `connected` (real credentials —
    /// `GET /provider` returns `connected: [ids]`) are surfaced: a shared
    /// server advertises hundreds of providers most of which have no API key,
    /// and a `/model` picker over all of them is unusable. When the response
    /// has no `connected` field (older server) every provider is kept.
    async fn list_models(&self, http: &Transport) -> Vec<ProviderModels> {
        let Ok(resp) = http.client().get(http.url(PROVIDER)).send().await else {
            return Vec::new();
        };
        let Ok(text) = resp.text().await else {
            return Vec::new();
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Vec::new();
        };
        parse_provider_models(&v)
    }

    /// Reject a question request (canonical: `POST /question/{id}/reject`).
    /// `session_id` is V2's routing key and is ignored here.
    async fn reject_question(
        &self,
        http: &Transport,
        _session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        let mut url = reqwest::Url::parse(&http.url(&format!("{QUESTION}/{request_id}/reject")))?;
        if let Some(d) = directory {
            url.query_pairs_mut().append_pair("directory", d);
        }
        let resp = http.client().post(url).timeout(REPLY_TIMEOUT).send().await?;
        check_reply_status(resp, "question", request_id)?;
        Ok(())
    }

    /// Interrupt an active session.
    async fn interrupt(&self, http: &Transport, session_id: &str) -> Result<()> {
        // Canonical path has NO `/api` prefix (see AGENTS.md pitfall `generations`); the
        // old `/api/session/{id}/interrupt` 404'd so `/stop` silently failed.
        http.client()
            .post(http.url(&format!("{SESSION}/{session_id}/abort")))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Compact a session's context (`POST /api/session/{id}/compact`, the
    /// `/api` surface both generations serve). V1 sends no body and answers
    /// **204 No Content**; V2's payload/response shape lives in its own
    /// strategy. Unlike V2, V1's failure taxonomy is status-based (its prompt
    /// and reply endpoints all read a 404 that way), so the
    /// default `error_for_status` already yields a 404
    /// `BridgeError::Http` that `is_session_not_found()` recognises — no
    /// tag-aware mapping is missing here.
    async fn compact(&self, http: &Transport, session_id: &str) -> Result<()> {
        http.client()
            .post(http.url(&format!("{API_SESSION}/{session_id}/compact")))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

/// One registered skill (`Skill.Info`) — V1's shape (spec #652, tickets
/// #656/#655). There is no id: the name is the identity, so it becomes the
/// neutral `id` too. `location` is ignored; `content` is the skill's own
/// markdown as the list route reports it.
#[derive(Debug, serde::Deserialize)]
struct WireSkill {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

impl WireSkill {
    fn into_neutral(self) -> SkillInfo {
        SkillInfo {
            id: self.name.clone(),
            name: self.name,
            description: self.description,
            content: self.content,
        }
    }
}

/// One pending permission request (`PermissionV1.Request`) — the V1 spellings
/// of the neutral [`PermissionRequest`]. The V2 generation renames these fields
/// (`action`/`resources`/`save`), so its decode lives with its own strategy.
#[derive(Debug, serde::Deserialize)]
struct WirePermission {
    id: String,
    #[serde(rename = "sessionID", default)]
    session_id: Option<String>,
    #[serde(default)]
    permission: Option<String>,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
    #[serde(default)]
    always: Vec<String>,
}

impl WirePermission {
    fn into_neutral(self) -> PermissionRequest {
        PermissionRequest {
            request_id: self.id,
            session_id: self.session_id,
            permission: self.permission,
            patterns: self.patterns,
            metadata: self.metadata,
            always: self.always,
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        }
    }
}

/// One pending question request (`Question.Request`) — V1's positional shape.
#[derive(Debug, serde::Deserialize)]
struct WireQuestion {
    id: String,
    #[serde(rename = "sessionID")]
    session_id: String,
    questions: Vec<WireQuestionInfo>,
}

#[derive(Debug, serde::Deserialize)]
struct WireQuestionInfo {
    question: String,
    #[serde(default)]
    header: String,
    #[serde(default)]
    options: Vec<WireQuestionOption>,
    #[serde(default)]
    multiple: Option<bool>,
    #[serde(default)]
    custom: Option<bool>,
}

#[derive(Debug, serde::Deserialize)]
struct WireQuestionOption {
    label: String,
    #[serde(default)]
    description: String,
}

impl WireQuestion {
    /// V1 has no field keys or types: each question becomes a `String` (or
    /// `Multiselect`) field keyed positionally, and the label is both the
    /// option's value and its display label.
    fn into_neutral(self) -> QuestionRequest {
        QuestionRequest {
            id: self.id,
            session_id: self.session_id,
            title: String::new(),
            questions: self
                .questions
                .into_iter()
                .enumerate()
                .map(|(index, question)| QuestionInfo {
                    key: format!("q{index}"),
                    question: question.question,
                    header: question.header,
                    kind: if question.multiple == Some(true) {
                        FormFieldKind::Multiselect
                    } else {
                        FormFieldKind::String
                    },
                    options: question
                        .options
                        .into_iter()
                        .map(|option| QuestionOption {
                            value: option.label.clone(),
                            label: option.label,
                            description: option.description,
                        })
                        .collect(),
                    custom: question.custom,
                    required: false,
                    min_length: None,
                    allow_empty_required: false,
                    url: None,
                    default_value: None,
                    accept_blank_submit: false,
                    secret: false,
                    masked: false,
                })
                .collect(),
            uncollectable: None,
            // V1 questions are always session-backed: it has no MCP
            // elicitation-form surface (ADR-0103).
            scope: crate::backend::types::RequestScope::Session,
            server: None,
            message: None,
            url: None,
            supports_cancel: false,
        }
    }
}

/// Fold the caller's skill attachment ([`PromptSkill`]) into V1's prompt text.
/// V1 has neither a structured `skills` field nor a skill prompt part, so the
/// only way to load a skill is to name it and tell the model to load it with
/// its `skill` tool. V1's `skill` tool takes the skill's **name** (its `Info`
/// carries no id; skills are keyed by their frontmatter name), and V1's identity
/// *is* the name — so this fold uses [`PromptSkill::name`] and never `id`, which
/// only V2's structured `skills` path consumes. An empty attachment returns the
/// text untouched — a bare prompt stays byte-for-byte what it was (spec #652).
/// Used by `prompt`.
fn fold_skills(text: &str, skills: &[PromptSkill]) -> String {
    if skills.is_empty() {
        return text.to_string();
    }
    let names = skills
        .iter()
        // V1's `skill` tool loads by name; `id` is V2's key and never appears here.
        .map(|skill| format!("`{}`", skill.name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("Use the `skill` tool to load {names}, then continue with the request below.\n\n{text}")
}

/// The prompt `parts` array: a text part followed by one data-URL `file` part
/// per attachment. OpenCode decodes the data URL, normalizes an image before
/// handing it to a vision-capable model, and expands a `text/plain` payload
/// into its own text parts at ingest (FilePartInput). A file's `filename` is
/// the display name the record line shows (ADR-0076); an image carries none.
/// Used by `prompt`.
fn build_parts(text: &str, files: &[PromptFile]) -> Vec<serde_json::Value> {
    let mut parts = vec![serde_json::json!({ "type": "text", "text": text })];
    for file in files {
        let mut part = serde_json::json!({
            "type": "file",
            "mime": file.mime,
            "url": format!("data:{};base64,{}", file.mime, file.data_base64),
        });
        if let Some(name) = &file.name {
            part["filename"] = serde_json::json!(name);
        }
        parts.push(part);
    }
    parts
}

/// Attach the effective model to a prompt body. The adapter already resolved
/// the per-session override and the configured default; when neither is set
/// the server uses its own default. `variant` is independent — it is written
/// whenever set, applying to whatever model the server runs this turn. Used
/// by `prompt`.
fn inject_model(body: &mut serde_json::Value, model: Option<&ModelInfo>, variant: Option<&str>) {
    if let Some(model) = model {
        body["model"] = serde_json::json!({
            "providerID": model.provider_id,
            "modelID": model.id,
        });
    }
    if let Some(v) = variant {
        body["variant"] = serde_json::json!(v);
    }
}

/// Attach the per-session agent override to a prompt body. When unset the
/// server uses the session's own/default agent. Used by `prompt`.
fn inject_agent(body: &mut serde_json::Value, agent: Option<&str>) {
    if let Some(a) = agent {
        body["agent"] = serde_json::json!(a);
    }
}

/// Attach the cola-chosen user-message id to a prompt body (`msg_cola_…`,
/// ADR-0026). When set the server persists that id (idempotent on retries);
/// when None it generates one. Used by `prompt`.
fn inject_message_id(body: &mut serde_json::Value, message_id: Option<&str>) {
    if let Some(mid) = message_id {
        body["messageID"] = serde_json::json!(mid);
    }
}

/// Apply the V1 reply-endpoint policy to a response: on this generation a 404
/// means the request was already resolved elsewhere — benign and expected (a
/// double-click, another client, or a click replayed after a cola restart) —
/// so it maps to `BridgeError::NotFound`, which the bridge renders as a
/// neutral "already handled" card rather than a failure. Any other error
/// status stays a real failure. Shared by the permission and question reply
/// endpoints so their behaviour cannot drift apart. V2's session-scoped reply
/// routes need their own read of a 404 (a gone session is not an answered
/// request), so this policy lives with the V1 generation.
fn check_reply_status(resp: reqwest::Response, what: &str, request_id: &str) -> Result<()> {
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(crate::error::BridgeError::NotFound(format!(
            "{what} {request_id}"
        )));
    }
    resp.error_for_status()?;
    Ok(())
}

/// Parse one `GET /session/status` map entry (e.g. `{"type":"busy"}`) into a
/// [`SessionStatus`]. `None` for an unrecognised/absent `type` — never guess.
fn parse_session_status_entry(entry: &serde_json::Value) -> Option<SessionStatus> {
    match entry.get("type").and_then(|t| t.as_str()) {
        Some("idle") => Some(SessionStatus::Idle),
        Some("busy") => Some(SessionStatus::Busy),
        Some("retry") => Some(SessionStatus::Retry),
        _ => None,
    }
}

/// Parse a `GET /provider` response body into the provider → models map the
/// `/model` and `/think` cards render. Only providers the server reports as
/// `connected` are surfaced (see [`V1Strategy::list_models`]). Pure so it is
/// unit-testable against a captured fixture.
fn parse_provider_models(v: &serde_json::Value) -> Vec<ProviderModels> {
    let Some(all) = v.get("all").and_then(|a| a.as_array()) else {
        return Vec::new();
    };
    let connected: Option<std::collections::HashSet<String>> = v
        .get("connected")
        .and_then(|c| c.as_array())
        .map(|ids| ids.iter().filter_map(|i| i.as_str()).map(String::from).collect());
    all.iter()
        .filter(|prov| {
            connected
                .as_ref()
                .is_none_or(|ids| ids.contains(prov.get("id").and_then(|i| i.as_str()).unwrap_or("")))
        })
        .filter_map(|prov| {
            let id = prov.get("id").and_then(|i| i.as_str())?.to_string();
            let models: Vec<ModelOption> = prov
                .get("models")
                .and_then(|m| m.as_object())
                .map(|m| {
                    m.iter()
                        .map(|(model_id, m_info)| ModelOption {
                            id: model_id.clone(),
                            variants: declared_variants(m_info),
                            ..ModelOption::default()
                        })
                        .collect()
                })
                .unwrap_or_default();
            if models.is_empty() {
                None
            } else {
                Some(ProviderModels { provider: id, models })
            }
        })
        .collect()
}

/// The variant names a model declares, per `GET /provider`. The server
/// serializes `model.variants` as a Record keyed by variant id (`{"low": {...},
/// "high": {...}, ...}`); very old servers sent an array of `{id, ...}` objects.
/// Accept both so `/think` and the `/model` auto-clear resolve the same set
/// either way.
fn declared_variants(m_info: &serde_json::Value) -> Vec<String> {
    let Some(variants) = m_info.get("variants") else {
        return Vec::new();
    };
    if let Some(obj) = variants.as_object() {
        return obj.keys().cloned().collect();
    }
    variants
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.get("id").and_then(|i| i.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}
