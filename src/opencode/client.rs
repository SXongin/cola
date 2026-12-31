//! The generation-blind OpenCode adapter (ADR-0055).
//!
//! [`OpenCodeBackend`] owns the HTTP transport and the generation strategy
//! selected for the attached server. Every protocol call is forwarded to that
//! strategy (the boundary is [`crate::opencode::strategy`]), so this adapter —
//! and everything above it — never branches on a protocol generation. The
//! strategy for a generation owns its endpoint paths, request bodies and
//! response decoders; V1's lives under [`crate::opencode::v1`], and deleting
//! that module is V1 retirement.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::backend::{ChildEvidence, PromptSkill, SessionTranscript, SkillInfo, TaskRuntime};
use crate::bridge::tasks::TasksHandle;
use crate::config::OpenCodeConfig;
use crate::state::StateLayout;

use super::discovery::{DEFAULT_SERVER_USERNAME, ResolvedServer};
use super::strategy::{Generation, GenerationStrategy};
use super::transport::Transport;
use crate::backend::parsing::parse_model;
use crate::backend::types::{
    AgentInfo, ChangeScope, CreateSessionInput, CreateSessionResponse, FormAnswer, Location, McpServerStatus,
    ModelInfo, ModelOption, ModelScope, ModelSurface, ModelSurfaceQuery, PermissionRequest, PromptFile,
    ProviderModels, QuestionRequest, Session, SessionInfo, SessionList, SessionSelection, SessionStatus,
};

/// Session creation, on the `/api` surface both generations serve. It is a
/// current-generation call, not V1 coupling, so it lives on the
/// generation-blind adapter rather than in a strategy.
const API_SESSION: &str = "/api/session";

/// One OpenCode server attachment, generation-blind.
///
/// The server cola talks to can be restarted/replaced at runtime (another tool
/// like OpenChamber manages it), which may change its port and password. So the
/// endpoint — base URL + auth — is held by the shared [`Transport`] and can be
/// swapped via [`OpenCodeBackend::reconnect`] without dropping the shared
/// `Arc<dyn Backend>`.
pub struct OpenCodeBackend {
    transport: Transport,
    /// The username used for Basic auth (reused when going serverless).
    username: Option<String>,
    /// Default model for new sessions, e.g. "opencode/deepseek-v4-flash-free"
    pub model: Option<ModelInfo>,
    /// The strategy that speaks the attached server's generation. Attach
    /// detection resolves the generation (spec #364 §2); [`Self::reconnect`]
    /// swaps this arm without dropping a backend handle, so it lives behind a
    /// lock shared across clones.
    strategy: Arc<RwLock<Arc<dyn GenerationStrategy>>>,
    /// The monotonic event-stream reconnect epoch shared by every V2 strategy
    /// this backend builds, so a strategy replacement never resets the clock.
    event_stream_epoch: Arc<AtomicU64>,
    /// The pid of the attached server, when the attach path knew it — the
    /// neutral identity token the reconnect loop compares to notice a
    /// replacement on the same port (a new generation or password). Shared
    /// across clones like the strategy.
    attached_pid: Arc<RwLock<Option<i32>>>,
    /// The multi-server condition the reconcile loop already reported (issue
    /// #1209): a second default-store server cola does not attach to is a
    /// **standing** fact, so the loop WARNs on a change of the canonical +
    /// ignored set, logs an identical repeat at DEBUG and a clear at INFO —
    /// ADR-0048's level policy, which the in-pass line used to sidestep;
    /// ADR-0117 records the decision. Shared across clones: a per-clone latch
    /// would WARN once per clone for the same condition.
    multi_server: Arc<Mutex<Option<String>>>,
    /// The Background Task State handle the adapter was constructed with
    /// (ADR-0079, ticket #682): the module's one handle, which owns the
    /// volatile liveness tier — the Background Task facts a Runtime
    /// Reconciliation (or a cleanup) established this cola life (issue #454,
    /// review #588) — and is applied to every transcript read so the durable
    /// launch record cannot resurrect a retired task and a marker survives the
    /// reads the shared throttle spends no verdict on. `src/main.rs` creates it
    /// and threads it in ([`Self::with_tasks`]); the Bridge holds the same
    /// handle through [`crate::backend::Backend::tasks`], so the two can never
    /// disagree.
    tasks: TasksHandle,
    /// This client's OpenCode options (`[opencode]` / `[clients.<id>]`): the
    /// start policy, the preferred port and the generation override the
    /// lifecycle obeys.
    settings: OpenCodeConfig,
    /// The one owner of the on-disk layout: the Owned Server's pid record and
    /// the Shared Service's log/registration paths are derived from it
    /// (ADR-0090 §6).
    layout: StateLayout,
    /// Serializes every server mutation — Lazy Start spawns, the reconnect
    /// loop's re-attach/yield — so concurrent first messages cannot
    /// double-spawn or race a yield with a reconnect.
    server_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Clone for OpenCodeBackend {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            username: self.username.clone(),
            model: self.model.clone(),
            strategy: Arc::clone(&self.strategy),
            event_stream_epoch: Arc::clone(&self.event_stream_epoch),
            attached_pid: Arc::clone(&self.attached_pid),
            multi_server: Arc::clone(&self.multi_server),
            tasks: self.tasks.clone(),
            settings: self.settings.clone(),
            layout: self.layout.clone(),
            server_lock: Arc::clone(&self.server_lock),
        }
    }
}

impl OpenCodeBackend {
    /// Build a backend bound to a server, or serverless (None) when Lazy Start
    /// hasn't spawned one yet (ADR-0013). A serverless backend has an empty
    /// base URL and does no requests until `reconnect` points it at a real
    /// server; the username is still pinned so a later reconnect carries Basic
    /// auth with both parts.
    ///
    /// The attachment's generation was resolved by attach detection (spec #364
    /// §2), which selects the generation strategy here.
    ///
    /// Constructs a default Background Task State handle ([`TasksHandle::new`]);
    /// `src/main.rs` threads the process's one handle in through
    /// [`Self::with_tasks`] instead, so the adapter and the Bridge share it.
    /// Kept for the tests that construct an adapter without threading a handle
    /// (the allow is for the non-test build, where only `with_tasks` is called).
    #[allow(dead_code)]
    pub fn new(model: Option<&str>, server: Option<ResolvedServer>) -> Self {
        let backend = Self::with_tasks_and_generation(
            model,
            String::new(),
            Some(DEFAULT_SERVER_USERNAME),
            None,
            Generation::V1,
            None,
            TasksHandle::new(),
            OpenCodeConfig::default(),
            StateLayout::default(),
        );
        backend.reconnect(server.as_ref());
        backend
    }

    /// [`Self::new`] with the process's Background Task State handle threaded in
    /// at construction (ADR-0079, ticket #682), and the lifecycle settings this
    /// client obeys (start policy, preferred port, generation override) plus the
    /// state layout its Owned Server record lives under.
    ///
    /// The client starts serverless and attaches through
    /// [`crate::backend::ServerLifecycle::ensure_attached`]; that is the boot
    /// path `src/main.rs` takes, so there is one attach implementation rather
    /// than a constructor-shaped second one.
    pub fn with_tasks(
        model: Option<&str>,
        settings: &OpenCodeConfig,
        layout: StateLayout,
        tasks: TasksHandle,
    ) -> Self {
        Self::with_tasks_and_generation(
            model,
            String::new(),
            Some(DEFAULT_SERVER_USERNAME),
            None,
            Generation::V1,
            None,
            tasks,
            settings.clone(),
            layout,
        )
    }

    /// Build a backend against an explicit base URL and credentials, speaking
    /// V1 — the constructor tests use to point the real backend at a local fake
    /// server so the HTTP layer is exercised end to end (ADR-0031). A trailing
    /// slash is tolerated.
    ///
    /// Basic auth is attached only when BOTH username and password are present
    /// — a half-credential must never reach the wire (the server checks the
    /// username too, so a password-only request 401s).
    #[cfg(test)]
    pub fn with_base_url(
        model: Option<&str>,
        base_url: impl Into<String>,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Self {
        Self::with_generation(model, base_url, username, password, Generation::V1, None)
    }

    /// [`Self::with_base_url`] with the generation strategy and the attached
    /// server's identity made explicit. Kept for the tests that build an
    /// adapter directly; the non-test build reaches it only through
    /// `with_base_url` (also test-only), hence the allow.
    #[allow(dead_code)]
    pub(crate) fn with_generation(
        model: Option<&str>,
        base_url: impl Into<String>,
        username: Option<&str>,
        password: Option<&str>,
        generation: Generation,
        attached_pid: Option<i32>,
    ) -> Self {
        Self::with_tasks_and_generation(
            model,
            base_url,
            username,
            password,
            generation,
            attached_pid,
            TasksHandle::new(),
            OpenCodeConfig::default(),
            StateLayout::default(),
        )
    }

    /// The one build path: the constructors above differ only in their server
    /// shape, the Background Task State handle they carry, and the lifecycle
    /// settings/layout the adapter owns.
    #[allow(clippy::too_many_arguments)] // the constructor's flat wiring list
    fn with_tasks_and_generation(
        model: Option<&str>,
        base_url: impl Into<String>,
        username: Option<&str>,
        password: Option<&str>,
        generation: Generation,
        attached_pid: Option<i32>,
        tasks: TasksHandle,
        settings: OpenCodeConfig,
        layout: StateLayout,
    ) -> Self {
        let event_stream_epoch = Arc::new(AtomicU64::new(0));
        Self {
            transport: Transport::new(username, password, base_url),
            username: username.map(str::to_string),
            model: model.and_then(parse_model),
            strategy: Arc::new(RwLock::new(generation.strategy(Arc::clone(&event_stream_epoch)))),
            event_stream_epoch,
            attached_pid: Arc::new(RwLock::new(attached_pid)),
            multi_server: Arc::new(Mutex::new(None)),
            tasks,
            settings,
            layout,
            server_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// The strategy that speaks the currently attached generation. The clone
    /// completes before the guard's temporary is dropped at the end of the
    /// statement, and nothing is awaited while it is held.
    fn strategy(&self) -> Arc<dyn GenerationStrategy> {
        self.strategy
            .read()
            .expect("the strategy lock is never poisoned")
            .clone()
    }

    /// The pid of the attached server, when the attach path knew it: the
    /// reconnect loop's identity check for a same-URL replacement.
    pub fn attached_server_pid(&self) -> Option<i32> {
        *self
            .attached_pid
            .read()
            .expect("the attached-pid lock is never poisoned")
    }

    /// The slot for the standing multi-server condition (issue #1209). The
    /// backend owns the state so it outlives a reconcile pass and is shared by
    /// every clone; the lifecycle owns the level policy, so this is only the
    /// slot.
    pub(crate) fn multi_server_latch(&self) -> &Mutex<Option<String>> {
        &self.multi_server
    }

    /// Point this backend at a (re)discovered attachment, selecting its
    /// generation strategy; `None` goes serverless. The generation was
    /// resolved by attach detection before this call (spec #364 §2) — the
    /// backend never probes and never guesses.
    ///
    /// Rare; only the reconnect loop (a server restarted/replaced) and Lazy
    /// Start call it.
    pub fn reconnect(&self, server: Option<&ResolvedServer>) {
        match server {
            Some(server) => {
                self.transport
                    .repoint(&server.url, &server.password, Some(&server.username));
                // A reconnect is a stream discontinuity: advance the shared
                // epoch so Session Sync reconciles even if the new strategy
                // replaces an old reader before its stream ends.
                self.event_stream_epoch.fetch_add(1, Ordering::SeqCst);
                let strategy = server.generation.strategy(Arc::clone(&self.event_stream_epoch));
                let capabilities = strategy.capabilities();
                *self
                    .strategy
                    .write()
                    .expect("the strategy lock is never poisoned") = strategy;
                *self
                    .attached_pid
                    .write()
                    .expect("the attached-pid lock is never poisoned") = server.pid;
                tracing::info!(
                    "reconnected opencode backend to {} (generation={})",
                    server.url,
                    server.generation.as_str()
                );
                // The one attach-time capability line (ADR-0106 decision 2):
                // absent surfaces are declared here, never warned about on
                // every render.
                capabilities.log_absent(server.generation.as_str());
            }
            None => {
                self.transport.repoint("", "", self.username.as_deref());
                *self
                    .attached_pid
                    .write()
                    .expect("the attached-pid lock is never poisoned") = None;
                tracing::info!("opencode backend is serverless (the attached server is gone)");
            }
        }
    }

    /// The current base URL.
    pub fn base_url(&self) -> String {
        self.transport.base_url()
    }

    /// This client's OpenCode settings — the lifecycle policy it obeys.
    pub(crate) fn settings(&self) -> &OpenCodeConfig {
        &self.settings
    }

    /// The state layout the Owned Server's pid record and the Shared Service's
    /// files live under.
    pub(crate) fn layout(&self) -> &StateLayout {
        &self.layout
    }

    /// The lock serializing every server mutation on this client.
    pub(crate) fn server_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.server_lock
    }

    /// The configured default model (`[opencode] model`), parsed at startup.
    /// The second rung of the `/think` effective-model resolution.
    pub fn configured_default_model(&self) -> Option<ModelInfo> {
        self.model.clone()
    }

    /// The request body for a new session, applying the configured default
    /// model and an optional directory.
    pub fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput {
        CreateSessionInput {
            id: None,
            agent: None,
            model: self.model.clone(),
            location: directory.map(|d| Location {
                directory: d.to_string(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
            origin_thread: None,
        }
    }

    /// Create a new session with an optional directory and agent, on the
    /// current-generation `/api/session` route (where `location.directory`
    /// lives; both generations serve it).
    pub async fn create_session(&self, input: &CreateSessionInput) -> crate::error::Result<Session> {
        let resp = self
            .transport
            .client()
            .post(self.transport.url(API_SESSION))
            .json(input)
            .send()
            .await?
            .error_for_status()?;
        let body: CreateSessionResponse = resp.json().await?;
        Ok(body.data)
    }

    pub async fn list_sessions(
        &self,
        query: crate::backend::types::SessionListQuery,
    ) -> crate::error::Result<SessionList> {
        self.strategy().list_sessions(&self.transport, query).await
    }

    /// The generation's lightweight readiness probe (V2 `GET /api/info`, V1
    /// `GET /global/health`), independent of the session-list size.
    pub async fn readiness_probe(&self) -> crate::error::Result<()> {
        self.strategy().readiness_probe(&self.transport).await
    }

    /// Session locations observed on the live event stream since the last
    /// drain (V2's `session.moved` events; empty on V1).
    pub fn take_session_moves(&self) -> Vec<(String, String)> {
        self.strategy().take_session_moves()
    }

    /// The live event stream's reconnect epoch (V2; `0` on V1).
    pub fn event_stream_epoch(&self) -> u64 {
        self.strategy().event_stream_epoch()
    }

    pub async fn update_session_title(&self, session_id: &str, title: &str) -> crate::error::Result<()> {
        self.strategy()
            .update_session_title(&self.transport, session_id, title)
            .await
    }

    /// Delete a session server-side (V2 answers 204 and cascades to children;
    /// V1 answers a boolean body).
    pub async fn delete_session(&self, session_id: &str) -> crate::error::Result<()> {
        self.strategy().delete_session(&self.transport, session_id).await
    }

    /// Submit a prompt through the attached generation's strategy (ADR-0056's
    /// submit+observe contract: the call returns once the message is durable,
    /// and the Turn observes completion from the transcript + run state).
    #[allow(clippy::too_many_arguments)] // prompt axes: session/text/files/skills + model/variant/agent/message-id
    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> crate::error::Result<()> {
        // Resolve the effective model here (per-session override → configured
        // default): which model runs is cola policy, how it is spelled on the
        // wire is the strategy's business.
        let model = model.or(self.model.as_ref());
        self.strategy()
            .prompt(
                &self.transport,
                session_id,
                text,
                files,
                skills,
                model,
                variant,
                agent,
                message_id,
            )
            .await
    }

    pub async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.strategy()
            .reply_permission(&self.transport, session_id, request_id, reply, directory)
            .await
    }

    /// The fixed `reject` wire decision for a refusal that has no offered
    /// reject option id to send.
    pub async fn cancel_permission(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.reply_permission(session_id, request_id, "reject", directory)
            .await
    }

    pub async fn list_permissions(
        &self,
        directory: Option<&str>,
    ) -> crate::error::Result<Vec<PermissionRequest>> {
        self.strategy().list_permissions(&self.transport, directory).await
    }

    pub async fn list_questions(
        &self,
        directory: Option<&str>,
    ) -> crate::error::Result<Vec<QuestionRequest>> {
        self.strategy().list_questions(&self.transport, directory).await
    }

    /// The MCP server statuses for one directory — `None` on a generation
    /// without the pull surface (V1). See
    /// [`crate::backend::Backend::mcp_server_statuses`].
    pub async fn mcp_server_statuses(
        &self,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<Vec<McpServerStatus>>> {
        self.strategy()
            .mcp_server_statuses(&self.transport, directory)
            .await
    }

    pub async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.strategy()
            .reply_question(&self.transport, session_id, request_id, answers, directory)
            .await
    }

    pub async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.strategy()
            .reject_question(&self.transport, session_id, request_id, directory)
            .await
    }

    /// Answer a directory-owned Location Form (ADR-0103): the generation's
    /// location route, scoped by the owning directory.
    pub async fn reply_location_form(
        &self,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.strategy()
            .reply_location_form(&self.transport, request_id, answers, directory)
            .await
    }

    /// Cancel a directory-owned Location Form (ADR-0103).
    pub async fn reject_location_form(
        &self,
        request_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<()> {
        self.strategy()
            .reject_location_form(&self.transport, request_id, directory)
            .await
    }

    /// The session transcript, with this cola life's run lifecycle applied
    /// ([`RunLifecycle::observe`](crate::backend::runs::RunLifecycle::observe),
    /// issue #454, review #588): a Background Task the runtime confirmed ended
    /// leaves the live list here, and a task the runtime could not confirm as
    /// running carries its `⚠️ 状态待确认` marker, so no read path resurrects a
    /// retired task or drops a marker between verdicts.
    pub async fn transcript(&self, session_id: &str) -> crate::error::Result<SessionTranscript> {
        let mut transcript = self.strategy().transcript(&self.transport, session_id).await?;
        // A read has no carrier write to gate the overlay on: the pass's
        // durable facts are already recorded, so its admission is dropped here
        // (ADR-0111 §2).
        let _pass = self
            .tasks
            .runs()
            .observe(session_id, &mut transcript, self.surface());
        Ok(transcript)
    }

    /// One Turn's file diff where the generation serves a session diff
    /// endpoint (V2's `GET /api/session/{id}/diff`); `None` on V1, which has no
    /// Turn Diff at all (ADR-0087).
    pub async fn session_diff(
        &self,
        session_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u32>,
    ) -> crate::error::Result<Option<crate::backend::TurnDiff>> {
        self.strategy()
            .session_diff(&self.transport, session_id, from, to, context)
            .await
    }

    /// The Background Task State handle every [`Self::transcript`] read applies
    /// the liveness tier through ([`TasksHandle`], issue #454, review #588).
    /// The Bridge reaches the SAME handle through
    /// [`crate::backend::Backend::tasks`], so a retirement the reconcile commits
    /// lands on exactly the handle every later read goes through. The module
    /// owns the tier's bytes and its instance (ticket #682).
    pub(crate) fn tasks(&self) -> &TasksHandle {
        &self.tasks
    }

    /// The run lifecycle's owner the same handle carries (ADR-0111 §2). The
    /// Bridge reaches the SAME instance through
    /// [`crate::backend::Backend::runs`].
    pub(crate) fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        self.tasks.runs()
    }

    /// The session's durable model/agent selection where the generation keeps
    /// one server-side (V2); `None` on V1 (its picks ride each prompt).
    pub async fn session_selection(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<SessionSelection>> {
        self.strategy()
            .session_selection(&self.transport, session_id, directory)
            .await
    }

    /// The model the session last actually ran with where the generation can
    /// name one (V2's newest assistant message); `None` on V1, whose ladder
    /// reads the server-recorded session model instead.
    pub async fn session_last_run_model(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<ModelInfo>> {
        self.strategy()
            .session_last_run_model(&self.transport, session_id, directory)
            .await
    }

    /// Make the session's model selection durable (V2); a no-op on V1.
    pub async fn switch_session_model(
        &self,
        session_id: &str,
        model: &ModelInfo,
    ) -> crate::error::Result<()> {
        self.strategy()
            .switch_session_model(&self.transport, session_id, model)
            .await
    }

    /// Make the session's agent selection durable (V2); a no-op on V1.
    pub async fn switch_session_agent(&self, session_id: &str, agent: &str) -> crate::error::Result<()> {
        self.strategy()
            .switch_session_agent(&self.transport, session_id, agent)
            .await
    }

    /// Whether the attached generation keeps model/agent choices as durable
    /// session state (V2) rather than sending them per prompt (V1).
    pub fn keeps_session_selection(&self) -> bool {
        self.strategy().keeps_session_selection()
    }

    /// Whether a same-id re-post of an admitted user message can continue the
    /// turn on the attached generation (V1's upsert-continue) or is a no-op
    /// (V2's admission key). See
    /// [`crate::backend::Backend::reuse_continues_an_admitted_turn`].
    pub fn reuse_continues_an_admitted_turn(&self) -> bool {
        self.strategy().reuse_continues_an_admitted_turn()
    }

    /// Whether the attached generation serves the durable resume write
    /// (`POST /api/session/{id}/resume`, V2). See
    /// [`crate::backend::Backend::resume_supported`].
    pub fn resume_supported(&self) -> bool {
        self.strategy().resume_supported()
    }

    /// Whether the attached generation serves the background write
    /// (`POST /api/session/{id}/background`, V2). See
    /// [`crate::backend::Backend::background_supported`].
    pub fn background_supported(&self) -> bool {
        self.strategy().background_supported()
    }

    pub async fn session_status(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<SessionStatus>> {
        self.strategy()
            .session_status(&self.transport, session_id, directory)
            .await
    }

    /// The runtime verdict for the named Background Tasks of one session (V2's
    /// live shell/session registries; issue #454). See
    /// [`crate::backend::Backend::task_runtime`].
    pub async fn task_runtime(
        &self,
        session_id: &str,
        directory: Option<&str>,
        shells: &[String],
        children: &[String],
    ) -> crate::error::Result<TaskRuntime> {
        self.strategy()
            .task_runtime(&self.transport, session_id, directory, shells, children)
            .await
    }

    /// The attached generation's explicit capability declaration (ADR-0106,
    /// spec #1057 P5). Read per attachment: a generation switch swaps the
    /// strategy and with it every axis.
    pub fn capabilities(&self) -> crate::backend::AgentCapabilities {
        self.strategy().capabilities()
    }

    /// The surface this read may observe, as the run lifecycle owner takes it
    /// (ADR-0106/0111): the capability axes read once, so the owner never names
    /// a backend capability itself.
    fn surface(&self) -> crate::backend::runs::LiveRunSurface {
        let capabilities = self.capabilities();
        crate::backend::runs::LiveRunSurface {
            reports_live_runs: capabilities.reports_live_runs(),
            child_evidence: capabilities.child_evidence,
        }
    }

    /// One shell's captured output window (spec #588, #592). See
    /// [`crate::backend::Backend::shell_output`].
    pub async fn shell_output(
        &self,
        shell_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::ShellOutputWindow>> {
        self.strategy()
            .shell_output(&self.transport, shell_id, directory)
            .await
    }

    /// The evidence one child session's newest assistant message carries about
    /// its run (#591, issue #464). See
    /// [`crate::backend::Backend::child_evidence`].
    pub async fn child_evidence(&self, session_id: &str) -> crate::error::Result<ChildEvidence> {
        self.strategy().child_evidence(&self.transport, session_id).await
    }

    pub async fn model_context_window(
        &self,
        provider: &str,
        model: &str,
    ) -> crate::error::Result<Option<i64>> {
        self.strategy()
            .model_context_window(&self.transport, provider, model)
            .await
    }

    pub async fn list_agents(&self) -> Vec<AgentInfo> {
        self.strategy().list_agents(&self.transport).await
    }

    /// The registered skills (`GET /api/skill` on V2, `GET /skill` on V1), for
    /// the `/skill` picker and the `/skill <id>` resolution (spec #652, ticket
    /// #656). `directory` scopes the read to the session's location; `None`
    /// keeps the server default. Best-effort: an unreadable failure yields an
    /// empty list.
    pub async fn list_skills(&self, directory: Option<&str>) -> Vec<SkillInfo> {
        self.strategy().list_skills(&self.transport, directory).await
    }

    pub async fn list_models(&self) -> Vec<ProviderModels> {
        self.strategy().list_models(&self.transport).await
    }

    /// The `/model` surface for one card page (`GET /provider` mapped onto the
    /// neutral DTO). The root page lists providers; a drilled page
    /// (`query.scope = Some("provider")`, `query.selected = Some(id)`) lists
    /// that provider's models, keeping the two-page flow's callback values —
    /// provider ids on the root page, `provider/model` on the model page.
    pub async fn model_surface(&self, query: ModelSurfaceQuery<'_>) -> ModelSurface {
        // The read is **bounded** (issue #908): a server that accepts the
        // request and then stalls must not keep a detached card handler alive
        // past Feishu's ack deadline. A callback read may spend only what its
        // budget leaves after the card build and the ack; a command page keeps
        // a fixed allowance. Past the bound the surface degrades to what is
        // known (nothing, for this all-or-nothing read) plus a note.
        let bound = model_surface_timeout(query.ack_budget);
        let (providers, timed_out) = match tokio::time::timeout(bound, self.list_models()).await {
            Ok(providers) => (providers, false),
            Err(_) => (Vec::new(), true),
        };
        let mut surface = model_surface_from_providers(&providers, &query);
        if timed_out && let Some(scope) = surface.scopes.first_mut() {
            scope.note = Some(format!(
                "_（读取 provider 超时（{} 毫秒）：先显示已知内容，可稍后重试）_",
                bound.as_millis()
            ));
        }
        surface
    }

    pub async fn session_info(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<SessionInfo> {
        self.strategy()
            .session_info(&self.transport, session_id, directory)
            .await
    }

    pub async fn interrupt(&self, session_id: &str) -> crate::error::Result<()> {
        self.strategy().interrupt(&self.transport, session_id).await
    }

    /// Resume a session (`POST /api/session/{id}/resume`, V2): promote a queued
    /// steer at a new run's start. Only called where
    /// [`Self::resume_supported`] is true.
    pub async fn resume(&self, session_id: &str) -> crate::error::Result<()> {
        self.strategy().resume(&self.transport, session_id).await
    }

    /// Move a session's blocking foreground work into the background
    /// (`POST /api/session/{id}/background`, V2). Only called where
    /// [`Self::background_supported`] is true.
    pub async fn background(&self, session_id: &str) -> crate::error::Result<()> {
        self.strategy().background(&self.transport, session_id).await
    }

    /// Compact a session's context. The `/api/session/{id}/compact` path is
    /// shared, but the bodies around it are not (V1 sends none and answers 204;
    /// V2 sends `{}` and answers `{data}`), so the strategy owns the call.
    pub async fn compact(&self, session_id: &str) -> crate::error::Result<()> {
        self.strategy().compact(&self.transport, session_id).await
    }

    /// Test-only: point the live transport at a no-proxy HTTP client so the
    /// wire tests' loopback fake server is never intercepted by a developer
    /// shell's `http_proxy` (ticket 09). Every other byte of the construction
    /// stays production's (ADR-0031).
    #[cfg(test)]
    pub(crate) fn disable_env_proxy(&self, username: Option<&str>, password: Option<&str>) {
        self.transport.disable_env_proxy(username, password);
    }
}

/// The fixed allowance a **command-page** `/provider` read gets (issue #908):
/// a server that stalls must not leave the read running forever.
#[cfg(not(test))]
const MODEL_SURFACE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
#[cfg(test)]
const MODEL_SURFACE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// What a card build and its ack response need out of a callback budget; the
/// provider read may spend only the remainder.
const CALLBACK_ACK_MARGIN: std::time::Duration = std::time::Duration::from_millis(500);

/// The total bound for one `/provider` read: the callback budget minus the
/// card/ack margin when there is one, never more than [`MODEL_SURFACE_TIMEOUT`].
fn model_surface_timeout(ack_budget: Option<std::time::Duration>) -> std::time::Duration {
    ack_budget
        .map(|budget| {
            budget
                .saturating_sub(CALLBACK_ACK_MARGIN)
                .min(MODEL_SURFACE_TIMEOUT)
        })
        .unwrap_or(MODEL_SURFACE_TIMEOUT)
}

/// Map `GET /provider`'s provider → model tree onto the client-declared
/// [`ModelSurface`], preserving OpenCode's two-page flow.
///
/// * Root (`query.scope = None`): one `provider` scope whose options are the
///   provider ids, plus the current-model line. This is exactly the card
///   [`crate::feishu::card::picker::build_model_surface_cards`] renders today.
/// * Drilled (`query.scope = Some("provider")`, `query.selected = Some(id)`):
///   one `model` scope titled with the provider, whose options keep the
///   `provider/model` callback value and the model's declared variants. The
///   provider is already chosen, so the label stays the bare model id.
///
/// Any other drill-down selection falls back to the root page — a stale
/// callback cannot leave the user on an unreachable page.
pub(crate) fn model_surface_from_providers(
    providers: &[ProviderModels],
    query: &ModelSurfaceQuery<'_>,
) -> ModelSurface {
    if let (Some("provider"), Some(provider)) = (query.scope, query.selected) {
        let models = providers
            .iter()
            .find(|p| p.provider == provider)
            .map(|p| p.models.as_slice())
            .unwrap_or_default();
        let options: Vec<ModelOption> = models
            .iter()
            .map(|model| ModelOption {
                id: model.id.clone(),
                variants: model.variants.clone(),
                value: Some(format!("{provider}/{}", model.id)),
                ..ModelOption::default()
            })
            .collect();
        let intro = if options.is_empty() {
            "_(该 provider 没有可用模型)_"
        } else {
            "**选择 model**（下一条消息开始生效）："
        };
        return ModelSurface {
            // The model page never showed the current line (the provider page
            // does), so it is omitted here — the page's shape stays identical.
            current: None,
            scopes: vec![ModelScope {
                id: "model".into(),
                title: provider.to_string(),
                changeable: ChangeScope::ThisTurn,
                pick: crate::backend::types::PickKind::Model,
                options,
                note: None,
                free_text: None,
                intro: Some(intro.to_string()),
            }],
        };
    }
    let options: Vec<ModelOption> = providers
        .iter()
        .map(|p| ModelOption::new(p.provider.clone()))
        .collect();
    let intro = if options.is_empty() {
        "_(没有可用模型)_".to_string()
    } else {
        format!("**选择 provider**（共 {} 个）：", options.len())
    };
    ModelSurface {
        current: query.current.clone(),
        scopes: vec![ModelScope {
            id: "provider".into(),
            title: "选择模型".into(),
            changeable: ChangeScope::ThisTurn,
            // Navigation, not a selection: the pick opens this provider's
            // models. Codex's `provider` scope is the opposite (issue #910), so
            // the surface states it instead of letting the name decide.
            pick: crate::backend::types::PickKind::DrillDown,
            options,
            note: None,
            free_text: None,
            intro: Some(intro),
        }],
    }
}
