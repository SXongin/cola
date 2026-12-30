//! The ACP Agent Client: one lazily spawned, initialized ACP v1 agent process
//! shared by the client's Sessions (ADR-0147).
//!
//! This slice owns the process lifecycle, the `initialize` negotiation,
//! diagnostics/restart, `session/new`, text Turn streaming, the Session
//! surfaces (`list`/`set_title`/`delete`/`close`), restore after an ACP
//! process or cola restart (#1591), the host fs/terminal callbacks (#1592),
//! and agent permission requests with their ordered options (#1594).
//! Session-keyed operations
//! and pending requests stay bound to their process generation; the ACP
//! `sessionId` is the durable identity used for restore and `session/list`.
//! Control waits are timeout-bounded; a timed-out Turn gets a bounded cancel
//! grace, after which its session is abandoned without disturbing shared turns.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::backend::lifecycle::{
    AttachOutcome, Capability, ClientReport, ClientState, EnsureAttached, RestartOutcome, RestartPlan,
    ServerLifecycle,
};
use crate::backend::types::{
    AgentCapabilities, AgentInfo, CreateSessionInput, FormAnswer, ModelInfo, ModelSurface, ModelSurfaceQuery,
    PermissionRequest, PromptFile, ProviderModels, QuestionRequest, Session, SessionCapabilities,
    SessionInfo, SessionList, SessionListInfo, SessionListQuery, SessionStatus, SessionTime, ThreadSettings,
    ThreadSettingsPatch,
};
use crate::backend::{
    Backend, BackendDirectory, ChildAgentMode, MessageError, PendingRequestRecovery, PlanMode, PromptSkill,
    QuestionMode, SessionTranscript, SkillInfo, SteerOutcome, TurnDiff, UsageMode,
};
use crate::bridge::tasks::TasksHandle;
use crate::config::AcpConfig;
use crate::error::{BridgeError, Result as BridgeResult};

use super::error::{ACP_PROTOCOL_VERSION, AcpError, Result};
use super::host::{AcpHost, connection_nonce};
use super::listed::{SESSION_LIST_PAGE_CAP, WireListedSession, WireListedSessions};
use super::session::{
    AcpSessionStore, CancelState, ListedAcpSession, PromptTimeoutOutcome, abandoned_session_error,
};
use super::transport::{AcpProcess, AcpRequest, DEFAULT_REQUEST_TIMEOUT, NotificationHandler, WaitStep};

/// How long `initialize` may take before the spawned agent is called wedged.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one `session/prompt` Turn may run before cola marks it failed.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Per-client request budgets: short control RPCs, long streaming Turns and
/// the bounded cancel grace a timed-out Turn gets before its session is abandoned.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AcpTimeouts {
    pub(crate) request: Duration,
    pub(crate) prompt: Duration,
    pub(crate) cancel_grace: Duration,
}

impl Default for AcpTimeouts {
    fn default() -> Self {
        Self {
            request: DEFAULT_REQUEST_TIMEOUT,
            prompt: PROMPT_TIMEOUT,
            cancel_grace: Duration::from_secs(5),
        }
    }
}

/// One initialized agent process and the identity it reported.
pub(crate) struct AttachedAgent {
    pub(super) process: Arc<AcpProcess>,
    pub(crate) initialize: AcpInitialize,
    pub(crate) generation: u64,
    pub(super) host: Arc<AcpHost>,
    cleanup: tokio::task::JoinHandle<()>,
}

impl AttachedAgent {
    async fn shutdown(self) {
        self.cleanup.abort();
        self.host.shutdown().await;
        self.process.shutdown().await;
    }
}

/// How the agent identified itself during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AcpAgentInfo {
    pub name: String,
    pub title: Option<String>,
    pub version: String,
}

impl AcpAgentInfo {
    pub(crate) fn display_name(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.name)
    }
}

/// The negotiated initialization facts kept for diagnostics and later slices.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AcpInitialize {
    pub protocol_version: u32,
    pub agent_info: Option<AcpAgentInfo>,
    pub agent_capabilities: Value,
    pub auth_methods: Vec<Value>,
}

/// The optional Session methods the agent advertised in `initialize`.
#[derive(Debug, Clone, Copy, Default)]
struct AcpSessionSurfaces {
    list: bool,
    resume: bool,
    close: bool,
    delete: bool,
    title: bool,
    load_session: bool,
}

fn session_capability_advertised(capabilities: &Value, key: &str) -> bool {
    matches!(
        capabilities
            .get("sessionCapabilities")
            .and_then(|caps| caps.get(key)),
        Some(Value::Bool(true)) | Some(Value::Object(_))
    )
}

impl AcpInitialize {
    fn agent_label(&self) -> String {
        match &self.agent_info {
            Some(info) => format!("{} {}", info.display_name(), info.version),
            None => "unknown agent".to_string(),
        }
    }

    fn session_surfaces(&self) -> AcpSessionSurfaces {
        AcpSessionSurfaces {
            list: session_capability_advertised(&self.agent_capabilities, "list"),
            resume: session_capability_advertised(&self.agent_capabilities, "resume"),
            close: session_capability_advertised(&self.agent_capabilities, "close"),
            delete: session_capability_advertised(&self.agent_capabilities, "delete"),
            title: session_capability_advertised(&self.agent_capabilities, "title"),
            load_session: self
                .agent_capabilities
                .get("loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// The active `kind = "acp"` Agent Client.
pub(crate) struct AcpClient {
    settings: AcpConfig,
    pub(super) attached: Arc<tokio::sync::Mutex<Option<AttachedAgent>>>,
    sessions: Arc<AcpSessionStore>,
    session_locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    authored: Arc<crate::codex::Authorship>,
    timeouts: AcpTimeouts,
    next_generation: AtomicU64,
    connection_nonce: String,
    pass: tokio::sync::Mutex<()>,
    detaching: tokio::sync::watch::Sender<bool>,
    _detaching_keepalive: tokio::sync::watch::Receiver<bool>,
    tasks: TasksHandle,
}

impl AcpClient {
    pub(crate) fn new(settings: AcpConfig) -> Self {
        Self::with_authorship(settings, crate::codex::Authorship::in_memory())
    }

    pub(crate) fn with_authorship(settings: AcpConfig, authored: Arc<crate::codex::Authorship>) -> Self {
        Self::with_store(settings, authored, Arc::new(AcpSessionStore::new()))
    }

    pub(crate) fn with_sessions_file(
        settings: AcpConfig,
        authored: Arc<crate::codex::Authorship>,
        path: PathBuf,
        client_id: &str,
    ) -> anyhow::Result<Self> {
        let store = Arc::new(AcpSessionStore::open(path, client_id)?);
        Ok(Self::with_store(settings, authored, store))
    }

    fn with_store(
        settings: AcpConfig,
        authored: Arc<crate::codex::Authorship>,
        sessions: Arc<AcpSessionStore>,
    ) -> Self {
        let (detaching, detaching_keepalive) = tokio::sync::watch::channel(false);
        Self {
            settings,
            attached: Arc::new(tokio::sync::Mutex::new(None)),
            sessions,
            session_locks: std::sync::Mutex::new(HashMap::new()),
            authored,
            timeouts: AcpTimeouts::default(),
            next_generation: AtomicU64::new(0),
            connection_nonce: connection_nonce(),
            pass: tokio::sync::Mutex::new(()),
            detaching,
            _detaching_keepalive: detaching_keepalive,
            tasks: TasksHandle::new(),
        }
    }

    pub(crate) fn with_timeouts(mut self, timeouts: AcpTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    pub(crate) fn session_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.session_locks
                .lock()
                .expect("acp session locks")
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn is_detaching(&self) -> bool {
        *self.detaching.borrow()
    }

    fn command_line(&self) -> String {
        self.settings.command_line()
    }

    /// The live generation's host when the agent process can still answer a
    /// permission; process death makes every pending permission unanswerable
    /// with a clear error instead of a false success.
    async fn answerable_permission_host(&self, request_id: &str) -> BridgeResult<Arc<AcpHost>> {
        let slot = self.attached.lock().await;
        let Some(attached) = slot.as_ref() else {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP agent process is not running; permission `{request_id}` is not answerable"
                ),
            });
        };
        if !attached.process.is_alive().await {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP agent process exited; pending permission `{request_id}` is no longer answerable"
                ),
            });
        }
        if !attached.host.owns_request_id(request_id) {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP permission request `{request_id}` belongs to an older connection generation and is no longer answerable"
                ),
            });
        }
        Ok(Arc::clone(&attached.host))
    }

    fn client_error(error: AcpError) -> BridgeError {
        BridgeError::Client {
            client: "acp",
            detail: error.to_string(),
        }
    }

    async fn spawn_and_initialize(&self) -> Result<AttachedAgent> {
        let command = self.command_line();
        let generation = self.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let sessions = Arc::clone(&self.sessions);
        let notifications: NotificationHandler =
            Arc::new(move |params| sessions.apply_update(generation, &params));
        let host = Arc::new(AcpHost::with_nonce(
            Arc::clone(&self.sessions),
            generation,
            &self.connection_nonce,
        ));
        let requests = super::host::request_handler(Arc::clone(&host));
        let process = AcpProcess::spawn(&self.settings, notifications, requests).await?;
        let mut detach_rx = self.detaching.subscribe();
        if *detach_rx.borrow() {
            host.shutdown().await;
            process.shutdown().await;
            return Err(AcpError::Initialize {
                command,
                version: ACP_PROTOCOL_VERSION,
                detail: "client detached before initialize".to_string(),
            });
        }
        let response = {
            let params = initialize_params();
            let initialize = process.request("initialize", params);
            tokio::pin!(initialize);
            let initialized = tokio::time::timeout(INITIALIZE_TIMEOUT, &mut initialize);
            tokio::pin!(initialized);
            tokio::select! {
                biased;
                _ = detach_rx.changed() => {
                    host.shutdown().await;
                    process.shutdown().await;
                    return Err(AcpError::Initialize {
                        command,
                        version: ACP_PROTOCOL_VERSION,
                        detail: "client detached while initializing".to_string(),
                    });
                }
                result = &mut initialized => match result {
                    Err(_) => {
                        host.shutdown().await;
                        process.shutdown().await;
                        return Err(AcpError::Initialize {
                            command,
                            version: ACP_PROTOCOL_VERSION,
                            detail: format!("initialize did not answer within {INITIALIZE_TIMEOUT:?}"),
                        });
                    }
                    Ok(Err(error)) => {
                        host.shutdown().await;
                        process.shutdown().await;
                        return Err(AcpError::initialize_failure(&command, error));
                    }
                    Ok(Ok(response)) => response,
                },
            }
        };
        match parse_initialize(&command, response) {
            Ok(initialize) => {
                let cleanup_host = Arc::clone(&host);
                let watcher = process.close_watcher();
                let cleanup = tokio::spawn(async move {
                    watcher.wait_closed().await;
                    cleanup_host.shutdown().await;
                });
                Ok(AttachedAgent {
                    process,
                    initialize,
                    generation,
                    host,
                    cleanup,
                })
            }
            Err(error) => {
                host.shutdown().await;
                process.shutdown().await;
                Err(error)
            }
        }
    }

    async fn report(&self) -> ClientReport {
        let resolved = resolve_command(&self.settings.command, &self.settings.env);
        let slot = self.attached.lock().await;
        let attached = match slot.as_ref() {
            Some(attached) if attached.process.is_alive().await => Some(attached),
            _ => None,
        };
        let (state, detail, version, capabilities, runtime_binary, surface_source) = match attached {
            Some(attached) => {
                let init = &attached.initialize;
                let version = init.agent_info.as_ref().map(|info| info.version.clone());
                let detail = format!(
                    "{} initialized (ACP protocolVersion {})",
                    init.agent_label(),
                    init.protocol_version
                );
                let capabilities = vec![
                    Capability {
                        name: "protocol".to_string(),
                        value: init.protocol_version.to_string(),
                    },
                    Capability {
                        name: "agent".to_string(),
                        value: init.agent_label(),
                    },
                ];
                (
                    ClientState::Attached,
                    detail,
                    version,
                    capabilities,
                    resolved.as_ref().map(|path| path.display().to_string()),
                    Some(format!("ACP protocolVersion {}", init.protocol_version)),
                )
            }
            None => (
                ClientState::Absent,
                "ACP agent is not running (lazy start on first demand)".to_string(),
                None,
                Vec::new(),
                None,
                None,
            ),
        };
        ClientReport {
            endpoint: self.settings.endpoint(),
            state,
            detail,
            runtime_binary,
            version,
            platform: None,
            surface_source,
            capabilities,
            user_clients: Vec::new(),
            client_binary: resolved.map(|path| path.display().to_string()),
        }
    }

    fn ensure_session_known(&self, session_id: &str) -> BridgeResult<()> {
        if self.sessions.is_abandoned(session_id) {
            return Err(abandoned_session_error(session_id));
        }
        if let Some(detail) = self.sessions.lost_detail(session_id) {
            return Err(BridgeError::SessionLost {
                session_id: session_id.to_string(),
                detail,
            });
        }
        if !self.sessions.contains(session_id) {
            return Err(BridgeError::SessionNotFound(session_id.to_string()));
        }
        Ok(())
    }

    /// Ensure a known Session is attached to the live agent process. Across a
    /// process respawn or cola restart it resumes with `session/resume` when
    /// advertised, else replays via `session/load`; an agent advertising
    /// neither yields the typed lost-session failure carrying the `/new`
    /// remedy. The stored ACP `sessionId` is the durable identity contract.
    async fn ensure_session_live(&self, session_id: &str) -> BridgeResult<(Arc<AcpProcess>, u64)> {
        self.ensure_session_known(session_id)?;
        let session_generation = self.sessions.generation(session_id).unwrap_or(0);
        let known = {
            let slot = self.attached.lock().await;
            match slot.as_ref() {
                Some(attached) => {
                    let alive = attached.process.is_alive().await;
                    if session_generation != 0 && attached.generation == session_generation && alive {
                        return Ok((Arc::clone(&attached.process), attached.generation));
                    }
                    let surfaces = attached.initialize.session_surfaces();
                    if alive
                        && !surfaces.resume
                        && !surfaces.load_session
                        && !self.sessions.is_restored(session_id)
                        && self.sessions.route_matches(session_id, attached.generation)
                    {
                        let generation = attached.generation;
                        self.sessions.bind_resumed(session_id, generation);
                        return Ok((Arc::clone(&attached.process), generation));
                    }
                    Some((surfaces, alive, attached.generation))
                }
                None => None,
            }
        };
        if let Some((surfaces, alive, attached_generation)) = known
            && !surfaces.resume
            && !surfaces.load_session
        {
            let cause = if !alive {
                "process exited"
            } else if session_generation == 0 {
                "is not active on the process"
            } else if attached_generation != session_generation {
                "process restarted"
            } else {
                "is not running"
            };
            return Err(lost_no_restore_error(session_id, cause));
        }
        let (process, generation, initialize) = self.attached_with_initialize().await?;
        let surfaces = initialize.session_surfaces();
        if !surfaces.resume && !surfaces.load_session {
            return Err(lost_no_restore_error(session_id, "is not running"));
        }
        let Some((wire_id, cwd)) = self.sessions.identity(session_id) else {
            return Err(BridgeError::SessionNotFound(session_id.to_string()));
        };
        let restore_params = json!({ "sessionId": wire_id, "cwd": cwd, "mcpServers": [] });
        if surfaces.resume {
            process
                .request_with_timeout("session/resume", restore_params, self.timeouts.request)
                .await
                .map_err(|error| lost_restore_error(session_id, format!("session/resume failed: {error}")))?;
            self.sessions.bind_resumed(session_id, generation);
        } else {
            self.sessions.begin_load(session_id, generation);
            if let Err(error) = process
                .request_with_timeout("session/load", restore_params, self.timeouts.request)
                .await
            {
                self.sessions.fail_load(session_id, generation);
                return Err(lost_restore_error(
                    session_id,
                    format!("session/load failed: {error}"),
                ));
            }
        }
        Ok((process, generation))
    }

    async fn fetch_wire_listed_rows(
        &self,
        process: &AcpProcess,
    ) -> BridgeResult<(Vec<WireListedSession>, bool)> {
        let mut wire_rows = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        let mut pages = 0usize;
        let mut truncated = false;
        loop {
            let params = match cursor.as_deref() {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = process
                .request_with_timeout("session/list", params, self.timeouts.request)
                .await
                .map_err(Self::client_error)?;
            let page: WireListedSessions = serde_json::from_value(result)
                .map_err(|error| unsupported(&format!("ACP session/list result is malformed: {error}")))?;
            for raw in page.sessions {
                if raw.session_id.is_empty() {
                    return Err(unsupported("ACP session/list row carries an empty sessionId"));
                }
                wire_rows.push(raw);
            }
            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(unsupported("ACP session/list repeated a pagination cursor"));
                    }
                    pages += 1;
                    if pages >= SESSION_LIST_PAGE_CAP {
                        truncated = true;
                        break;
                    }
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok((wire_rows, truncated))
    }

    async fn compensate_orphan_session(
        &self,
        process: &Arc<AcpProcess>,
        initialize: &AcpInitialize,
        wire_session_id: &str,
    ) -> Option<String> {
        if !initialize.session_surfaces().delete {
            return Some(format!(
                "orphan ACP session `{wire_session_id}` remains because the agent does not advertise \
                 sessionCapabilities.delete"
            ));
        }
        match process
            .request_with_timeout(
                "session/delete",
                json!({ "sessionId": wire_session_id }),
                self.timeouts.request,
            )
            .await
        {
            Ok(_) => None,
            Err(AcpError::Rpc {
                code: Some(-32002), ..
            }) => None,
            Err(error) => Some(format!(
                "orphan ACP session `{wire_session_id}` could not be deleted: {error}"
            )),
        }
    }

    pub(crate) fn cancel_snapshot(&self, session_id: &str) -> Option<CancelState> {
        self.sessions.cancel_state(session_id)
    }

    /// Cancel only if the snapshot's generation and active turn are still the
    /// Session's current ones. Serialized with prompt lifecycle so a delayed
    /// stop can never cancel a later turn that started after its snapshot.
    pub(crate) async fn cancel_if_current(
        &self,
        session_id: &str,
        snapshot: CancelState,
    ) -> BridgeResult<()> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        if self.sessions.is_abandoned(session_id) {
            return Err(abandoned_session_error(session_id));
        }
        let current_generation = self.sessions.generation(session_id);
        if current_generation.is_some_and(|current| current != snapshot.generation) {
            return Err(lost_session_error(session_id, "process restarted"));
        }
        if !self
            .sessions
            .turn_matches(session_id, snapshot.generation, snapshot.active_turn)
        {
            return Ok(());
        }
        let (process, host) = {
            let slot = self.attached.lock().await;
            let Some(attached) = slot.as_ref() else {
                return Err(lost_session_error(session_id, "is not running"));
            };
            if attached.generation != snapshot.generation {
                return Err(lost_session_error(session_id, "process restarted"));
            }
            if !attached.process.is_alive().await {
                return Err(lost_session_error(session_id, "process exited"));
            }
            (Arc::clone(&attached.process), Arc::clone(&attached.host))
        };
        host.cancel_session_permissions(session_id).await?;
        if snapshot.active_turn.is_none() {
            return Ok(());
        }
        process
            .notify(
                "session/cancel",
                json!({ "sessionId": &snapshot.wire_id }),
                self.timeouts.request,
            )
            .await
            .map_err(Self::client_error)?;
        if let Some(turn_id) = snapshot.active_turn {
            self.sessions
                .mark_turn_cancelled(session_id, snapshot.generation, turn_id);
        }
        Ok(())
    }

    /// Ensure the shared agent process is attached and alive, spawning a fresh
    /// one on demand (ADR-0147 decision 3), and return it with its generation.
    async fn attached_for_operation(&self) -> BridgeResult<(Arc<AcpProcess>, u64)> {
        let busy = || false;
        let outcome = self
            .ensure_attached(EnsureAttached {
                allow_spawn: true,
                heal_when_busy: false,
                busy: &busy,
                boot: false,
            })
            .await?;
        if !matches!(outcome, AttachOutcome::Attached) {
            return Err(unsupported("ACP agent is not attached"));
        }
        let slot = self.attached.lock().await;
        let attached = slot
            .as_ref()
            .ok_or_else(|| unsupported("ACP agent is not attached"))?;
        if !attached.process.is_alive().await {
            return Err(unsupported("ACP agent process is not running"));
        }
        Ok((Arc::clone(&attached.process), attached.generation))
    }

    async fn attached_with_initialize(&self) -> BridgeResult<(Arc<AcpProcess>, u64, AcpInitialize)> {
        let (process, generation) = self.attached_for_operation().await?;
        let slot = self.attached.lock().await;
        let initialize = slot
            .as_ref()
            .filter(|attached| attached.generation == generation)
            .map(|attached| attached.initialize.clone())
            .ok_or_else(|| unsupported("ACP agent is not attached"))?;
        Ok((process, generation, initialize))
    }
}

async fn close_idle_session_owned(
    attached: Arc<tokio::sync::Mutex<Option<AttachedAgent>>>,
    sessions: Arc<AcpSessionStore>,
    session_lock: Arc<tokio::sync::Mutex<()>>,
    session_id: String,
    timeouts: AcpTimeouts,
) -> BridgeResult<bool> {
    let _operation = session_lock.lock().await;
    let (process, host, generation, wire_session_id) = {
        let slot = attached.lock().await;
        let Some(attached) = slot.as_ref() else {
            return Ok(false);
        };
        if !attached.initialize.session_surfaces().close {
            return Ok(false);
        }
        if !attached.process.is_alive().await {
            return Ok(false);
        }
        let Some(wire_session_id) = sessions.closeable_wire(&session_id, attached.generation) else {
            return Ok(false);
        };
        (
            Arc::clone(&attached.process),
            Arc::clone(&attached.host),
            attached.generation,
            wire_session_id,
        )
    };
    host.cancel_session_permissions(&session_id).await?;
    match request_classified(
        &process,
        "session/close",
        json!({ "sessionId": wire_session_id }),
        timeouts.request,
    )
    .await
    {
        Ok(_) => {}
        Err(RpcFailure::NotSent(error)) => return Err(AcpClient::client_error(error)),
        Err(RpcFailure::Ambiguous(AcpError::Rpc {
            code: Some(-32002), ..
        })) => {}
        Err(RpcFailure::Ambiguous(error)) => {
            if let Err(cancel_error) = host.cancel_session_permissions(&session_id).await {
                tracing::warn!(
                    session = %session_id,
                    "ACP permission cancel during ambiguous close failed: {cancel_error}"
                );
            }
            let detail = format!("session/close outcome is unknown: {error}");
            let persisted = sessions.mark_lost(&session_id, &detail);
            let bridge = AcpClient::client_error(error);
            let note = match persisted {
                Ok(()) => "the session was marked lost because the close outcome is unknown".to_string(),
                Err(persist) => format!(
                    "the session was marked lost in memory because the close outcome is unknown, \
                     but persisting the lost marker failed: {persist}"
                ),
            };
            return Err(with_note(bridge, &note));
        }
    }
    if let Err(cancel_error) = host.cancel_session_permissions(&session_id).await {
        tracing::warn!(
            session = %session_id,
            "ACP permission cancel after close failed: {cancel_error}"
        );
    }
    sessions.mark_detached(&session_id, generation);
    Ok(true)
}

/// The `initialize` request cola sends: v1, its client identity, and only the
/// client capabilities this build actually handles. ACP treats every omitted
/// capability as unsupported; later slices extend this declaration only with
/// their handlers (ADR-0147 decision 4).
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientCapabilities": client_capabilities(),
        "clientInfo": {
            "name": "cola",
            "title": "cola",
            "version": crate::version::release_version(),
        },
    })
}

/// Only what this build handles is advertised; see ADR-0147's `## Update
/// (2026-12-30, ticket #1593)` (following #1602's staged foundation and
/// #1592's fs/terminal slice) for the per-ticket capability declaration.
pub(crate) fn client_capabilities() -> Value {
    json!({
        "fs": {
            "readTextFile": true,
            "writeTextFile": true,
        },
        "terminal": true,
        "plan": {},
        "session": {
            "compaction": {},
        },
    })
}

fn acp_capabilities() -> AgentCapabilities {
    AgentCapabilities {
        background_runs: false,
        child_agents: ChildAgentMode::None,
        child_evidence: false,
        plan: PlanMode::TurnPlan,
        compaction: true,
        usage: UsageMode::None,
        questions: QuestionMode::None,
        modes: false,
        diffs: false,
        mcp: false,
    }
}

fn parse_initialize(command: &str, value: Value) -> Result<AcpInitialize> {
    let object = value.as_object().ok_or_else(|| AcpError::Initialize {
        command: command.to_string(),
        version: ACP_PROTOCOL_VERSION,
        detail: "initialize result is not a JSON object".to_string(),
    })?;
    let protocol_version = object
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| AcpError::Initialize {
            command: command.to_string(),
            version: ACP_PROTOCOL_VERSION,
            detail: "initialize result carries no numeric protocolVersion".to_string(),
        })?;
    if protocol_version != u64::from(ACP_PROTOCOL_VERSION) {
        return Err(AcpError::VersionMismatch {
            command: command.to_string(),
            expected: ACP_PROTOCOL_VERSION,
            got: protocol_version.min(u32::MAX as u64) as u32,
        });
    }
    let agent_info = match object.get("agentInfo") {
        None | Some(Value::Null) => None,
        Some(value) => Some(parse_agent_info(command, value)?),
    };
    Ok(AcpInitialize {
        protocol_version: ACP_PROTOCOL_VERSION,
        agent_info,
        agent_capabilities: object
            .get("agentCapabilities")
            .cloned()
            .unwrap_or_else(|| json!({})),
        auth_methods: object
            .get("authMethods")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    })
}

fn parse_agent_info(command: &str, value: &Value) -> Result<AcpAgentInfo> {
    let object = value.as_object().ok_or_else(|| AcpError::Initialize {
        command: command.to_string(),
        version: ACP_PROTOCOL_VERSION,
        detail: "initialize agentInfo is not a JSON object".to_string(),
    })?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AcpError::Initialize {
            command: command.to_string(),
            version: ACP_PROTOCOL_VERSION,
            detail: "initialize agentInfo carries no name".to_string(),
        })?
        .to_string();
    let version = object
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(AcpAgentInfo {
        name,
        title: object.get("title").and_then(Value::as_str).map(str::to_string),
        version,
    })
}

/// Resolve a configured command the way a spawn will: a path is checked as-is,
/// a bare name is searched on the effective `PATH` (the configured `env`
/// override, else the ambient environment). Windows `PATHEXT` follows the same
/// effective-environment rule.
pub(crate) fn resolve_command(command: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if command.trim().is_empty() {
        return None;
    }
    let candidate = Path::new(command);
    if candidate.is_absolute() || command.contains('/') || command.contains('\\') {
        return crate::update::is_executable_file(candidate).then(|| candidate.to_path_buf());
    }
    let path = effective_env(env, "PATH")?;
    let pathext = effective_env(env, "PATHEXT");
    for directory in std::env::split_paths(&path) {
        if let Some(found) = executable_in_dir(&directory, command, pathext.as_deref()) {
            return Some(found);
        }
    }
    None
}

fn effective_env(env: &BTreeMap<String, String>, key: &str) -> Option<OsString> {
    let configured = if cfg!(windows) {
        env.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| OsString::from(value))
    } else {
        env.get(key).map(OsString::from)
    };
    configured.or_else(|| std::env::var_os(key))
}

fn executable_in_dir(directory: &Path, command: &str, pathext: Option<&OsStr>) -> Option<PathBuf> {
    let direct = directory.join(command);
    if crate::update::is_executable_file(&direct) {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        let extensions = pathext
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
        for extension in extensions.split(';') {
            let extension = extension.trim_start_matches('.').trim();
            if extension.is_empty() {
                continue;
            }
            let candidate = directory.join(format!("{command}.{extension}"));
            if crate::update::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = pathext;
    None
}

/// One resolved launch invocation: a direct executable or a Windows batch
/// script wrapped through the command interpreter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProcessInvocation {
    Direct { program: PathBuf, args: Vec<String> },
    WindowsBatch(WindowsBatchInvocation),
}

/// The Windows `cmd.exe` invocation for one `.cmd`/`.bat` agent script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WindowsBatchInvocation {
    pub(crate) program: OsString,
    pub(crate) flags: Vec<&'static str>,
    pub(crate) command_line: String,
}

pub(crate) fn process_invocation(
    resolved: &Path,
    settings: &AcpConfig,
) -> std::result::Result<ProcessInvocation, String> {
    if cfg!(windows) && is_windows_batch_script(resolved) {
        return batch_invocation(resolved, &settings.args, &settings.env)
            .map(ProcessInvocation::WindowsBatch);
    }
    Ok(ProcessInvocation::Direct {
        program: resolved.to_path_buf(),
        args: settings.args.clone(),
    })
}

fn is_windows_batch_script(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str).is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    })
}

/// Build the `cmd.exe` invocation for a batch script. The command line mirrors
/// Rust std's batch-file escaping: an outer quote around the script plus each
/// argument, `%` neutralized with the `%cd:~,%` no-op, and embedded quotes
/// doubled behind their backslash run.
pub(crate) fn batch_invocation(
    script: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> std::result::Result<WindowsBatchInvocation, String> {
    let script = script.to_string_lossy();
    if script.contains('"') || script.ends_with('\\') {
        return Err("a Windows batch script path may not contain `\"` or end with `\\`".to_string());
    }
    let mut command_line = String::from("\"\"");
    command_line.push_str(&script);
    command_line.push('"');
    for arg in args {
        if arg.contains(['\r', '\n', '\0']) {
            return Err("a Windows batch argument may not contain CR, LF or NUL".to_string());
        }
        command_line.push(' ');
        append_bat_arg(&mut command_line, arg);
    }
    command_line.push('"');
    Ok(WindowsBatchInvocation {
        program: batch_interpreter(env),
        flags: vec!["/e:ON", "/v:OFF", "/d", "/c"],
        command_line,
    })
}

fn batch_interpreter(env: &BTreeMap<String, String>) -> OsString {
    let Some(raw) = effective_env(env, "COMSPEC") else {
        return OsString::from("cmd.exe");
    };
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(trimmed);
    if unquoted.is_empty() {
        OsString::from("cmd.exe")
    } else {
        OsString::from(unquoted)
    }
}

fn append_bat_arg(out: &mut String, arg: &str) {
    let mut quote = arg.is_empty() || arg.ends_with('\\');
    const UNQUOTED: &str = r"#$*+-./:?@\_";
    for ch in arg.chars() {
        if (ch.is_ascii() && !(ch.is_ascii_alphanumeric() || UNQUOTED.contains(ch))) || ch.is_control() {
            quote = true;
        }
    }
    if quote {
        out.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                out.push('"');
            } else if ch == '%' || ch == '\r' {
                out.push_str("%%cd:~,");
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    if quote {
        for _ in 0..backslashes {
            out.push('\\');
        }
        out.push('"');
    }
}

#[async_trait]
impl ServerLifecycle for AcpClient {
    async fn ensure_attached(&self, request: EnsureAttached<'_>) -> BridgeResult<AttachOutcome> {
        let _pass = self.pass.lock().await;
        // Serverless at boot: the first demand (or doctor's explicit probe)
        // starts the one process; boot never does.
        if request.boot || self.is_detaching() {
            return Ok(AttachOutcome::Serverless);
        }
        {
            let mut slot = self.attached.lock().await;
            if let Some(attached) = slot.as_ref()
                && attached.process.is_alive().await
            {
                return Ok(AttachOutcome::Attached);
            }
            if let Some(dead) = slot.take() {
                dead.shutdown().await;
            }
        }
        let want_spawn = request.allow_spawn || (request.heal_when_busy && (request.busy)());
        if !want_spawn {
            return Ok(AttachOutcome::Serverless);
        }
        let attached = match self.spawn_and_initialize().await {
            Ok(attached) => attached,
            Err(_) if self.is_detaching() => return Ok(AttachOutcome::Serverless),
            Err(error) => return Err(Self::client_error(error)),
        };
        if self.is_detaching() {
            attached.shutdown().await;
            return Ok(AttachOutcome::Serverless);
        }
        *self.attached.lock().await = Some(attached);
        Ok(AttachOutcome::Attached)
    }

    async fn client_report(&self) -> Option<ClientReport> {
        Some(self.report().await)
    }

    async fn restart_plan(&self) -> BridgeResult<RestartPlan> {
        let slot = self.attached.lock().await;
        let alive = match slot.as_ref() {
            Some(attached) => attached.process.is_alive().await,
            None => false,
        };
        Ok(if alive {
            RestartPlan::Restartable
        } else {
            RestartPlan::NoServer { may_start: true }
        })
    }

    async fn restart_server(&self) -> BridgeResult<RestartOutcome> {
        let _pass = self.pass.lock().await;
        if self.is_detaching() {
            return Ok(RestartOutcome::NoServer);
        }
        let previous = {
            let mut slot = self.attached.lock().await;
            let Some(attached) = slot.as_ref() else {
                return Ok(RestartOutcome::NoServer);
            };
            if !attached.process.is_alive().await {
                if let Some(dead) = slot.take() {
                    dead.shutdown().await;
                }
                return Ok(RestartOutcome::NoServer);
            }
            slot.take()
        };
        if let Some(previous) = previous {
            previous.shutdown().await;
        }
        let fresh = match self.spawn_and_initialize().await {
            Ok(fresh) => fresh,
            Err(_) if self.is_detaching() => return Ok(RestartOutcome::NoServer),
            Err(error) => return Err(Self::client_error(error)),
        };
        if self.is_detaching() {
            fresh.shutdown().await;
            return Ok(RestartOutcome::NoServer);
        }
        *self.attached.lock().await = Some(fresh);
        Ok(RestartOutcome::Restarted)
    }

    async fn detach(&self, budget: Duration) {
        self.detaching.send_replace(true);
        let _ = tokio::time::timeout(budget, async {
            let _pass = self.pass.lock().await;
            let attached = self.attached.lock().await.take();
            if let Some(attached) = attached {
                attached.shutdown().await;
            }
        })
        .await;
    }
}

struct PromptWaiter {
    pending: AcpRequest,
    store: Arc<AcpSessionStore>,
    session_lock: Arc<tokio::sync::Mutex<()>>,
    session: String,
    generation: u64,
    turn_id: u64,
    wire_session_id: String,
    process: Arc<AcpProcess>,
    host: Option<Arc<AcpHost>>,
    timeouts: AcpTimeouts,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
}

impl PromptWaiter {
    async fn run(mut self) {
        let deadline = tokio::time::Instant::now() + self.timeouts.prompt;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                self.timeout().await;
                return;
            }
            let step = tokio::select! {
                biased;
                changed = self.cancel_rx.changed() => match changed {
                    Ok(()) if *self.cancel_rx.borrow() => {
                        self.cancelled().await;
                        return;
                    }
                    Ok(()) => continue,
                    Err(_) => self.pending.wait_step(remaining).await,
                },
                step = self.pending.wait_step(remaining) => step,
            };
            match step {
                WaitStep::Finished(result) => {
                    self.finish(result).await;
                    return;
                }
                WaitStep::TimedOut => {
                    self.timeout().await;
                    return;
                }
            }
        }
    }

    async fn cancelled(self) {
        let PromptWaiter {
            mut pending,
            store,
            session_lock,
            session,
            generation,
            turn_id,
            timeouts,
            ..
        } = self;
        match pending.wait_step(timeouts.cancel_grace).await {
            WaitStep::Finished(result) => {
                if let Err(error) = &result {
                    tracing::debug!(
                        session = %session,
                        "cancelled ACP prompt settled after process loss: {error}"
                    );
                }
                drop(pending);
                let _operation = session_lock.lock().await;
                store.settle_cancelled_prompt(&session, generation, turn_id);
            }
            WaitStep::TimedOut => {
                tracing::warn!(
                    session = %session,
                    grace_ms = timeouts.cancel_grace.as_millis(),
                    "cancelled ACP prompt ignored cancel; abandoning the session"
                );
                drop(pending);
                let _operation = session_lock.lock().await;
                store.abandon_active_turn(&session, generation, turn_id);
            }
        }
    }

    async fn finish(self, result: Result<Value>) {
        let _operation = self.session_lock.lock().await;
        match result {
            Ok(value) => match super::session::parse_stop_reason(&value) {
                Ok(stop) => {
                    self.store
                        .complete_prompt(&self.session, self.generation, self.turn_id, stop);
                }
                Err(detail) => self.store.fail_prompt(
                    &self.session,
                    self.generation,
                    self.turn_id,
                    MessageError::unclassified(detail),
                ),
            },
            Err(error) => self.store.fail_prompt(
                &self.session,
                self.generation,
                self.turn_id,
                MessageError::unclassified(error.to_string()),
            ),
        }
    }

    async fn timeout(self) {
        let PromptWaiter {
            mut pending,
            store,
            session_lock,
            session,
            generation,
            turn_id,
            wire_session_id,
            process,
            host,
            timeouts,
            ..
        } = self;
        let timeout_error = pending.timeout_error(timeouts.prompt);
        let permissions_cancelled = match &host {
            Some(host) => match host.cancel_session_permissions(&session).await {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(
                        session = %session,
                        "ACP timed-out prompt permission cancel failed: {error}"
                    );
                    false
                }
            },
            None => true,
        };
        let outcome = {
            let _operation = session_lock.lock().await;
            let outcome = store.timeout_prompt(
                &session,
                generation,
                turn_id,
                MessageError::unclassified(timeout_error.to_string()),
            );
            if outcome == PromptTimeoutOutcome::MarkedTimeout
                && permissions_cancelled
                && let Err(error) = process
                    .notify(
                        "session/cancel",
                        json!({ "sessionId": &wire_session_id }),
                        timeouts.request,
                    )
                    .await
            {
                tracing::warn!(
                    session = %session,
                    "ACP timed-out prompt cancel failed: {error}"
                );
            }
            outcome
        };
        if outcome == PromptTimeoutOutcome::NotActive {
            drop(pending);
            return;
        }
        match pending.wait_step(timeouts.cancel_grace).await {
            WaitStep::Finished(result) => match result {
                Ok(_) => tracing::debug!(
                    session = %session,
                    "timed-out ACP prompt settled with a late response"
                ),
                Err(error) => tracing::debug!(
                    session = %session,
                    "timed-out ACP prompt settled after process loss: {error}"
                ),
            },
            WaitStep::TimedOut => {
                tracing::warn!(
                    session = %session,
                    grace_ms = timeouts.cancel_grace.as_millis(),
                    "timed-out ACP prompt ignored cancel; abandoning the session"
                );
                drop(pending);
                let _operation = session_lock.lock().await;
                store.abandon_active_turn(&session, generation, turn_id);
                return;
            }
        }
        drop(pending);
        let _operation = session_lock.lock().await;
        store.settle_timed_out_prompt(&session, generation, turn_id);
    }
}

fn unsupported(detail: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: detail.to_string(),
    }
}

fn lost_session_error(session_id: &str, cause: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!("ACP agent {cause}; session `{session_id}` was lost and must be started again"),
    }
}

fn with_note(error: BridgeError, note: &str) -> BridgeError {
    match error {
        BridgeError::Client { client, detail } => BridgeError::Client {
            client,
            detail: format!("{detail}; {note}"),
        },
        other => other,
    }
}

enum RpcFailure {
    /// The request was refused before it entered the outgoing queue.
    NotSent(AcpError),
    /// The request may have reached the agent before the error or timeout.
    Ambiguous(AcpError),
}

async fn request_classified(
    process: &AcpProcess,
    method: &str,
    params: Value,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    let started = tokio::time::Instant::now();
    let mut request = match process.start_request(method, params, timeout).await {
        Ok(request) => request,
        Err(error) => return Err(RpcFailure::NotSent(error)),
    };
    let remaining = timeout.saturating_sub(started.elapsed());
    match request.wait_step(remaining).await {
        WaitStep::Finished(Ok(value)) => Ok(value),
        WaitStep::Finished(Err(error)) => Err(RpcFailure::Ambiguous(error)),
        WaitStep::TimedOut => {
            let error = request.timeout_error(timeout);
            drop(request);
            Err(RpcFailure::Ambiguous(error))
        }
    }
}

fn lost_no_restore_error(session_id: &str, cause: &str) -> BridgeError {
    BridgeError::SessionLost {
        session_id: session_id.to_string(),
        detail: format!("the ACP agent {cause} and advertises neither session/resume nor session/load"),
    }
}

fn lost_restore_error(session_id: &str, detail: String) -> BridgeError {
    BridgeError::SessionLost {
        session_id: session_id.to_string(),
        detail: format!("the ACP agent could not restore it ({detail})"),
    }
}

#[async_trait]
impl Backend for AcpClient {
    fn capabilities(&self) -> AgentCapabilities {
        acp_capabilities()
    }

    fn client_name(&self) -> &'static str {
        "ACP Agent"
    }

    fn client_kind(&self) -> crate::config::ClientKind {
        crate::config::ClientKind::Acp
    }

    fn start_hint(&self) -> &'static str {
        "检查 `[clients.<id>]` 的 `command`、`args` 和 `env`，并确认该 ACP Agent 可以手动启动。"
    }

    fn pending_request_recovery(&self) -> PendingRequestRecovery {
        PendingRequestRecovery::Reattach
    }

    /// Connection-scoped: a pending agent permission belongs to the process
    /// generation that received it. Reattaching the Session gives the agent
    /// its one chance to replay on resume/load; a respawn starts a fresh
    /// generation whose pending list is empty.
    async fn recover_pending_requests(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<bool> {
        self.ensure_session_live(session_id).await?;
        Ok(true)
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
        }
    }

    async fn create_session(&self, input: &CreateSessionInput) -> BridgeResult<Session> {
        if input.id.is_some() {
            return Err(unsupported(
                "ACP session/new assigns the session id; a caller-supplied session id is not supported",
            ));
        }
        let directory = input
            .location
            .as_ref()
            .map(|location| location.directory.as_str())
            .filter(|directory| !directory.is_empty());
        let cwd = absolute_directory(directory)?;
        let (process, generation, initialize) = self.attached_with_initialize().await?;
        let result = process
            .request_with_timeout(
                "session/new",
                json!({ "cwd": cwd, "mcpServers": [] }),
                self.timeouts.request,
            )
            .await
            .map_err(Self::client_error)?;
        let wire_session_id = parse_session_id(&result)?;
        let now = jiff::Timestamp::now().as_millisecond();
        let session_id = match self
            .sessions
            .insert(wire_session_id.clone(), cwd.clone(), generation, now)
        {
            Ok(session_id) => session_id,
            Err(error) => {
                let note = self
                    .compensate_orphan_session(&process, &initialize, &wire_session_id)
                    .await;
                return Err(match note {
                    Some(note) => with_note(error, &note),
                    None => error,
                });
            }
        };
        Ok(Session {
            id: session_id,
            project_id: None,
            agent: None,
            title: None,
            location: Some(json!({ "directory": cwd })),
            cost: None,
            time: Some(SessionTime {
                created: now,
                updated: now,
                archived: None,
            }),
        })
    }

    async fn list_sessions(&self, query: SessionListQuery) -> BridgeResult<SessionList> {
        let (process, generation, initialize) = self.attached_with_initialize().await?;
        if !initialize.session_surfaces().list {
            return Ok(SessionList::new(Vec::new(), false));
        }
        let (wire_rows, truncated) = self.fetch_wire_listed_rows(&process).await?;
        let mut rows = Vec::with_capacity(wire_rows.len());
        for raw in wire_rows {
            let WireListedSession {
                session_id,
                cwd,
                title,
                updated_at,
            } = raw;
            let updated_ms = updated_at
                .as_deref()
                .and_then(|raw| raw.parse::<jiff::Timestamp>().ok())
                .map(|timestamp| timestamp.as_millisecond());
            let neutral = self.sessions.upsert_listed(
                ListedAcpSession {
                    wire_id: session_id,
                    cwd,
                    title,
                    updated_ms,
                },
                generation,
            )?;
            let normalized = self
                .sessions
                .session_info(&neutral)
                .ok_or_else(|| BridgeError::SessionNotFound(neutral.clone()))?;
            let time = normalized.time.map(|time| SessionTime {
                created: time.updated,
                updated: time.updated,
                archived: None,
            });
            rows.push(SessionListInfo {
                id: neutral,
                title: normalized.title.unwrap_or_default(),
                directory: normalized.directory,
                parent_id: None,
                agent: None,
                model: None,
                time,
            });
        }
        Ok(query.apply_locally(SessionList::new(rows, truncated)))
    }

    async fn readiness_probe(&self) -> BridgeResult<()> {
        Ok(())
    }

    async fn update_session_title(&self, session_id: &str, title: &str) -> BridgeResult<()> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let _ = self.sessions.require_identity(session_id)?;
        let (process, _generation, initialize) = self.attached_with_initialize().await?;
        if !initialize.session_surfaces().title {
            return Err(unsupported(
                "ACP agent does not advertise sessionCapabilities.title; session/set_title is unsupported",
            ));
        }
        let (wire_session_id, _cwd) = self.sessions.require_identity(session_id)?;
        let result = match request_classified(
            &process,
            "session/set_title",
            json!({ "sessionId": wire_session_id, "title": title }),
            self.timeouts.request,
        )
        .await
        {
            Ok(result) => result,
            Err(RpcFailure::NotSent(error)) => return Err(Self::client_error(error)),
            Err(RpcFailure::Ambiguous(error)) => return Err(Self::client_error(error)),
        };
        let stored = result.get("title").and_then(Value::as_str).unwrap_or(title);
        let now = jiff::Timestamp::now().as_millisecond();
        self.sessions.set_title(session_id, stored, now)?;
        Ok(())
    }

    async fn delete_session(&self, session_id: &str) -> BridgeResult<()> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let (wire_session_id, _cwd) = self.sessions.require_identity(session_id)?;
        let (process, _generation, initialize) = self.attached_with_initialize().await?;
        if !initialize.session_surfaces().delete {
            return Err(unsupported(
                "ACP agent does not advertise sessionCapabilities.delete; session/delete is unsupported",
            ));
        }
        let removed = self.sessions.prepare_remove(session_id)?;
        match request_classified(
            &process,
            "session/delete",
            json!({ "sessionId": wire_session_id }),
            self.timeouts.request,
        )
        .await
        {
            Ok(_) => Ok(()),
            Err(RpcFailure::NotSent(error)) => {
                let error = Self::client_error(error);
                match self.sessions.restore_removed(removed) {
                    Ok(()) => Err(error),
                    Err(restore) => Err(with_note(
                        error,
                        &format!("local session record rollback failed: {restore}"),
                    )),
                }
            }
            Err(RpcFailure::Ambiguous(error)) => {
                let bridge = Self::client_error(error);
                Err(with_note(
                    bridge,
                    "the local session record stays removed because the delete outcome is unknown",
                ))
            }
        }
    }

    async fn release_session(&self, _session_id: &str) -> BridgeResult<()> {
        Ok(())
    }

    async fn release_idle_session(&self, session_id: &str) -> BridgeResult<bool> {
        let task = tokio::spawn(close_idle_session_owned(
            Arc::clone(&self.attached),
            Arc::clone(&self.sessions),
            self.session_lock(session_id),
            session_id.to_string(),
            self.timeouts,
        ));
        task.await.map_err(|error| BridgeError::Client {
            client: "acp",
            detail: format!("session/close task failed: {error}"),
        })?
    }

    #[allow(clippy::too_many_arguments)] // session/text/files/skills/model/variant/agent/message-id (#1602)
    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        _model: Option<&ModelInfo>,
        _variant: Option<&str>,
        _agent: Option<&str>,
        message_id: Option<&str>,
    ) -> BridgeResult<()> {
        if !files.is_empty() {
            return Err(unsupported("ACP prompt attachments are not available yet"));
        }
        if !skills.is_empty() {
            return Err(unsupported("ACP prompt skills are not available yet"));
        }
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let (process, generation) = self.ensure_session_live(session_id).await?;
        let host = {
            let slot = self.attached.lock().await;
            slot.as_ref()
                .filter(|attached| attached.generation == generation)
                .map(|attached| Arc::clone(&attached.host))
        };
        let chosen_id = message_id
            .map(str::to_string)
            .unwrap_or_else(crate::backend::parsing::cola_message_id);
        self.sessions.check_prompt(session_id, generation)?;
        self.authored
            .record_authored(session_id, &chosen_id)
            .map_err(|detail| BridgeError::Client {
                client: "acp",
                detail,
            })?;
        let (turn_id, cancel_rx) = self
            .sessions
            .begin_prompt(session_id, generation, &chosen_id, text)?;
        let wire_session_id = self
            .sessions
            .wire_id(session_id)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))?;
        let cancel_wire_session_id = wire_session_id.clone();
        let params = json!({
            "sessionId": wire_session_id,
            "prompt": [{ "type": "text", "text": text }],
        });
        let pending = match process
            .start_request("session/prompt", params, self.timeouts.request)
            .await
        {
            Ok(pending) => pending,
            Err(error) => {
                let error = Self::client_error(error);
                self.sessions.fail_prompt(
                    session_id,
                    generation,
                    turn_id,
                    MessageError::unclassified(error.to_string()),
                );
                return Err(error);
            }
        };
        drop(_operation);
        let waiter = PromptWaiter {
            pending,
            store: Arc::clone(&self.sessions),
            session_lock,
            session: session_id.to_string(),
            generation,
            turn_id,
            wire_session_id: cancel_wire_session_id,
            process,
            host,
            timeouts: self.timeouts,
            cancel_rx,
        };
        tokio::spawn(waiter.run());
        Ok(())
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<()> {
        let host = self.answerable_permission_host(request_id).await?;
        host.reply_permission(session_id, request_id, reply).await
    }

    async fn cancel_permission(
        &self,
        session_id: &str,
        request_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<()> {
        let host = self.answerable_permission_host(request_id).await?;
        host.cancel_permission(session_id, request_id).await
    }

    async fn list_permissions(&self, directory: Option<&str>) -> BridgeResult<Vec<PermissionRequest>> {
        let host = {
            let slot = self.attached.lock().await;
            match slot.as_ref() {
                Some(attached) if attached.process.is_alive().await => Some(Arc::clone(&attached.host)),
                _ => None,
            }
        };
        Ok(host
            .map(|host| host.list_permissions(directory))
            .unwrap_or_default())
    }

    async fn list_questions(&self, _directory: Option<&str>) -> BridgeResult<Vec<QuestionRequest>> {
        Ok(Vec::new())
    }

    async fn reply_question(
        &self,
        _session_id: &str,
        _request_id: &str,
        _answers: &[FormAnswer],
        _directory: Option<&str>,
    ) -> BridgeResult<()> {
        Err(unsupported("ACP questions are not available yet"))
    }

    async fn reject_question(
        &self,
        _session_id: &str,
        _request_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<()> {
        Err(unsupported("ACP questions are not available yet"))
    }

    fn is_addressable_session_id(&self, id: &str) -> bool {
        !id.is_empty()
    }

    async fn is_cola_authored(&self, message_id: &str) -> bool {
        self.authored.is_authored_anywhere(message_id)
    }

    async fn transcript(&self, session_id: &str) -> BridgeResult<SessionTranscript> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let (_, generation) = self.ensure_session_live(session_id).await?;
        let host = {
            let slot = self.attached.lock().await;
            slot.as_ref()
                .filter(|attached| attached.generation == generation)
                .map(|attached| Arc::clone(&attached.host))
        };
        let terminals = |terminal_id: &str| {
            host.as_ref()
                .and_then(|host| host.terminal_snapshot(session_id, terminal_id))
        };
        self.sessions
            .transcript_with_terminal(session_id, &terminals)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))
    }

    async fn session_diff(
        &self,
        _session_id: &str,
        _from: Option<&str>,
        _to: Option<&str>,
        _context: Option<u32>,
    ) -> BridgeResult<Option<TurnDiff>> {
        Ok(None)
    }

    async fn session_status(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<Option<SessionStatus>> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        Ok(Some(self.sessions.status(session_id).ok_or_else(|| {
            BridgeError::SessionNotFound(session_id.to_string())
        })?))
    }

    async fn session_capabilities(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<Option<SessionCapabilities>> {
        Ok(None)
    }

    async fn thread_settings(
        &self,
        _session_id: &str,
        _directory: Option<&str>,
    ) -> BridgeResult<Option<ThreadSettings>> {
        Ok(None)
    }

    async fn update_thread_settings(
        &self,
        _session_id: &str,
        _patch: &ThreadSettingsPatch,
        _directory: Option<&str>,
    ) -> BridgeResult<Option<ThreadSettings>> {
        Ok(None)
    }

    async fn model_context_window(&self, _provider: &str, _model: &str) -> BridgeResult<Option<i64>> {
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

    async fn model_surface(&self, _query: ModelSurfaceQuery<'_>) -> ModelSurface {
        ModelSurface::default()
    }

    async fn list_models(&self) -> Vec<ProviderModels> {
        Vec::new()
    }

    async fn session_info(&self, session_id: &str, _directory: Option<&str>) -> BridgeResult<SessionInfo> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        self.ensure_session_live(session_id).await?;
        self.sessions
            .session_info(session_id)
            .ok_or_else(|| BridgeError::SessionNotFound(session_id.to_string()))
    }

    async fn interrupt(&self, session_id: &str) -> BridgeResult<()> {
        let Some(snapshot) = self.cancel_snapshot(session_id) else {
            return Ok(());
        };
        self.cancel_if_current(session_id, snapshot).await
    }

    fn compact_supported(&self) -> bool {
        false
    }

    async fn compact(&self, _session_id: &str) -> BridgeResult<()> {
        Err(unsupported("ACP compaction is not available yet"))
    }

    fn base_url(&self) -> String {
        self.settings.endpoint()
    }

    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn crate::backend::DirectoryBackend> {
        Arc::new(BackendDirectory::new(self, directory.to_string()))
    }

    fn tasks(&self) -> &TasksHandle {
        &self.tasks
    }

    fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        self.tasks.runs()
    }

    async fn steer(
        &self,
        _session_id: &str,
        _text: &str,
        _files: &[PromptFile],
        _skills: &[PromptSkill],
        _model: Option<&ModelInfo>,
        _variant: Option<&str>,
        _agent: Option<&str>,
        _message_id: Option<&str>,
        _may_start_turn: bool,
    ) -> BridgeResult<SteerOutcome> {
        Err(unsupported("ACP prompt steering is not available yet"))
    }
}

fn absolute_directory(directory: Option<&str>) -> BridgeResult<String> {
    let raw = match directory {
        Some(directory) => PathBuf::from(directory),
        None => std::env::current_dir().map_err(|error| BridgeError::Client {
            client: "acp",
            detail: format!("could not resolve the ACP session cwd: {error}"),
        })?,
    };
    let absolute = std::path::absolute(&raw).map_err(|error| BridgeError::Client {
        client: "acp",
        detail: format!(
            "could not resolve the ACP session cwd `{}`: {error}",
            raw.display()
        ),
    })?;
    Ok(absolute.to_string_lossy().into_owned())
}

fn parse_session_id(value: &Value) -> BridgeResult<String> {
    value
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| unsupported("ACP session/new result carries no non-empty sessionId"))
}
