//! The backend contract: the traits the Bridge calls and the neutral read model
//! it consumes (ADR-0010, ADR-0053).
//!
//! The seam's read side carries a [`SessionTranscript`] — typed messages and
//! typed parts — instead of backend wire JSON. Backend protocol field names
//! for that read live only in the adapter's private decoders, so a protocol
//! change is an adapter change, not a Bridge-and-card change. The public
//! session/permission/provider/agent DTOs in [`crate::backend::types`] are
//! the known out-of-scope exception (spec #332): they still spell the
//! list/read wire fields, and the session list's raw `model` payload is
//! normalized where it is displayed (`bridge::display::model_display`).
//!
//! Every caller imports these traits from here, never from the adapter; the
//! OpenCode HTTP adapter and the test mock implement them. The DTOs the trait
//! speaks live in [`types`], beside it (spec #860, #870).

pub mod auth;
pub mod config_option;
pub mod diff_html;
pub mod file_content;
pub mod lifecycle;
pub mod output;
pub mod parsing;
pub mod runs;
pub mod transcript;
pub mod turn_diff;
pub mod types;

pub(crate) use lifecycle::wait_for_server_ready;
pub use lifecycle::{AttachOutcome, EnsureAttached, RestartOutcome, RestartPlan, ServerLifecycle};
pub use types::{
    AgentCapabilities, ChildAgentMode, PERMISSION_BODY_MAX_CHARS, PERMISSION_TARGET_MAX_CHARS, PlanMode,
    QuestionMode, UsageMode,
};

// The neutral views are re-exported at the contract root: consumers import
// them from here, never from the decoder's module path.
// No consumer lands in the generator's own ticket; the re-export is the
// contract root #801/#803 import from, not dead surface.
#[allow(unused_imports)]
pub use diff_html::*;
pub use file_content::*;
pub use transcript::*;
pub use turn_diff::*;

use std::sync::Arc;

use async_trait::async_trait;

use crate::error::Result;

use types::{
    AgentInfo, AuthRequest, AuthRetryOutcome, CreateSessionInput, FormAnswer, McpServerStatus, ModelInfo,
    ModelSurface, ModelSurfaceQuery, PermissionRequest, PromptFile, ProviderModels, QuestionRequest, Session,
    SessionCapabilities, SessionConfigOption, SessionConfigOptionValue, SessionInfo, SessionList,
    SessionListQuery, SessionSelection, SessionStatus, ThreadSettings, ThreadSettingsPatch,
};

/// One skill a caller attaches to a prompt (spec #652): a small generation-neutral
/// `{ id, name }` pair. `id` is the skill's identity in the attached generation's
/// own space — V2's `Skill.ID`, the only field its structured prompt `skills`
/// request carries — while `name` is the human-facing name. V1 has neither the
/// field nor a skill prompt part, so its strategy folds `name` into the prompt
/// text; the loaded-skill fold names it on the Turn card too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSkill {
    pub id: String,
    pub name: String,
}

/// One registered skill as the skill-list read exposes it (spec #652, tickets
/// #656/#655): a small generation-neutral `{ id, name, description?, content? }`.
/// `id` is the skill's identity in the attached generation's own space — V2's
/// `Skill.ID` (what the structured prompt `skills` request carries and what the
/// picker sends back), while on V1, whose `Skill.Info` has no id, `id` IS
/// `name` (V1 keys skills by name and its `skill` tool loads by name). `name`
/// is the human-facing name; `description` is the frontmatter description when
/// the skill declares one. `content` is the skill's own markdown as the list
/// route reports it (raw, with no `<skill_content>` envelope to unwrap), and
/// `None` when the route carried none. The read is deliberately unfiltered: a hidden
/// (`disable-model-invocation`) or description-less skill is listed too, since
/// the whole point of the picker is to reach exactly the skills the model never
/// advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub content: Option<String>,
}

/// A directory-scoped handle to the backend. Instance routing lives here: the
/// handle carries the directory, so a caller cannot silently omit `?directory=`
/// and scope a request to the wrong server instance (ADR-0010). Directory-scoped
/// calls (permissions, questions, session info) take no directory argument — the
/// handle owns it.
#[async_trait]
pub trait DirectoryBackend: Send + Sync {
    /// The attached client's capability declaration (ADR-0106). Per
    /// **attachment**, not per directory: the handle forwards the one read.
    fn capabilities(&self) -> AgentCapabilities;

    async fn list_permissions(&self) -> Result<Vec<PermissionRequest>>;

    async fn reply_permission(&self, session_id: &str, request_id: &str, reply: &str) -> Result<()>;

    /// Refuse/cancel a pending permission without selecting an agent option
    /// id (for a request whose option list offered no reject option).
    async fn cancel_permission(&self, session_id: &str, request_id: &str) -> Result<()>;

    async fn list_questions(&self) -> Result<Vec<QuestionRequest>>;

    async fn reply_question(&self, session_id: &str, request_id: &str, answers: &[FormAnswer]) -> Result<()>;

    async fn reject_question(&self, session_id: &str, request_id: &str) -> Result<()>;

    /// Dismiss a pending question/form without choosing a decline (ACP's
    /// `cancel` elicitation action). Defaults to the client's reject path.
    async fn cancel_question(&self, session_id: &str, request_id: &str) -> Result<()> {
        self.reject_question(session_id, request_id).await
    }

    /// List pending authentication surfaces for this directory (ADR-0147).
    /// Clients without protocol auth return an empty list (not applicable).
    async fn list_auth_requests(&self) -> Result<Vec<AuthRequest>> {
        Ok(Vec::new())
    }

    /// Pick one agent-type auth method on an auth card and run
    /// `authenticate(methodId)`. `Ok(None)` means authentication succeeded and
    /// the pending operation continues; `Ok(Some(updated))` keeps the card with
    /// failure/fallback state.
    async fn select_auth_method(
        &self,
        session_id: &str,
        request_id: &str,
        method_id: &str,
    ) -> Result<Option<AuthRequest>> {
        let _ = (session_id, request_id, method_id);
        Err(crate::error::BridgeError::OpenCode(
            "authentication is not supported by this client".into(),
        ))
    }

    /// Retry an auth surface after a failure, loopback fallback or timeout.
    /// A terminal-only surface resumes its pending operation without invoking
    /// `authenticate`; only a real authenticate success returns `Resolved`.
    async fn retry_auth(&self, session_id: &str, request_id: &str) -> Result<AuthRetryOutcome> {
        let _ = (session_id, request_id);
        Err(crate::error::BridgeError::OpenCode(
            "authentication is not supported by this client".into(),
        ))
    }

    /// Answer a directory-owned **Location Form** (ADR-0103): no Session owns
    /// it, so the route carries the owning directory instead.
    async fn reply_location_form(&self, request_id: &str, answers: &[FormAnswer]) -> Result<()>;

    /// Cancel a directory-owned **Location Form** (ADR-0103).
    async fn reject_location_form(&self, request_id: &str) -> Result<()>;

    async fn session_info(&self, session_id: &str) -> Result<SessionInfo>;
}

/// The single concrete [`DirectoryBackend`]: wraps any [`Backend`] and forwards
/// the carried directory into its directory-scoped methods. Both the real
/// OpenCode adapter and test mocks produce this via [`Backend::for_directory`],
/// so the directory-scoped seam is implemented once.
pub struct BackendDirectory {
    backend: Arc<dyn Backend>,
    directory: String,
}

impl BackendDirectory {
    pub(crate) fn new(backend: Arc<dyn Backend>, directory: String) -> Self {
        Self { backend, directory }
    }
}

#[async_trait]
impl DirectoryBackend for BackendDirectory {
    fn capabilities(&self) -> AgentCapabilities {
        self.backend.capabilities()
    }

    async fn list_permissions(&self) -> Result<Vec<PermissionRequest>> {
        self.backend.list_permissions(Some(&self.directory)).await
    }

    async fn reply_permission(&self, session_id: &str, request_id: &str, reply: &str) -> Result<()> {
        self.backend
            .reply_permission(session_id, request_id, reply, Some(&self.directory))
            .await
    }

    async fn cancel_permission(&self, session_id: &str, request_id: &str) -> Result<()> {
        self.backend
            .cancel_permission(session_id, request_id, Some(&self.directory))
            .await
    }

    async fn list_questions(&self) -> Result<Vec<QuestionRequest>> {
        self.backend.list_questions(Some(&self.directory)).await
    }

    async fn reply_question(&self, session_id: &str, request_id: &str, answers: &[FormAnswer]) -> Result<()> {
        self.backend
            .reply_question(session_id, request_id, answers, Some(&self.directory))
            .await
    }

    async fn reject_question(&self, session_id: &str, request_id: &str) -> Result<()> {
        self.backend
            .reject_question(session_id, request_id, Some(&self.directory))
            .await
    }

    async fn cancel_question(&self, session_id: &str, request_id: &str) -> Result<()> {
        self.backend
            .cancel_question(session_id, request_id, Some(&self.directory))
            .await
    }

    async fn list_auth_requests(&self) -> Result<Vec<AuthRequest>> {
        self.backend.list_auth_requests(Some(&self.directory)).await
    }

    async fn select_auth_method(
        &self,
        session_id: &str,
        request_id: &str,
        method_id: &str,
    ) -> Result<Option<AuthRequest>> {
        self.backend
            .select_auth_method(session_id, request_id, method_id, Some(&self.directory))
            .await
    }

    async fn retry_auth(&self, session_id: &str, request_id: &str) -> Result<AuthRetryOutcome> {
        self.backend
            .retry_auth(session_id, request_id, Some(&self.directory))
            .await
    }

    async fn reply_location_form(&self, request_id: &str, answers: &[FormAnswer]) -> Result<()> {
        self.backend
            .reply_location_form(request_id, answers, Some(&self.directory))
            .await
    }

    async fn reject_location_form(&self, request_id: &str) -> Result<()> {
        self.backend
            .reject_location_form(request_id, Some(&self.directory))
            .await
    }

    async fn session_info(&self, session_id: &str) -> Result<SessionInfo> {
        self.backend.session_info(session_id, Some(&self.directory)).await
    }
}

/// How a new attachment obtains pending approvals/questions raised on an
/// earlier connection (ADR-0142 §4, #1298).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingRequestRecovery {
    /// The server owns the pending list; a plain list after attach sees every
    /// still-pending request, and absence after a complete sweep means resolved.
    ServerListed,
    /// Pending requests belong to the connection that received them. Reattaching
    /// the Session may replay them; one still absent after reattach may be
    /// unrecoverable from cola.
    Reattach,
}

/// What a [`Backend::steer`] did with a Supplement (ADR-0109).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerOutcome {
    /// The message merged into a run the adapter steered into.
    Merged,
    /// The adapter could not merge and the caller allowed a new turn; the
    /// message may have started one. A caller that must merge passes
    /// `may_start_turn = false` and is refused instead, so no run is left
    /// without a renderer.
    StartedTurn,
    /// The adapter observed no run it could steer into and the caller forbade a
    /// start, so it refused **before submitting**: nothing reached the Backend,
    /// nothing may still land, and the caller is free to route the same message
    /// another way (#1086, ADR-0113). A typed answer on purpose — an `Err` stays
    /// ambiguous (a lost response may have landed, ADR-0092) and must never be
    /// re-routed.
    RefusedNoLiveRun,
}

/// The backend, abstracted so tests can drive the bridge with canned responses
/// instead of a live server. The real implementation is the OpenCode adapter;
/// mock implementations feed scripted transcripts/permissions and verify what
/// cola renders from them.
///
/// # The lifecycle seam
///
/// A client also owns how it is attached to its runtime — discovery, attach,
/// health and an optional start all live behind [`ServerLifecycle`], which
/// this trait extends. The bridge's poll loop has one call
/// ([`ServerLifecycle::ensure_attached`]) and one failure signal
/// ([`AttachOutcome`]); the OpenCode-specific yield-and-reap policy stays in
/// the adapter (spec #860, ticket #875, ADR-0090).
///
/// # The core, and the surfaces a client may lack
///
/// Some methods describe one runtime's own surface, not a fact every agent
/// client has. They carry a default body stating **this client has no such
/// surface**, in the vocabulary the trait already uses: `Ok(None)`, `false`,
/// the no-op `Ok(())`, `Ok(TaskRuntime::default())`,
/// `Ok(ChildEvidence::Unfinished)`. They are
/// [`Self::session_selection`], [`Self::session_last_run_model`],
/// [`Self::switch_session_model`], [`Self::switch_session_agent`],
/// [`Self::keeps_session_selection`], [`Self::reuse_continues_an_admitted_turn`],
/// [`Self::resume_supported`], [`Self::resume`],
/// [`Self::background_supported`], [`Self::background`], [`Self::session_diff`],
/// [`Self::task_runtime`], [`Self::shell_output`], [`Self::child_evidence`],
/// [`Self::mcp_server_statuses`], [`Self::session_capabilities`],
/// [`Self::thread_settings`], [`Self::update_thread_settings`],
/// [`Self::recover_pending_requests`], [`Self::rekey_pending_request`],
/// [`Self::take_session_moves`] and [`Self::event_stream_epoch`].
///
/// One more default is structural rather than a missing surface:
/// [`Self::is_addressable_session_id`] answers the `ses…` id shape both
/// OpenCode generations mint, and a client whose ids have another shape (Codex
/// thread UUIDs) overrides it so its requests are not filtered out as
/// unaddressable.
///
/// A future adapter (spec #860) is expected to leave every optional surface
/// defaulted when the runtime it attaches to publishes no equivalent surface, and to override
/// the ones it does publish; it must still state every [`Self::capabilities`]
/// axis explicitly (ADR-0106). The rest of the trait — session lifecycle,
/// [`Self::prompt`], [`Self::transcript`], permissions/questions,
/// [`Self::session_status`], the pickers, the tasks handle and the
/// directory handle — is the core it must always implement.
///
/// The distinction is the trait's throughout: a default shape means *not
/// applicable to this client*, never that a read failed. A client that has the
/// surface overrides the method, answers the default shape only where the read
/// or write genuinely has nothing to report, and reports a failure as an
/// `Err`. A default must never look like a failed read.
#[async_trait]
pub trait Backend: ServerLifecycle + Send + Sync {
    /// This attachment's **capability declaration** (ADR-0106, spec #1057 P5).
    ///
    /// Required, not defaulted: every Agent Client states every axis, so an
    /// optional surface's absence is declared instead of discovered from an
    /// empty read. It is the property of the **attachment** — a reattach may
    /// change it, and a value read from a stale connection must not render a
    /// new one. The card never asks which client this is; it asks whether a
    /// surface exists.
    fn capabilities(&self) -> AgentCapabilities;

    fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput;

    /// Create a session. A client whose provider is a **creation fact**
    /// validates the pair here, before the create request: Codex runs one
    /// provider per process, so a thread on another provider would be refused
    /// at its first turn (spec #922).
    async fn create_session(&self, input: &CreateSessionInput) -> Result<Session>;

    /// List sessions in the shared store, applying the structural query:
    /// parent relation, optional directory and optional newest-first limit.
    /// Reports whether the read stopped before the store was exhausted or a
    /// limit kept only a prefix.
    async fn list_sessions(&self, query: SessionListQuery) -> Result<SessionList>;

    /// One lightweight request proving a freshly started server is past its
    /// startup window, before the caller sends its first real work.
    ///
    /// Any HTTP response — success or error — is `Ok(())`; a transport failure
    /// is an `Err` carrying the failure. The lifecycle retry
    /// ([`wait_for_server_ready`]) bounds each attempt and retries a transport
    /// failure until its outer deadline, so a server whose startup window
    /// swallows requests recovers once it finally responds, while a wedged one
    /// still fails. Implementations pick their generation's cheapest single
    /// request rather than walking mutable state such as the session list.
    async fn readiness_probe(&self) -> Result<()>;

    /// Session locations observed on the backend's live event stream since the
    /// last drain, as `(session_id, directory)` pairs. The default is empty:
    /// a client without a live move event (V1, Codex) reports nothing, and
    /// Session Sync falls back to its periodic `session_info` reconcile.
    fn take_session_moves(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// A monotonic counter that changes when the backend's live event stream
    /// reconnects, so a caller can reconcile state that may have changed during
    /// the disconnect. The default is `0`: a client without such a stream has
    /// no reconnect signal to report.
    fn event_stream_epoch(&self) -> u64 {
        0
    }

    /// Rename a session server-side (`PATCH /session/{id}` with a title).
    async fn update_session_title(&self, session_id: &str, title: &str) -> Result<()>;

    /// Delete a session server-side. V2 cascades to the session's child
    /// sessions and answers 204; V1 deletes the one session (boolean body).
    /// Un-mapping a chat from a session is a separate, local act.
    ///
    /// No Bridge command deletes a session yet (`/switch forget` deliberately
    /// keeps the server session); the capability completes the session surface
    /// across generations (spec #364, S4a) and is pinned by the wire tests.
    /// This is the capability's only `#[allow(dead_code)]`: the allow keeps
    /// this trait method live, and the adapter and strategy methods are
    /// reachable through it.
    #[allow(dead_code)]
    async fn delete_session(&self, session_id: &str) -> Result<()>;

    /// The bridge no longer mirrors this session: the client may free whatever
    /// it retained to serve it — a push subscription, its fold of that stream.
    /// The server session itself **stays**: releasing is local mirror teardown,
    /// never a delete, and a released session can be adopted again later (the
    /// next read re-subscribes).
    ///
    /// The bridge calls this wherever a chat stops owning a session —
    /// `/switch forget`, a switch that displaces the previous one, a steal, a
    /// dead mapping being recreated — and treats every call as best-effort: a
    /// failure is logged, never surfaced to the user's command, because the
    /// local unmap already happened and the server state is untouched.
    ///
    /// The default is the no-op `Ok(())`: a client whose reads are stateless
    /// retains nothing to release, so the no-op is **not applicable to this
    /// client**. A client that does retain a subscription overrides this and
    /// answers `Err` when the release itself failed.
    async fn release_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    /// Release one mapped session's live subscription **only while it is
    /// idle**: no active turn, no pending approval/question and no queued
    /// submission. The mapping, card and cached transcript stay; later reads
    /// observe the session read-only, and the next interaction re-subscribes
    /// without carrying config overrides (issue #1442).
    ///
    /// Returns whether a live subscription was actually released. The default
    /// answers `false`: a client that retains no releasable subscription has
    /// nothing to do, which is not applicable to this client, never a failed
    /// release.
    async fn release_idle_session(&self, _session_id: &str) -> Result<bool> {
        Ok(false)
    }

    /// Submit one prompt: the message is persisted and a run is scheduled,
    /// then the call returns — it does NOT block until the turn finishes. How
    /// a generation sends a prompt does not change the contract: V1 uses the
    /// native fire-and-forget route, V2 its admit-then-return prompt.
    ///
    /// The Turn observes the submitted turn's completion from the transcript
    /// and the run state ([`Self::transcript`] + [`Self::session_status`]);
    /// a failure that cannot be observed there (a rejected submit, a transport
    /// error) surfaces as the call's `Err`.
    ///
    /// `model` is the per-session `/model` override (parsed "provider/model");
    /// None → the configured default applies, and if that's also unset the
    /// server uses its own default model.
    ///
    /// `variant` is the per-session `/think` override; None → the server's
    /// default variant (unset) for whatever model runs this turn.
    ///
    /// `agent` is the per-session `/agent` override; None → the server uses the
    /// session's own/default agent.
    ///
    /// `files` are the prompt's inbound attachments, each attached as a
    /// data-URL part; a non-text one requires a vision-capable model
    /// (unsupported models surface an error).
    ///
    /// `skills` asks the server to load those skills with this prompt. The
    /// attachment is generation-neutral ([`PromptSkill`]); each generation's
    /// strategy owns the wire: V2 emits the prompt body's structured `skills`
    /// array (the server injects each skill's body deterministically), while V1
    /// — which has no field for it — folds the request into the prompt text as
    /// an instruction naming the skill, so the model loads it with its `skill`
    /// tool. An empty slice leaves the prompt untouched on both generations.
    ///
    /// `message_id` is the id cola chose for the user message this prompt will
    /// create (ADR-0026: `msg_cola_` self-identifies cola-authored messages).
    /// A re-post is idempotent either way, but only on a generation where
    /// [`Self::reuse_continues_an_admitted_turn`] is true does it continue the
    /// admitted turn (V1); on V2 the admitted id makes the re-post a no-op.
    /// None falls back to a server-generated id.
    #[allow(clippy::too_many_arguments)] // prompt axes: session/text/files/skills + model/variant/agent/message-id
    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<()>;

    /// Submit one prompt and return the agent-owned model display captured
    /// under the same Session snapshot as the submit, when the client owns its
    /// model surface as Session Config Options. The default delegates to
    /// [`Self::prompt`] and reports no extra snapshot.
    #[allow(clippy::too_many_arguments)] // the prompt axes, unchanged (#1602)
    async fn prompt_with_model_footer(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<Option<crate::backend::types::PromptModelFooter>> {
        self.prompt(session_id, text, files, skills, model, variant, agent, message_id)
            .await?;
        Ok(None)
    }

    /// Submit a **Supplement**: merge this message into the Turn already running
    /// on `session_id` instead of starting a second one, so the user can append
    /// context mid-run without `/stop`. The message is persisted and observed
    /// exactly like a prompt's ([`Self::prompt`]); only the wire differs.
    ///
    /// The default delegates to [`Self::prompt`]: on a generation whose server
    /// steers a prompt into the in-flight run (V1's merge, V2's admitted
    /// message), a supplement IS a prompt. A client with a dedicated steer verb
    /// overrides this — Codex's `turn/steer` — so the bridge never has to know
    /// which shape the attached client speaks.
    ///
    /// `may_start_turn` is the caller's contract (ADR-0109): a Supplement is
    /// only routed while an in-process guard proves a writer, and the bridge
    /// passes `false` — the steer must merge and must not start a run nobody
    /// renders. An adapter with a fallback start respects it and reports
    /// [`SteerOutcome::RefusedNoLiveRun`] before submitting; one whose plain
    /// prompt merges-or-starts reports [`SteerOutcome::Merged`] because the
    /// caller's Turn owns the submitted message either way.
    ///
    /// The remaining arguments carry the same per-turn axes as [`Self::prompt`].
    #[allow(clippy::too_many_arguments)] // the prompt axes, unchanged
    async fn steer(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
        may_start_turn: bool,
    ) -> Result<SteerOutcome> {
        if !may_start_turn {
            // This generation's prompt starts an Execution when the session is
            // idle. A merge-only steer must not leave that run without a
            // renderer (#1056, ADR-0109): refuse before submitting when the
            // status read says no run is live. Typed, because nothing was
            // submitted — the caller re-routes the message instead of showing
            // the ambiguous-failure notice (#1086).
            let live = self
                .session_status(session_id, None)
                .await?
                .is_some_and(|status| status.is_live());
            if !live {
                return Ok(SteerOutcome::RefusedNoLiveRun);
            }
        }
        self.prompt(session_id, text, files, skills, model, variant, agent, message_id)
            .await?;
        Ok(SteerOutcome::Merged)
    }

    /// Whether `message_id` names a message **cola itself** wrote into this
    /// Session (ADR-0026), and must therefore never be reported as an External
    /// Message or treated as a Turn boundary.
    ///
    /// The default answers from the id convention every OpenCode generation
    /// echoes back: a message cola submitted carries the `msg_cola_` id it chose
    /// at send time. A client that assigns its own ids — Codex — overrides this
    /// and answers from its own record of the turns it started (ADR-0090's
    /// authorship consequence), which is durable across a restart.
    ///
    /// A client whose record is unusable must fail **closed** (answer `true`):
    /// telling the user about cola's own message is the failure this seam
    /// exists to prevent.
    async fn is_cola_authored(&self, message_id: &str) -> bool {
        crate::backend::parsing::is_cola_message_id(message_id)
    }

    /// The session's durable model/agent selection, where the generation keeps
    /// one server-side (V2's session-scoped switches). `None` on a generation
    /// whose selection rides each prompt (V1: cola's own override is
    /// authoritative, and the server-recorded model is only a display
    /// fallback), and for a Pending Session (no server identity to read).
    ///
    /// This is what the next turn will actually run: shared session state that
    /// another client may have changed, not cola's local mirror.
    ///
    /// The default answers `Ok(None)`: a client that keeps no durable
    /// selection has no such surface, so `None` is **not applicable to this
    /// client**, never a failed read. A client that has the surface overrides
    /// this and still answers `Err` when the read itself fails.
    async fn session_selection(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<SessionSelection>> {
        Ok(None)
    }

    /// The model the session last actually ran with — the newest assistant
    /// message's model ref (variant inside it). A durable generation records a
    /// model on the session only after an explicit switch, so for a session
    /// started from the server's own default this message ref is the public
    /// record of what is running; the effective-model ladder reads it as the
    /// last rung before giving up. `None` on V1, whose ladder already reads
    /// the server-recorded session model through `session_info`, and for a
    /// session with no assistant message yet.
    ///
    /// The default answers `Ok(None)`: a client with no assistant-message
    /// model record has no such surface, so `None` is **not applicable to this
    /// client**, never a failed read. A client that has the surface overrides
    /// this and still answers `Err` when the read itself fails.
    async fn session_last_run_model(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<ModelInfo>> {
        Ok(None)
    }

    /// Make the session's model selection durable so subsequent turns use it
    /// with nothing re-sent (V2's `POST /api/session/{id}/model`); the variant
    /// rides inside `model`. A no-op on V1, where the selection rides each
    /// prompt.
    ///
    /// The default is a no-op (`Ok(())`): a client whose selection rides each
    /// prompt has no durable switch to make, so the no-op is **not applicable
    /// to this client**. A client that has the switch overrides this and
    /// answers `Err` when the write fails.
    async fn switch_session_model(&self, _session_id: &str, _model: &ModelInfo) -> Result<()> {
        Ok(())
    }

    /// Record a **one-shot next-turn** model for a live session without
    /// changing the session's current selection. Codex has no durable model
    /// switch on its public surface: `turn/start.model` (and `effort`) are
    /// documented to become the thread's defaults for later turns, so the pick
    /// rides the next genuinely **new** turn and is then consumed.
    ///
    /// `variant` is the `/think` level the pick keeps (after ADR-0020's clear
    /// rule); the pending owns it beside the model so one selection reaches the
    /// turn as one pair. Recording is in-memory only — a restart drops it and
    /// the thread's own model stays the fact — because a persisted pending
    /// cannot distinguish an accepted turn whose response was lost from one
    /// that never ran.
    ///
    /// The default is `Ok(())`: a client whose selection rides each prompt has
    /// no next-turn window to record, so recording is **not applicable to this
    /// client**. A client that has the window overrides this and answers `Err`
    /// when the write cannot reach its adapter (for example, no attached
    /// client).
    async fn record_pending_model(
        &self,
        _session_id: &str,
        _model: &str,
        _variant: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    /// Record a live model pick only if the provider fact generation used by
    /// validation is still current. A replaced fact makes the channel unknown,
    /// so Codex stores the neutral `<codex>/<model>` ref instead of carrying a
    /// stale provider into the next turn. The lifecycle adapter overrides this
    /// to serialize the generation check with attachment replacement.
    async fn record_pending_model_for_generation(
        &self,
        session_id: &str,
        model: &str,
        variant: Option<&str>,
        provider_fact: Option<crate::backend::types::ProviderFactSnapshot>,
    ) -> Result<()> {
        let expected_generation = provider_fact.as_ref().map(|fact| fact.generation);
        let (model, _) = crate::backend::parsing::model_spec_for_provider_generation(
            model,
            expected_generation,
            self.provider_fact_generation(),
            self.neutral_provider_id(),
            provider_fact
                .as_ref()
                .and_then(|fact| fact.provider_id.as_deref()),
        );
        self.record_pending_model(session_id, &model, variant).await
    }

    /// Record a **one-shot next-turn** `/think` level, preserving any pending
    /// model. `None` clears the pending effort (the model's own default). A
    /// pending that ends up carrying neither a model nor an effort is dropped.
    ///
    /// The default is `Ok(())`: **not applicable to a client** with no
    /// next-turn window. A client that has one overrides this and answers `Err`
    /// when the write cannot reach its adapter.
    async fn record_pending_variant(&self, _session_id: &str, _variant: Option<&str>) -> Result<()> {
        Ok(())
    }

    /// The model a live session's next new turn will carry, as a
    /// `provider/model` reference, while a pending selection exists. This is
    /// cola state, not the thread's current fact: the model card shows it as
    /// 待应用 until the next new turn is accepted.
    ///
    /// The default answers `None`: **not applicable to a client** with no
    /// next-turn pending. A client that has one overrides this.
    async fn pending_model(&self, _session_id: &str) -> Option<String> {
        None
    }

    /// The `/think` level a live session's next new turn will carry while a
    /// pending selection exists. This is cola state (the pending's effort), not
    /// the session's mirror; a turn captures it at send time for its footer.
    ///
    /// The default answers `None`: **not applicable to a client** with no
    /// next-turn pending. A client that has one overrides this.
    async fn pending_variant(&self, _session_id: &str) -> Option<String> {
        None
    }

    /// Whether a next-turn pending selection exists at all, including an
    /// explicit `/think --reset` marker whose model and effort are both absent.
    /// The bridge uses this one seam before committing an applied effort, so a
    /// clear marker is not mistaken for "no pending".
    ///
    /// The default answers `false`: **not applicable to a client** with no
    /// next-turn pending. A client that has one overrides this.
    async fn has_pending_selection(&self, _session_id: &str) -> bool {
        false
    }

    /// Take the effort an accepted turn actually applied, waiting to be written
    /// to the session mirror. `None` means nothing is waiting; `Some(None)` is
    /// an explicit clear. The adapter records this at acceptance, so a bridge
    /// cancellation after that point leaves it for the next turn.
    ///
    /// The default answers `None`: **not applicable to a client** with no
    /// next-turn pending. A client that has one overrides this.
    async fn take_applied_effort(&self, _session_id: &str) -> Option<Option<String>> {
        None
    }

    /// Peek at the effort an accepted turn applied without removing it. The
    /// bridge reads this, writes the mirror, and only then takes the record —
    /// so a failed mirror write is retried by the next turn.
    ///
    /// The default answers `None`: **not applicable to a client** with no
    /// next-turn pending. A client that has one overrides this.
    async fn applied_effort(&self, _session_id: &str) -> Option<Option<String>> {
        None
    }

    /// Make the session's agent selection durable (V2's
    /// `POST /api/session/{id}/agent`). A no-op on V1, where the selection
    /// rides each prompt.
    ///
    /// The default is a no-op (`Ok(())`): a client whose selection rides each
    /// prompt has no durable switch to make, so the no-op is **not applicable
    /// to this client**. A client that has the switch overrides this and
    /// answers `Err` when the write fails.
    async fn switch_session_agent(&self, _session_id: &str, _agent: &str) -> Result<()> {
        Ok(())
    }

    /// Whether this client owns a **one-shot next-turn pending** for its model
    /// and `/think` level (Codex's `turn/start.model` + `effort`) instead of
    /// sending a per-prompt mirror (OpenCode's `prompt.model`). The bridge uses
    /// it to know which side records a live pick and where the 待应用 line
    /// comes from; it says nothing about whether the client knows a
    /// thread-level provider.
    ///
    /// The default answers `false` — a client whose selection rides each prompt
    /// has no next-turn window to record.
    fn owns_next_turn_pending(&self) -> bool {
        false
    }

    /// Whether this client tracks a **thread-level provider fact** (Codex's
    /// `modelProvider`): the adapter's projection knows which provider a live
    /// thread runs, which is the fact a `/model` pick validates against and a
    /// provider surface names. It does not mean a provider can ride
    /// `thread/start` or `thread/resume` — a provider is a config fact
    /// (spec #930). The default answers `false` — a client whose provider
    /// rides each prompt (OpenCode) has no such thread fact.
    fn tracks_thread_provider(&self) -> bool {
        false
    }

    /// The client's display name for the bridge's user-facing lifecycle
    /// messages ("start failed", "no server, `start_server = never`"). It never
    /// rides the wire; it exists so a message names the client the user
    /// configured instead of whichever adapter the sentence was written for.
    fn client_name(&self) -> &'static str {
        "Agent Client"
    }

    /// The adapter this Agent Client selects (ADR-0090 decision 1). The bridge
    /// needs it for the few sentences and remedies that genuinely differ per
    /// kind — `/restart-runtime`'s runtime noun and manual command (ADR-0128).
    /// Every card surface still asks [`Self::capabilities`], never this.
    fn client_kind(&self) -> crate::config::ClientKind;

    /// How to get this client's backend running by hand, for the
    /// `start_server = "never"` message. The adapter owns the remedy it can
    /// actually recommend.
    fn start_hint(&self) -> &'static str {
        "启动客户端的后端服务，或把 `start_server` 改为 `auto`。"
    }

    /// Whether `provider` is this client's **neutral bucket** — a selection
    /// that names no thread-level channel (Codex's `codex`), so a pick using it
    /// is a model-only pick no matter what the thread currently runs. The
    /// bridge must not compare such a pick to the thread's real provider
    /// (issue #910).
    fn is_neutral_provider(&self, _provider: &str) -> bool {
        false
    }

    /// The thread-level provider this client's **own cache** holds for the
    /// session, when it knows one (Codex's ordered thread fact). Cache-only: no
    /// RPC, so a card callback can decide whether a provider comparison is
    /// relevant without a request. The cache decides whether a live pick names
    /// the thread's own provider, and a different provider is refused without
    /// any request. `None` means unknown — which must **not** be treated as a
    /// mismatch (spec #930's accepted residual limit).
    async fn known_thread_provider(&self, _session_id: &str) -> Option<String> {
        None
    }

    /// The live thread provider and the attachment generation that supplied
    /// it. A provider comparison is valid only while this generation remains
    /// current at the eventual model write.
    async fn known_thread_provider_fact(
        &self,
        session_id: &str,
    ) -> crate::backend::types::ProviderFactSnapshot {
        crate::backend::types::ProviderFactSnapshot {
            provider_id: self.known_thread_provider(session_id).await,
            generation: self.provider_fact_generation(),
        }
    }

    /// The provider this client's configuration names (`config/read`'s
    /// top-level `model_provider`) **for the exact `directory`** a successful
    /// read was scoped to. Cache-only: no RPC on the pick path, because a
    /// `/model` pick must be decided without a request. `None` means unknown
    /// (no read for that directory, a failed read, or the fact was invalidated
    /// by a new attachment), and an unknown channel never blocks a pick.
    fn configured_provider(&self, _directory: &str) -> Option<String> {
        None
    }

    /// The configured provider fact and its attachment generation, read
    /// atomically by clients that cache it. Unknown facts still carry their
    /// generation so a late model write can notice that the cache was replaced.
    fn configured_provider_fact(&self, directory: &str) -> crate::backend::types::ProviderFactSnapshot {
        crate::backend::types::ProviderFactSnapshot {
            provider_id: self.configured_provider(directory),
            generation: self.provider_fact_generation(),
        }
    }

    /// The current generation of provider facts. The bridge captures it during
    /// pick validation and re-checks it immediately before writing.
    fn provider_fact_generation(&self) -> u64 {
        0
    }

    /// The neutral provider bucket used when a pick's fact generation expires.
    /// A client without one leaves its picks unchanged.
    fn neutral_provider_id(&self) -> Option<&'static str> {
        None
    }

    /// Whether this generation keeps model/agent choices as durable session
    /// state (V2's session switches) rather than sending them with each prompt
    /// (V1). A caller uses this to know a server-side switch is REQUIRED for a
    /// pick to take effect; it must never infer it from a failed selection
    /// read (which only says "unknown").
    ///
    /// The default answers `false`: a client with no durable selection keeps
    /// none, so `false` is **not applicable to this client** — not a failed
    /// read (a failed selection read is that read's own `Err`, and must never
    /// be folded into this answer).
    fn keeps_session_selection(&self) -> bool {
        false
    }

    /// Whether a same-id re-post of a user message this server has ALREADY
    /// admitted can still continue that turn. True on V1, where re-posting an
    /// admitted, unfinished (failed, no terminal finish) `msg_cola_` id upserts
    /// the one user message and runs a new step; false on V2, where the id is
    /// an admission key: once admitted, a same-id re-post returns without
    /// running (only a never-admitted id runs). It states the server contract,
    /// never a policy.
    ///
    /// The default answers `false`: a client with no continuation-by-re-post
    /// surface cannot promise the turn continues, so `false` is **not
    /// applicable to this client**. There is no read here, so there is no
    /// `Err`; a client that would answer `true` must override this explicitly.
    ///
    /// No bridge action re-posts under the same id any more (ADR-0120 retired
    /// the retry matrix; Unreceived's resubmit is deliberately not
    /// generation-gated), so this states a server contract that only the wire
    /// conformance pins today. This is the capability's only
    /// `#[allow(dead_code)]`: the allow keeps the trait method live, and the
    /// adapter and strategy methods are reachable through it.
    #[allow(dead_code)]
    fn reuse_continues_an_admitted_turn(&self) -> bool {
        false
    }

    /// Whether this generation can resume a Session through [`Self::resume`]
    /// (`POST /api/session/{id}/resume`, V2): a message queued in the session
    /// inbox (cola's steered submit) is promoted at the new run's start. V1 has
    /// no resume endpoint, so the Unreceived card's 重新发起 action degrades to
    /// resubmitting the message as a new Turn there (#437). States the server
    /// contract, never a policy.
    ///
    /// The default answers `false`: a client with no resume endpoint has no
    /// such surface, so `false` is **not applicable to this client** and the
    /// action degrades to a resubmit. There is no read here, so there is no
    /// `Err`; a client that answers `true` must override [`Self::resume`] too.
    fn resume_supported(&self) -> bool {
        false
    }

    /// Resume a Session: promote the queued steer at a new run's start
    /// (`POST /api/session/{id}/resume`, 204). The 重新发起 action pairs it
    /// with an [`Self::interrupt`] (a no-op when the Session is idle): the
    /// interrupt stops whatever stale run still holds the Session, and the
    /// resume promotes cola's already-admitted message into a fresh run —
    /// pressing the button never duplicates the transcript message. Only
    /// called where [`Self::resume_supported`] is true.
    ///
    /// The default is a no-op (`Ok(())`): a client with no resume endpoint has
    /// nothing to promote, so the no-op is **not applicable to this client**.
    /// It is reachable only where [`Self::resume_supported`] is true, so a
    /// defaulted pair is never called; a client that answers `true` overrides
    /// this, and a resume that was attempted and failed is its `Err`.
    async fn resume(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    /// Whether this client can move a Session's blocking foreground
    /// shell/subagent work into the background (`POST
    /// /api/session/{id}/background`, V2). V1 has no `jobs.block` foreground
    /// surface and Codex has no equivalent, so the default answers `false`.
    fn background_supported(&self) -> bool {
        false
    }

    /// Move the Session's active blocking foreground shell/subagent work into
    /// the background: it keeps running and the Turn stops waiting for it.
    /// Only called where [`Self::background_supported`] is true.
    ///
    /// The default is a no-op (`Ok(())`): a client with no background surface
    /// has no such write, so the no-op is **not applicable to this client**.
    /// It is reachable only where [`Self::background_supported`] is true, so a
    /// defaulted pair is never called; a client that answers `true` overrides
    /// this, and a background write that was attempted and failed is its `Err`.
    async fn background(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    /// Reply to a pending permission with the selected Permission Option id.
    /// The fixed OpenCode/Codex projection uses `once` / `always` / `reject`.
    /// `session_id` is the requesting session (the child session for a sub-task
    /// ask): V2's reply is session-scoped and needs it; V1 routes by `directory`.
    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> Result<()>;

    /// Cancel a pending permission without selecting an agent option id.
    /// Existing clients map this to their fixed `reject` wire decision; a
    /// client with a protocol-level cancellation maps it to that outcome.
    async fn cancel_permission(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        self.reply_permission(session_id, request_id, "reject", directory)
            .await
    }

    /// List the pending permissions for one directory/instance. V1 reads the
    /// global `?directory=`-scoped list; V2 the location-scoped one — either
    /// way one call per known directory, never per session.
    async fn list_permissions(&self, directory: Option<&str>) -> Result<Vec<PermissionRequest>>;

    /// List the pending forms/questions for one directory/instance (the same
    /// per-directory read as [`Self::list_permissions`]).
    async fn list_questions(&self, directory: Option<&str>) -> Result<Vec<QuestionRequest>>;

    /// How a new attachment obtains pending approvals/questions that were
    /// raised on an earlier connection to the same server (ADR-0142 §4).
    ///
    /// Required, not defaulted: a default would guess whether absence after a
    /// complete sweep means resolved or unrecoverable.
    fn pending_request_recovery(&self) -> PendingRequestRecovery;

    /// Attempt to recover pending approvals/questions raised on an earlier
    /// connection for this Session. A client whose pending lists are
    /// server-owned has nothing to do (the default no-op); a connection-scoped
    /// client reattaches the Session so the server can replay them.
    ///
    /// Returns whether the attempt has settled (`true`) or is still in progress
    /// (`false`); a caller keeps the recovered surface alive and retries on the
    /// next sweep while unsettled instead of declaring the request lost.
    async fn recover_pending_requests(&self, _session_id: &str, _directory: Option<&str>) -> Result<bool> {
        Ok(true)
    }

    /// Re-key a replayed pending request from the fresh connection's neutral id
    /// to the persisted id its card already carries (#1298). The default answers
    /// `false`: a server-listed client has no connection-tagged id to rewrite.
    async fn rekey_pending_request(&self, _from: &str, _to: &str) -> bool {
        false
    }

    /// The MCP server statuses for one directory — the read half of the
    /// `/mcp` pull surface (ADR-0103). `None` is **not applicable to this
    /// client**: OpenCode V1 publishes a status read but no
    /// elicitation-form surface, and Codex publishes neither the full pair, so
    /// `/mcp` answers "unavailable" rather than shipping a status-only card.
    /// A client with the surface overrides this and still reports a failed
    /// read as `Err`.
    async fn mcp_server_statuses(&self, _directory: Option<&str>) -> Result<Option<Vec<McpServerStatus>>> {
        Ok(None)
    }

    /// The per-session capability read the deterministic Session Card surface
    /// reports (issue #1440). `None` is **not applicable to this client** — the
    /// default every OpenCode generation keeps; a client that publishes a
    /// session-scoped capability status overrides it and reports a failed read
    /// as `Err`, never as an empty list.
    async fn session_capabilities(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<SessionCapabilities>> {
        Ok(None)
    }

    /// The Session's server-owned Thread Settings (ADR-0142): the approval
    /// policy and sandbox fields, their available choices, the current known
    /// values and per-choice risk metadata, plus whether an explicit partial
    /// update is available. `None` is **not applicable to this client**
    /// (OpenCode); a faulted read is an `Err`, never a fabricated default.
    async fn thread_settings(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        Ok(None)
    }

    /// Apply an explicit partial Thread Settings mutation. Only the `Some`
    /// fields in `patch` are sent; a read-only attachment refuses with `Err`.
    /// `Ok(None)` is **not applicable to this client** (OpenCode).
    ///
    /// `/mode` is the first consumer (#1476).
    async fn update_thread_settings(
        &self,
        _session_id: &str,
        _patch: &ThreadSettingsPatch,
        _directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        Ok(None)
    }

    /// Whether `id` can name a Session on this client at all. Every OpenCode
    /// generation mints `ses…` ids, so the default preserves the structural
    /// filter that keeps a session-less request (`global`, an empty optional
    /// id) from paying a doomed read every tick. Codex mints UUID thread ids,
    /// which are just as addressable — the prefix rule must not silently drop
    /// every Codex approval.
    fn is_addressable_session_id(&self, id: &str) -> bool {
        id.starts_with("ses")
    }

    /// Answer a pending form/question with keyed answers (V2's `Form.Answer`);
    /// V1 flattens the values into its positional `answers` arrays.
    /// `session_id` is the requesting session (V2's reply is session-scoped).
    async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()>;

    /// Cancel a pending form (V2: DELETE) / reject a question (V1).
    async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()>;

    /// Dismiss a pending question/form without choosing a decline (ACP's
    /// `cancel` elicitation action). The default keeps existing clients on
    /// their reject path.
    async fn cancel_question(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        self.reject_question(session_id, request_id, directory).await
    }

    /// List pending authentication surfaces for one directory (ADR-0147). The
    /// default answers an empty list: a client without protocol authentication
    /// has no auth surface, never a failed read.
    async fn list_auth_requests(&self, _directory: Option<&str>) -> Result<Vec<AuthRequest>> {
        Ok(Vec::new())
    }

    /// Run `authenticate(methodId)` for one pending auth request. `method_id`
    /// must be one of that request's agent-type methods; a terminal method is
    /// refused before any wire call. `Ok(None)` resolves the auth surface and
    /// continues the pending operation; `Ok(Some(updated))` renders the
    /// failure/fallback state.
    async fn select_auth_method(
        &self,
        _session_id: &str,
        _request_id: &str,
        _method_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<AuthRequest>> {
        Err(crate::error::BridgeError::OpenCode(
            "authentication is not supported by this client".into(),
        ))
    }

    /// Retry a pending auth surface after failure, loopback fallback or
    /// timeout. A terminal-only surface resumes its pending operation without
    /// invoking `authenticate`. The default is unsupported, matching
    /// [`Self::select_auth_method`].
    async fn retry_auth(
        &self,
        _session_id: &str,
        _request_id: &str,
        _directory: Option<&str>,
    ) -> Result<AuthRetryOutcome> {
        Err(crate::error::BridgeError::OpenCode(
            "authentication is not supported by this client".into(),
        ))
    }

    /// Answer a directory-owned **Location Form** (ADR-0103) — an MCP
    /// elicitation whose owner is a directory, not a Session. The route carries
    /// `directory` and the generation's own location placeholder; no Session
    /// id exists to pass. The default answers an error: a client without an
    /// elicitation-form surface cannot have a pending Location Form, so this is
    /// **not applicable** rather than a silently guessed route.
    async fn reply_location_form(
        &self,
        _request_id: &str,
        _answers: &[FormAnswer],
        _directory: Option<&str>,
    ) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(
            "location forms are not supported by this client".into(),
        ))
    }

    /// Cancel a directory-owned **Location Form** (ADR-0103). The same
    /// not-applicable default as [`Self::reply_location_form`].
    async fn reject_location_form(&self, _request_id: &str, _directory: Option<&str>) -> Result<()> {
        Err(crate::error::BridgeError::OpenCode(
            "location forms are not supported by this client".into(),
        ))
    }

    /// Read one Session as a neutral [`SessionTranscript`] — the read model the
    /// Bridge consumes (ADR-0053). The adapter's wire envelope never reaches
    /// the caller.
    async fn transcript(&self, session_id: &str) -> Result<SessionTranscript>;

    /// One Turn's complete file diff ([`TurnDiff`]), where the generation
    /// serves a session diff endpoint (V2's `GET /api/session/{id}/diff`).
    /// `from` is the Turn anchor's user-message id — V2 scopes the diff to
    /// that turn's snapshot, so later edits cannot drift into it; `to` and
    /// `context` are the endpoint's other axes and are omitted from the query
    /// when `None`. `Ok(None)` is strictly "this generation has no session diff
    /// endpoint" (V1), never an empty diff: V1 has no Turn Diff at all — no
    /// card index and no artifact (ADR-0087).
    ///
    /// The Turn card's settle index and its 「查看完整变化」 callback (#801)
    /// read this one source.
    ///
    /// The default answers `Ok(None)`: a client with no session diff endpoint
    /// has no Turn Diff at all, so `None` is **not applicable to this client**
    /// — never an empty diff and never a failed read. A client that has the
    /// endpoint overrides this and still answers `Err` when the read fails.
    async fn session_diff(
        &self,
        _session_id: &str,
        _from: Option<&str>,
        _to: Option<&str>,
        _context: Option<u32>,
    ) -> Result<Option<TurnDiff>> {
        Ok(None)
    }

    /// The server's live run state for one session (`GET /session/status`).
    /// `directory` selects the instance (ADR-0010). A successful read always
    /// yields a status (absent = idle); `Ok(None)` is an unrecognised status
    /// type (never guessed), an `Err` a failed read.
    async fn session_status(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionStatus>>;

    /// The runtime verdict for the named Background Tasks of one session
    /// (issue #454; V2 reads `GET /api/shell` + `GET /api/shell/{id}` + `GET
    /// /api/session/active`). `shells` and `children` are the task identities
    /// the caller cares about; every id the read can place gets a verdict, and
    /// an id left out is no evidence — the caller must not guess from absence.
    ///
    /// The reads are process-local to the attached server: a restarted server
    /// answers `Missing` for shells it never hosted. V1 carries no Background
    /// Tasks, so its callers never ask (it still answers an empty read without
    /// a request).
    ///
    /// The default answers `Ok(TaskRuntime::default())` — an empty verdict for
    /// every id asked about, which is no evidence at all: a client with no live
    /// runtime registry has no such surface, so the empty verdict is **not
    /// applicable to this client**, never a failed read. A client that has the
    /// surface overrides this and still answers `Err` when the read fails.
    async fn task_runtime(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
        _shells: &[String],
        _children: &[String],
    ) -> Result<TaskRuntime> {
        Ok(TaskRuntime::default())
    }

    /// Whether this client reports **live runs** — a Background Task or a
    /// Turn-scoped child agent — so the live-run ledger, the panel liveness
    /// line and the runtime reconciliation's early return are meaningful. This
    /// is a thin delegation to [`AgentCapabilities::reports_live_runs`]
    /// (`background_runs || child_evidence`, ADR-0106): the capability is the
    /// one source, and no client overrides this.
    fn reports_live_runs(&self) -> bool {
        self.capabilities().reports_live_runs()
    }

    /// The Background Task State module's card-delivery handle (ADR-0079,
    /// tickets #681/#682) — the one instance the adapter was constructed with:
    /// the per-Session `TaskCell` store the card chain seeds and re-keys.
    ///
    /// The run liveness tier is NOT here (ADR-0111 §3): it moved to
    /// [`Self::runs`], so this handle keeps card-chain state only. `src/main.rs`
    /// creates it and threads it into the adapter at construction, and both the
    /// adapter and the Bridge hold that same handle.
    ///
    /// In-memory on purpose: the bindings are a cola-life fact, not durable
    /// state.
    fn tasks(&self) -> &crate::bridge::tasks::TasksHandle;

    /// The run lifecycle's one owner (ADR-0111 §2): the live/ended fact's
    /// single writer — the durable-ending prune, the owed synthesis and the
    /// retirement transitions. The adapter applies
    /// [`crate::backend::runs::RunLifecycle::observe`] to every
    /// [`Self::transcript`] read, so a run the reconcile confirmed ended leaves
    /// the live list and one it could not confirm keeps its `⚠️ 状态待确认`
    /// marker on every read path.
    ///
    /// Split from [`Self::tasks`] on purpose (ADR-0111 §3): that handle owns
    /// card-chain state (the `TaskCell` bindings), this one owns run state.
    /// They are created together (`TasksHandle::new`) so the adapter and the
    /// Bridge share ONE instance of each, and the Bridge reaches the owner here
    /// rather than through the cell store.
    fn runs(&self) -> &crate::backend::runs::RunLifecycle;

    /// Read one shell's captured output window (spec #588, ticket #592): the
    /// record's last [`SHELL_OUTPUT_WINDOW_BYTES`] bytes, decoded and clipped
    /// to its last [`SHELL_OUTPUT_WINDOW_LINES`] lines. V2 pages the capture
    /// by absolute byte cursor — the server's own tail idiom asks for the size
    /// first, then the last window. `Ok(None)` is strictly "no record to
    /// read": the runtime no longer keeps it (404). A record that exists and
    /// captured nothing answers `Some` with an empty window — a readable-empty
    /// result the row and the entry omit, never 「输出已不可用」 — while `Err`
    /// is a failed read. V1 carries no shell records, so it answers `Ok(None)`
    /// without a request.
    ///
    /// Display-only: the read never prompts, never changes a task's liveness
    /// and never settles anything.
    ///
    /// The default answers `Ok(None)`: a client with no shell records has no
    /// record to read, so `None` is **not applicable to this client**, never a
    /// failed read. A client that has the surface overrides this and still
    /// answers `Err` when the read fails (and `Ok(None)` only for a record the
    /// runtime no longer keeps).
    async fn shell_output(
        &self,
        _shell_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<ShellOutputWindow>> {
        Ok(None)
    }
    /// The evidence one child session's newest assistant message carries about
    /// its Background Task's run (#591, issue #464): one page of projected
    /// messages, newest assistant first (V2 reads
    /// `GET /api/session/{id}/message?type=assistant&order=desc&limit=1`).
    /// [`ChildEvidence::Terminal`] is a terminal step finish with the message's
    /// completion stamp — positive evidence the run ended; [`ChildEvidence::Gone`]
    /// is a 404 — positive evidence the session no longer exists; an
    /// `Ok(ChildEvidence::Unfinished)` is no evidence at all (the caller must
    /// not retire from it), and an `Err` is an unreadable child (same). V1
    /// carries no Background Tasks; it answers `Unfinished` without a request.
    ///
    /// The default answers `Ok(ChildEvidence::Unfinished)`: a client with no
    /// child sessions has no evidence to read, so no-evidence is **not
    /// applicable to this client**, never a failed read. A client that has the
    /// surface overrides this and still answers `Err` for an unreadable child.
    async fn child_evidence(&self, _session_id: &str) -> Result<ChildEvidence> {
        Ok(ChildEvidence::Unfinished)
    }

    /// The model's context-window size (tokens), from `GET /provider`. Used to
    /// compute the context-usage ratio for the card footer. Best-effort: None
    /// when the provider/model can't be resolved.
    async fn model_context_window(&self, provider: &str, model: &str) -> Result<Option<i64>>;

    /// The model configured as cola's default (`[opencode] model`), if any —
    /// the second rung of the `/think` effective-model resolution (session
    /// override → configured default → server-recorded session model).
    fn configured_default_model(&self) -> Option<ModelInfo>;

    /// Available agents (`GET /agent`), for the `/agent` card picker. Empty on
    /// failure (the card degrades to a text prompt).
    async fn list_agents(&self) -> Vec<AgentInfo>;

    /// Session-scoped agent choices for the `/agent` picker. The default
    /// delegates to [`Self::list_agents`] (OpenCode/Codex keep one catalog);
    /// a client whose choices live on the Session (ACP's mode config option
    /// or legacy modes) overrides it.
    async fn list_agents_for_session(&self, _session_id: Option<&str>) -> Vec<AgentInfo> {
        self.list_agents().await
    }

    /// The Session's current agent/mode display name, when the client keeps
    /// it as Session state rather than cola's mirror. The default answers
    /// `None` (not applicable), keeping the caller's mirror value.
    async fn session_agent(&self, _session_id: &str) -> Option<String> {
        None
    }

    /// Fallible Session-scoped agent choices: a failed restore/read propagates
    /// its typed error so `/agent` renders an error (with the `/new` remedy for
    /// a lost Session) instead of cached/stale choices.
    async fn try_list_agents_for_session(&self, session_id: Option<&str>) -> Result<Vec<AgentInfo>> {
        Ok(self.list_agents_for_session(session_id).await)
    }

    /// Fallible current-agent read for the `/agent` card and header.
    async fn try_session_agent(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self.session_agent(session_id).await)
    }

    /// The server default agent for `/agent --reset`, or `None` when the
    /// client cannot establish one. ACP overrides this with its recorded
    /// session/default mode; other clients keep the first visible primary
    /// agent rule.
    async fn default_agent_for_session(&self, session_id: &str) -> Result<Option<String>> {
        let agents = self.try_list_agents_for_session(Some(session_id)).await?;
        Ok(AgentInfo::default_agent(&agents))
    }

    /// Whether a `/agent` pick switches the Session's agent immediately. The
    /// default matches [`Self::keeps_session_selection`] (V2 OpenCode); a
    /// client whose Session config options carry the selection overrides it.
    fn switches_agent_on_pick(&self) -> bool {
        self.keeps_session_selection()
    }

    /// Read one Session's **Session Config Options** (ADR-0147). `Ok(None)`
    /// is not-applicable: a client with no config-option surface (OpenCode,
    /// Codex, or an ACP agent that advertised none).
    async fn session_config_options(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<Vec<crate::backend::types::SessionConfigOption>>> {
        Ok(None)
    }

    /// Write one Session Config Option and return the complete updated option
    /// set. `Ok(None)` is not-applicable (no config-option surface).
    async fn set_session_config_option(
        &self,
        _session_id: &str,
        _option_id: &str,
        _value: &crate::backend::types::SessionConfigOptionValue,
        _directory: Option<&str>,
    ) -> Result<Option<Vec<crate::backend::types::SessionConfigOption>>> {
        Ok(None)
    }

    /// The Session's selectable **Session Mode** option (`/mode`) when the
    /// client exposes one as a Session Config Option (or ACP legacy modes).
    /// `Ok(None)` is not-applicable: Codex serves `/mode` through Thread
    /// Settings instead, and OpenCode has no session-mode config option.
    async fn session_mode_option(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionConfigOption>> {
        Ok(self
            .session_config_options(session_id, directory)
            .await?
            .and_then(|options| options.into_iter().find(|option| option.is_mode())))
    }

    /// Select one value of the Session Mode option and return the updated
    /// option. `Ok(None)` means not-applicable (no session-mode surface).
    async fn set_session_mode(
        &self,
        session_id: &str,
        value: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionConfigOption>> {
        let Some(option) = self.session_mode_option(session_id, directory).await? else {
            return Ok(None);
        };
        let Some(choice) = option.choice(value) else {
            return Err(crate::error::BridgeError::State(format!(
                "invalid value `{value}` for session mode `{}`",
                option.id
            )));
        };
        let selected = SessionConfigOptionValue::Select(choice.value.clone());
        let Some(options) = self
            .set_session_config_option(session_id, &option.id, &selected, directory)
            .await?
        else {
            return Ok(None);
        };
        Ok(options.into_iter().find(|option| option.is_mode()))
    }

    /// The Session's recorded server default for `/mode --reset`, when the
    /// client tracks one. `Ok(None)` means no default is available.
    async fn default_session_mode(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// The Session's selectable **Thought Level** option (`/think`) when the
    /// client exposes one as a Session Config Option. `Ok(None)` means the
    /// client uses the model-variant `/think` surface instead.
    async fn session_thought_level_option(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionConfigOption>> {
        Ok(self
            .session_config_options(session_id, directory)
            .await?
            .and_then(|options| options.into_iter().find(|option| option.is_thought_level())))
    }

    /// Whether this Session currently exposes the **Model Surface**
    /// (`/model`). The default follows the attachment capability; ACP ensures
    /// the Session is live and checks its own `model`-category option, so a
    /// persisted Session can restore before the surface is judged absent.
    async fn session_supports_model(
        &self,
        _session_id: Option<&str>,
        _directory: Option<&str>,
    ) -> Result<bool> {
        Ok(self.capabilities().models)
    }

    /// Whether this Session currently exposes agent selection (`/agent`).
    /// The default follows the attachment capability. ACP carries no agent
    /// selection category, so its sessions report false and `/mode` owns the
    /// `mode`-category option instead.
    async fn session_supports_agent(
        &self,
        _session_id: Option<&str>,
        _directory: Option<&str>,
    ) -> Result<bool> {
        Ok(self.capabilities().modes)
    }

    /// Whether this Session currently exposes generic Session Config Options
    /// (`/settings`). The default follows the attachment capability; ACP
    /// ensures the Session is live and checks for an option outside the
    /// `model`/`mode`/`thought_level` categories.
    async fn session_supports_settings(
        &self,
        _session_id: Option<&str>,
        _directory: Option<&str>,
    ) -> Result<bool> {
        Ok(self.capabilities().settings)
    }

    /// The registered skills, for the `/skill` picker and the `/skill <id>`
    /// resolution (spec #652, ticket #656). V2 reads `GET /api/skill`
    /// (`Skill.Info[]`); V1 reads its own `GET /skill`, whose identity IS the
    /// name (V1's `Skill.Info` has no id). `directory` selects the location the
    /// read is scoped to — project skills live under `<directory>/.opencode`,
    /// so a session's own directory is what the eventual prompt runs in; `None`
    /// keeps the server's default location. Best-effort: an unreadable failure
    /// returns an empty list, so the picker degrades to its no-skills state.
    async fn list_skills(&self, directory: Option<&str>) -> Vec<SkillInfo>;

    /// The `/model` card's one data source: what this client can offer, on the
    /// page the caller asked for, plus the running selection.
    ///
    /// The surface is declared by the client, not assumed to be OpenCode's
    /// provider → model tree: OpenCode's two-page flow is a root page whose
    /// one `provider` scope lists providers, and a drilled page
    /// (`query.scope = Some("provider")`, `query.selected = Some(id)`) whose
    /// `model` scope lists that provider's models; Codex's flat catalog is one
    /// `model` scope with no pseudo provider level. `session_id`/`directory`
    /// are the session the card is for (a session fact, like
    /// [`Self::session_info`]); `current` is the selection the caller already
    /// resolved for the next turn, so the card has one source for its current
    /// line. Best-effort: an unreadable catalog yields an empty scope, never a
    /// failed read.
    ///
    /// `query.ack_budget` means **this read answers a card callback** and must
    /// fit that budget; `None` is a read that is not bound by an ack — a
    /// command's page, or a callback's validation read whose completeness
    /// matters more than its toast. A client that does network work here
    /// decides how to spend it (Codex narrows its config and catalog reads and
    /// serves probe answers from cache only); OpenCode ignores it.
    async fn model_surface(&self, query: ModelSurfaceQuery<'_>) -> ModelSurface;

    /// Fallible model-surface read: a failed restore/read propagates to the
    /// card caller instead of degrading to an empty picker. Clients with an
    /// infallible catalog inherit `Ok(model_surface(...))`.
    async fn try_model_surface(&self, query: ModelSurfaceQuery<'_>) -> Result<ModelSurface> {
        Ok(self.model_surface(query).await)
    }

    /// The client's own current model selection for a Session when it lives in
    /// a session-scoped config/state read rather than a mirror or durable
    /// selection (ACP model-category config option). `None` falls through to
    /// the existing `/status` ladder.
    async fn current_model_selection(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Option<ModelInfo> {
        None
    }

    /// The client's display label for the Session's current model when that
    /// label comes from an agent-owned surface rather than a provider/model ref
    /// (ACP's `model`-category Session Config Option choice name). `Ok(None)`
    /// falls back to the existing `provider/model` formatting.
    async fn current_model_label(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether a `/model` provider option opens a real provider→model page.
    /// Codex's provider is a config fact, so stale provider-navigation clicks
    /// must not render an OpenCode-style back button there.
    fn has_provider_navigation(&self) -> bool {
        false
    }

    /// Available models grouped by provider (`GET /provider`), for the `/model`
    /// card picker. Empty on failure (the card degrades to a text prompt).
    /// Kept for a client's own surface mapping and the `/think` variant read;
    /// the `/model` card goes through [`Self::model_surface`].
    async fn list_models(&self) -> Vec<ProviderModels>;

    /// Fetch a session's info (exposes the parent chain for sub-task sessions).
    async fn session_info(&self, session_id: &str, directory: Option<&str>) -> Result<SessionInfo>;

    async fn interrupt(&self, session_id: &str) -> Result<()>;

    /// Whether `/compact` can call [`Self::compact`]. Defaults to the
    /// compaction rendering capability; a client that only renders the agent's
    /// compaction notifications overrides this false so `/compact` reports
    /// unavailable instead of failing at the call.
    fn compact_supported(&self) -> bool {
        self.capabilities().compaction
    }

    /// Compact a session's context. V1 takes no request body and answers 204;
    /// V2 takes an empty payload and answers `{data}` — the strategy owns the
    /// generation's shape.
    async fn compact(&self, session_id: &str) -> Result<()>;

    /// The base URL this backend currently targets (used by the reconnect loop
    /// to detect a changed server). Empty when serverless (Lazy Start hasn't
    /// attached or spawned yet).
    fn base_url(&self) -> String;

    /// A directory-scoped handle for instance-routed calls (permissions,
    /// questions, session info). The returned handle owns the directory, so no
    /// call site can silently omit it and hit the server cwd instance
    /// (ADR-0010).
    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn DirectoryBackend>;
}

/// The second adapter's shape, pinned: a client that implements the core and
/// leaves every generation-specific surface defaulted (spec #860, ticket #873).
///
/// This module is the executable half of the trait-level doc comment — if a
/// future change removes a default, or a default starts answering something
/// other than "not applicable to this client", this stops compiling or fails.
/// The body of [`CoreClient`] is deliberately trivial: the point is which
/// methods it does NOT have to write.
#[cfg(test)]
mod core_only_client {
    use super::*;
    use crate::backend::types::CreateSessionInput;

    /// A client with the neutral core and no OpenCode-generation surface.
    #[derive(Default)]
    struct CoreClient {
        tasks: crate::bridge::tasks::TasksHandle,
    }

    /// No runtime to discover: the explicit "attached, nothing to do" body
    /// every no-lifecycle client owes the required method.
    #[async_trait]
    impl ServerLifecycle for CoreClient {
        async fn ensure_attached(&self, _request: EnsureAttached<'_>) -> Result<AttachOutcome> {
            Ok(AttachOutcome::Attached)
        }
    }

    #[async_trait]
    impl Backend for CoreClient {
        fn capabilities(&self) -> AgentCapabilities {
            // The neutral core owns no optional surface; a real client wraps it
            // and states its own axes.
            AgentCapabilities::none()
        }

        fn pending_request_recovery(&self) -> PendingRequestRecovery {
            PendingRequestRecovery::ServerListed
        }

        fn client_kind(&self) -> crate::config::ClientKind {
            // The core is not a client kind of its own; the legacy default is
            // the honest answer for a shell with no adapter behind it.
            crate::config::ClientKind::Opencode
        }

        fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput {
            CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: directory.map(|directory| crate::backend::types::Location {
                    directory: directory.to_string(),
                }),
                origin: crate::config::ThreadOrigin::Unknown,
                origin_thread: None,
            }
        }

        async fn create_session(&self, _input: &CreateSessionInput) -> Result<Session> {
            Ok(Session {
                id: "ses_core".into(),
                project_id: None,
                agent: None,
                title: None,
                location: None,
                cost: None,
                time: None,
            })
        }

        async fn list_sessions(&self, _query: SessionListQuery) -> Result<SessionList> {
            Ok(SessionList::default())
        }

        async fn readiness_probe(&self) -> Result<()> {
            Ok(())
        }

        async fn update_session_title(&self, _session_id: &str, _title: &str) -> Result<()> {
            Ok(())
        }

        async fn delete_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        async fn prompt(
            &self,
            _session_id: &str,
            _text: &str,
            _files: &[PromptFile],
            _skills: &[PromptSkill],
            _model: Option<&ModelInfo>,
            _variant: Option<&str>,
            _agent: Option<&str>,
            _message_id: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn reply_permission(
            &self,
            _session_id: &str,
            _request_id: &str,
            _reply: &str,
            _directory: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn cancel_permission(
            &self,
            _session_id: &str,
            _request_id: &str,
            _directory: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn list_permissions(&self, _directory: Option<&str>) -> Result<Vec<PermissionRequest>> {
            Ok(Vec::new())
        }

        async fn list_questions(&self, _directory: Option<&str>) -> Result<Vec<QuestionRequest>> {
            Ok(Vec::new())
        }

        async fn reply_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: &[FormAnswer],
            _directory: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn reject_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _directory: Option<&str>,
        ) -> Result<()> {
            Ok(())
        }

        async fn transcript(&self, _session_id: &str) -> Result<SessionTranscript> {
            Ok(SessionTranscript::new(Vec::new()))
        }

        async fn session_status(
            &self,
            _session_id: &str,
            _directory: Option<&str>,
        ) -> Result<Option<SessionStatus>> {
            Ok(Some(SessionStatus::Idle))
        }

        fn tasks(&self) -> &crate::bridge::tasks::TasksHandle {
            &self.tasks
        }

        fn runs(&self) -> &crate::backend::runs::RunLifecycle {
            self.tasks.runs()
        }

        async fn model_context_window(&self, _provider: &str, _model: &str) -> Result<Option<i64>> {
            Ok(None)
        }

        fn configured_default_model(&self) -> Option<ModelInfo> {
            None
        }

        async fn list_agents(&self) -> Vec<AgentInfo> {
            Vec::new()
        }

        async fn list_skills(&self, _directory: Option<&str>) -> Vec<SkillInfo> {
            Vec::new()
        }

        async fn list_models(&self) -> Vec<ProviderModels> {
            Vec::new()
        }

        async fn model_surface(&self, _query: ModelSurfaceQuery<'_>) -> ModelSurface {
            ModelSurface::default()
        }

        async fn session_info(&self, session_id: &str, _directory: Option<&str>) -> Result<SessionInfo> {
            Ok(SessionInfo {
                id: session_id.to_string(),
                parent_id: None,
                directory: String::new(),
                title: None,
                agent: None,
                model: None,
                time: None,
            })
        }

        async fn interrupt(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        async fn compact(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }

        fn base_url(&self) -> String {
            String::new()
        }

        fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn DirectoryBackend> {
            Arc::new(BackendDirectory::new(self, directory.to_string()))
        }
    }

    /// Every defaulted method answers "this client has no such surface" — an
    /// inert value, never an `Err` that would read as a failed read.
    #[tokio::test]
    async fn the_defaulted_surfaces_answer_not_applicable() {
        use crate::backend::types::ModelInfo;

        let client = CoreClient::default();
        let model = ModelInfo {
            id: "m".into(),
            provider_id: "p".into(),
            variant: None,
        };

        assert!(
            client
                .session_selection("ses_core", None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .session_last_run_model("ses_core", None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .session_diff("ses_core", None, None, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!client.keeps_session_selection());
        assert!(!client.reuse_continues_an_admitted_turn());
        assert!(!client.resume_supported());
        assert!(!client.background_supported());
        assert!(!client.owns_next_turn_pending());
        assert!(!client.tracks_thread_provider());
        assert_eq!(client.configured_provider("/work/cola"), None);
        assert!(
            client.take_session_moves().is_empty(),
            "a client without a move event stream reports no pending moves"
        );
        assert_eq!(
            client.event_stream_epoch(),
            0,
            "a client without a move event stream reports no reconnect epoch"
        );
        client.resume("ses_core").await.unwrap();
        client.background("ses_core").await.unwrap();
        client.switch_session_model("ses_core", &model).await.unwrap();
        client.switch_session_agent("ses_core", "build").await.unwrap();
        assert!(client.shell_output("sh_1", None).await.unwrap().is_none());
        assert!(
            !client.capabilities().background_runs,
            "a client with no Background Task surface says so, and renders no ledger"
        );

        let runtime = client
            .task_runtime("ses_core", None, &["sh_1".into()], &["ses_child".into()])
            .await
            .unwrap();
        assert!(runtime.shell("sh_1").is_none(), "an empty verdict is no evidence");
        assert!(runtime.child("ses_child").is_none());

        assert_eq!(
            client.child_evidence("ses_child").await.unwrap(),
            ChildEvidence::Unfinished
        );
    }
}
