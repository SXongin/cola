//! Thread discovery, adoption and subscription over `codex app-server`
//! (spec #860, ticket #878).
//!
//! app-server owns a thread store. `thread/list` and `thread/read` are the
//! discovery reads (server-global, cursor-paged); adopting a thread is
//! [`Threads::adopt`], which sends `thread/resume` — that call **is** the
//! subscription, and after it the server pushes `turn/*` and `item/*`
//! notifications on this connection only (ADR-0090's amendment, question 2).
//! The reader loop in [`super::transport`] routes those frames here; this
//! module fans them to the subscriber of the thread they name.
//!
//! Two facts from the spike shape the API:
//!
//! - **`thread/sessionId` is the session tree root**, not something derived
//!   from the thread id. Every [`Thread`] carries it as read from the wire.
//! - **A thread created by `thread/start` cannot be resumed until it has run a
//!   turn.** `thread/resume` answers `-32600 no rollout found` until then, so
//!   [`Threads::adopt`] reports [`Adoption::NoHistoryYet`] — a named state, not
//!   a transport error.
//!
//! Releasing a subscription sends `thread/unsubscribe`; the server keeps the
//! thread loaded for another subscriber (and for its 30-minute grace), and this
//! module never unsubscribes a thread another local handle still holds.
//!
//! The poll-shaped `Backend` (#879) serves `transcript` from what these
//! subscriptions accumulate: the read model lives in [`super::read_model`] and
//! the subscription/cache wiring in [`super::backend`]. This module stays the
//! fan-out surface — it does not interpret item payloads itself.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::backend::types::{SessionListInfo, SessionTime};
use crate::config::{ApprovalPolicy, ReasoningSummary, SandboxMode, ThreadOrigin};

use super::computer_use::ProvisioningPlan;
use super::error::{CodexError, Result};
use super::thread_settings::{ObservedThreadSettings, decode_approval_policy, decode_sandbox};
use super::transport::{Inbound, RpcConnection};

/// The source kinds a human-facing session list shows: a TUI (`cli`), VS Code
/// (`vscode`) and another app-server client. `exec` is a one-shot run and the
/// `subAgent*` kinds are a thread's children, neither of which belongs in
/// cola's session list.
pub(crate) const INTERACTIVE_SOURCE_KINDS: &[&str] = &["cli", "vscode", "appServer"];

/// How many thread events one subscriber may fall behind before the broadcast
/// drops the oldest (reported as [`CodexError::SubscriptionLagged`]).
const EVENT_CAPACITY: usize = 1024;

/// How long a release waits for the server's `thread/unsubscribe` answer
/// before reporting a timeout; the local handle is gone either way.
pub(crate) const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The `-32600` detail `thread/resume` returns for a thread with no rollout
/// (ADR-0090's amendment, question 2): `no rollout found for thread id <id>`.
/// Matched together with the code and this thread's id, never on the phrase
/// alone.
const NO_ROLLOUT: &str = "no rollout found for thread id ";

/// The most `thread/list` pages the child-absence probe will scan. The probe
/// runs only after a failed child read (not on every reconcile), stops at the
/// first page that holds the child, and a scan that never ends is a failed
/// probe — never an inferred absence. Bounding it keeps one wedged child from
/// spending an unbounded number of requests per cycle.
const ABSENCE_PROBE_MAX_PAGES: usize = 16;

/// One app-server thread, as `thread/list`, `thread/read` and `thread/resume`
/// return it. Only the fields cola reads today are decoded; turns and status
/// are the read model's (#879).
// `session_id` is the tree root the attach path (#881) reads from the wire;
// `source` and `status` feed `cola doctor` (#883). They are decoded here so the
// contract is exercised, not guessed from the thread id.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Thread {
    /// The thread's identity, used for every thread-scoped call.
    pub(crate) id: String,
    /// **The session tree root** (ADR-0090, ticket #878). Read from the wire;
    /// coalescing threads by session must never hash the thread id for it.
    pub(crate) session_id: String,
    /// The user-facing title, when the thread has one.
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// The parent thread of a sub-agent thread; absent for a top-level one.
    /// Mapped onto [`SessionListInfo::parent_id`], so the neutral child filter
    /// works unchanged.
    #[serde(default)]
    pub(crate) parent_thread_id: Option<String>,
    /// Usually the first user message — the title fallback.
    #[serde(default)]
    pub(crate) preview: String,
    pub(crate) cwd: String,
    /// The model this thread runs with, as `thread/list` / `thread/read`
    /// report it (issue #904). Nullable on the wire, and the only model fact
    /// Codex offers: its items carry none.
    #[serde(default)]
    pub(crate) model: Option<String>,
    /// The provider beside it (`modelProvider`), nullable too. cola shows it as
    /// the real source of the model rather than claiming OpenAI.
    #[serde(default)]
    pub(crate) model_provider: Option<String>,
    #[serde(default)]
    pub(crate) created_at: i64,
    #[serde(default)]
    pub(crate) updated_at: i64,
    #[serde(default)]
    pub(crate) source: Value,
    #[serde(default)]
    pub(crate) status: Value,
    #[serde(default)]
    pub(crate) turns: Vec<Value>,
}

impl Thread {
    /// The title the session list shows: the server's `name`, or its preview
    /// fallback (the first user message) when the thread was never named.
    pub(crate) fn title(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.preview)
    }

    /// The neutral row the session list consumes (spec #860, #870). `id` is the
    /// **thread** id — the identity every thread-scoped call takes — while the
    /// session tree root stays on [`Thread::session_id`], where `/attach` reads
    /// it (ADR-0090, ticket #878).
    ///
    /// `SessionListInfo` has **no field for the session tree root**, and the
    /// adapter does not smuggle one into `agent`/`model`: a list row is a
    /// selection/display surface only. Before attaching, the root is the one
    /// [`Threads::read`] returns for the selected id (or the `Thread` inside
    /// the [`Adoption::Subscribed`] response), and that read — never the listed
    /// id — is authoritative. `model` and `agent` have no equivalent on this
    /// wire yet, so they stay empty rather than being guessed at; the read
    /// model (#879) owns that mapping when it needs it.
    pub(crate) fn list_info(&self) -> SessionListInfo {
        SessionListInfo {
            id: self.id.clone(),
            title: self.title().to_string(),
            directory: crate::paths::plain_display(&self.cwd),
            parent_id: self.parent_thread_id.clone(),
            agent: None,
            model: None,
            time: Some(SessionTime {
                created: self.created_at,
                updated: self.updated_at,
                archived: None,
            }),
        }
    }
}

/// One page of [`Threads::list`], in the neutral session shape the list
/// surface consumes. `next_cursor` is `None` on the last page.
#[derive(Debug, Clone)]
pub(crate) struct ThreadPage {
    pub(crate) sessions: Vec<SessionListInfo>,
    pub(crate) next_cursor: Option<String>,
}

/// How adopting a thread ended.
#[derive(Debug)]
pub(crate) enum Adoption {
    /// `thread/resume` succeeded: the server now pushes this thread's
    /// `turn/*` and `item/*` notifications here.
    Subscribed(Box<ThreadSubscription>),
    /// The thread exists but has never run a turn, so it has no rollout to
    /// resume (`-32600 no rollout found`). Named, not an error: the caller can
    /// tell the user to run one turn in their client first.
    NoHistoryYet,
}

/// `thread/unsubscribe`'s answer. `NotSubscribed` is the server's reply for a
/// connection that holds no subscription to the thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UnsubscribeStatus {
    NotLoaded,
    NotSubscribed,
    Unsubscribed,
}

/// What a subscription delivers. The method and params are kept as the wire
/// sent them; the read model (#879) decodes them into transcript parts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ThreadEvent {
    /// A notification the server pushed for this thread, with the connection's
    /// receipt sequence (the order the reader loop fanned it out).
    Notification { seq: u64, method: String, params: Value },
    /// The dispatcher fell behind the connection's push stream and dropped
    /// `skipped` events. A silent gap would render a transcript with holes, so
    /// this is delivered to every live subscriber, which can resync through
    /// `thread/read` (or end its subscription) instead of assuming the stream
    /// is complete.
    Lagged { skipped: u64 },
}

/// What `thread/start` answered: the created thread and the settings the
/// server reported in the same response.
pub(crate) struct StartedThread {
    pub(crate) thread: Thread,
    pub(crate) settings: ObservedThreadSettings,
}

impl std::ops::Deref for StartedThread {
    type Target = Thread;

    fn deref(&self) -> &Self::Target {
        &self.thread
    }
}

/// A live subscription to one thread.
///
/// Dropping it releases the local handle (the server-side subscription stays
/// until the connection closes); [`ThreadSubscription::release`] is the
/// explicit, server-acknowledged path the adapter's release uses.
pub(crate) struct ThreadSubscription {
    thread: Thread,
    settings: ObservedThreadSettings,
    events: broadcast::Receiver<ThreadEvent>,
    // Held for their `Drop`/release semantics: the guard releases this local
    // holder, and the connection sends the acknowledged unsubscribe.
    guard: ReleaseGuard,
    connection: RpcConnection,
}

impl std::fmt::Debug for ThreadSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ThreadSubscription")
            .field("thread", &self.thread.id)
            .finish_non_exhaustive()
    }
}

impl ThreadSubscription {
    /// The thread that was resumed.
    pub(crate) fn thread(&self) -> &Thread {
        &self.thread
    }

    /// The settings the resume response reported for the thread.
    pub(crate) fn settings(&self) -> ObservedThreadSettings {
        self.settings
    }

    /// The next event for this thread: a notification, or an explicit `Lagged`
    /// marker when the dispatcher dropped events before this one.
    pub(crate) async fn next_event(&mut self) -> Result<ThreadEvent> {
        match self.events.recv().await {
            Ok(event) => Ok(event),
            Err(broadcast::error::RecvError::Lagged(skipped)) => Err(CodexError::SubscriptionLagged {
                thread_id: self.thread.id.clone(),
                skipped,
            }),
            Err(broadcast::error::RecvError::Closed) => Err(CodexError::NoResponse(format!(
                "thread subscription {}",
                self.thread.id
            ))),
        }
    }

    /// Try the next already-queued event without awaiting. `Ok(None)` means the
    /// queue is empty right now; a lag is the same named error as
    /// [`Self::next_event`]'s.
    pub(crate) fn try_next_event(&mut self) -> Result<Option<ThreadEvent>> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => Ok(None),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                Err(CodexError::SubscriptionLagged {
                    thread_id: self.thread.id.clone(),
                    skipped,
                })
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => Err(CodexError::NoResponse(format!(
                "thread subscription {}",
                self.thread.id
            ))),
        }
    }

    /// Leave the subscription. Returns the server's answer when this was the
    /// last local handle for the thread, or `None` when another handle still
    /// holds it (no `thread/unsubscribe` is sent: the server must keep
    /// streaming to that handle). This is the **only** unsubscribe path, so a
    /// caller cannot stop a stream another handle is reading.
    pub(crate) async fn release(mut self) -> Result<Option<UnsubscribeStatus>> {
        // Claim the local release atomically: two handles releasing at once
        // cannot both decide they are the last (and neither can both skip).
        if !self.guard.take() {
            return Ok(None);
        }
        let result = tokio::time::timeout(
            UNSUBSCRIBE_TIMEOUT,
            self.connection
                .request("thread/unsubscribe", json!({ "threadId": self.thread.id })),
        )
        .await
        .map_err(|_| CodexError::Timeout(UNSUBSCRIBE_TIMEOUT))??;
        let response: UnsubscribeResponse = decode("thread/unsubscribe", result)?;
        Ok(Some(response.status))
    }
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct UnsubscribeResponse {
    status: UnsubscribeStatus,
}

/// The new-thread defaults cola sends on `thread/start` (issues #898, #900,
/// ADR-0142). New-thread defaults only: adopting or re-attaching an existing
/// thread never carries `sandbox`, `approvalPolicy` or `config` overrides.
///
/// The sandbox/approval pair is optional: an unset one sends nothing, so the
/// daemon's own default stays in force — the behaviour before this existed. The
/// reasoning summary is optional in the same sense, but the client's config
/// always names one (`auto` by default), because the daemon's own default
/// leaves the model's reasoning invisible on the card.
///
/// These are the **only** levers in the released schema: named permission
/// profiles (`[permissions.<name>]`, defined in the daemon's own config — the
/// middle ground where `.git`/`.codex` are writable while the rest stays
/// sandboxed) are not client-schema fields, so cola cannot select one. Mutating
/// the daemon's config instead is not cola's to do: the daemon is shared, may be
/// started by the user's own client, and carries their provider tokens.
///
/// Every field is in the **pinned** 0.166 `ThreadStartParams` (checked with
/// `codex-cli 0.166.0 app-server generate-json-schema`), with the same value
/// sets, so no version gate guards them. The summary is a config override
/// rather than `TurnStartParams.summary`: the live 0.163 daemon measured here
/// ignored the turn-level field (a turn asked for `detailed` still recorded
/// `none`), while the same value under `thread/start`'s `config` takes effect
/// and streams `item/reasoning/summaryTextDelta`; the 0.166 pin keeps the same
/// shape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ThreadCreationDefaults {
    /// `thread/start`'s `sandbox`.
    pub(crate) sandbox: Option<SandboxMode>,
    /// `thread/start`'s `approvalPolicy`.
    pub(crate) approval_policy: Option<ApprovalPolicy>,
    /// `thread/start`'s `config.model_reasoning_summary` (issue #900).
    pub(crate) reasoning_summary: Option<ReasoningSummary>,
}

impl ThreadCreationDefaults {
    /// Merge the creation defaults into a `thread/start` request's params.
    /// Only `thread/start` calls this; `thread/resume` never carries them.
    fn add_params(self, params: &mut Value, provisioning: Option<&ProvisioningPlan>) {
        if let Some(sandbox) = self.sandbox {
            params["sandbox"] = json!(sandbox.as_str());
        }
        if let Some(policy) = self.approval_policy {
            params["approvalPolicy"] = json!(policy.as_str());
        }
        if let Some(config) = merge_start_config(self, provisioning) {
            params["config"] = config;
        }
    }
}

/// Merge cola's `thread/start` config keys into one object: the reasoning
/// summary and any start-only capability plan are merged, never replacing one
/// another. Returns `None` when there is nothing to send.
pub(crate) fn merge_start_config(
    defaults: ThreadCreationDefaults,
    provisioning: Option<&ProvisioningPlan>,
) -> Option<Value> {
    let mut config = serde_json::Map::new();
    if let Some(summary) = defaults.reasoning_summary {
        config.insert("model_reasoning_summary".to_string(), json!(summary.as_str()));
    }
    if let Some(plan) = provisioning
        && let Value::Object(entries) = plan.config()
    {
        for (key, value) in entries {
            config.insert(key, value);
        }
    }
    (!config.is_empty()).then_some(Value::Object(config))
}

impl From<&crate::config::CodexConfig> for ThreadCreationDefaults {
    /// The active client's new-thread defaults are the source: the same flat
    /// keys the file spells are the ones `thread/start` carries.
    fn from(config: &crate::config::CodexConfig) -> Self {
        let defaults = &config.new_thread;
        Self {
            sandbox: defaults.sandbox,
            approval_policy: defaults.approval_policy,
            reasoning_summary: Some(defaults.reasoning_summary),
        }
    }
}

/// The model a thread is created with (spec #930).
///
/// The provider is **not** a creation field any more: Codex's daemon runs one
/// provider per process, so the thread always takes the config's own
/// `model_provider`. `turn/start` has no provider field either, so cola never
/// sends one there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ThreadModel<'a> {
    /// `thread/start`'s `model`: the model id the new thread runs.
    pub(crate) model: Option<&'a str>,
}

impl ThreadModel<'_> {
    /// Merge the model into a request's params. An unset model sends nothing,
    /// so the daemon's own default stays in force.
    fn add_params(self, params: &mut Value) {
        if let Some(model) = self.model {
            params["model"] = json!(model);
        }
    }
}

/// The thread surface over one attached connection.
#[derive(Clone)]
pub(crate) struct Threads {
    connection: RpcConnection,
    /// Outlives every subscription it handed out: the dispatcher is owned here,
    /// not by [`Threads`], so a subscription taken from a client that is later
    /// dropped still receives its stream.
    registry: Arc<Registry>,
    /// The new-thread defaults this client sends on `thread/start` (issues
    /// #898, #900); `Default` sends nothing. Never carried on `thread/resume`.
    defaults: ThreadCreationDefaults,
    /// The start-only Computer Use plan (#1467), applied only when the thread
    /// origin is `ColaCreated`; never sent on `thread/resume`.
    provisioning: Option<ProvisioningPlan>,
}

impl std::fmt::Debug for Threads {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Threads").finish_non_exhaustive()
    }
}

impl Threads {
    /// Start the dispatcher over an attached connection. One per
    /// [`super::CodexClient`]; the client owns it for its lifetime.
    pub(crate) fn new(connection: RpcConnection, defaults: ThreadCreationDefaults) -> Self {
        let registry = Registry::start(connection.clone());
        Self {
            connection,
            registry,
            defaults,
            provisioning: None,
        }
    }

    /// Build a thread surface with the start-only Computer Use plan (#1467).
    pub(crate) fn with_provisioning(
        connection: RpcConnection,
        defaults: ThreadCreationDefaults,
        provisioning: Option<ProvisioningPlan>,
    ) -> Self {
        let mut threads = Self::new(connection, defaults);
        threads.provisioning = provisioning;
        threads
    }

    /// The connection's newest inbound notification sequence — the page
    /// boundary a history rebuild records its derived status against.
    pub(crate) fn inbound_seq(&self) -> u64 {
        self.connection.inbound_seq()
    }

    /// One page of the server's thread list. `cwd` is the discovery scopes'
    /// filter; `None` asks for every thread (the neutral `list_sessions` read,
    /// which has no directory axis).
    async fn list_page(
        &self,
        cwd: Option<&str>,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<ThreadPage> {
        self.list_page_for(Some(INTERACTIVE_SOURCE_KINDS), cwd, cursor, limit)
            .await
    }

    /// [`Self::list_page`] for an explicit source-kind set (`None` lists every
    /// kind): the child-absence probe must see a child thread the interactive
    /// session list deliberately filters out.
    async fn list_page_for(
        &self,
        sources: Option<&[&str]>,
        cwd: Option<&str>,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<ThreadPage> {
        let mut params = json!({});
        if let Some(sources) = sources {
            params["sourceKinds"] = json!(sources);
        }
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        if let Some(limit) = limit {
            params["limit"] = json!(limit);
        }

        let result = self.connection.request("thread/list", params).await?;
        let response: ListResponse = decode("thread/list", result)?;
        Ok(ThreadPage {
            sessions: response.data.iter().map(Thread::list_info).collect(),
            next_cursor: response.next_cursor,
        })
    }

    /// Every thread the server lists, with no cwd filter. Codex emulates the
    /// neutral query's parent/directory/limit filters locally after this read
    /// (spec #1429): `thread/list` only carries the interactive source kinds
    /// and cursor here, never structural query parameters.
    pub(crate) async fn list_all_any(&self) -> Result<Vec<SessionListInfo>> {
        self.list_all_page(None).await
    }

    /// Whether the server still holds `thread_id` at all — any source kind.
    /// This is the definitive absence [`crate::backend::ChildEvidence::Gone`]
    /// needs: a child thread is excluded from the interactive session list, so
    /// the probe must ask for every kind before a miss can mean "gone". A read
    /// failure with no answer is not an absence — `Err` stays a failed read.
    pub(crate) async fn child_exists(&self, thread_id: &str) -> Result<bool> {
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..ABSENCE_PROBE_MAX_PAGES {
            let page = self.list_page_for(None, None, cursor.as_deref(), None).await?;
            if page.sessions.iter().any(|session| session.id == thread_id) {
                return Ok(true);
            }
            match page.next_cursor {
                None => return Ok(false),
                Some(next) => {
                    if !seen.insert(next.clone()) {
                        return Err(CodexError::Protocol {
                            method: "thread/list".to_string(),
                            detail: format!("the server repeated pagination cursor `{next}`"),
                        });
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(CodexError::Protocol {
            method: "thread/list".to_string(),
            detail: format!("child-absence probe did not finish within {ABSENCE_PROBE_MAX_PAGES} pages"),
        })
    }

    async fn list_all_page(&self, cwd: Option<&str>) -> Result<Vec<SessionListInfo>> {
        let mut sessions = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let page = self.list_page(cwd, cursor.as_deref(), None).await?;
            sessions.extend(page.sessions);
            match page.next_cursor {
                None => return Ok(sessions),
                Some(next) => {
                    if !seen.insert(next.clone()) {
                        return Err(CodexError::Protocol {
                            method: "thread/list".to_string(),
                            detail: format!("the server repeated pagination cursor `{next}`"),
                        });
                    }
                    cursor = Some(next);
                }
            }
        }
    }

    /// Read one thread's metadata. `include_turns` asks the server for its
    /// persisted turns, but that page is **bounded** — the read model (#879)
    /// must page [`Self::all_turns`] when it needs the whole history, or it
    /// would mistake a prefix for the thread.
    pub(crate) async fn read(&self, thread_id: &str, include_turns: bool) -> Result<Thread> {
        let result = self
            .connection
            .request(
                "thread/read",
                json!({ "threadId": thread_id, "includeTurns": include_turns }),
            )
            .await?;
        let response: ReadResponse = decode("thread/read", result)?;
        Ok(response.thread)
    }

    /// Every persisted turn of `thread_id`, oldest first, following
    /// `nextCursor` until exhaustion. `thread/read` returns a bounded page, so
    /// a resync that needs the complete history reads turns through this
    /// method — never through the `thread/read` prefix.
    pub(crate) async fn all_turns(&self, thread_id: &str) -> Result<Vec<Value>> {
        let mut turns = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let mut params = json!({
                "threadId": thread_id,
                "sortDirection": "asc",
                "itemsView": "full",
            });
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = json!(cursor);
            }
            let result = self.connection.request("thread/turns/list", params).await?;
            let page: TurnsResponse = decode("thread/turns/list", result)?;
            turns.extend(page.data);
            match page.next_cursor {
                None => return Ok(turns),
                Some(next) => {
                    if !seen.insert(next.clone()) {
                        return Err(CodexError::Protocol {
                            method: "thread/turns/list".to_string(),
                            detail: format!("the server repeated pagination cursor `{next}`"),
                        });
                    }
                    cursor = Some(next);
                }
            }
        }
    }

    /// Start a new thread (`thread/start`). The server assigns the thread id;
    /// `cwd` scopes it to the session's directory when the caller has one.
    /// The response is the same [`Thread`] `thread/read` returns.
    ///
    /// The configured new-thread defaults ride along: cola creates this thread,
    /// so it owns the choice (issues #898, #900, ADR-0142). `model` is the
    /// Pending Session's chosen model (spec #930): a provider is a config fact,
    /// so it never rides creation. An unset model sends nothing.
    pub(crate) async fn start(&self, cwd: Option<&str>, model: ThreadModel<'_>) -> Result<StartedThread> {
        self.start_with_plan(cwd, model, self.provisioning.as_ref()).await
    }

    /// Start a new thread with an explicit Thread Origin (#1467): only a
    /// `ColaCreated` origin carries the capability provisioning plan.
    pub(crate) async fn start_with_origin(
        &self,
        cwd: Option<&str>,
        model: ThreadModel<'_>,
        origin: ThreadOrigin,
    ) -> Result<StartedThread> {
        if origin == ThreadOrigin::ColaCreated {
            self.start(cwd, model).await
        } else {
            self.start_with_plan(cwd, model, None).await
        }
    }

    async fn start_with_plan(
        &self,
        cwd: Option<&str>,
        model: ThreadModel<'_>,
        provisioning: Option<&ProvisioningPlan>,
    ) -> Result<StartedThread> {
        let mut params = json!({});
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        model.add_params(&mut params);
        self.defaults.add_params(&mut params, provisioning);
        let result = self.connection.request("thread/start", params).await?;
        let response: SettingsResponse = decode("thread/start", result)?;
        let settings = response.settings();
        Ok(StartedThread {
            thread: response.thread,
            settings,
        })
    }

    /// Adopt a thread or re-attach an idle one: `thread/resume` is the
    /// subscription (ADR-0090's amendment, question 2; ADR-0142). The receiver
    /// is registered **before** the call, so a turn that starts while the
    /// response is in flight is not lost. The request carries only the thread
    /// id: cola never sends new-thread defaults or config overrides on resume,
    /// so per-thread settings another client owns stay in force.
    pub(crate) async fn adopt(&self, thread_id: &str) -> Result<Adoption> {
        // The holder is counted before the await and released by `guard`'s
        // `Drop` on every exit that does not hand it to a returned
        // subscription — including a caller cancelling this future while
        // `thread/resume` is in flight. A holder that survived a cancellation
        // would make the next real handle look non-last and skip
        // `thread/unsubscribe` forever.
        let guard = ReleaseGuard {
            thread_id: thread_id.to_string(),
            registry: Arc::clone(&self.registry),
            released: false,
        };
        let events = self.registry.subscribe(thread_id);
        let params = json!({ "threadId": thread_id });
        let result = self.connection.request("thread/resume", params).await;

        match result {
            Ok(result) => {
                let response: SettingsResponse = decode("thread/resume", result)?;
                let settings = response.settings();
                // `guard` moves into the subscription: its holder now lives as
                // long as the subscription and is released by `release` or by
                // dropping it.
                Ok(Adoption::Subscribed(Box::new(ThreadSubscription {
                    thread: response.thread,
                    settings,
                    events,
                    guard,
                    connection: self.connection.clone(),
                })))
            }
            // A never-run thread has no rollout; that is a state of the
            // thread, not a transport failure (the spike's exact answer).
            Err(CodexError::Rpc { code, detail, .. }) if is_no_rollout(code, thread_id, &detail) => {
                Ok(Adoption::NoHistoryYet)
            }
            Err(error) => Err(error),
        }
    }

    /// End every live subscription's stream (test-only), as a broken
    /// connection would.
    #[cfg(test)]
    pub(crate) fn simulate_close(&self) {
        self.registry.close_all();
    }

    /// Deliver a lag marker to every live subscription (test-only): the same
    /// path the connection dispatcher takes when it falls behind, so the
    /// subscriber's resync is exercised rather than simulated separately.
    #[cfg(test)]
    pub(crate) fn simulate_lag(&self, skipped: u64) {
        self.registry.lag_all(skipped);
    }

    /// The local handle count for a thread (test-only): proves a cancelled
    /// adopt did not leak a holder.
    #[cfg(test)]
    pub(crate) fn local_holders(&self, thread_id: &str) -> usize {
        self.registry
            .threads
            .lock()
            .expect("thread registry")
            .get(thread_id)
            .map(|entry| entry.holders)
            .unwrap_or(0)
    }

    /// Rename a thread (`thread/name/set`); the next `thread/list` reads the
    /// stored name.
    pub(crate) async fn rename(&self, thread_id: &str, name: &str) -> Result<()> {
        self.connection
            .request("thread/name/set", json!({ "threadId": thread_id, "name": name }))
            .await?;
        Ok(())
    }
}

/// Whether an app-server error is the documented **no-rollout** answer for
/// **this** thread: `-32600` and exactly `no rollout found for thread id
/// <id>`. A near-match (another code, another thread's id, or a message that
/// merely contains the phrase) is not this state and stays an error.
///
/// `thread/resume` reports it for a thread that has not run yet, and a child
/// thread the server no longer holds answers the same recorded shape — the
/// evidence a child-only run retires on (`src/codex/backend.rs`'s
/// `child_evidence`). One predicate, so both readers agree on the form.
pub(crate) fn is_no_rollout(code: Option<i64>, thread_id: &str, detail: &str) -> bool {
    if code != Some(-32600) {
        return false;
    }
    let Some(rest) = detail.trim().strip_prefix(NO_ROLLOUT) else {
        return false;
    };
    rest.trim() == thread_id
}

fn decode<T: DeserializeOwned>(method: &str, value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|error| CodexError::Protocol {
        method: method.to_string(),
        detail: error.to_string(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListResponse {
    #[serde(default)]
    data: Vec<Thread>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReadResponse {
    thread: Thread,
}

/// The response shape shared by `thread/start` and `thread/resume`: the thread
/// plus the authoritative top-level approval/sandbox facts.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsResponse {
    thread: Thread,
    #[serde(default)]
    approval_policy: Option<Value>,
    #[serde(default)]
    sandbox: Option<Value>,
}

impl SettingsResponse {
    fn settings(&self) -> ObservedThreadSettings {
        ObservedThreadSettings {
            approval_policy: decode_approval_policy(self.approval_policy.as_ref()),
            sandbox: decode_sandbox(self.sandbox.as_ref()),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnsResponse {
    /// Required: a page without `data` is malformed, not an empty page. A
    /// default here would let a broken response clear the resync's incomplete
    /// marker with no turns at all.
    data: Vec<Value>,
    #[serde(default)]
    next_cursor: Option<String>,
}

/// The local subscription table: one broadcast channel per adopted thread.
///
/// `holders` counts local handles, not server subscribers: the server fans a
/// thread to every connection that resumed it, and this table only decides when
/// *this* connection's last handle may unsubscribe.
#[derive(Default)]
struct Registry {
    threads: Mutex<HashMap<String, Entry>>,
    /// The dispatcher task. It captures only a `Weak`, so this handle does not
    /// keep the registry alive; aborting it on the registry's drop stops the
    /// routing when the last subscription and the [`Threads`] are gone.
    dispatcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        if let Some(dispatcher) = self.dispatcher.get_mut().expect("dispatcher").take() {
            dispatcher.abort();
        }
    }
}

struct Entry {
    sender: broadcast::Sender<ThreadEvent>,
    holders: usize,
}

impl Registry {
    /// Build the registry and start its dispatcher over `connection`'s
    /// notification broadcast.
    fn start(connection: RpcConnection) -> Arc<Self> {
        let registry = Arc::new(Self::default());
        let dispatcher = tokio::spawn(dispatch(connection.inbound(), Arc::downgrade(&registry)));
        *registry.dispatcher.lock().expect("dispatcher") = Some(dispatcher);
        registry
    }

    fn subscribe(&self, thread_id: &str) -> broadcast::Receiver<ThreadEvent> {
        let mut threads = self.threads.lock().expect("thread registry");
        let entry = threads.entry(thread_id.to_string()).or_insert_with(|| {
            let (sender, _) = broadcast::channel(EVENT_CAPACITY);
            Entry { sender, holders: 0 }
        });
        entry.holders += 1;
        entry.sender.subscribe()
    }

    /// Drop one local handle. Returns whether it was the last one.
    fn release(&self, thread_id: &str) -> bool {
        let mut threads = self.threads.lock().expect("thread registry");
        let Some(entry) = threads.get_mut(thread_id) else {
            return true;
        };
        entry.holders = entry.holders.saturating_sub(1);
        if entry.holders == 0 {
            threads.remove(thread_id);
            true
        } else {
            false
        }
    }

    fn sender(&self, thread_id: &str) -> Option<broadcast::Sender<ThreadEvent>> {
        self.threads
            .lock()
            .expect("thread registry")
            .get(thread_id)
            .map(|entry| entry.sender.clone())
    }

    /// Deliver an explicit lag marker to every live subscription.
    fn lag_all(&self, skipped: u64) {
        let senders: Vec<_> = self
            .threads
            .lock()
            .expect("thread registry")
            .values()
            .map(|entry| entry.sender.clone())
            .collect();
        for sender in senders {
            let _ = sender.send(ThreadEvent::Lagged { skipped });
        }
    }

    /// Drop every per-thread sender, so each subscription's stream reports
    /// `Closed` when the connection ends instead of waiting forever.
    fn close_all(&self) {
        self.threads.lock().expect("thread registry").clear();
    }
}

/// The handle whose drop releases one local subscription. Kept separate so
/// `ThreadSubscription::release` can ask whether it is the last **before**
/// consuming itself.
struct ReleaseGuard {
    thread_id: String,
    registry: Arc<Registry>,
    released: bool,
}

impl ReleaseGuard {
    /// Drop this local handle and report whether it was the last one.
    fn take(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        self.registry.release(&self.thread_id)
    }
}

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        if !self.released {
            self.registry.release(&self.thread_id);
        }
    }
}

/// Route notifications by `params.threadId` to the subscriber of that thread.
/// Broadcasts without a thread (`thread/started`, `remoteControl/…`) are not a
/// subscription's traffic, and server requests ride their own lossless stream
/// (the approval surface, #882) instead of this broadcast.
async fn dispatch(mut inbound: broadcast::Receiver<Inbound>, registry: Weak<Registry>) {
    loop {
        let event = inbound.recv().await;
        // Upgrade per event, never across the await above: a strong handle held
        // by this task would keep the registry (and this task) alive forever.
        let Some(registry) = registry.upgrade() else {
            return;
        };
        match event {
            Ok(Inbound::Notification { seq, method, params }) => {
                let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(sender) = registry.sender(thread_id) {
                    // No receiver means every local handle already dropped;
                    // the server stops sending once the connection unsubscribes
                    // or closes, so a dropped event costs nothing.
                    let _ = sender.send(ThreadEvent::Notification { seq, method, params });
                }
            }
            Ok(Inbound::Closed) => {
                registry.close_all();
                return;
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                // Losing events here would silently punch holes in a
                // transcript. Tell every live subscription how many were
                // dropped so its consumer can resync from `thread/read`.
                tracing::warn!(
                    "the codex connection's push stream outran the thread dispatcher by \
                     {skipped} event(s); marking every subscription lagged"
                );
                registry.lag_all(skipped);
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::codex::client::{CodexClient, CodexOptions};
    use crate::codex::schema::PinnedProbe;
    use crate::codex::test_server::{FakeServer, ScriptedThread};
    use crate::codex::transport::Endpoint;

    fn notification(event: ThreadEvent) -> (String, Value) {
        match event {
            ThreadEvent::Notification { method, params, .. } => (method, params),
            other => panic!("expected a notification, got {other:?}"),
        }
    }

    async fn connect(url: &str) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        CodexClient::connect(&CodexOptions::new(endpoint), &PinnedProbe)
            .await
            .expect("attach to the scripted app-server")
    }

    async fn connect_with(url: &str, defaults: ThreadCreationDefaults) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        CodexClient::connect(
            &CodexOptions::new(endpoint).with_new_thread_defaults(defaults),
            &PinnedProbe,
        )
        .await
        .expect("attach to the scripted app-server")
    }

    async fn connect_with_computer_use(
        url: &str,
        defaults: ThreadCreationDefaults,
        plan: crate::codex::computer_use::ProvisioningPlan,
    ) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        CodexClient::connect(
            &CodexOptions::new(endpoint)
                .with_new_thread_defaults(defaults)
                .with_computer_use(true, Some(plan)),
            &PinnedProbe,
        )
        .await
        .expect("attach to the scripted app-server")
    }

    /// Issue #1467: the `thread/start` config merger carries both
    /// `model_reasoning_summary` and the sanitized `mcp_servers.cua_repl`
    /// override in ONE object when the capability plan is present.
    #[test]
    fn start_config_merges_reasoning_summary_and_sanitized_cua_repl() {
        let plan = crate::codex::test_server::sample_computer_use_plan();
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Detailed),
            ..ThreadCreationDefaults::default()
        };
        let config = merge_start_config(defaults, Some(&plan)).expect("config");
        assert_eq!(
            config["model_reasoning_summary"], "detailed",
            "the reasoning summary is preserved beside the capability: {config}"
        );
        let cua = &config["mcp_servers"]["cua_repl"];
        assert_eq!(
            cua["command"], plan.command,
            "the sanitized command rides thread/start config: {config}"
        );
        let args = cua["args"].as_array().expect("args");
        assert!(args.iter().any(|arg| arg == "--disable-sandbox"), "{config}");
        assert_eq!(cua["env"]["CODEX_HOME"], "C:/Users/test/.codex");
        assert_eq!(
            cua["env"]["CODEX_CLI_PATH"],
            "C:/Program Files/WindowsApps/OpenAI.Codex/app/resources/codex.exe"
        );
        assert_eq!(cua["CUA_REPL_INSTRUCTIONS"], "Use the approved app");
        let text = config.to_string();
        let servers = config["mcp_servers"].as_object().expect("mcp_servers");
        assert_eq!(
            servers.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["cua_repl"],
            "only cua_repl is provisioned; Desktop's node_repl/codex_app/artifact_session stay excluded: {config}"
        );
        for forbidden in [
            "SKY_CUA_NATIVE_PIPE",
            "private-pipe",
            "BROWSER_USE_ACCESS_",
            "private-token",
            "artifact_session",
            "codex_app",
        ] {
            assert!(
                !text.contains(forbidden),
                "the merged config must stay sanitized (no `{forbidden}`): {config}"
            );
        }
        assert_eq!(plan.config()["mcp_servers"]["cua_repl"], cua.clone());
    }

    /// Issue #1467: with no provisioning plan (disabled or unavailable) the
    /// merged start config has no `cua_repl` key, and an empty default sends no
    /// config object at all.
    #[test]
    fn start_config_omits_cua_repl_without_a_provisioning_plan() {
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Concise),
            ..ThreadCreationDefaults::default()
        };
        let config = merge_start_config(defaults, None).expect("summary only");
        assert_eq!(
            config,
            json!({ "model_reasoning_summary": "concise" }),
            "no capability plan means no cua_repl key: {config}"
        );
        assert!(
            config.get("mcp_servers").is_none(),
            "disabled/unavailable provisioning must not create mcp_servers: {config}"
        );
        assert_eq!(
            merge_start_config(ThreadCreationDefaults::default(), None),
            None,
            "nothing configured sends no config object"
        );
    }

    /// Issue #1467: disabled or unsupported settings resolve no provisioning
    /// plan, so `thread/start` never carries capability config.
    #[test]
    fn disabled_or_unsupported_computer_use_resolves_no_provisioning_plan() {
        use crate::codex::computer_use::{ComputerUsePlatform, provisioning_plan_for_environment};
        use crate::codex::discovery::Environment;

        let environment = Environment::at_home(std::path::PathBuf::from("/tmp/codex-home"));
        assert!(
            provisioning_plan_for_environment(false, &environment, ComputerUsePlatform::Windows).is_none(),
            "disabled capability resolves no plan even with a Desktop fixture"
        );
        assert!(
            provisioning_plan_for_environment(true, &environment, ComputerUsePlatform::Unsupported).is_none(),
            "an unsupported platform resolves no plan"
        );
        assert!(
            provisioning_plan_for_environment(true, &environment, ComputerUsePlatform::Windows).is_none(),
            "an unavailable provider resolves no plan instead of failing the thread"
        );
    }

    /// Issue #1467: an enabled setting with an installed Desktop fixture
    /// resolves a plan whose sanitized override merges beside the reasoning
    /// summary in `thread/start`'s ONE config object.
    #[test]
    fn enabled_available_computer_use_resolves_plan_and_merges_start_config() {
        use crate::codex::computer_use::{ComputerUsePlatform, provisioning_plan_for_environment};
        use crate::codex::discovery::Environment;

        let root = tempfile::tempdir().expect("tempdir");
        let install = root.path().join("OpenAI.Codex");
        let resources = install.join("app/resources");
        let runtime = resources.join("cua_node");
        std::fs::create_dir_all(runtime.join("bin")).expect("runtime bin");
        std::fs::write(runtime.join("bin/node_repl.exe"), b"").expect("node_repl");
        std::fs::write(runtime.join("bin/node.exe"), b"").expect("node");
        std::fs::write(resources.join("codex.exe"), b"").expect("codex bundle");
        let plugin = resources.join("plugins/openai-bundled/plugins/unified-computer-use");
        std::fs::create_dir_all(&plugin).expect("plugin template");
        std::fs::write(plugin.join("manifest.json"), r#"{"version":"26.1215.41732"}"#)
            .expect("plugin manifest");
        let desktop = crate::codex::installation::DesktopInstallation {
            installed: true,
            package_version: Some("1.0".into()),
            install_location: Some(install),
            bundled_path: Some(resources.join("codex.exe")),
            bundled_binary: Some(resources.join("codex.exe")),
            bundled_version: Some("0.179.0".into()),
            ..Default::default()
        };
        let environment = Environment::at_home(root.path().join("codex-home")).with_desktop(desktop);
        let plan = provisioning_plan_for_environment(true, &environment, ComputerUsePlatform::Windows)
            .expect("enabled and available resolves a plan");
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Detailed),
            ..ThreadCreationDefaults::default()
        };
        let config = merge_start_config(defaults, Some(&plan)).expect("config");
        assert_eq!(config["model_reasoning_summary"], "detailed");
        assert_eq!(
            config["mcp_servers"]["cua_repl"]["command"], plan.command,
            "enabled and available merges the sanitized override: {config}"
        );
    }

    /// Issue #1467: the request log proves `thread/start` carries the sanitized
    /// `cua_repl` override while `thread/resume` carries no capability override
    /// and preserves a Desktop-loaded per-thread config.
    #[tokio::test]
    async fn thread_start_carries_cua_repl_and_resume_preserves_a_loaded_config() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        let loaded = json!({
            "mcp_servers": { "node_repl": { "command": "desktop-node" } },
            "model_reasoning_summary": "detailed",
        });
        server.seed_thread_config("thread-1", loaded.clone());
        let plan = crate::codex::test_server::sample_computer_use_plan();
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Detailed),
            ..ThreadCreationDefaults::default()
        };
        let client = connect_with_computer_use(&url, defaults, plan.clone()).await;

        client
            .threads()
            .start_with_origin(
                Some("/work/cola"),
                ThreadModel::default(),
                ThreadOrigin::ColaCreated,
            )
            .await
            .expect("start");
        let starts = server.start_params();
        assert_eq!(starts.len(), 1, "one thread/start: {starts:?}");
        assert_eq!(starts[0]["config"]["model_reasoning_summary"], "detailed");
        assert_eq!(
            starts[0]["config"]["mcp_servers"]["cua_repl"],
            plan.config()["mcp_servers"]["cua_repl"],
            "thread/start carries the sanitized cua_repl override: {starts:?}"
        );

        let Adoption::Subscribed(_first) = client.threads().adopt("thread-1").await.expect("adopt") else {
            panic!("must subscribe");
        };
        assert_eq!(
            server.resume_params(),
            vec![json!({ "threadId": "thread-1" })],
            "adopting carries no capability config or per-thread overrides"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(loaded.clone()),
            "the loaded Desktop config survives cola's adopt"
        );

        let second = connect_with_computer_use(&url, defaults, plan).await;
        let Adoption::Subscribed(_second) = second.threads().adopt("thread-1").await.expect("reattach")
        else {
            panic!("must subscribe");
        };
        for params in server.resume_params() {
            assert!(
                !params.to_string().contains("cua_repl") && params.get("config").is_none(),
                "thread/resume never carries capability config: {params:?}"
            );
        }
        assert_eq!(
            server.thread_config("thread-1"),
            Some(loaded),
            "re-attaching with no overrides leaves the loaded config intact"
        );
    }

    /// Issue #1467: only a `ColaCreated` thread receives the provisioning plan
    /// at `thread/start`; an adopted origin never does.
    #[tokio::test]
    async fn thread_start_with_adopted_origin_omits_the_provisioning_plan() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let plan = crate::codex::test_server::sample_computer_use_plan();
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Detailed),
            ..ThreadCreationDefaults::default()
        };
        let client = connect_with_computer_use(&url, defaults, plan).await;

        client
            .threads()
            .start_with_origin(Some("/work/cola"), ThreadModel::default(), ThreadOrigin::Adopted)
            .await
            .expect("start");
        let starts = server.start_params();
        assert_eq!(starts.len(), 1, "one thread/start: {starts:?}");
        assert_eq!(
            starts[0]["config"],
            json!({ "model_reasoning_summary": "detailed" }),
            "an adopted-origin thread must get no cua_repl plan: {starts:?}"
        );
    }

    /// Issue #898: cola creates the thread, so the configured pair rides on
    /// `thread/start` — exactly the values the file spelled, not a default.
    #[tokio::test]
    async fn thread_start_carries_the_configured_sandbox_and_approval_policy() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let client = connect_with(
            &url,
            ThreadCreationDefaults {
                sandbox: Some(SandboxMode::DangerFullAccess),
                approval_policy: Some(ApprovalPolicy::OnRequest),
                reasoning_summary: None,
            },
        )
        .await;

        let thread = client
            .threads()
            .start(Some("/work/cola"), ThreadModel::default())
            .await
            .expect("start");

        assert_eq!(thread.cwd, "/work/cola");
        let params = server.start_params();
        assert_eq!(params.len(), 1, "one thread/start: {params:?}");
        assert_eq!(params[0]["cwd"], "/work/cola");
        assert_eq!(params[0]["sandbox"], "danger-full-access");
        assert_eq!(params[0]["approvalPolicy"], "on-request");
    }

    /// Issue #900 + ADR-0142: the reasoning summary is a `thread/start`
    /// config override, and `thread/resume` carries none of the defaults.
    #[tokio::test]
    async fn thread_start_carries_the_reasoning_summary_and_resume_never_carries_defaults() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        let defaults = ThreadCreationDefaults {
            reasoning_summary: Some(ReasoningSummary::Detailed),
            ..ThreadCreationDefaults::default()
        };
        let client = connect_with(&url, defaults).await;

        client
            .threads()
            .start_with_origin(
                Some("/work/cola"),
                ThreadModel::default(),
                ThreadOrigin::ColaCreated,
            )
            .await
            .expect("start");
        let params = server.start_params();
        assert_eq!(
            params[0]["config"],
            json!({ "model_reasoning_summary": "detailed" }),
            "the summary rides thread/start's config: {params:?}"
        );
        assert!(
            params[0].get("sandbox").is_none() && params[0].get("approvalPolicy").is_none(),
            "the summary alone must not invent the other defaults: {params:?}"
        );

        let Adoption::Subscribed(_first) = client.threads().adopt("thread-1").await.expect("adopt") else {
            panic!("must subscribe");
        };
        assert_eq!(
            server.resume_params(),
            vec![json!({ "threadId": "thread-1" })],
            "adopting must not send per-thread settings or config overrides"
        );
    }

    /// Unset means "send nothing": the daemon's own default stays in force, so
    /// a client that did not configure a default behaves exactly as before #898.
    #[tokio::test]
    async fn thread_start_sends_no_overrides_when_they_are_unset() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let client = connect(&url).await;

        client
            .threads()
            .start_with_origin(
                Some("/work/cola"),
                ThreadModel::default(),
                ThreadOrigin::ColaCreated,
            )
            .await
            .expect("start");

        let params = server.start_params();
        assert_eq!(params.len(), 1, "one thread/start: {params:?}");
        assert_eq!(params[0], json!({ "cwd": "/work/cola" }));
    }

    /// ADR-0142: every `thread/resume` (adopt or re-attach) carries only the
    /// thread id, even when the client configured all new-thread defaults.
    #[tokio::test]
    async fn thread_resume_never_carries_creation_defaults() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));

        let defaults = ThreadCreationDefaults {
            sandbox: Some(SandboxMode::DangerFullAccess),
            approval_policy: Some(ApprovalPolicy::Never),
            reasoning_summary: Some(ReasoningSummary::Detailed),
        };
        let client = connect_with(&url, defaults).await;
        let Adoption::Subscribed(_first) = client.threads().adopt("thread-1").await.expect("adopt") else {
            panic!("must subscribe");
        };
        let second = connect_with(&url, defaults).await;
        let Adoption::Subscribed(_second) = second.threads().adopt("thread-1").await.expect("adopt") else {
            panic!("must subscribe");
        };
        assert_eq!(
            server.resume_params(),
            vec![
                json!({ "threadId": "thread-1" }),
                json!({ "threadId": "thread-1" })
            ],
            "resume must carry no sandbox, approvalPolicy or config"
        );
    }

    /// Spec #930: a new thread takes its model at creation, and **never** a
    /// provider — the daemon's config owns that fact.
    #[tokio::test]
    async fn thread_start_carries_the_chosen_model_without_a_provider() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let client = connect(&url).await;

        let thread = client
            .threads()
            .start(
                Some("/work/cola"),
                ThreadModel {
                    model: Some("deepseek-v4-pro"),
                },
            )
            .await
            .expect("start");

        let params = server.start_params();
        assert_eq!(params.len(), 1, "one thread/start: {params:?}");
        assert_eq!(params[0]["cwd"], "/work/cola");
        assert_eq!(params[0]["model"], "deepseek-v4-pro");
        assert!(
            params[0].get("modelProvider").is_none(),
            "a provider is a config fact, never a creation field: {params:?}"
        );
        assert_eq!(
            thread.model_provider, None,
            "the server named no provider because none was sent"
        );
    }

    /// Ticket #878 acceptance 1: the list is scoped to the directory, shows
    /// the stored titles, reads `sessionId` from the wire, and paging reaches
    /// the end (the scripted page size is 2, so five threads are three calls).
    #[tokio::test]
    async fn the_list_pages_to_the_end_for_the_directory() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        for index in 0..5 {
            server.seed_thread(ScriptedThread::adopted(
                &format!("thread-{index}"),
                &format!("session-root-{index}"),
                "/work/cola",
                &format!("title {index}"),
            ));
        }
        server.seed_thread(ScriptedThread::adopted(
            "thread-elsewhere",
            "session-elsewhere",
            "/work/other",
            "not this directory",
        ));
        // A sub-agent thread in the same directory keeps its parent, so the
        // neutral child filter (`parent_id`) sees it.
        let mut child = ScriptedThread::adopted(
            "thread-child",
            "session-root-0",
            "/work/cola",
            "a sub-agent thread",
        );
        child.parent_thread_id = Some("thread-0".to_string());
        server.seed_thread(child);
        let client = connect(&url).await;

        let sessions = client
            .threads()
            .list_all_page(Some("/work/cola"))
            .await
            .expect("the list pages to the end");

        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            [
                "thread-0",
                "thread-1",
                "thread-2",
                "thread-3",
                "thread-4",
                "thread-child"
            ]
        );
        assert!(sessions[5].is_child(), "a sub-agent thread keeps its parent");
        assert_eq!(sessions[0].title, "title 0");
        assert_eq!(sessions[3].directory, "/work/cola");
        assert_eq!(
            sessions[0].time.as_ref().map(|time| time.updated),
            Some(1_700_000_000)
        );
        assert_eq!(server.list_calls(), 3, "6 threads at 2 per page is 3 calls");

        let params = server.list_params();
        assert_eq!(params[0]["cwd"], "/work/cola");
        assert_eq!(
            params[0]["sourceKinds"],
            json!(INTERACTIVE_SOURCE_KINDS),
            "the list asks for the interactive source kinds"
        );
        assert!(params[0].get("cursor").is_none(), "the first page has no cursor");
        assert_eq!(params[1]["cursor"], "2");
        assert_eq!(params[2]["cursor"], "4");
    }

    /// #1435: Codex's neutral list applies parent/directory/limit locally and
    /// never sends unsupported query parameters on `thread/list`.
    #[tokio::test]
    async fn list_sessions_applies_structural_query_locally_without_wire_filters() {
        use crate::backend::Backend;
        use crate::backend::types::{ParentFilter, SessionListQuery};

        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-a",
            "session-a",
            "/work/cola",
            "root a",
        ));
        let mut child = ScriptedThread::adopted("thread-child", "session-child", "/work/cola", "child");
        child.parent_thread_id = Some("thread-a".to_string());
        server.seed_thread(child);
        server.seed_thread(ScriptedThread::adopted(
            "thread-b",
            "session-b",
            "/work/other",
            "root b",
        ));
        server.seed_thread(ScriptedThread::adopted(
            "thread-c",
            "session-c",
            "/work/cola",
            "root c",
        ));
        let client = connect(&url).await;

        let ids = |list: &crate::backend::types::SessionList| {
            list.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
        };

        let roots = Backend::list_sessions(
            &client,
            SessionListQuery {
                parent: ParentFilter::RootsOnly,
                ..Default::default()
            },
        )
        .await
        .expect("roots list");
        assert_eq!(ids(&roots), ["thread-a", "thread-b", "thread-c"]);
        assert!(!roots.truncated);

        let children = Backend::list_sessions(
            &client,
            SessionListQuery {
                parent: ParentFilter::ChildrenOf("thread-a".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("children list");
        assert_eq!(ids(&children), ["thread-child"]);

        let directory = Backend::list_sessions(
            &client,
            SessionListQuery {
                directory: Some("/work/cola".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("directory list");
        assert_eq!(ids(&directory), ["thread-a", "thread-child", "thread-c"]);

        let limited = Backend::list_sessions(
            &client,
            SessionListQuery {
                directory: Some("/work/cola".to_string()),
                limit: Some(2),
                ..Default::default()
            },
        )
        .await
        .expect("limited list");
        assert_eq!(ids(&limited), ["thread-a", "thread-child"]);
        assert!(
            limited.truncated,
            "more matching threads than the limit is truncated"
        );

        let exact = Backend::list_sessions(
            &client,
            SessionListQuery {
                limit: Some(4),
                ..Default::default()
            },
        )
        .await
        .expect("exact limit list");
        assert_eq!(ids(&exact).len(), 4);
        assert!(!exact.truncated, "keeping every matching thread is not truncated");

        for params in server.list_params() {
            assert!(
                params.get("parentID").is_none()
                    && params.get("directory").is_none()
                    && params.get("limit").is_none()
                    && params.get("order").is_none(),
                "Codex emulates the structural query locally: {params:?}"
            );
        }
    }

    /// Issue #962: a sub-agent thread is a thread's child, not a session the
    /// session list offers. `thread/list` filters by `sourceKinds`, so this
    /// pins the constant the request sends — the one place a future change
    /// could quietly start listing sub-agent threads — against every
    /// `subAgent*` kind the pinned app-server spells. It deliberately tests
    /// unchanged list behavior (the ticket's acceptance 5); the rendering the
    /// ticket adds is held by `cards::a_collab_call_and_a_child_activity_render_on_the_card`.
    #[test]
    fn the_interactive_source_filter_never_lists_a_sub_agent_thread() {
        for kind in [
            "subAgent",
            "subAgentReview",
            "subAgentCompact",
            "subAgentThreadSpawn",
            "subAgentOther",
        ] {
            assert!(
                !INTERACTIVE_SOURCE_KINDS.contains(&kind),
                "{kind} must stay out of cola's session list"
            );
        }
        assert_eq!(
            INTERACTIVE_SOURCE_KINDS,
            &["cli", "vscode", "appServer"],
            "the interactive set is pinned; widening it is a product decision"
        );
    }

    /// `thread/read` returns one thread with the same identity fields; a title
    /// falls back to the preview when the thread was never named.
    #[tokio::test]
    async fn read_returns_one_thread_and_title_falls_back_to_the_preview() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::never_run(
            "thread-new",
            "session-root",
            "/work/cola",
        ));
        let client = connect(&url).await;

        let thread = client.threads().read("thread-new", false).await.expect("read");
        assert_eq!(thread.id, "thread-new");
        assert_eq!(thread.session_id, "session-root");
        assert_eq!(thread.title(), "", "a never-run thread has no preview yet");
        assert_eq!(thread.cwd, "/work/cola");
    }

    /// Ticket #878 acceptance 2: adopting a thread with history subscribes it,
    /// and an item event for it arrives on this connection.
    #[tokio::test]
    async fn adopting_a_thread_with_history_streams_its_items() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        let Adoption::Subscribed(mut subscription) = client
            .threads()
            .adopt("thread-1")
            .await
            .expect("adopt the thread")
        else {
            panic!("a thread with history must subscribe");
        };
        assert_eq!(subscription.thread().session_id, "session-root");
        assert_eq!(server.resume_calls(), 1);
        server.wait_for_subscribers("thread-1", 1).await;

        assert_eq!(server.push_item("thread-1", "item-1", "hello from the server"), 1);
        let event = tokio::time::timeout(Duration::from_secs(2), subscription.next_event())
            .await
            .expect("the item arrives on this connection")
            .expect("a thread event");
        let (method, params) = notification(event);
        assert_eq!(method, "item/completed");
        assert_eq!(params["item"]["text"], "hello from the server");
        assert_eq!(params["threadId"], "thread-1");
    }

    /// Ticket #878 acceptance 3: a never-run thread reports the documented
    /// state, not a transport error, and leaves no local subscription behind.
    #[tokio::test]
    async fn adopting_a_never_run_thread_reports_no_history_yet() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::never_run(
            "thread-new",
            "session-root",
            "/work/cola",
        ));
        let client = connect(&url).await;

        let adoption = client
            .threads()
            .adopt("thread-new")
            .await
            .expect("a never-run thread is a state, not a failure");

        assert!(matches!(adoption, Adoption::NoHistoryYet));
        assert_eq!(server.subscribers("thread-new"), 0);
        assert_eq!(
            server.unsubscribe_calls(),
            0,
            "this connection never subscribed, so it sends no unsubscribe"
        );
    }

    /// Ticket #878 acceptance 4: a rename reaches the server and the next list
    /// read shows it.
    #[tokio::test]
    async fn a_rename_round_trips_through_the_next_list() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "first message");
        thread.name = None;
        server.seed_thread(thread);
        let client = connect(&url).await;

        let listed = client
            .threads()
            .list_all_page(Some("/work/cola"))
            .await
            .expect("list");
        assert_eq!(listed[0].title, "first message");

        client
            .threads()
            .rename("thread-1", "renamed in Feishu")
            .await
            .expect("rename");
        assert_eq!(
            server.thread_name("thread-1").as_deref(),
            Some("renamed in Feishu")
        );

        let listed = client
            .threads()
            .list_all_page(Some("/work/cola"))
            .await
            .expect("re-list");
        assert_eq!(listed[0].title, "renamed in Feishu");
    }

    /// Ticket #878 acceptance 5: two connections subscribe to one thread;
    /// releasing one leaves the other's stream intact (the spike's guarantee
    /// that `thread/unsubscribe` does not unload a thread another subscriber
    /// holds).
    #[tokio::test]
    async fn releasing_one_subscription_leaves_another_connection_streaming() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "shared thread",
        ));
        let first = connect(&url).await;
        let second = connect(&url).await;

        let Adoption::Subscribed(mut first_subscription) =
            first.threads().adopt("thread-1").await.expect("first adopts")
        else {
            panic!("the first connection must subscribe");
        };
        let Adoption::Subscribed(mut second_subscription) =
            second.threads().adopt("thread-1").await.expect("second adopts")
        else {
            panic!("the second connection must subscribe");
        };
        server.wait_for_subscribers("thread-1", 2).await;

        assert_eq!(
            server.push_item("thread-1", "item-1", "both see this"),
            2,
            "a subscribed thread fans out to both connections"
        );
        for subscription in [&mut first_subscription, &mut second_subscription] {
            let event = tokio::time::timeout(Duration::from_secs(2), subscription.next_event())
                .await
                .expect("both streams receive the first item")
                .expect("a thread event");
            let (_, params) = notification(event);
            assert_eq!(params["item"]["text"], "both see this");
        }

        let status = first_subscription
            .release()
            .await
            .expect("release the first subscription");
        assert_eq!(status, Some(UnsubscribeStatus::Unsubscribed));
        assert_eq!(server.subscribers("thread-1"), 1, "only the first left");

        assert_eq!(
            server.push_item("thread-1", "item-2", "only the second sees this"),
            1,
            "the remaining connection still owns the subscription"
        );
        let event = tokio::time::timeout(Duration::from_secs(2), second_subscription.next_event())
            .await
            .expect("the remaining stream is intact")
            .expect("a thread event");
        let (_, params) = notification(event);
        assert_eq!(params["item"]["text"], "only the second sees this");

        assert_eq!(
            second_subscription
                .release()
                .await
                .expect("release the last subscription"),
            Some(UnsubscribeStatus::Unsubscribed)
        );
        assert_eq!(server.subscribers("thread-1"), 0);
    }

    /// Two local handles on one connection: releasing either one must not send
    /// `thread/unsubscribe` while the other still reads.
    #[tokio::test]
    async fn a_second_local_handle_keeps_the_server_subscription() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "shared thread",
        ));
        let client = connect(&url).await;

        let Adoption::Subscribed(first) = client.threads().adopt("thread-1").await.expect("adopt") else {
            panic!("must subscribe");
        };
        let Adoption::Subscribed(mut second) = client.threads().adopt("thread-1").await.expect("adopt")
        else {
            panic!("must subscribe");
        };
        assert_eq!(server.subscribers("thread-1"), 1, "one connection, two resumes");

        assert_eq!(
            first.release().await.expect("release one handle"),
            None,
            "another local handle still holds the thread"
        );
        assert_eq!(server.unsubscribe_calls(), 0);

        assert_eq!(server.push_item("thread-1", "item-1", "still streaming"), 1);
        let event = tokio::time::timeout(Duration::from_secs(2), second.next_event())
            .await
            .expect("the remaining handle still reads")
            .expect("a thread event");
        let (_, params) = notification(event);
        assert_eq!(params["item"]["text"], "still streaming");

        assert_eq!(
            second.release().await.expect("release the last handle"),
            Some(UnsubscribeStatus::Unsubscribed)
        );
        assert_eq!(server.unsubscribe_calls(), 1);
    }

    /// A subscription owns what it needs: it keeps streaming after the
    /// [`Threads`] surface (and the client) that handed it out is dropped,
    /// because the dispatcher lives with the registry, not with that surface.
    #[tokio::test]
    async fn a_subscription_outlives_the_surface_that_created_it() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let mut subscription = {
            let client = connect(&url).await;
            let Adoption::Subscribed(subscription) = client.threads().adopt("thread-1").await.expect("adopt")
            else {
                panic!("must subscribe");
            };
            subscription
        };
        server.wait_for_subscribers("thread-1", 1).await;

        assert_eq!(server.push_item("thread-1", "item-1", "still here"), 1);
        let event = tokio::time::timeout(Duration::from_secs(2), subscription.next_event())
            .await
            .expect("the stream survives the surface")
            .expect("a thread event");
        let (_, params) = notification(event);
        assert_eq!(params["item"]["text"], "still here");
    }

    /// A connection that dies ends the subscription's stream instead of
    /// leaving `next_event` waiting forever, and later reads fail rather than
    /// hanging on a response that cannot come.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_lost_connection_ends_the_subscription() {
        let directory = crate::codex::test_server::socket_tempdir();
        let socket = directory.path().join("app-server.sock");
        let server = FakeServer::unix(&socket, "codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let endpoint = Endpoint::Unix(socket.clone());
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint).with_proxy_binary(crate::codex::test_server::proxy_helper()),
            &PinnedProbe,
        )
        .await
        .expect("attach");
        let Adoption::Subscribed(mut subscription) = client.threads().adopt("thread-1").await.expect("adopt")
        else {
            panic!("must subscribe");
        };

        server.die().await;
        // The real proxy keeps stdout open after the daemon socket closes, so
        // the transport watches the control path; a shut-down daemon removes
        // it, and that is this connection's loss.
        let _ = std::fs::remove_file(&socket);

        let ended = tokio::time::timeout(Duration::from_secs(2), subscription.next_event())
            .await
            .expect("the stream ends instead of hanging forever");
        assert!(ended.is_err(), "a closed connection is not an event: {ended:?}");
        assert!(
            client.threads().read("thread-1", false).await.is_err(),
            "a read after the socket died fails instead of waiting for a response"
        );
    }

    #[test]
    fn only_the_documented_no_rollout_answer_is_a_named_state() {
        let id = "019a";
        assert!(is_no_rollout(
            Some(-32600),
            id,
            "no rollout found for thread id 019a"
        ));
        // Near matches stay errors: another thread's id, the right phrase in
        // the wrong shape, another code, or no code at all.
        assert!(!is_no_rollout(
            Some(-32600),
            id,
            "no rollout found for thread id 019b"
        ));
        assert!(!is_no_rollout(
            Some(-32600),
            id,
            "prefix: no rollout found for thread id 019a"
        ));
        assert!(!is_no_rollout(
            Some(-32600),
            id,
            "no rollout found for thread id 019a and more"
        ));
        assert!(!is_no_rollout(Some(-32600), id, "no rollout found"));
        assert!(!is_no_rollout(
            Some(-32602),
            id,
            "no rollout found for thread id 019a"
        ));
        assert!(!is_no_rollout(None, id, "no rollout found for thread id 019a"));
    }

    /// `SessionListInfo` has no field for the session tree root, so a list row
    /// is selection/display only: `/attach` must take the root from
    /// `thread/read` (or the resume response), never from the listed id. This
    /// pins the decision the list API cannot express.
    #[tokio::test]
    async fn the_session_root_comes_from_read_not_the_list_row() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        let listed = client
            .threads()
            .list_all_page(Some("/work/cola"))
            .await
            .expect("list");
        assert_eq!(listed[0].id, "thread-1");

        let thread = client
            .threads()
            .read(&listed[0].id, false)
            .await
            .expect("the attach read");
        assert_eq!(thread.session_id, "session-root");
        assert_ne!(
            thread.session_id, thread.id,
            "the root is read from the wire, never derived from the thread id"
        );
    }

    /// A cancelled adopt releases its local holder: without RAII the phantom
    /// holder makes the next handle look non-last and the release below skips
    /// `thread/unsubscribe` (this test then fails on the call count).
    #[tokio::test]
    async fn cancelling_an_adopt_releases_the_local_holder() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        server.silence_next_resume();

        let cancelled =
            tokio::time::timeout(Duration::from_millis(150), client.threads().adopt("thread-1")).await;
        assert!(cancelled.is_err(), "the resume is deliberately unanswered");
        server.wait_for_resume_calls(1).await;
        assert_eq!(
            client.threads().local_holders("thread-1"),
            0,
            "a cancelled adopt must not leave a phantom holder"
        );

        // A real adopt on the same thread must still be the last holder, so
        // its release reaches the server.
        let Adoption::Subscribed(subscription) = client.threads().adopt("thread-1").await.expect("adopt")
        else {
            panic!("must subscribe");
        };
        assert_eq!(
            subscription.release().await.expect("release"),
            Some(UnsubscribeStatus::Unsubscribed)
        );
        assert_eq!(server.unsubscribe_calls(), 1);
    }

    /// A dispatcher that falls behind the connection's push stream delivers an
    /// explicit lag marker instead of silently skipping events: every live
    /// subscriber learns how many were dropped and can resync.
    #[tokio::test]
    async fn a_lagging_dispatcher_tells_subscriptions_how_many_events_were_lost() {
        let registry = Arc::new(Registry::default());
        let mut events = registry.subscribe("thread-1");
        let (inbound, receiver) = broadcast::channel::<Inbound>(1);
        let dispatcher = tokio::spawn(dispatch(receiver, Arc::downgrade(&registry)));

        // Three sends with no await in between over a capacity-1 channel: the
        // dispatcher has to observe two losses before the last event.
        for text in ["dropped-1", "dropped-2", "delivered"] {
            inbound
                .send(Inbound::Notification {
                    seq: 1,
                    method: "item/completed".to_string(),
                    params: json!({
                        "threadId": "thread-1",
                        "item": { "type": "agentMessage", "id": "i", "text": text },
                    }),
                })
                .expect("the test receiver is alive");
        }

        let marker = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("the lag marker arrives")
            .expect("the subscription is open");
        assert_eq!(marker, ThreadEvent::Lagged { skipped: 2 });

        let delivered = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("the retained event arrives")
            .expect("the subscription is open");
        let (method, params) = notification(delivered);
        assert_eq!(method, "item/completed");
        assert_eq!(params["item"]["text"], "delivered");

        dispatcher.abort();
    }
}
