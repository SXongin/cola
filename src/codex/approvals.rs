//! Server-initiated approvals and questions (spec #860, ticket #882).
//!
//! app-server asks the *client* for decisions: a command/file-change approval,
//! an additional-permission grant, a tool's user input or an MCP elicitation.
//! They are JSON-RPC requests with an id the **server** owns, so answering one
//! is a response frame on this connection — never a client call
//! ([`RpcConnection::respond`]).
//!
//! The server numbers those ids per **connection** and restarts the counter on
//! a reconnect, so the wire id alone does not identify a request across
//! connections. The bridge, however, keys its long-lived records by the neutral
//! id for the whole process — the double-click guard, the surfaced set, the
//! persisted card surfaces — so this module mints each neutral id with its connection's
//! own tag (`Approvals::request_key`). Without it, a request from a new
//! connection could be mistaken for one an earlier connection already answered,
//! and its click would be re-served as "already answered" instead of answered
//! (issue #896; the same collision as #893).
//!
//! The spike (ADR-0090's amendment, question 1) established the peer property
//! this module preserves: an approval is delivered to **every subscriber** of
//! the thread, and an answer from the non-initiating client resolves it on all
//! of them. The adapter therefore never filters by "who started the turn":
//! every connection records every approval it receives, and the first answer
//! (from either side) is the one the server acts on. `serverRequest/resolved`
//! is the server's own word that a request is gone, so the record drops it and
//! the bridge's existing stale-card sweep withdraws the Feishu card — a card
//! that stayed clickable after another client answered would be the regression
//! the ticket names.
//!
//! # The neutral projection
//!
//! The bridge never sees a Codex wire name. Each request is projected onto the
//! neutral [`PermissionRequest`] / [`QuestionRequest`] the poll-shaped
//! `Backend` already serves, exactly as #879 projected the read model:
//!
//! - `item/commandExecution/requestApproval`, `execCommandApproval` and
//!   `item/permissions/requestApproval` → a permission ask;
//! - `item/fileChange/requestApproval`, `applyPatchApproval` → a permission ask;
//! - `item/tool/requestUserInput` and a form-mode `mcpServer/elicitation/request`
//!   → a question form.
//!
//! The wire reply is where the variants live. The card offers only what cola
//! can express — `once` → `accept`, `always` → `acceptForSession` **only where
//! the method's response schema advertises it**, `reject` → `decline` — and a
//! request cola cannot express is declined explicitly rather than approximated.
//! An unknown server request is refused with a JSON-RPC error naming the
//! method, so the server never waits on a client that will not answer.
//!
//! # Which decisions are offered, and how confidently
//!
//! The session-scoped control is a per-method capability read from the
//! **response schemas** of the attached server: [`super::schema::Surface`]
//! records the approval methods whose generated response advertises
//! `acceptForSession` (or the legacy `approved_for_session`), and this module
//! consults that set ([`advertises_session_decision`]). The pinned `0.166.0`
//! surface contributes the four it advertises; a probed newer daemon
//! contributes only what its own generated files declare, so a server that
//! kept the method but dropped the variant gets no "always" control.
//! `item/permissions/requestApproval` is never in the set: its response is a
//! granted profile with a `turn`/`session` scope, not an `acceptForSession`
//! decision. A method outside the set never shows the session control, and a
//! stale `always` reply against it is declined rather than approximated.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::backend::types::{
    FormAnswer, FormFieldKind, FormValue, PermissionOptionKind, PermissionRequest, QuestionInfo,
    QuestionOption, QuestionRequest, default_permission_options,
};
use crate::error::{BridgeError, Result};

use super::approval_warning::{abandoned_summary, clip, warn_abandoned};
use super::backend::Projections;
use super::error::CodexError;
use super::transport::{RESPONSE_WRITE_TIMEOUT, RpcConnection, ServerEvent};

/// The JSON-RPC error code for a method this client does not implement.
const METHOD_NOT_FOUND: i64 = -32601;

/// The JSON-RPC error code for an implementation-defined server error — here,
/// a request refused because the connection already holds too many unresolved
/// decisions.
const TOO_MANY_PENDING: i64 = -32000;

/// The operator-only diagnostic trace for server-initiated requests (#1093).
///
/// Any set value (`summary`, `1`, an empty string) emits a bounded summary at
/// INFO plus the decode outcome at DEBUG; `raw` inlines the whole params
/// object at DEBUG, because ADR-0048's level policy keeps full payload dumps
/// off INFO. Unset means neither line exists, so production's log volume is
/// unchanged. This var only observes: no projection, card or answer depends
/// on it.
const TRACE_ENV: &str = "COLA_CODEX_TRACE_REQUESTS";

/// How many params keys the summary lists before it counts the rest.
const TRACE_KEYS_MAX: usize = 12;

/// How many unresolved server decisions one connection may retain.
///
/// The stream that feeds this record is bounded (transport
/// `SERVER_EVENT_CAPACITY`), but a peer can still leave requests unanswered:
/// each is retained until the server resolves it, and a peer that never does
/// would grow this map for the connection's lifetime. A turn blocks on one
/// decision at a time, so a backlog this size is abuse rather than work. The
/// **excess is refused by name** and never retained; an already-waiting
/// decision is never evicted to make room, because that one may still be the
/// card a user is about to answer.
const MAX_PENDING: usize = 64;

/// One approval/question request a server is waiting on, keyed by the canonical
/// spelling of its id.
#[derive(Clone)]
struct Pending {
    /// The exact JSON-RPC id the server chose; the response frame must echo it
    /// verbatim (a string id stays a string, a number stays a number).
    id: Value,
    /// Connection-tagged key kept for `serverRequest/resolved` after a replay rekey.
    wire_key: String,
    method: String,
    /// The thread whose turn is blocked on this request (issue #1442): an idle
    /// detach must not release a subscription with a decision still pending.
    thread_id: Option<String>,
    /// The thread's working directory when the adapter knew it. The bridge
    /// lists pending requests per known directory; an unknown directory is
    /// surfaced under the first one that asks, never dropped.
    directory: Option<String>,
    /// The raw params, for the reply variants that echo them (a requested
    /// permission profile, an elicitation's answer shape).
    params: Value,
    permission: Option<PermissionRequest>,
    question: Option<QuestionRequest>,
    /// The token of the answer currently being written, when one is. The entry
    /// stays in the map so `serverRequest/resolved` can remove it while the
    /// send is in flight; it is hidden from the polled lists until the send
    /// commits or fails. `None` means the request is idle and answerable.
    replying: Option<u64>,
}

impl Pending {
    fn is_permission(&self) -> bool {
        self.permission.is_some()
    }

    fn is_question(&self) -> bool {
        self.question.is_some()
    }
}

/// The approvals/questions one connection has received and not yet resolved.
///
/// Cloning is not needed: [`super::client::CodexClient`] holds one `Arc` and
/// its clones share it, exactly like the read-model cache.
pub(crate) struct Approvals {
    pending: Mutex<HashMap<String, Pending>>,
    /// This connection's namespace for the neutral request ids. The server
    /// numbers its JSON-RPC requests per **connection** and restarts the
    /// counter, so the wire id alone does not identify a request across a
    /// reconnect. The bridge keys several long-lived records by the neutral id
    /// — the double-click guard, the surfaced set, the persisted card surfaces
    /// — for the life of the cola process, so two requests from two connections must
    /// never share one (issue #896; the same collision as #893). The tag is
    /// random rather than a counter because a persisted card surface outlives
    /// the process: a fresh process must not re-adopt a dead connection's card
    /// as the new request's own.
    tag: String,
    /// The approval methods the attached server's own response schemas
    /// advertise a session decision for (ticket #882). Production always
    /// supplies this from the probed surface — [`Approvals::new`] — so a newer
    /// daemon that kept a method but dropped `acceptForSession` gets no
    /// "always" control and an unadvertised decision is never sent.
    session_decisions: BTreeSet<String>,
    /// How long a reply may wait for the writer's queue, in milliseconds. Zero
    /// means the transport's [`RESPONSE_WRITE_TIMEOUT`]; tests lower it so a
    /// stalled-writer path runs without waiting seconds.
    reply_timeout_ms: AtomicU64,
    /// The watcher task. Aborted when the last client holding this record is
    /// dropped, so a replaced attachment stops recording into a map nothing
    /// reads.
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The next reply token. A token distinguishes this send from a resolved or
    /// replaced entry with the same id, so a late guard can only touch its own
    /// in-flight state.
    next_reply: AtomicU64,
    /// Count of server-request frames this watcher finished ingesting, for the
    /// replay recovery barrier (#1298).
    server_events_processed: tokio::sync::watch::Sender<u64>,
}

impl Default for Approvals {
    /// The pinned surface's session decisions, for a record built without an
    /// attached server (tests, and a hermetic construction). Production goes
    /// through [`Approvals::new`] with the probed surface, so this default is
    /// never what an attached client offers a newer daemon.
    fn default() -> Self {
        Self::new(super::schema::Surface::pinned().session_decisions())
    }
}

impl Drop for Approvals {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().expect("approval tasks").drain(..) {
            task.abort();
        }
    }
}

impl Approvals {
    /// Record server requests against one attached server, whose advertised
    /// session decisions are `session_decisions`.
    pub(crate) fn new(session_decisions: BTreeSet<String>) -> Self {
        // 48 random bits: enough that a fresh process never re-adopts a card
        // persisted for a dead connection (see the field's own note).
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        Self {
            pending: Mutex::new(HashMap::new()),
            tag: uuid[..12].to_string(),
            session_decisions,
            reply_timeout_ms: AtomicU64::new(0),
            tasks: Mutex::new(Vec::new()),
            next_reply: AtomicU64::new(0),
            server_events_processed: tokio::sync::watch::channel(0).0,
        }
    }

    /// Wait for queued server-request frames; `false` means closed before settling (#1298).
    pub(crate) async fn sync_server_events(&self, connection: &RpcConnection) -> bool {
        let target = connection.server_events_sent();
        let mut processed = self.server_events_processed.subscribe();
        loop {
            let value = *processed.borrow_and_update();
            if value >= target {
                return value != u64::MAX;
            }
            if processed.changed().await.is_err() {
                return false;
            }
        }
    }

    fn reply_timeout(&self) -> Duration {
        let millis = self.reply_timeout_ms.load(Ordering::Relaxed);
        if millis == 0 {
            RESPONSE_WRITE_TIMEOUT
        } else {
            Duration::from_millis(millis)
        }
    }

    #[cfg(test)]
    fn set_reply_timeout(&self, timeout: Duration) {
        self.reply_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    /// Start consuming this connection's server requests and resolutions. The
    /// task holds a weak reference, so the record's own `Drop` is the lifetime
    /// edge (the same shape the projections' subscribers use).
    ///
    /// The stream is the connection's **lossless** one, not the notification
    /// broadcast: a request dropped by a lagged fan-out leaves a server waiting
    /// forever with no card, and a dropped resolution leaves a card clickable
    /// for a request nobody waits on. Those are decisions, not transcript
    /// events a reader can repair from a later read, so they never share the
    /// lossy path.
    ///
    /// The close signal is watched beside the stream on purpose: when the
    /// stream overflowed, the `Closed` frame could not be queued, so this is
    /// the only edge that still clears the pending set.
    pub(crate) fn watch(self: &Arc<Self>, connection: &RpcConnection, projections: &Arc<Projections>) {
        // One connection installs one approval record (`CodexClient::connect`);
        // a second taker would silently record nothing, so say so loudly.
        let Some(mut server_events) = connection.take_server_events() else {
            tracing::warn!("the codex connection's server-request stream was already taken");
            return;
        };
        let mut closing = connection.closing();
        let approvals = Arc::downgrade(self);
        let connection = connection.clone();
        let projections = Arc::clone(projections);
        // Resolved once per connection: the diagnostic var is an operator's
        // restart-time switch, not something a running process is expected to
        // pick up mid-stream.
        let trace = TraceMode::from_env();
        let task = tokio::spawn(async move {
            let mut processed_count = 0u64;
            loop {
                // Checked before the select as well: a connection closed
                // before this task first ran has no pending `changed()` to
                // wake it.
                if *closing.borrow() {
                    Self::drain_and_clear(&approvals, &projections, &mut server_events, trace).await;
                    return;
                }
                let event = tokio::select! {
                    event = server_events.recv() => event,
                    changed = closing.changed() => {
                        // A dropped sender means no later value can arrive, so
                        // the connection is gone for good rather than merely
                        // still-closing.
                        if changed.is_err() {
                            Self::drain_and_clear(&approvals, &projections, &mut server_events, trace)
                            .await;
                            return;
                        }
                        continue;
                    }
                };
                match event {
                    Some(ServerEvent::Request { id, method, params }) => {
                        let Some(approvals) = approvals.upgrade() else {
                            return;
                        };
                        approvals
                            .ingest(&connection, &projections, id, method, params, trace)
                            .await;
                        processed_count += 1;
                        approvals.server_events_processed.send_replace(processed_count);
                    }
                    Some(ServerEvent::Resolved { params }) => {
                        let Some(approvals) = approvals.upgrade() else {
                            return;
                        };
                        approvals.resolve(&params);
                        processed_count += 1;
                        approvals.server_events_processed.send_replace(processed_count);
                    }
                    // The socket is gone: no answer can reach the server, so
                    // every pending request must stop being listed and no card
                    // may stay clickable. The watcher holds a connection clone,
                    // so it is this frame — not the drop — that ends the loop.
                    Some(ServerEvent::Closed) | None => {
                        Self::drain_and_clear(&approvals, &projections, &mut server_events, trace).await;
                        return;
                    }
                }
            }
        });
        self.tasks.lock().expect("approval tasks").push(task);
    }

    /// Drain requests the transport already queued before the close was seen,
    /// then forget every pending request. #1093 promises one trace line per
    /// dispatched request, so the close edge must not drop the frames the
    /// watcher had not consumed; their replies now fail on the closed socket
    /// and are logged like any other failed reply, but the diagnostic line is
    /// what must survive.
    async fn drain_and_clear(
        approvals: &std::sync::Weak<Approvals>,
        projections: &Arc<Projections>,
        server_events: &mut tokio::sync::mpsc::Receiver<ServerEvent>,
        trace: TraceMode,
    ) {
        let Some(approvals) = approvals.upgrade() else {
            return;
        };
        let mut unnamed = Vec::new();
        let mut queued: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        while let Ok(event) = server_events.try_recv() {
            match event {
                ServerEvent::Request { id, method, params } => {
                    let key = approvals.request_key(&id);
                    let summary = abandoned_summary(key.as_deref(), &method, request_session(&params));
                    if let Some(key) = &key {
                        queued.insert(key.clone(), summary);
                    } else {
                        unnamed.push(summary);
                    }
                    // Trace only: the socket is gone, so inserting the request
                    // would expose a card whose reply cannot be sent.
                    let _ =
                        approvals.trace_and_decode(trace, &method, key.as_deref(), &id, &params, projections);
                }
                ServerEvent::Resolved { params } => {
                    if let Some(id) = params.get("requestId")
                        && let Some(key) = approvals.request_key(id)
                    {
                        queued.remove(&key);
                    }
                    approvals.resolve(&params);
                }
                ServerEvent::Closed => {}
            }
        }
        let mut abandoned = unnamed;
        abandoned.extend(queued.into_values());
        abandoned.extend(approvals.take_pending_summaries());
        warn_abandoned(&mut abandoned);
        approvals.server_events_processed.send_replace(u64::MAX);
    }

    /// Forget every pending request: the connection they arrived on is gone,
    /// so no answer can reach the server and the cards must not stay
    /// clickable. Returns a bounded, sorted summary naming each dropped request.
    fn take_pending_summaries(&self) -> Vec<String> {
        let mut pending = self.pending.lock().expect("pending approvals");
        let mut entries: Vec<(String, Pending)> = pending.drain().collect();
        drop(pending);
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        entries
            .into_iter()
            .map(|(key, pending)| {
                abandoned_summary(Some(&key), &pending.method, pending.thread_id.as_deref())
            })
            .collect()
    }

    /// Whether `thread_id` has any unresolved server request on this
    /// connection (including one whose reply is in flight).
    pub(crate) fn has_pending_for_thread(&self, thread_id: &str) -> bool {
        self.pending
            .lock()
            .expect("pending approvals")
            .values()
            .any(|pending| pending.thread_id.as_deref() == Some(thread_id))
    }

    /// The diagnostic half of [`Self::ingest`]: one `session` span, the trace
    /// line, and the decode-outcome line, returned for the caller to store (or
    /// ignore, on the close path).
    fn trace_and_decode(
        &self,
        trace: TraceMode,
        method: &str,
        key: Option<&str>,
        id: &Value,
        params: &Value,
        projections: &Arc<Projections>,
    ) -> std::result::Result<Decoded, Decode> {
        let span = start_request_diagnostics(trace, method, key, id, params);
        let decoded = decode_request(method, params, projections, &self.session_decisions);
        log_decode_outcome(span.as_ref(), key, id, method, &decoded);
        decoded
    }

    /// The neutral id of one wire request on **this** connection: a
    /// wire-type-preserving encoding of the JSON-RPC id (a string id and a
    /// number id are distinct protocol `RequestId`s) plus this record's
    /// namespace tag. The card carries it back, so it must round-trip exactly
    /// (`take_permission`/`take_question` look it up) and it must never
    /// describe a request another connection received.
    fn request_key(&self, id: &Value) -> Option<String> {
        let (prefix, text) = match id {
            Value::String(text) => ("s", text.clone()),
            Value::Number(number) => ("n", number.to_string()),
            _ => return None,
        };
        Some(format!("{prefix}:{text}@{}", self.tag))
    }

    /// Re-key a replayed request from the fresh connection's neutral id to the
    /// persisted id its card already carries (#1298). The wire response still
    /// answers the stored JSON-RPC id; `resolve` finds the entry by `wire_key`.
    pub(crate) fn rekey(&self, from: &str, to: &str) -> bool {
        if from == to {
            return true;
        }
        let mut pending = self.pending.lock().expect("pending approvals");
        if pending.contains_key(to) {
            return false;
        }
        let Some(mut entry) = pending.remove(from) else {
            return false;
        };
        if let Some(permission) = &mut entry.permission {
            permission.request_id = to.to_string();
        }
        if let Some(question) = &mut entry.question {
            question.id = to.to_string();
        }
        pending.insert(to.to_string(), entry);
        true
    }

    /// Drop a request the server resolved (another client answered it, or the
    /// turn ended). The bridge's next sweep sees it absent and withdraws the
    /// card through the existing stale-card path.
    fn resolve(&self, params: &Value) {
        let Some(id) = params.get("requestId") else {
            return;
        };
        let Some(key) = self.request_key(id) else {
            return;
        };
        let removed = {
            let mut pending = self.pending.lock().expect("pending approvals");
            let canonical = if pending.contains_key(&key) {
                Some(key.clone())
            } else {
                pending
                    .iter()
                    .find(|(_, entry)| entry.wire_key == key)
                    .map(|(canonical, _)| canonical.clone())
            };
            canonical.and_then(|canonical| pending.remove(&canonical))
        };
        match removed {
            Some(pending) if pending.replying.is_some() => {
                // Removing the entry is what stops a failed/cancelled send from
                // restoring it: the reply guard only clears a `replying` flag it
                // still owns, and never re-inserts a removed entry.
                tracing::info!("codex server request {key} resolved elsewhere while a reply was in flight");
            }
            Some(_) => tracing::info!("codex server request {key} resolved elsewhere"),
            None => {}
        }
    }

    async fn ingest(
        &self,
        connection: &RpcConnection,
        projections: &Arc<Projections>,
        id: Value,
        method: String,
        params: Value,
        trace: TraceMode,
    ) {
        let key = self.request_key(&id);
        // Decode before the id is checked: the outcome is a fact of the
        // payload, and an unroutable id must not hide it from the trace.
        let decoded = self.trace_and_decode(trace, &method, key.as_deref(), &id, &params, projections);
        let Some(key) = key else {
            tracing::warn!("codex server request {method} carries no routable id");
            return;
        };
        let mut decoded = match decoded {
            Ok(request) => request,
            Err(Decode::Unsupported) => {
                tracing::warn!(
                    "codex server request `{method}` is not one cola answers; refusing it explicitly"
                );
                if let Err(error) = connection
                    .respond_error(&id, METHOD_NOT_FOUND, &format!("cola does not answer `{method}`"))
                    .await
                {
                    tracing::warn!("codex server request `{method}` refusal failed: {error}");
                }
                return;
            }
            Err(Decode::CannotExpress(why)) => {
                tracing::warn!("codex server request `{method}` cannot be expressed: {why}; declining it");
                if let Err(error) = decline(&method, connection, &id).await {
                    tracing::warn!("codex server request `{method}` explicit decline failed: {error}");
                }
                return;
            }
            Err(Decode::Malformed(detail)) => {
                tracing::warn!("codex server request `{method}` is malformed: {detail}; refusing it");
                if let Err(error) = connection
                    .respond_error(&id, -32602, &format!("cola cannot decode `{method}`: {detail}"))
                    .await
                {
                    tracing::warn!("codex server request `{method}` refusal failed: {error}");
                }
                return;
            }
        };

        // The neutral id is the canonical key: it is what the card carries
        // back, and what `serverRequest/resolved` is matched against.
        if let Some(permission) = &mut decoded.permission {
            permission.request_id = key.clone();
        }
        if let Some(question) = &mut decoded.question {
            question.id = key.clone();
        }

        // A packet the connection cannot answer is one this record cannot
        // forget until the server resolves it, so the size is bounded here and
        // the excess is refused by name (never retained, never evicted).
        let at_capacity = {
            let pending = self.pending.lock().expect("pending approvals");
            pending.len() >= MAX_PENDING && !pending.contains_key(&key)
        };
        if at_capacity {
            tracing::error!(
                "codex server request `{method}` refused: {MAX_PENDING} decisions are already \
                 unresolved on this connection"
            );
            if let Err(error) = connection
                .respond_error(
                    &id,
                    TOO_MANY_PENDING,
                    &format!(
                        "cola already holds {MAX_PENDING} unresolved decisions on this connection; \
                         this request was refused rather than queued"
                    ),
                )
                .await
            {
                tracing::warn!("codex server request `{method}` cap refusal failed: {error}");
            }
            return;
        }

        let pending = Pending {
            id,
            wire_key: key.clone(),
            method,
            thread_id: decoded.thread_id,
            directory: decoded.directory,
            params,
            permission: decoded.permission,
            question: decoded.question,
            replying: None,
        };
        if let Some(previous) = self
            .pending
            .lock()
            .expect("pending approvals")
            .insert(key.clone(), pending)
        {
            tracing::warn!(
                "codex server request {key} replaced an unanswered {} request",
                previous.method
            );
        }
    }

    /// The pending permission asks visible under `directory`. A request whose
    /// thread directory is known belongs to exactly that directory; an unknown
    /// one is visible everywhere (the sweep surfaces it under the first
    /// directory that asks, and `seen` keeps it single).
    pub(crate) fn permissions(&self, directory: Option<&str>) -> Vec<PermissionRequest> {
        self.pending
            .lock()
            .expect("pending approvals")
            .values()
            .filter(|pending| {
                pending.replying.is_none()
                    && pending.is_permission()
                    && directory_matches(pending.directory.as_deref(), directory)
            })
            .filter_map(|pending| pending.permission.clone())
            .collect()
    }

    /// The pending question forms visible under `directory`, with the same
    /// directory rule as [`Self::permissions`].
    pub(crate) fn questions(&self, directory: Option<&str>) -> Vec<QuestionRequest> {
        self.pending
            .lock()
            .expect("pending approvals")
            .values()
            .filter(|pending| {
                pending.replying.is_none()
                    && pending.is_question()
                    && directory_matches(pending.directory.as_deref(), directory)
            })
            .filter_map(|pending| pending.question.clone())
            .collect()
    }

    /// Answer one permission ask with the card's neutral reply.
    ///
    /// The pending record is removed for the duration of the send and put back
    /// by [`PendingReply`]'s `Drop` unless the frame was queued: an enqueue
    /// failure, a timeout, or a cancelled Feishu callback leaves the request
    /// answerable, so a later poll/click can retry. Only a successful enqueue
    /// commits the removal.
    pub(crate) async fn reply_permission(
        &self,
        connection: &RpcConnection,
        request_id: &str,
        reply: &str,
    ) -> Result<()> {
        let mut guard = self.take_permission(request_id)?;
        let result = permission_result(guard.pending(), reply)?;
        self.respond(connection, guard.pending().id.clone(), result)
            .await?;
        guard.commit();
        Ok(())
    }

    /// Answer one question form with its keyed answers. Same remove-on-success
    /// ordering as [`Self::reply_permission`].
    pub(crate) async fn reply_question(
        &self,
        connection: &RpcConnection,
        request_id: &str,
        answers: &[FormAnswer],
    ) -> Result<()> {
        let mut guard = self.take_question(request_id)?;
        let result = question_result(guard.pending(), answers)?;
        self.respond(connection, guard.pending().id.clone(), result)
            .await?;
        guard.commit();
        Ok(())
    }

    /// Cancel a question form. A tool's user-input request has no cancel
    /// variant, so it is answered with no answers (the tool continues);
    /// an elicitation carries the protocol's own `decline`. Same
    /// remove-on-success ordering as [`Self::reply_permission`].
    pub(crate) async fn reject_question(&self, connection: &RpcConnection, request_id: &str) -> Result<()> {
        let mut guard = self.take_question(request_id)?;
        let result = match guard.pending().method.as_str() {
            "mcpServer/elicitation/request" => super::elicitation::decline(&guard.pending().params),
            _ => json!({ "answers": {} }),
        };
        self.respond(connection, guard.pending().id.clone(), result)
            .await?;
        guard.commit();
        Ok(())
    }

    /// Enqueue one response with this record's budget. A timeout is a named
    /// error, so the caller (and the card) can say the answer was not sent.
    async fn respond(&self, connection: &RpcConnection, id: Value, result: Value) -> Result<()> {
        connection
            .respond_within(&id, result, self.reply_timeout())
            .await
            .map_err(bridge_error)
    }

    fn take_permission(&self, request_id: &str) -> Result<PendingReply<'_>> {
        let mut pending = self.pending.lock().expect("pending approvals");
        let Some(request) = pending.get_mut(request_id) else {
            return Err(BridgeError::NotFound(format!(
                "codex approval {request_id} is no longer pending"
            )));
        };
        if !request.is_permission() {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!("{request_id} is a question request, not a permission"),
            });
        }
        if request.replying.is_some() {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!("codex approval {request_id} is already being answered"),
            });
        }
        let token = self.next_reply.fetch_add(1, Ordering::Relaxed);
        request.replying = Some(token);
        let view = request.clone();
        Ok(PendingReply {
            approvals: self,
            key: request_id.to_string(),
            token,
            view,
            committed: false,
        })
    }

    fn take_question(&self, request_id: &str) -> Result<PendingReply<'_>> {
        let mut pending = self.pending.lock().expect("pending approvals");
        let Some(request) = pending.get_mut(request_id) else {
            return Err(BridgeError::NotFound(format!(
                "codex question {request_id} is no longer pending"
            )));
        };
        if !request.is_question() {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!("{request_id} is a permission request, not a question"),
            });
        }
        if request.replying.is_some() {
            return Err(BridgeError::Client {
                client: "codex",
                detail: format!("codex question {request_id} is already being answered"),
            });
        }
        let token = self.next_reply.fetch_add(1, Ordering::Relaxed);
        request.replying = Some(token);
        let view = request.clone();
        Ok(PendingReply {
            approvals: self,
            key: request_id.to_string(),
            token,
            view,
            committed: false,
        })
    }
}

/// A pending request whose answer is being written. The entry stays in the
/// map, marked `replying` with this guard's token, so `serverRequest/resolved`
/// can remove it while the send is in flight.
///
/// On a successful enqueue the entry is removed. On an error, timeout or
/// cancelled callback future the `replying` flag is cleared **only when the
/// entry still carries this token** — so an answer that resolved elsewhere
/// mid-send is never resurrected, and a replacement request that reused the id
/// is never touched. This token is the whole resolution record: no separate
/// resolved set is needed, because resolution removes the entry and the guard
/// never re-inserts from its view.
struct PendingReply<'a> {
    approvals: &'a Approvals,
    key: String,
    token: u64,
    /// The entry as it looked when the send began, for building the wire
    /// result. Never restored.
    view: Pending,
    committed: bool,
}

impl PendingReply<'_> {
    fn pending(&self) -> &Pending {
        &self.view
    }

    fn commit(&mut self) {
        self.committed = true;
        let mut pending = self.approvals.pending.lock().expect("pending approvals");
        if pending
            .get(&self.key)
            .is_some_and(|entry| entry.replying == Some(self.token))
        {
            pending.remove(&self.key);
        }
    }
}

impl Drop for PendingReply<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut pending = self.approvals.pending.lock().expect("pending approvals");
        if let Some(entry) = pending.get_mut(&self.key)
            && entry.replying == Some(self.token)
        {
            // No entry means the server resolved it (or the connection cleared
            // it). Restoring the view here is the bug this guard must not
            // reintroduce.
            entry.replying = None;
        }
    }
}

fn directory_matches(owner: Option<&str>, asked: Option<&str>) -> bool {
    match (owner, asked) {
        (Some(owner), Some(asked)) => owner == asked,
        (Some(_), None) | (None, _) => true,
    }
}

fn bridge_error(error: CodexError) -> BridgeError {
    BridgeError::Client {
        client: "codex",
        detail: error.to_string(),
    }
}

/// Why a server request did not become a card.
#[derive(Debug)]
pub(super) enum Decode {
    /// This adapter has no handler for the method.
    Unsupported,
    /// The request is one cola knows, but this instance's answer cannot be
    /// expressed in cola's neutral model (a URL elicitation, a schema with a
    /// nested object). It is declined explicitly.
    CannotExpress(&'static str),
    /// The payload does not match the pinned schema.
    Malformed(String),
}

/// How much of a server request [`TRACE_ENV`] asks the trace to emit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TraceMode {
    /// The var is absent: no trace line is built at all.
    Off,
    /// One bounded line: byte size, the params' key names, and the
    /// elicitation facts a shape can be identified by.
    Summary,
    /// The explicit `raw` value: the whole params object, inline at DEBUG
    /// (ADR-0048 keeps full payload dumps off INFO).
    Raw,
}

impl TraceMode {
    /// The operator's value, parsed apart from the environment so the mapping
    /// is testable without mutating process state.
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some(value) if value.eq_ignore_ascii_case("raw") => Self::Raw,
            Some(_) => Self::Summary,
            None => Self::Off,
        }
    }

    fn from_env() -> Self {
        Self::parse(std::env::var(TRACE_ENV).ok().as_deref())
    }
}

/// The request's `session` span (ADR-0048): both diagnostic lines below run
/// inside it, so a busy process retrieves them with `rg 'session=<id>'`. The
/// watcher task itself has no span, and the request's own
/// `threadId`/`conversationId` is the only Session fact an approval carries.
///
/// The session value is clipped and control-sanitised like every other
/// server-supplied scalar, so it cannot forge a line through the span prefix.
fn request_span(params: &Value) -> tracing::Span {
    // `field::display` matches `bridge::span`'s recording: a plain `&str`
    // renders quoted (`session="thread-1"`) and `rg 'session=thread-1'` would
    // miss it.
    let session = request_session(params).map(clip);
    let span = tracing::info_span!("codex_request", session = tracing::field::Empty);
    if let Some(session) = &session {
        span.record("session", tracing::field::display(session));
    }
    span
}

/// Start a request's diagnostics: create its `session` span when either
/// diagnostic line needs one, and emit the trace line inside it. The span is
/// returned for [`log_decode_outcome`], so both lines share one request span.
fn start_request_diagnostics(
    trace: TraceMode,
    method: &str,
    key: Option<&str>,
    id: &Value,
    params: &Value,
) -> Option<tracing::Span> {
    // Unset means both lines are off: the decode outcome is part of the same
    // diagnostic and must not add volume to a default run (AC #1093).
    if trace == TraceMode::Off {
        return None;
    }
    let span = request_span(params);
    log_request_trace(trace, method, key, id, params, &span);
    Some(span)
}

/// The successful decode's debug line, inside the request's `session` span.
/// Every wire-supplied scalar is clipped here too: the neutral key embeds the
/// server's string id, and the method is wire data.
fn log_decode_outcome(
    span: Option<&tracing::Span>,
    key: Option<&str>,
    id: &Value,
    method: &str,
    decoded: &std::result::Result<Decoded, Decode>,
) {
    let Some(span) = span else {
        return;
    };
    // An unroutable id has no neutral key; the raw id keeps the line
    // identifiable (and is clipped like every other wire scalar).
    let identity = match key {
        Some(key) => format!("key={}", clip(key)),
        None => format!("id={}", clip(&id.to_string())),
    };
    span.in_scope(|| {
        tracing::debug!(
            "codex server request {identity} {} decoded: {}",
            clip(method),
            clip(&decode_outcome(decoded))
        );
    });
}

/// Emit the trace line inside `span`. The level follows ADR-0048: a summary
/// is INFO, a full params dump (`raw`) is DEBUG.
fn log_request_trace(
    mode: TraceMode,
    method: &str,
    key: Option<&str>,
    id: &Value,
    params: &Value,
    span: &tracing::Span,
) {
    let Some(line) = trace_request(mode, method, key, id, params) else {
        return;
    };
    span.in_scope(|| {
        if mode == TraceMode::Raw {
            tracing::debug!("{line}");
        } else {
            tracing::info!("{line}");
        }
    });
}

/// Trace a request the lossless stream could not queue. The overflow closes
/// the connection, but #1093's one-line-per-dispatched-request promise still
/// holds for the frame that caused it.
pub(crate) fn trace_dropped_request(id: &Value, method: &str, params: &Value) {
    let trace = TraceMode::from_env();
    if trace == TraceMode::Off {
        return;
    }
    let span = request_span(params);
    log_request_trace(trace, method, None, id, params, &span);
}

/// The Session an approval belongs to, as the wire names it. The codex
/// adapter's Session is the thread (`QuestionRequest.session_id` is the same
/// `threadId`); the legacy approval families call it `conversationId`.
fn request_session(params: &Value) -> Option<&str> {
    ["threadId", "conversationId"]
        .into_iter()
        .find_map(|key| params.get(key).and_then(Value::as_str))
}

/// One trace line for a server-initiated request, or `None` when the var is
/// unset. `key` is the neutral id this connection minted (absent only for a
/// wire id cola cannot route).
///
/// The summary deliberately drops values: it names the params' keys and the
/// `_meta` facts that decide the elicitation's shape, so a Windows run can
/// answer "did a frame arrive, in which mode/kind" from the log without
/// publishing an approval's `tool_params` or a credential challenge. `raw` is
/// the explicit opt-in that prints them.
fn trace_request(
    mode: TraceMode,
    method: &str,
    key: Option<&str>,
    id: &Value,
    params: &Value,
) -> Option<String> {
    if mode == TraceMode::Off {
        return None;
    }
    // Every server-supplied scalar is clipped and control-char-sanitised: a
    // method or a string id is wire data too, and a newline in any of them
    // would turn one trace line into several.
    let mut line = format!(
        "codex server request `{}` id={}",
        clip(method),
        clip(&id.to_string())
    );
    if let Some(key) = key {
        line.push_str(&format!(" key={}", clip(key)));
    }
    if mode == TraceMode::Raw {
        line.push_str(&format!(" params(raw): {params}"));
    } else {
        line.push_str(&format!(
            " params: {} bytes, keys: {}",
            params.to_string().len(),
            summary_keys(params)
        ));
    }
    if let Some(facts) = elicitation_facts(params) {
        line.push(' ');
        line.push_str(&facts);
    }
    Some(line)
}

/// The bounded key list of a params object: what the summary kept, never what
/// the values were.
fn summary_keys(params: &Value) -> String {
    let Some(object) = params.as_object() else {
        return "<non-object>".to_string();
    };
    if object.is_empty() {
        return "<none>".to_string();
    }
    let total = object.len();
    let mut keys: Vec<String> = object.keys().take(TRACE_KEYS_MAX).map(|key| clip(key)).collect();
    if total > keys.len() {
        keys.push(format!("... +{}", total - keys.len()));
    }
    keys.join(", ")
}

/// The facts that identify an elicitation shape: its mode, the privileged
/// `_meta` discriminator and its companions, and the requested fields. Absent
/// for a request that is not shaped like an elicitation.
fn elicitation_facts(params: &Value) -> Option<String> {
    let mode = params.get("mode").and_then(Value::as_str);
    let meta = params.get("_meta");
    let schema = params.get("requestedSchema");
    if mode.is_none() && meta.is_none() && schema.is_none() {
        return None;
    }

    let mut facts: Vec<String> = Vec::new();
    if let Some(mode) = mode {
        facts.push(format!("mode={}", clip(mode)));
    }
    if let Some(meta) = meta {
        match meta.as_object() {
            Some(object) => {
                // The order is fixed so two traces of the same shape diff
                // cleanly; a missing key is simply absent, never `None`. Only
                // shape facts carry a value: `origin`, `reason` and the
                // challenge id can hold private context, so summary mode names
                // their presence and never their value (the trace contract at
                // the top of this module).
                for (wire, label) in [
                    ("codex_approval_kind", "kind"),
                    ("tool_name", "tool"),
                    ("persist", "persist"),
                ] {
                    if let Some(value) = object.get(wire).and_then(Value::as_str) {
                        facts.push(format!("{label}={}", clip(value)));
                    }
                }
                for (wire, label) in [
                    ("origin", "origin"),
                    ("reason", "reason"),
                    ("browser_auth_challenge_id", "challenge"),
                ] {
                    if object.get(wire).and_then(Value::as_str).is_some() {
                        facts.push(format!("{label}=set"));
                    }
                }
                if let Some(fields) = object.get("fields").and_then(Value::as_array) {
                    let ids = field_ids(fields.iter());
                    facts.push(format!("meta_fields={}", field_count(&ids)));
                }
            }
            None => facts.push("meta=<non-object>".to_string()),
        }
    }
    if let Some(properties) = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
    {
        let ids: Vec<&str> = properties.keys().map(String::as_str).collect();
        facts.push(format!("fields={}", field_count(&ids)));
    }
    (!facts.is_empty()).then(|| facts.join(" "))
}

/// The `id` of each requested `_meta` field, in the order the request listed
/// them.
fn field_ids<'a>(fields: impl Iterator<Item = &'a Value>) -> Vec<String> {
    fields
        .filter_map(|field| field.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// `0` for an empty form, `2[a, b]` otherwise: the field count and its ids,
/// with both the number of ids shown and each id's length bounded.
fn field_count<T: AsRef<str>>(ids: &[T]) -> String {
    if ids.is_empty() {
        return "0".to_string();
    }
    let mut shown: Vec<String> = ids
        .iter()
        .take(TRACE_KEYS_MAX)
        .map(|id| clip(id.as_ref()))
        .collect();
    if ids.len() > shown.len() {
        shown.push(format!("... +{}", ids.len() - shown.len()));
    }
    format!("{}[{}]", ids.len(), shown.join(", "))
}

/// The one-line outcome of [`decode_request`], for the debug log. It names
/// what the request became, so a silent success is visible where the error
/// arms already log at WARN.
fn decode_outcome(result: &std::result::Result<Decoded, Decode>) -> String {
    match result {
        Ok(decoded) => match (&decoded.permission, &decoded.question) {
            (Some(_), _) => "permission".to_string(),
            // An uncollectable request has no answerable field by design; say
            // so rather than reporting a zero-field form (issue #1094).
            (None, Some(question)) if question.uncollectable.is_some() => {
                "question (uncollectable)".to_string()
            }
            (None, Some(question)) => format!("question ({} fields)", question.questions.len()),
            (None, None) => "nothing".to_string(),
        },
        Err(Decode::Unsupported) => "unsupported".to_string(),
        Err(Decode::CannotExpress(why)) => format!("cannot-express ({why})"),
        Err(Decode::Malformed(detail)) => format!("malformed ({detail})"),
    }
}

struct Decoded {
    thread_id: Option<String>,
    directory: Option<String>,
    permission: Option<PermissionRequest>,
    question: Option<QuestionRequest>,
}

fn decode_request(
    method: &str,
    params: &Value,
    projections: &Projections,
    session_decisions: &BTreeSet<String>,
) -> std::result::Result<Decoded, Decode> {
    let mut decoded = match method {
        "item/commandExecution/requestApproval" => {
            let approval: CommandApproval = decode(method, params)?;
            Decoded {
                thread_id: Some(approval.thread_id.clone()),
                directory: approval.cwd.clone(),
                permission: Some(permission_from_command(&approval)),
                question: None,
            }
        }
        "execCommandApproval" => {
            let approval: ExecCommandApproval = decode(method, params)?;
            Decoded {
                thread_id: Some(approval.conversation_id.clone()),
                directory: Some(approval.cwd.clone()),
                permission: Some(permission_from_exec(&approval)),
                question: None,
            }
        }
        "item/fileChange/requestApproval" => {
            let approval: FileChangeApproval = decode(method, params)?;
            let directory = projections.cwd(&approval.thread_id);
            Decoded {
                thread_id: Some(approval.thread_id.clone()),
                directory,
                permission: Some(permission_from_file_change(&approval)),
                question: None,
            }
        }
        "applyPatchApproval" => {
            let approval: PatchApproval = decode(method, params)?;
            let directory = projections.cwd(&approval.conversation_id);
            Decoded {
                thread_id: Some(approval.conversation_id.clone()),
                directory,
                permission: Some(permission_from_patch(&approval)),
                question: None,
            }
        }
        "item/permissions/requestApproval" => {
            let approval: PermissionsApproval = decode(method, params)?;
            // Approving echoes the profile; a field the card cannot show must
            // not be granted behind the user's back.
            expressible_permission_profile(&approval.permissions)?;
            Decoded {
                thread_id: Some(approval.thread_id.clone()),
                directory: Some(approval.cwd.clone()),
                permission: Some(permission_from_permissions(&approval)),
                question: None,
            }
        }
        "item/tool/requestUserInput" => {
            let input: ToolInput = decode(method, params)?;
            let directory = projections.cwd(&input.thread_id);
            Decoded {
                thread_id: Some(input.thread_id.clone()),
                directory,
                permission: None,
                question: Some(question_from_tool_input(&input)?),
            }
        }
        "mcpServer/elicitation/request" => {
            let elicitation = super::elicitation::decode(params)?;
            let directory = projections.cwd(&elicitation.thread_id);
            Decoded {
                thread_id: Some(elicitation.thread_id.clone()),
                directory,
                permission: elicitation.permission,
                question: elicitation.question,
            }
        }
        _ => return Err(Decode::Unsupported),
    };
    // The session control is a property of the **method** — whether the
    // server's response schema advertises the variant — so it is decided once
    // here from the attached surface, never inferred from a request payload.
    //
    // An elicitation is the exception: its session scope is a **per-request**
    // offer (`_meta.persist`), which the projection already read. Applying the
    // method-level set here would erase it.
    if let Some(permission) = &mut decoded.permission
        && method != "mcpServer/elicitation/request"
    {
        permission.options =
            default_permission_options(advertises_session_decision(session_decisions, method));
    }
    Ok(decoded)
}

fn decode<T: serde::de::DeserializeOwned>(method: &str, params: &Value) -> std::result::Result<T, Decode> {
    serde_json::from_value(params.clone()).map_err(|error| Decode::Malformed(format!("{method}: {error}")))
}

/// Answer a request cola cannot express with the protocol's own refusal for
/// its kind. There is no generic "no"; each request family has a shape that
/// means "nothing granted / not now".
async fn decline(method: &str, connection: &RpcConnection, id: &Value) -> super::error::Result<()> {
    let result = match method {
        "item/permissions/requestApproval" => json!({ "permissions": {} }),
        "mcpServer/elicitation/request" => json!({ "action": "decline" }),
        "item/tool/requestUserInput" => json!({ "answers": {} }),
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "decision": "decline" })
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({ "decision": { "denied": { "rejection": "Rejected by user" } } })
        }
        _ => {
            return connection
                .respond_error(id, METHOD_NOT_FOUND, &format!("cola cannot answer `{method}`"))
                .await;
        }
    };
    connection.respond(id, result).await
}

// ---------------------------------------------------------------------------
// Wire params → neutral DTOs
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandApproval {
    thread_id: String,
    item_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    approval_id: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    started_at_ms: Option<i64>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileChangeApproval {
    thread_id: String,
    item_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    grant_root: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    started_at_ms: Option<i64>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionsApproval {
    thread_id: String,
    item_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    cwd: String,
    permissions: Value,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    started_at_ms: Option<i64>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecCommandApproval {
    conversation_id: String,
    call_id: String,
    #[serde(default)]
    approval_id: Option<String>,
    command: Vec<String>,
    cwd: String,
    #[serde(default)]
    reason: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchApproval {
    conversation_id: String,
    call_id: String,
    #[serde(default)]
    file_changes: HashMap<String, Value>,
    #[serde(default)]
    grant_root: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolInput {
    thread_id: String,
    item_id: String,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    is_blocking: bool,
    questions: Vec<ToolQuestion>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolQuestion {
    id: String,
    #[serde(default)]
    header: String,
    #[serde(default)]
    question: String,
    #[serde(default)]
    options: Option<Vec<ToolOption>>,
    #[serde(default)]
    is_other: bool,
    #[serde(default)]
    is_secret: bool,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct ToolOption {
    label: String,
    #[serde(default)]
    description: String,
}

pub(super) fn metadata(fields: &[(&str, Option<String>)]) -> Option<Value> {
    let mut object = Map::new();
    for (key, value) in fields {
        if let Some(value) = value.as_ref().filter(|value| !value.trim().is_empty()) {
            object.insert((*key).to_string(), Value::String(value.clone()));
        }
    }
    (!object.is_empty()).then_some(Value::Object(object))
}

/// Build the neutral permission ask.
///
/// `always_supported` is the construction default. The wire mappings below pass
/// `false`: the session control is the **attached server's** answer, so
/// `decode_request` fills it from the advertised variants (ticket #882) rather
/// than each mapping claiming it.
pub(super) fn permission(
    id: &str,
    thread_id: &str,
    action: &str,
    patterns: Vec<String>,
    metadata: Option<Value>,
    always_supported: bool,
) -> PermissionRequest {
    PermissionRequest {
        request_id: id.to_string(),
        session_id: Some(thread_id.to_string()),
        permission: Some(action.to_string()),
        patterns,
        metadata,
        always: Vec::new(),
        options: default_permission_options(always_supported),
        decision: Default::default(),
        tool: None,
    }
}

/// Whether `method` advertises a session-scoped decision on the attached
/// server. The set is the **response schema's** word (ticket #882), probed at
/// construction — never a fixed table: a newer daemon that kept the method but
/// removed `acceptForSession` must not get an "always" button.
/// `item/permissions/requestApproval` is outside the set's domain: its
/// response is a granted profile with a `turn`/`session` scope, not an
/// `acceptForSession` decision.
fn advertises_session_decision(session_decisions: &BTreeSet<String>, method: &str) -> bool {
    session_decisions.contains(method)
}

fn permission_from_command(approval: &CommandApproval) -> PermissionRequest {
    // `codex` sends the command as one string; an empty one is still a request
    // (an approval for a different environment), so the card must render.
    let patterns = approval
        .command
        .iter()
        .filter(|command| !command.trim().is_empty())
        .cloned()
        .collect();
    permission(
        "",
        &approval.thread_id,
        "command",
        patterns,
        metadata(&[
            ("reason", approval.reason.clone()),
            ("cwd", approval.cwd.clone()),
            ("item_id", Some(approval.item_id.clone())),
            ("turn_id", approval.turn_id.clone()),
            ("approval_id", approval.approval_id.clone()),
        ]),
        false,
    )
}

fn permission_from_file_change(approval: &FileChangeApproval) -> PermissionRequest {
    let patterns = approval.grant_root.iter().cloned().collect();
    permission(
        "",
        &approval.thread_id,
        "edit",
        patterns,
        metadata(&[
            ("reason", approval.reason.clone()),
            ("item_id", Some(approval.item_id.clone())),
            ("turn_id", approval.turn_id.clone()),
            ("grant_root", approval.grant_root.clone()),
        ]),
        // The session control is decided by `decode_request` from the
        // server's advertised response variants, not here.
        false,
    )
}

fn permission_from_permissions(approval: &PermissionsApproval) -> PermissionRequest {
    permission(
        "",
        &approval.thread_id,
        "permissions",
        permission_patterns(&approval.permissions),
        metadata(&[
            ("reason", approval.reason.clone()),
            ("cwd", Some(approval.cwd.clone())),
            ("item_id", Some(approval.item_id.clone())),
            ("turn_id", approval.turn_id.clone()),
        ]),
        // The response shape is a grant (`scope: turn|session`), not the
        // session decision the command/file-change schemas advertise (see
        // `advertises_session_decision`). A session-wide arbitrary profile is
        // the one grant cola cannot express faithfully, so the card offers
        // once/deny only.
        false,
    )
}

fn permission_from_exec(approval: &ExecCommandApproval) -> PermissionRequest {
    let command = approval.command.join(" ");
    permission(
        "",
        &approval.conversation_id,
        "command",
        (!command.trim().is_empty())
            .then_some(command)
            .into_iter()
            .collect(),
        metadata(&[
            ("reason", approval.reason.clone()),
            ("cwd", Some(approval.cwd.clone())),
            ("item_id", Some(approval.call_id.clone())),
            ("approval_id", approval.approval_id.clone()),
        ]),
        false,
    )
}

fn permission_from_patch(approval: &PatchApproval) -> PermissionRequest {
    let mut files: Vec<String> = approval.file_changes.keys().cloned().collect();
    files.sort();
    let filepath = files.first().cloned();
    permission(
        "",
        &approval.conversation_id,
        "patch",
        files,
        metadata(&[
            ("reason", approval.reason.clone()),
            ("filepath", filepath),
            ("grant_root", approval.grant_root.clone()),
            ("item_id", Some(approval.call_id.clone())),
        ]),
        false,
    )
}

/// The one reason a requested grant is refused: the card can only show the
/// filesystem arrays/entries and the network switch, so any other field would
/// be granted without being visible. The names are deliberately about the card,
/// not the client's schema.
const PROFILE_UNEXPRESSIBLE: &str = "the requested permission profile has a grant the card cannot show";

/// Whether the card can render every part of a requested permission profile.
/// `permission_patterns` is the renderer; this is its completeness proof, so an
/// `once` grant can echo the profile without hiding a field.
///
/// This is a **structural** proof only. Length is deliberately not charged
/// here: an overlong profile is still fully expressible, and the bridge owns
/// the display budget. Its [`crate::bridge::request::kind::permission_overflow`]
/// then routes the request to the companion lane (and, failing that, the
/// two-step fallback card) instead of letting the adapter turn a browsable
/// profile into a silent server-side refusal (ADR-0102 / #1011).
fn expressible_permission_profile(profile: &Value) -> std::result::Result<(), Decode> {
    let Some(object) = profile.as_object() else {
        return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
    };
    for (key, value) in object {
        match key.as_str() {
            "fileSystem" => expressible_file_system(value)?,
            "network" => expressible_network(value)?,
            _ if value.is_null() => {}
            _ => return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE)),
        }
    }
    Ok(())
}

fn expressible_file_system(value: &Value) -> std::result::Result<(), Decode> {
    if value.is_null() {
        return Ok(());
    }
    let Some(file_system) = value.as_object() else {
        return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
    };
    for (key, value) in file_system {
        match key.as_str() {
            "read" => expressible_path_array(value)?,
            "write" => expressible_path_array(value)?,
            "entries" => expressible_entries(value)?,
            _ if value.is_null() => {}
            _ => return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE)),
        }
    }
    Ok(())
}

fn expressible_path_array(value: &Value) -> std::result::Result<(), Decode> {
    if value.is_null() {
        return Ok(());
    }
    let Some(paths) = value.as_array() else {
        return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
    };
    for path in paths {
        if !path.is_string() {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        }
    }
    Ok(())
}

fn expressible_entries(value: &Value) -> std::result::Result<(), Decode> {
    if value.is_null() {
        return Ok(());
    }
    let Some(entries) = value.as_array() else {
        return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
    };
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        };
        if entry.keys().any(|key| !matches!(key.as_str(), "access" | "path")) {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        }
        if entry.get("access").and_then(Value::as_str).is_none() {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        }
        let Some(path) = entry.get("path").and_then(Value::as_object) else {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        };
        // `path` and `glob_pattern` are the two shapes the card names in full;
        // a `special` root (`project_roots` + subpath, `slash_tmp`, …) has
        // semantics the one-line pattern loses.
        let (allowed, value_key): (&[&str], &str) = match path.get("type").and_then(Value::as_str) {
            Some("path") => (&["type", "path"], "path"),
            Some("glob_pattern") => (&["type", "pattern"], "pattern"),
            _ => return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE)),
        };
        if path.keys().any(|key| !allowed.contains(&key.as_str())) {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        }
        if path.get(value_key).and_then(Value::as_str).is_none() {
            return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
        }
    }
    Ok(())
}

fn expressible_network(value: &Value) -> std::result::Result<(), Decode> {
    if value.is_null() {
        return Ok(());
    }
    let Some(network) = value.as_object() else {
        return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE));
    };
    for (key, value) in network {
        match key.as_str() {
            "enabled" if value.is_null() || value.is_boolean() => {}
            _ if value.is_null() => {}
            _ => return Err(Decode::CannotExpress(PROFILE_UNEXPRESSIBLE)),
        }
    }
    Ok(())
}

/// The human-read patterns of a requested permission profile: write/read paths
/// (the current `entries` shape and the legacy arrays) plus network access.
fn permission_patterns(profile: &Value) -> Vec<String> {
    let mut patterns = Vec::new();
    let Some(file_system) = profile.get("fileSystem") else {
        if profile
            .get("network")
            .and_then(|network| network.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            patterns.push("网络访问".to_string());
        }
        return patterns;
    };
    for key in ["write", "read"] {
        for path in file_system
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            patterns.push(format!("{key}: {path}"));
        }
    }
    for entry in file_system
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let access = entry.get("access").and_then(Value::as_str).unwrap_or("?");
        let path = entry
            .get("path")
            .and_then(|path| path.get("path").or_else(|| path.get("pattern")))
            .and_then(Value::as_str)
            .or_else(|| {
                entry
                    .get("path")
                    .and_then(|path| path.get("value"))
                    .and_then(|value| value.get("kind"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("?");
        patterns.push(format!("{access}: {path}"));
    }
    if profile
        .get("network")
        .and_then(|network| network.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        patterns.push("网络访问".to_string());
    }
    patterns
}

fn question_from_tool_input(input: &ToolInput) -> std::result::Result<QuestionRequest, Decode> {
    // A secret answer would be visible on a shared card, in the answered-state
    // markdown and in the Interaction Receipt. Do not collect it: project the
    // request as an unanswerable refusal form, whose only control is the
    // ordinary reject button (and whose reply is the protocol's empty
    // `answers`, the decline).
    if input.questions.iter().any(|question| question.is_secret) {
        return Ok(QuestionRequest::uncollectable(&input.thread_id));
    }
    let questions = input
        .questions
        .iter()
        .map(|question| {
            let options: Vec<QuestionOption> = question
                .options
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|option| QuestionOption {
                    value: option.label.clone(),
                    label: option.label.clone(),
                    description: option.description.clone(),
                })
                .collect();
            QuestionInfo {
                key: question.id.clone(),
                question: question.question.clone(),
                header: if question.header.is_empty() {
                    question.id.clone()
                } else {
                    question.header.clone()
                },
                kind: FormFieldKind::String,
                options,
                // A question without options is free text; `isOther` is the
                // protocol's own "the user may type something else".
                custom: Some(question.is_other || question.options.as_deref().is_none_or(|o| o.is_empty())),
                required: false,
                min_length: None,
                allow_empty_required: false,
                url: None,
                default_value: None,
                accept_blank_submit: false,
                secret: false,
                masked: false,
            }
        })
        .collect();
    Ok(QuestionRequest {
        id: String::new(),
        session_id: input.thread_id.clone(),
        // The tool carries no form title; the card's default header is right.
        title: String::new(),
        questions,
        uncollectable: None,
        scope: crate::backend::types::RequestScope::Session,
        server: None,
        message: None,
        url: None,
        supports_cancel: false,
    })
}

// ---------------------------------------------------------------------------
// Neutral reply → wire result
// ---------------------------------------------------------------------------

fn permission_result(pending: &Pending, reply: &str) -> Result<Value> {
    let permission = pending.permission.as_ref();
    let always_offered = permission.is_some_and(|permission| permission.always_supported());
    // Carry the selected neutral option through to the fixed wire decision:
    // the option kind is the fact, its id is whatever the card sent back.
    let reply = permission
        .and_then(|permission| permission.options.iter().find(|option| option.option_id == reply))
        .map(|option| match option.kind {
            PermissionOptionKind::AllowOnce => "once",
            PermissionOptionKind::AllowAlways => "always",
            PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => "reject",
        })
        .unwrap_or(reply);
    match pending.method.as_str() {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let decision = match reply {
                "once" | "autoaccept" => "accept",
                "always" if always_offered => "acceptForSession",
                // The variant the button did not carry: decline, loudly. Never
                // an approximate `accept` — the user asked for something the
                // card did not offer.
                "always" => {
                    tracing::warn!(
                        "codex {} did not advertise acceptForSession; declining instead of approximating",
                        pending.method
                    );
                    "decline"
                }
                "reject" => "decline",
                other => {
                    return Err(BridgeError::Client {
                        client: "codex",
                        detail: format!("unknown permission reply `{other}`"),
                    });
                }
            };
            Ok(json!({ "decision": decision }))
        }
        "execCommandApproval" | "applyPatchApproval" => {
            let decision = match reply {
                "once" | "autoaccept" => json!("approved"),
                "always" if always_offered => json!("approved_for_session"),
                "always" => {
                    tracing::warn!(
                        "codex {} did not advertise a session approval; declining instead",
                        pending.method
                    );
                    json!({ "denied": { "rejection": "Rejected by user" } })
                }
                "reject" => json!({ "denied": { "rejection": "Rejected by user" } }),
                other => {
                    return Err(BridgeError::Client {
                        client: "codex",
                        detail: format!("unknown permission reply `{other}`"),
                    });
                }
            };
            Ok(json!({ "decision": decision }))
        }
        "item/permissions/requestApproval" => {
            // A grant echoes exactly the profile the server asked for; a
            // decline grants nothing. Never a silently empty accept.
            let requested = pending
                .params
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (permissions, scope) = match reply {
                "once" | "autoaccept" => (requested, "turn"),
                "always" if always_offered => (requested, "session"),
                "always" => {
                    tracing::warn!(
                        "codex item/permissions/requestApproval did not advertise a session grant; declining instead"
                    );
                    (json!({}), "turn")
                }
                "reject" => (json!({}), "turn"),
                other => {
                    return Err(BridgeError::Client {
                        client: "codex",
                        detail: format!("unknown permission reply `{other}`"),
                    });
                }
            };
            Ok(json!({ "permissions": permissions, "scope": scope }))
        }
        "mcpServer/elicitation/request" => {
            let action = pending
                .permission
                .as_ref()
                .and_then(|permission| permission.permission.as_deref());
            super::elicitation::permission_result(action, reply, always_offered, &pending.params)
                .unwrap_or_else(|| {
                    Err(BridgeError::Client {
                        client: "codex",
                        detail: "`mcpServer/elicitation/request` is not an approval this adapter answers"
                            .into(),
                    })
                })
        }
        other => Err(BridgeError::Client {
            client: "codex",
            detail: format!("`{other}` is not an approval this adapter answers"),
        }),
    }
}

fn question_result(pending: &Pending, answers: &[FormAnswer]) -> Result<Value> {
    match pending.method.as_str() {
        "item/tool/requestUserInput" => {
            let mut answer_map = Map::new();
            for answer in answers {
                let Some(value) = &answer.value else {
                    continue;
                };
                answer_map.insert(answer.key.clone(), json!({ "answers": value.to_strings() }));
            }
            Ok(json!({ "answers": answer_map }))
        }
        "mcpServer/elicitation/request" => {
            let mut content = Map::new();
            for answer in answers {
                let Some(value) = &answer.value else {
                    continue;
                };
                content.insert(answer.key.clone(), form_value_json(value));
            }
            Ok(json!({ "action": "accept", "content": content }))
        }
        other => Err(BridgeError::Client {
            client: "codex",
            detail: format!("`{other}` is not a question this adapter answers"),
        }),
    }
}

fn form_value_json(value: &FormValue) -> Value {
    match value {
        FormValue::Text(text) => Value::String(text.clone()),
        FormValue::Number(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        FormValue::Integer(integer) => json!(integer),
        FormValue::Bool(flag) => json!(flag),
        FormValue::List(values) => json!(values),
    }
}

#[cfg(test)]
mod tests {
    use super::super::elicitation::{Elicitation, TOOL_PARAMS_SUMMARY_MAX};
    use super::*;
    use crate::backend::types::{PermissionDecision, UncollectableReason};
    use tokio_tungstenite::tungstenite::Message;

    fn pending(method: &str, permissions: PermissionRequest, params: Value) -> Pending {
        Pending {
            id: json!(1),
            wire_key: String::new(),
            method: method.to_string(),
            thread_id: None,
            directory: None,
            params,
            permission: Some(permissions),
            question: None,
            replying: None,
        }
    }

    fn command() -> PermissionRequest {
        permission(
            "n:1",
            "thread-1",
            "command",
            vec!["rm -rf build".into()],
            None,
            true,
        )
    }

    fn question_pending() -> Pending {
        Pending {
            id: json!(2),
            wire_key: String::new(),
            method: "item/tool/requestUserInput".into(),
            thread_id: None,
            directory: None,
            params: json!({}),
            permission: None,
            question: Some(QuestionRequest {
                id: "n:2".into(),
                session_id: "thread-1".into(),
                title: String::new(),
                questions: vec![QuestionInfo {
                    key: "q1".into(),
                    ..Default::default()
                }],
                uncollectable: None,
                ..Default::default()
            }),
            replying: None,
        }
    }

    fn frame_json(frame: Message) -> Value {
        let Message::Text(text) = frame else {
            panic!("expected a text frame");
        };
        serde_json::from_str(&text).expect("the frame is JSON")
    }

    /// The session decisions the pinned surface advertises — what a record built
    /// without a probed server (`Default`) consults.
    fn pinned_decisions() -> BTreeSet<String> {
        crate::codex::schema::Surface::pinned().session_decisions()
    }

    /// The answer path must not consume the request before the frame is
    /// queued: a stalled writer times the send out, the record returns, and a
    /// retry then writes exactly one response.
    #[tokio::test]
    async fn a_timed_out_permission_answer_is_retryable() {
        let (connection, mut frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Approvals::default();
        approvals.set_reply_timeout(Duration::from_millis(20));
        approvals.pending.lock().expect("pending approvals").insert(
            "n:1".into(),
            pending("item/commandExecution/requestApproval", command(), json!({})),
        );
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");

        let error = approvals
            .reply_permission(&connection, "n:1", "once")
            .await
            .expect_err("the enqueue times out");
        assert!(
            error.to_string().contains("could not be queued"),
            "the failure is named: {error}"
        );
        assert!(
            approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key("n:1"),
            "the request is restored for a retry"
        );

        assert!(matches!(
            frames.recv().await.expect("the filler frame"),
            Message::Text(_)
        ));
        approvals
            .reply_permission(&connection, "n:1", "once")
            .await
            .expect("the retry is queued");
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key("n:1"),
            "a queued response commits the removal"
        );
        let response = frame_json(frames.recv().await.expect("the response frame"));
        assert_eq!(response["id"], json!(1));
        assert_eq!(response["result"], json!({ "decision": "accept" }));
        assert!(frames.try_recv().is_err(), "the timed-out attempt queued nothing");
    }

    /// The neutral id `approvals` mints for a numeric wire id, so a test that
    /// seeds the pending map by hand answers the same request `resolve` names.
    fn key_of(approvals: &Approvals, wire: i64) -> String {
        approvals.request_key(&json!(wire)).expect("a numeric wire id")
    }

    async fn wait_for_replying(approvals: &Approvals, key: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if approvals
                .pending
                .lock()
                .expect("pending approvals")
                .get(key)
                .is_some_and(|pending| pending.replying.is_some())
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{key} never entered the replying state"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Ticket #882 regression: a reply in flight while `serverRequest/resolved`
    /// arrives must not resurrect the request when the send then times out.
    /// The request is removed by the resolution; the guard only clears its own
    /// `replying` flag and never re-inserts from its view.
    #[tokio::test]
    async fn a_resolution_during_an_answer_never_restores_the_permission() {
        let (connection, mut frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Arc::new(Approvals::default());
        approvals.set_reply_timeout(Duration::from_millis(200));
        let key = key_of(&approvals, 1);
        approvals.pending.lock().expect("pending approvals").insert(
            key.clone(),
            pending("item/commandExecution/requestApproval", command(), json!({})),
        );
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");

        let task = tokio::spawn({
            let approvals = Arc::clone(&approvals);
            let connection = connection.clone();
            let key = key.clone();
            async move { approvals.reply_permission(&connection, &key, "once").await }
        });
        wait_for_replying(&approvals, &key).await;
        assert!(
            approvals.permissions(None).is_empty(),
            "an in-flight answer is hidden from the polled list"
        );

        approvals.resolve(&json!({ "requestId": 1 }));
        assert!(task.await.expect("join").is_err(), "the stalled send still fails");
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key(&key),
            "a resolved request is not restored by a failed reply"
        );
        assert!(
            approvals.permissions(None).is_empty(),
            "no card remains clickable after the resolution"
        );
        assert!(
            matches!(
                approvals.reply_permission(&connection, &key, "once").await,
                Err(BridgeError::NotFound(_))
            ),
            "a retry after the resolution is a no-op"
        );
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key(&key)
        );
        assert!(matches!(
            frames.recv().await.expect("the filler frame"),
            Message::Text(_)
        ));
        assert!(
            frames.try_recv().is_err(),
            "the resolved reply queued no response"
        );
    }

    /// The same interleaving for both question paths: a form answer and a
    /// rejection share the guard, so neither may restore a resolved request.
    #[tokio::test]
    async fn a_resolution_during_a_question_change_never_restores_it() {
        let (connection, _frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Arc::new(Approvals::default());
        approvals.set_reply_timeout(Duration::from_millis(200));
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");
        let answers = [FormAnswer {
            key: "q1".into(),
            value: Some(FormValue::Text("Yes".into())),
        }];

        let key = key_of(&approvals, 2);
        // A form answer in flight.
        approvals
            .pending
            .lock()
            .expect("pending approvals")
            .insert(key.clone(), question_pending());
        let task = tokio::spawn({
            let approvals = Arc::clone(&approvals);
            let connection = connection.clone();
            let answers = answers.clone();
            let key = key.clone();
            async move { approvals.reply_question(&connection, &key, &answers).await }
        });
        wait_for_replying(&approvals, &key).await;
        approvals.resolve(&json!({ "requestId": 2 }));
        assert!(task.await.expect("join").is_err());
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key(&key),
            "a resolved question is not restored by a failed answer"
        );

        // A rejection in flight on a fresh request.
        approvals
            .pending
            .lock()
            .expect("pending approvals")
            .insert(key.clone(), question_pending());
        let task = tokio::spawn({
            let approvals = Arc::clone(&approvals);
            let connection = connection.clone();
            let key = key.clone();
            async move { approvals.reject_question(&connection, &key).await }
        });
        wait_for_replying(&approvals, &key).await;
        approvals.resolve(&json!({ "requestId": 2 }));
        assert!(task.await.expect("join").is_err());
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key(&key),
            "a resolved question is not restored by a failed rejection"
        );
    }

    /// The ordinary path: a resolution with no reply in flight drops the
    /// request and a later click is a no-op.
    #[tokio::test]
    async fn a_resolved_request_is_dropped_without_a_reply() {
        let (connection, _frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Approvals::default();
        let key = key_of(&approvals, 1);
        approvals.pending.lock().expect("pending approvals").insert(
            key.clone(),
            pending("item/commandExecution/requestApproval", command(), json!({})),
        );
        assert_eq!(approvals.permissions(None).len(), 1);

        approvals.resolve(&json!({ "requestId": 1 }));
        assert!(approvals.permissions(None).is_empty());
        assert!(
            !approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key(&key)
        );
        assert!(matches!(
            approvals.reply_permission(&connection, &key, "once").await,
            Err(BridgeError::NotFound(_))
        ));
    }

    /// The Feishu callback's own cancellation (its deadline drops the click
    /// future) must restore the request too: the guard, not an error path, is
    /// what makes the ordering safe.
    #[tokio::test]
    async fn a_cancelled_answer_restores_the_request() {
        let (connection, _frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Arc::new(Approvals::default());
        approvals.set_reply_timeout(Duration::from_secs(5));
        approvals.pending.lock().expect("pending approvals").insert(
            "n:1".into(),
            pending("item/commandExecution/requestApproval", command(), json!({})),
        );
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");

        let task = tokio::spawn({
            let approvals = Arc::clone(&approvals);
            let connection = connection.clone();
            async move { approvals.reply_permission(&connection, "n:1", "once").await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        task.abort();
        let _ = task.await;
        assert!(
            approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key("n:1"),
            "a cancelled click puts the request back"
        );
    }

    #[tokio::test]
    async fn a_timed_out_question_answer_is_retryable() {
        let (connection, mut frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Approvals::default();
        approvals.set_reply_timeout(Duration::from_millis(20));
        approvals
            .pending
            .lock()
            .expect("pending approvals")
            .insert("n:2".into(), question_pending());
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");

        let answers = [FormAnswer {
            key: "q1".into(),
            value: Some(FormValue::Text("Yes".into())),
        }];
        approvals
            .reply_question(&connection, "n:2", &answers)
            .await
            .expect_err("the enqueue times out");
        assert!(
            approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key("n:2"),
            "the question is restored for a retry"
        );

        assert!(matches!(
            frames.recv().await.expect("the filler frame"),
            Message::Text(_)
        ));
        approvals
            .reply_question(&connection, "n:2", &answers)
            .await
            .expect("the retry is queued");
        let response = frame_json(frames.recv().await.expect("the response frame"));
        assert_eq!(response["id"], json!(2));
        assert_eq!(
            response["result"],
            json!({ "answers": { "q1": { "answers": ["Yes"] } } })
        );
        assert!(frames.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_timed_out_question_rejection_is_retryable() {
        let (connection, mut frames, _closing) = RpcConnection::test_connection(1);
        let approvals = Approvals::default();
        approvals.set_reply_timeout(Duration::from_millis(20));
        approvals
            .pending
            .lock()
            .expect("pending approvals")
            .insert("n:2".into(), question_pending());
        connection
            .notify("filler", None)
            .await
            .expect("fill the writer queue");

        approvals
            .reject_question(&connection, "n:2")
            .await
            .expect_err("the enqueue times out");
        assert!(
            approvals
                .pending
                .lock()
                .expect("pending approvals")
                .contains_key("n:2"),
            "the question is restored for a retry"
        );

        assert!(matches!(
            frames.recv().await.expect("the filler frame"),
            Message::Text(_)
        ));
        approvals
            .reject_question(&connection, "n:2")
            .await
            .expect("the retry is queued");
        let response = frame_json(frames.recv().await.expect("the response frame"));
        assert_eq!(response["id"], json!(2));
        assert_eq!(response["result"], json!({ "answers": {} }));
        assert!(frames.try_recv().is_err());
    }

    #[test]
    fn request_ids_keep_their_wire_type() {
        let approvals = Approvals::default();
        let number = approvals.request_key(&json!(7)).expect("a numeric id");
        let text = approvals.request_key(&json!("7")).expect("a string id");
        assert!(number.starts_with("n:7@"), "{number}");
        assert!(text.starts_with("s:7@"), "{text}");
        assert_ne!(number, text, "the wire type is part of the identity");
        assert_eq!(approvals.request_key(&Value::Null), None);
        // The tag belongs to the record, not to the value: the same wire id
        // maps to the same neutral id for as long as the connection lives, so
        // the card's click resolves the request it was rendered from.
        assert_eq!(approvals.request_key(&json!(7)), Some(number));
    }

    /// The server owns its request ids and numbers them per **connection**, so
    /// two connections both number their first request `0`. The neutral id the
    /// card carries is the bridge's identity for the request — the answered
    /// guard, the surfaced set and the persisted card surfaces are keyed by it — so it
    /// must be unique to the connection. Otherwise a brand-new request is
    /// mistaken for one an earlier connection already answered, and its click
    /// is re-served as "already answered" instead of answered.
    #[tokio::test]
    async fn two_connections_never_project_the_same_request_id() {
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": "ls",
            "cwd": "/work",
        });
        let (first_connection, _first_frames, _first_closing) = RpcConnection::test_connection(8);
        let (second_connection, _second_frames, _second_closing) = RpcConnection::test_connection(8);
        let projections = Arc::new(Projections::default());
        let first = Approvals::default();
        let second = Approvals::default();
        first
            .ingest(
                &first_connection,
                &projections,
                json!(0),
                "item/commandExecution/requestApproval".into(),
                params.clone(),
                TraceMode::Off,
            )
            .await;
        second
            .ingest(
                &second_connection,
                &projections,
                json!(0),
                "item/commandExecution/requestApproval".into(),
                params,
                TraceMode::Off,
            )
            .await;

        let first_id = first.permissions(None)[0].request_id.clone();
        let second_id = second.permissions(None)[0].request_id.clone();
        assert_ne!(
            first_id, second_id,
            "a request id reused by a new connection must not alias the old one"
        );
    }

    #[test]
    fn a_command_approval_maps_onto_the_neutral_permission() {
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": "rm -rf build",
            "cwd": "/work/cola",
            "reason": "needs network",
            "startedAtMs": 1_700_000_000_000_i64,
        });
        let Decoded {
            permission,
            directory,
            ..
        } = decode_request(
            "item/commandExecution/requestApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert_eq!(permission.session_id.as_deref(), Some("thread-1"));
        assert_eq!(permission.permission.as_deref(), Some("command"));
        assert_eq!(permission.patterns, vec!["rm -rf build"]);
        assert!(permission.always_supported());
        assert_eq!(directory.as_deref(), Some("/work/cola"));
        assert_eq!(
            permission
                .metadata
                .as_ref()
                .and_then(|m| m.get("reason"))
                .and_then(Value::as_str),
            Some("needs network")
        );
    }

    /// Whole-branch review #883 / re-review: the adapter decodes every
    /// command, including one past the card's display budget. The *bridge* is
    /// where the completeness proof runs (it declines such a request for a card
    /// surface; an Auto-Accept session approves it unseen and logs the length,
    /// #892), so it covers every client with one rule instead of each adapter
    /// carrying presentation policy. What the adapter must still do is hand the
    /// bridge the target truthfully.
    #[test]
    fn a_command_past_the_display_budget_still_decodes_for_the_bridge_to_decide() {
        let budget = crate::backend::types::PERMISSION_TARGET_MAX_CHARS;
        let command = format!("{}a", "a".repeat(budget));
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": command.clone(),
            "cwd": "/work/cola",
        });
        let Decoded { permission, .. } = decode_request(
            "item/commandExecution/requestApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert_eq!(permission.patterns, vec![command]);
        assert!(
            !permission.targets_are_fully_shown(),
            "the neutral proof reports what the bridge acts on"
        );
    }

    /// Two paths that each fit the target budget can still overflow the one
    /// element the card renders them in. The adapter must NOT turn that into a
    /// silent server-side refusal: the profile is structurally expressible, so
    /// it decodes and the bridge's overflow proof routes it to the companion
    /// lane (or the fallback card) with the full target delivered.
    #[test]
    fn a_profile_with_two_paths_over_the_summed_budget_reaches_the_bridge() {
        let path = "a".repeat(2_000);
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "cwd": "/work/cola",
            "permissions": {
                "fileSystem": { "write": [path.clone(), path] }
            }
        });
        let Decoded { permission, .. } = decode_request(
            "item/permissions/requestApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("a structurally expressible profile decodes even when it is long");
        let permission = permission.expect("a permission");
        assert!(
            !permission.targets_are_fully_shown(),
            "the bridge still sees the summed over-budget target and owns the decision"
        );
        assert!(
            permission.patterns.iter().all(|pattern| pattern.len() > 2_000),
            "the adapter hands the bridge the full paths, not a clipped form"
        );
    }

    /// The legacy family is subject to the same neutral proof: its target is
    /// the joined argv, so a long invocation is unshowable exactly like the
    /// modern one — and the bridge decides it there (decline for a card,
    /// approve unseen under Auto-Accept).
    #[test]
    fn a_legacy_command_past_the_display_budget_is_unshowable() {
        let budget = crate::backend::types::PERMISSION_TARGET_MAX_CHARS;
        let params = json!({
            "conversationId": "thread-1",
            "callId": "call-1",
            "command": ["a".repeat(budget), "b".to_string()],
            "cwd": "/work/cola",
        });
        let Decoded { permission, .. } = decode_request(
            "execCommandApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        assert!(!permission.expect("a permission").targets_are_fully_shown());
    }

    #[test]
    fn a_permission_grant_is_not_a_session_decision() {
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "cwd": "/work/cola",
            "permissions": {
                "fileSystem": { "write": ["/work/cola"] },
                "network": { "enabled": true }
            }
        });
        let Decoded { permission, .. } = decode_request(
            "item/permissions/requestApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert!(!permission.always_supported());
        assert!(
            permission
                .patterns
                .iter()
                .any(|pattern| pattern.contains("/work/cola"))
        );
        assert!(permission.patterns.iter().any(|pattern| pattern == "网络访问"));
    }

    #[test]
    fn accepts_map_to_the_advertised_decision_variants() {
        let request = command();
        let once = permission_result(
            &pending(
                "item/commandExecution/requestApproval",
                request.clone(),
                json!({}),
            ),
            "once",
        )
        .expect("once");
        assert_eq!(once, json!({ "decision": "accept" }));

        let always = permission_result(
            &pending("item/commandExecution/requestApproval", request, json!({})),
            "always",
        )
        .expect("always");
        assert_eq!(always, json!({ "decision": "acceptForSession" }));

        let decline = permission_result(
            &pending("item/fileChange/requestApproval", command(), json!({})),
            "reject",
        )
        .expect("reject");
        assert_eq!(decline, json!({ "decision": "decline" }));
    }

    #[test]
    fn a_session_variant_the_request_did_not_advertise_is_declined() {
        let mut request = command();
        request.options = default_permission_options(false);
        let result = permission_result(
            &pending("item/commandExecution/requestApproval", request, json!({})),
            "always",
        )
        .expect("a reply");
        assert_eq!(result, json!({ "decision": "decline" }));
    }

    /// The fixed Codex decisions project onto the neutral Permission Option
    /// list: a method whose schema advertises a session decision carries the
    /// allow-always option, and one that does not omits it.
    #[test]
    fn fixed_codex_decisions_project_onto_permission_options() {
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": "ls",
            "cwd": "/work/cola",
        });
        let Decoded { permission, .. } = decode_request(
            "item/commandExecution/requestApproval",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert_eq!(
            permission
                .options
                .iter()
                .map(|option| (option.option_id.as_str(), option.kind))
                .collect::<Vec<_>>(),
            vec![
                ("once", PermissionOptionKind::AllowOnce),
                ("always", PermissionOptionKind::AllowAlways),
                ("reject", PermissionOptionKind::RejectOnce),
            ],
            "the advertised decision projects allow_once/allow_always/reject_once"
        );
        assert!(permission.always_supported());

        let grant = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-2",
            "cwd": "/work/cola",
            "permissions": { "fileSystem": { "write": ["/work/cola"] } },
        });
        let Decoded { permission, .. } = decode_request(
            "item/permissions/requestApproval",
            &grant,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert_eq!(
            permission
                .options
                .iter()
                .map(|option| option.option_id.as_str())
                .collect::<Vec<_>>(),
            vec!["once", "reject"],
            "the grant offers no allow-always option"
        );
        assert!(!permission.always_supported());
    }

    /// A reply carrying an option id maps back through the option's kind to
    /// the fixed wire decision.
    #[test]
    fn a_selected_option_id_maps_through_its_kind() {
        let mut request = command();
        request.options = vec![
            crate::backend::types::PermissionOption {
                option_id: "opt_yes".into(),
                name: "Yes".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            crate::backend::types::PermissionOption {
                option_id: "opt_no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        let allow = permission_result(
            &pending(
                "item/commandExecution/requestApproval",
                request.clone(),
                json!({}),
            ),
            "opt_yes",
        )
        .expect("allow");
        assert_eq!(allow, json!({ "decision": "accept" }));
        let decline = permission_result(
            &pending("item/commandExecution/requestApproval", request, json!({})),
            "opt_no",
        )
        .expect("decline");
        assert_eq!(decline, json!({ "decision": "decline" }));
    }

    #[test]
    fn the_legacy_decisions_use_their_own_vocabulary() {
        let legacy = permission("n:1", "thread-1", "command", vec![], None, true);
        let once = permission_result(&pending("execCommandApproval", legacy.clone(), json!({})), "once")
            .expect("once");
        assert_eq!(once, json!({ "decision": "approved" }));
        let always = permission_result(
            &pending("execCommandApproval", legacy.clone(), json!({})),
            "always",
        )
        .expect("always");
        assert_eq!(always, json!({ "decision": "approved_for_session" }));
        let reject =
            permission_result(&pending("applyPatchApproval", legacy, json!({})), "reject").expect("reject");
        assert_eq!(
            reject,
            json!({ "decision": { "denied": { "rejection": "Rejected by user" } } })
        );
    }

    #[test]
    fn a_permission_grant_echoes_the_requested_profile_or_grants_nothing() {
        let requested = json!({
            "fileSystem": { "write": ["/work/cola"] },
            "network": { "enabled": true }
        });
        let grant = permission("n:1", "thread-1", "permissions", vec![], None, false);
        let accepted = permission_result(
            &pending(
                "item/permissions/requestApproval",
                grant.clone(),
                json!({ "permissions": requested.clone() }),
            ),
            "once",
        )
        .expect("accept");
        assert_eq!(accepted, json!({ "permissions": requested, "scope": "turn" }));

        let denied = permission_result(
            &pending(
                "item/permissions/requestApproval",
                grant,
                json!({ "permissions": requested }),
            ),
            "reject",
        )
        .expect("decline");
        assert_eq!(denied, json!({ "permissions": {}, "scope": "turn" }));
    }

    #[test]
    fn a_user_input_answer_is_keyed_by_the_question_id() {
        let question = QuestionRequest {
            id: "n:1".into(),
            session_id: "thread-1".into(),
            title: String::new(),
            questions: vec![QuestionInfo {
                key: "q1".into(),
                ..Default::default()
            }],
            uncollectable: None,
            ..Default::default()
        };
        let pending = Pending {
            id: json!(1),
            wire_key: String::new(),
            method: "item/tool/requestUserInput".into(),
            thread_id: None,
            directory: None,
            params: json!({}),
            permission: None,
            question: Some(question),
            replying: None,
        };
        let answers = [FormAnswer {
            key: "q1".into(),
            value: Some(FormValue::Text("Yes".into())),
        }];
        assert_eq!(
            question_result(&pending, &answers).expect("answer"),
            json!({ "answers": { "q1": { "answers": ["Yes"] } } })
        );
    }

    #[test]
    fn an_elicitation_form_is_projected_onto_typed_fields() {
        let params = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Pick a folder",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "enum": ["/a", "/b"] },
                    "confirm": { "type": "boolean", "title": "Confirm" },
                    "note": { "type": "string", "description": "anything" }
                },
                "required": ["folder"]
            }
        });
        let Decoded { question, .. } = decode_request(
            "mcpServer/elicitation/request",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let question = question.expect("a form");
        assert_eq!(question.title, "Pick a folder");
        assert_eq!(question.questions.len(), 3);
        let folder = question.questions.iter().find(|q| q.key == "folder").unwrap();
        assert_eq!(folder.kind, FormFieldKind::String);
        assert_eq!(folder.options.len(), 2);
        assert_eq!(folder.custom, Some(false));
        assert!(folder.required);
        let confirm = question.questions.iter().find(|q| q.key == "confirm").unwrap();
        assert_eq!(confirm.kind, FormFieldKind::Boolean);
    }

    fn decode_elicitation(params: &Value) -> Decoded {
        decode_request(
            "mcpServer/elicitation/request",
            params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("the elicitation decodes")
    }

    fn mcp_tool_call(persist: Value) -> Value {
        json!({
            "serverName": "codex-apps",
            "threadId": "thread-1",
            "message": "Allow write_record?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_request_type": "approval_request",
                "codex_approval_kind": "mcp_tool_call",
                "tool_name": "write_record",
                "tool_params": { "value": 42 },
                "persist": persist
            }
        })
    }

    /// #1094: a tool-call approval is a real permission card (not a zero-field
    /// form), its session scope comes from `_meta.persist`, and the answer
    /// echoes exactly that scope.
    #[test]
    fn an_mcp_tool_call_is_an_ordinary_permission_with_the_offered_scope() {
        let params = mcp_tool_call(json!(["session", "always"]));
        let Decoded {
            permission, question, ..
        } = decode_elicitation(&params);
        let permission = permission.expect("a permission");
        assert!(question.is_none());
        assert_eq!(permission.permission.as_deref(), Some("mcp_tool_call"));
        assert!(permission.always_supported(), "the wire offered a session scope");
        assert_eq!(permission.decision, PermissionDecision::Ordinary);
        assert!(
            permission.patterns.iter().any(|p| p.contains("write_record")),
            "the tool is named: {:?}",
            permission.patterns
        );
        assert!(
            permission.patterns.iter().any(|p| p.contains("42")),
            "the bounded params summary is shown: {:?}",
            permission.patterns
        );

        let pending = pending("mcpServer/elicitation/request", permission, params);
        assert_eq!(
            permission_result(&pending, "once").expect("accept"),
            json!({ "action": "accept" })
        );
        assert_eq!(
            permission_result(&pending, "always").expect("accept for session"),
            json!({ "action": "accept", "_meta": { "persist": "session" } })
        );
        assert_eq!(
            permission_result(&pending, "reject").expect("decline"),
            json!({ "action": "decline" })
        );
    }

    /// A permanent-only offer still gets the single 「始终允许」 control and
    /// the answer echoes the mode the server offered.
    #[test]
    fn an_mcp_tool_call_always_offer_opens_the_persist_control() {
        let params = mcp_tool_call(json!("always"));
        let permission = decode_elicitation(&params).permission.expect("a permission");
        assert!(permission.always_supported(), "the offered mode opens always");
        let pending = pending("mcpServer/elicitation/request", permission, params);
        assert_eq!(
            permission_result(&pending, "always").expect("accept"),
            json!({ "action": "accept", "_meta": { "persist": "always" } })
        );
    }

    /// A request that offered no persistent mode must not gain one from a
    /// stale "always" click.
    #[test]
    fn an_mcp_tool_call_without_a_persist_offer_declines_always() {
        let params = mcp_tool_call(json!([]));
        let permission = decode_elicitation(&params).permission.expect("a permission");
        assert!(
            !permission.always_supported(),
            "no persist offer means no always control"
        );
        let pending = pending("mcpServer/elicitation/request", permission, params);
        assert_eq!(
            permission_result(&pending, "always").expect("decline"),
            json!({ "action": "decline" })
        );
    }

    /// #1054: a Browser site-access grant arrives as `mcp_tool_call` but is
    /// the user's explicit consent for a site, never `/autoaccept`'s.
    #[test]
    fn a_browser_origin_grant_is_an_explicit_permission() {
        let params = json!({
            "serverName": "browser-use",
            "threadId": "thread-1",
            "message": "Allow access to https://example.com?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "connector_id": "browser-use",
                "tool_name": "access_browser_origin",
                "tool_params": { "origin": "https://example.com" },
                "origin": "https://example.com",
                "persist": "always"
            }
        });
        let Decoded {
            permission, question, ..
        } = decode_elicitation(&params);
        let permission = permission.expect("a permission");
        assert!(question.is_none());
        assert_eq!(permission.permission.as_deref(), Some("mcp_tool_call"));
        assert_eq!(permission.decision, PermissionDecision::Explicit);
        assert!(
            !permission.decision.auto_acceptable(),
            "browser-origin consent must stay outside /autoaccept"
        );
        assert!(
            permission
                .patterns
                .iter()
                .any(|p| p.contains("https://example.com")),
            "the site is named: {:?}",
            permission.patterns
        );
    }

    /// A `browser-use` tool call that is not a site-access grant keeps the
    /// ordinary decision surface.
    #[test]
    fn a_non_origin_browser_use_tool_call_stays_ordinary() {
        let params = json!({
            "serverName": "browser-use",
            "threadId": "thread-1",
            "message": "Allow read_page?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "connector_id": "browser-use",
                "tool_name": "read_page",
                "persist": "session"
            }
        });
        let permission = decode_elicitation(&params).permission.expect("a permission");
        assert_eq!(permission.decision, PermissionDecision::Ordinary);
        assert!(permission.decision.auto_acceptable());
    }

    /// #1094: browser sign-in is approvable (the host starts the flow), but it
    /// is the user's decision — never `/autoaccept`'s — and the challenge id
    /// rides both answers.
    #[test]
    fn a_browser_auth_is_approvable_but_never_auto_accepted() {
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in to continue browsing.",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "browser_auth_challenge_id": "challenge-1",
                "origin": "https://example.com",
                "reason": "Sign in to continue browsing.",
                "fields": [
                    { "id": "password", "label": "Password", "type": "password", "required": true }
                ]
            }
        });
        let Decoded {
            permission, question, ..
        } = decode_elicitation(&params);
        let permission = permission.expect("a permission");
        assert!(
            question.is_none(),
            "credentials are never projected onto a shared form"
        );
        assert_eq!(permission.permission.as_deref(), Some("browser_auth"));
        assert_eq!(permission.decision, PermissionDecision::Explicit);
        assert!(!permission.always_supported());
        assert_eq!(permission.patterns, vec!["https://example.com".to_string()]);

        let pending = pending("mcpServer/elicitation/request", permission, params);
        assert_eq!(
            permission_result(&pending, "once").expect("accept"),
            json!({ "action": "accept", "_meta": { "browser_auth_challenge_id": "challenge-1" } })
        );
        assert_eq!(
            permission_result(&pending, "reject").expect("decline"),
            json!({ "action": "decline", "_meta": { "browser_auth_challenge_id": "challenge-1" } })
        );
        assert_eq!(
            permission_result(&pending, "always").expect("decline"),
            json!({ "action": "decline", "_meta": { "browser_auth_challenge_id": "challenge-1" } })
        );
    }

    /// A browser authorization may itself offer a session scope; the card and
    /// the answer follow this request's `_meta.persist`.
    #[test]
    fn a_browser_auth_session_offer_is_echoed() {
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in to continue browsing.",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "browser_auth_challenge_id": "challenge-1",
                "origin": "https://example.com",
                "persist": ["session", "always"]
            }
        });
        let permission = decode_elicitation(&params).permission.expect("a permission");
        assert!(permission.always_supported(), "the wire offered a session scope");
        let pending = pending("mcpServer/elicitation/request", permission, params);
        assert_eq!(
            permission_result(&pending, "always").expect("accept for session"),
            json!({
                "action": "accept",
                "_meta": {
                    "persist": "session",
                    "browser_auth_challenge_id": "challenge-1"
                }
            })
        );
    }

    /// Device verification belongs to the host: cola shows the request as
    /// action-required and never projects it as an answerable permission.
    #[test]
    fn a_user_verification_is_action_required_and_never_accepted() {
        let params = json!({
            "serverName": "verification",
            "threadId": "thread-1",
            "title": "Verify action",
            "description": "Confirm this action on the device.",
            "mode": "openai/userVerification",
            "challenge": "AQID"
        });
        for params in [
            params,
            // A future wire that adds an expressible field must still not
            // become a form cola could submit.
            json!({
                "serverName": "verification",
                "threadId": "thread-1",
                "title": "Verify action",
                "description": "Confirm this action on the device.",
                "mode": "openai/userVerification",
                "challenge": "AQID",
                "requestedSchema": {
                    "type": "object",
                    "properties": { "code": { "type": "string" } }
                }
            }),
        ] {
            let Decoded {
                permission, question, ..
            } = decode_elicitation(&params);
            assert!(permission.is_none(), "a device proof is not a permission");
            let question = question.expect("an action-required card");
            assert_eq!(question.title, "Verify action");
            assert_eq!(question.uncollectable, Some(UncollectableReason::ActionRequired));
        }
    }

    /// A form with no schema at all (or the `codex_requires_user_input`
    /// marker) is an action-required card, never a silent decline.
    #[test]
    fn an_absent_schema_or_requires_user_input_is_action_required() {
        let no_schema = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Continue?",
            "mode": "form"
        });
        let marked = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Continue?",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "shape": { "type": "openai/imagePicker" }
                }
            },
            "_meta": { "codex_requires_user_input": true }
        });
        for params in [no_schema, marked] {
            let question = decode_elicitation(&params)
                .question
                .expect("an action-required card");
            assert_eq!(question.uncollectable, Some(UncollectableReason::ActionRequired));
        }
    }

    /// #1094: an empty schema never becomes a zero-field (reject-only) form.
    #[test]
    fn an_empty_form_is_action_required_not_a_zero_field_form() {
        let params = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Anything else?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} }
        });
        let Decoded {
            permission, question, ..
        } = decode_elicitation(&params);
        assert!(permission.is_none());
        let question = question.expect("an action-required card");
        assert!(question.questions.is_empty());
        assert_eq!(question.uncollectable, Some(UncollectableReason::ActionRequired));
    }

    /// An approval kind cola does not know is still shown, never declined.
    #[test]
    fn an_unknown_privileged_approval_is_action_required() {
        let params = json!({
            "serverName": "future",
            "threadId": "thread-1",
            "message": "Approve the new thing?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_request_type": "approval_request",
                "codex_approval_kind": "a_kind_from_a_newer_build"
            }
        });
        let question = decode_elicitation(&params)
            .question
            .expect("an action-required card");
        assert_eq!(question.uncollectable, Some(UncollectableReason::ActionRequired));
    }

    /// A privileged approval in the otherwise unsupported `url` mode is still
    /// shown: it must not be auto-declined behind a peer's back.
    #[test]
    fn a_privileged_url_mode_is_action_required_not_declined() {
        let params = json!({
            "serverName": "future",
            "threadId": "thread-1",
            "message": "Approve the new thing?",
            "mode": "url",
            "url": "https://example.test/consent",
            "elicitationId": "e-1",
            "_meta": {
                "codex_request_type": "approval_request",
                "codex_approval_kind": "a_kind_from_a_newer_build"
            }
        });
        let question = decode_elicitation(&params)
            .question
            .expect("an action-required card");
        assert_eq!(question.uncollectable, Some(UncollectableReason::ActionRequired));
    }

    /// The card-side `tool_params` summary is bounded by the shared clip
    /// entry point; a huge payload is cut, never echoed whole.
    #[test]
    fn a_tool_params_summary_is_bounded() {
        let params = mcp_tool_call(json!("session"));
        let mut params = params;
        params["_meta"]["tool_params"] = json!({ "blob": "x".repeat(TOOL_PARAMS_SUMMARY_MAX * 2) });
        let permission = decode_elicitation(&params).permission.expect("a permission");
        let summary = permission
            .patterns
            .iter()
            .find(|pattern| pattern.contains("blob"))
            .expect("the params summary");
        assert!(
            summary.chars().count() <= TOOL_PARAMS_SUMMARY_MAX + 1,
            "the summary is clipped: {} chars",
            summary.chars().count()
        );
        assert!(summary.ends_with('…'), "a cut says so: {summary}");
    }

    /// An absent or changed `_meta` degrades to the ordinary form projection.
    #[test]
    fn an_absent_or_changed_meta_keeps_the_form_projection() {
        let form = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Pick a folder",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "folder": { "type": "string" } }
            }
        });
        let mut unknown = form.clone();
        unknown["_meta"] = json!({ "some_future_key": { "nested": true } });
        let mut wrong_type = form.clone();
        wrong_type["_meta"] = json!({ "codex_approval_kind": 42 });
        for params in [form, unknown, wrong_type] {
            let decoded = decode_elicitation(&params);
            let question = decoded.question.expect("the ordinary form");
            assert_eq!(question.questions.len(), 1);
            assert!(question.uncollectable.is_none());
        }
    }

    /// #1094's peer AC: a privileged request cola cannot express must not be
    /// resolved behind another client's back — ingest writes no response and
    /// keeps the request pending for the user's card.
    #[tokio::test]
    async fn a_privileged_approval_is_not_declined_behind_a_peer() {
        let (connection, mut frames, _closing) = RpcConnection::test_connection(4);
        let approvals = Approvals::default();
        let params = json!({
            "serverName": "future",
            "threadId": "thread-1",
            "message": "Approve the new thing?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_request_type": "approval_request",
                "codex_approval_kind": "a_kind_from_a_newer_build"
            }
        });
        approvals
            .ingest(
                &connection,
                &Arc::new(Projections::default()),
                json!(1),
                "mcpServer/elicitation/request".into(),
                params,
                TraceMode::Off,
            )
            .await;
        assert!(
            frames.try_recv().is_err(),
            "a privileged request is never declined automatically"
        );
        assert_eq!(
            approvals.questions(None).len(),
            1,
            "the request stays pending for the user's card"
        );
    }

    /// The neutral tag a trace test pins; production mints it per connection.
    fn trace_summary(method: &str, params: &Value) -> String {
        trace_request(TraceMode::Summary, method, Some("n:1@tag"), &json!(1), params)
            .expect("summary mode emits a line")
    }

    /// #1093's AC: each pinned elicitation shape yields one exact trace line
    /// and one exact decode outcome. The facts are the wire's own (`_meta`,
    /// `requestedSchema`); the summary never echoes a value.
    #[test]
    fn each_elicitation_shape_traces_and_decodes_as_pinned() {
        let form = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Pick a folder",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "enum": ["/a", "/b"] },
                    "confirm": { "type": "boolean" }
                },
                "required": ["folder"]
            }
        });
        let mcp_tool_call = json!({
            "serverName": "codex-apps",
            "threadId": "thread-1",
            "message": "Allow access_browser_origin?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_request_type": "approval_request",
                "codex_approval_kind": "mcp_tool_call",
                "tool_name": "access_browser_origin",
                "tool_params": { "origin": "https://example.com" },
                "persist": "session"
            }
        });
        let browser_auth = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in to continue browsing.",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "browser_auth_challenge_id": "test_browser_auth_challenge_0123456789",
                "origin": "https://example.com",
                "reason": "Sign in to continue browsing.",
                "fields": [
                    { "id": "password", "label": "Password", "type": "password", "required": true }
                ]
            }
        });
        let url = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Open this",
            "mode": "url",
            "url": "https://example.test/consent",
            "elicitationId": "e-1"
        });
        let openai_form = json!({
            "serverName": "openai",
            "threadId": "thread-1",
            "message": "Select a template",
            "mode": "openai/form",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "template": {
                        "type": "openai/imagePicker",
                        "items": [{ "id": "monthly-review", "title": "Monthly review" }]
                    }
                }
            }
        });
        let openai_form_lower = {
            let mut params = openai_form.clone();
            params["mode"] = json!("openaiForm");
            params
        };
        // The real wire shape: `title`/`description`/`challenge`, no `message`
        // (the pinned `McpServerElicitationRequest::UserVerification`).
        let user_verification = json!({
            "serverName": "verification",
            "threadId": "thread-1",
            "title": "Verify action",
            "description": "Confirm this action on the device.",
            "mode": "openai/userVerification",
            "challenge": "AQID"
        });

        let cannot_express = "cannot-express (only form-mode elicitations have a card)";
        for (params, line, outcome) in [
            (
                &form,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 232 bytes, keys: message, mode, requestedSchema, serverName, threadId \
                 mode=form fields=2[confirm, folder]",
                "question (2 fields)",
            ),
            (
                &mcp_tool_call,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 347 bytes, keys: _meta, message, mode, requestedSchema, serverName, threadId \
                 mode=form kind=mcp_tool_call tool=access_browser_origin persist=session fields=0",
                "permission",
            ),
            (
                &browser_auth,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 424 bytes, keys: _meta, message, mode, requestedSchema, serverName, threadId \
                 mode=form kind=browser_auth origin=set reason=set challenge=set \
                 meta_fields=1[password] fields=0",
                "permission",
            ),
            (
                &url,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 138 bytes, keys: elicitationId, message, mode, serverName, threadId, url \
                 mode=url",
                cannot_express,
            ),
            (
                &openai_form,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 247 bytes, keys: message, mode, requestedSchema, serverName, threadId \
                 mode=openai/form fields=1[template]",
                "question (uncollectable)",
            ),
            (
                &openai_form_lower,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 246 bytes, keys: message, mode, requestedSchema, serverName, threadId \
                 mode=openaiForm fields=1[template]",
                "question (uncollectable)",
            ),
            (
                &user_verification,
                "codex server request `mcpServer/elicitation/request` id=1 key=n:1@tag \
                 params: 178 bytes, keys: challenge, description, mode, serverName, threadId, title \
                 mode=openai/userVerification",
                "question (uncollectable)",
            ),
        ] {
            assert_eq!(trace_summary("mcpServer/elicitation/request", params), line);
            let decoded = decode_request(
                "mcpServer/elicitation/request",
                params,
                &Projections::default(),
                &pinned_decisions(),
            );
            assert_eq!(decode_outcome(&decoded), outcome);
        }
    }

    /// The summary names the params keys but never a value; `tool_params` is
    /// where an origin, a path or a credential-adjacent argument lives.
    #[test]
    fn the_request_trace_summary_never_echoes_a_value() {
        let params = json!({
            "serverName": "mcp",
            "threadId": "thread-1",
            "message": "Allow the tool call?",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "tool_name": "write_record",
                "tool_params": { "value": "SECRET-MARKER-42" }
            }
        });
        let line = trace_summary("mcpServer/elicitation/request", &params);
        assert!(
            !line.contains("SECRET-MARKER-42"),
            "the summary must drop tool_params: {line}"
        );
        assert!(line.contains("keys: _meta, message, mode, requestedSchema, serverName, threadId"));
        assert!(line.contains("kind=mcp_tool_call tool=write_record"));
    }

    /// Off is the production default: no line is built at all. `raw` is the
    /// explicit opt-in that inlines the params.
    #[test]
    fn the_request_trace_is_off_by_default_and_raw_on_request() {
        let params = json!({ "tool_params": { "value": "SECRET-MARKER-42" } });
        assert_eq!(
            trace_request(TraceMode::Off, "item/tool/call", None, &json!(7), &params),
            None
        );
        let raw = trace_request(TraceMode::Raw, "item/tool/call", None, &json!(7), &params)
            .expect("raw emits a line");
        assert!(raw.contains("params(raw): {\"tool_params\":{\"value\":\"SECRET-MARKER-42\"}}"));
    }

    /// The production path: `ingest` emits the trace inside a `session` span,
    /// so a busy process can retrieve it with `rg 'session=…'` (ADR-0048). The
    /// per-shape tests call the formatter directly and would still pass if this
    /// call were removed.
    #[tokio::test]
    async fn ingest_logs_the_request_trace_in_the_session_span() {
        use crate::bridge::test_support::{capture_logs, line_level, line_with};

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "origin": "https://example.com"
            }
        });
        let ((), logs) = capture_logs(async {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    json!(0),
                    "mcpServer/elicitation/request".into(),
                    params,
                    TraceMode::Summary,
                )
                .await;
        })
        .await;
        let line = line_with(&logs, "codex server request `mcpServer/elicitation/request`");
        assert!(
            line.contains("session=thread-1"),
            "the trace must carry the Session: {line}"
        );
        assert!(line.contains("mode=form kind=browser_auth origin=set"), "{line}");
        let decoded = line_with(&logs, "decoded: permission");
        assert_eq!(
            line_level(decoded),
            "DEBUG",
            "the success outcome stays at debug: {decoded}"
        );
        assert!(
            decoded.contains("session=thread-1"),
            "the decode outcome is session-scoped too: {decoded}"
        );
    }

    /// The operator's value mapping, apart from the process environment.
    #[test]
    fn trace_mode_parses_the_operator_value() {
        assert_eq!(TraceMode::parse(None), TraceMode::Off);
        assert_eq!(TraceMode::parse(Some("")), TraceMode::Summary);
        assert_eq!(TraceMode::parse(Some("summary")), TraceMode::Summary);
        assert_eq!(TraceMode::parse(Some("1")), TraceMode::Summary);
        assert_eq!(TraceMode::parse(Some("raw")), TraceMode::Raw);
        assert_eq!(TraceMode::parse(Some("RAW")), TraceMode::Raw);
    }

    /// Every decode arm is named, not just the question one the shape table
    /// exercises.
    #[test]
    fn decode_outcomes_name_permission_unsupported_and_malformed() {
        let command = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": "ls",
            "cwd": "/work"
        });
        assert_eq!(
            decode_outcome(&decode_request(
                "item/commandExecution/requestApproval",
                &command,
                &Projections::default(),
                &pinned_decisions()
            )),
            "permission"
        );
        assert_eq!(
            decode_outcome(&decode_request(
                "item/tool/call",
                &json!({}),
                &Projections::default(),
                &pinned_decisions()
            )),
            "unsupported"
        );
        let malformed = decode_outcome(&decode_request(
            "mcpServer/elicitation/request",
            &json!({}),
            &Projections::default(),
            &pinned_decisions(),
        ));
        assert!(
            malformed.starts_with("malformed ("),
            "a missing elicitation field is malformed: {malformed}"
        );
    }

    /// `raw` is a full payload dump, so ADR-0048 puts it at DEBUG, never INFO;
    /// the session value is sanitised like every other wire scalar.
    #[tokio::test]
    async fn ingest_logs_raw_at_debug_and_sanitises_the_session() {
        use crate::bridge::test_support::{capture_logs, line_level, line_with};

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1\nINFO forged",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": { "codex_approval_kind": "browser_auth" }
        });
        let ((), logs) = capture_logs(async {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    json!(0),
                    "mcpServer/elicitation/request".into(),
                    params,
                    TraceMode::Raw,
                )
                .await;
        })
        .await;
        let line = line_with(&logs, "params(raw):");
        assert_eq!(line_level(line), "DEBUG", "raw is a payload dump: {line}");
        assert!(
            !logs.contains("\nINFO forged"),
            "the session value cannot forge a line: {logs}"
        );
        assert!(
            logs.contains("session=thread-1�INFO forged"),
            "the sanitised session is still identifiable: {logs}"
        );
    }

    /// Off is the production default: `ingest` builds no trace line (the debug
    /// decode line is a different event).
    #[tokio::test]
    async fn ingest_with_the_trace_off_logs_no_request_trace() {
        use crate::bridge::test_support::capture_logs;

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} }
        });
        let ((), logs) = capture_logs(async {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    json!(0),
                    "mcpServer/elicitation/request".into(),
                    params,
                    TraceMode::Off,
                )
                .await;
        })
        .await;
        assert!(
            !logs.contains("params: "),
            "no bounded summary may be emitted: {logs}"
        );
        assert!(
            !logs.contains("decoded:"),
            "the decode outcome is part of the trace and off with it: {logs}"
        );
    }

    /// A request the transport queued just before the close is still traced:
    /// the close path drains the stream before forgetting the pending set.
    #[tokio::test]
    async fn a_queued_request_is_drained_and_traced_on_close() {
        use crate::bridge::test_support::capture_logs;

        let (_connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Arc::new(Approvals::default());
        let projections = Arc::new(Projections::default());
        let (sender, mut server_events) = tokio::sync::mpsc::channel(8);
        sender
            .send(ServerEvent::Request {
                id: json!(0),
                method: "mcpServer/elicitation/request".into(),
                params: json!({
                    "serverName": "browser",
                    "threadId": "thread-1",
                    "message": "Sign in",
                    "mode": "form",
                    "requestedSchema": { "type": "object", "properties": {} }
                }),
            })
            .await
            .expect("queue one request");
        let weak = Arc::downgrade(&approvals);
        let ((), logs) = capture_logs(async {
            Approvals::drain_and_clear(&weak, &projections, &mut server_events, TraceMode::Summary).await;
        })
        .await;
        assert!(
            logs.contains("codex server request `mcpServer/elicitation/request`"),
            "the queued request is traced before the close: {logs}"
        );
        assert!(
            approvals.questions(None).is_empty(),
            "the close still forgets every pending request"
        );
    }

    /// A connection close takes unanswered requests with it; the warning names
    /// them without their payload and points to the fallback if a reattach does
    /// not replay them (#1298).
    #[tokio::test]
    async fn a_closed_connection_warns_about_unanswered_requests() {
        use crate::bridge::test_support::{assert_line_level, capture_logs};

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Arc::new(Approvals::default());
        let projections = Arc::new(Projections::default());
        approvals
            .ingest(
                &connection,
                &projections,
                json!(0),
                "mcpServer/elicitation/request".into(),
                json!({
                    "serverName": "browser",
                    "threadId": "thread-1",
                    "message": "SECRET PROMPT PAYLOAD",
                    "mode": "form",
                    "requestedSchema": { "type": "object", "properties": {} }
                }),
                TraceMode::Off,
            )
            .await;
        let (_, mut server_events) = tokio::sync::mpsc::channel(8);
        let weak = Arc::downgrade(&approvals);
        let ((), logs) = capture_logs(async {
            Approvals::drain_and_clear(&weak, &projections, &mut server_events, TraceMode::Off).await;
        })
        .await;
        let line = assert_line_level(&logs, "unanswered server request", "WARN");
        assert!(
            line.contains("n:0@")
                && line.contains("mcpServer/elicitation/request")
                && line.contains("thread-1"),
            "the warning names the request, method and thread: {line}"
        );
        assert!(
            line.contains("reattach") && line.contains("native Codex client"),
            "the warning names the limitation and the way out: {line}"
        );
        assert!(
            !line.contains("SECRET PROMPT PAYLOAD"),
            "the warning never echoes the payload: {line}"
        );
        assert!(approvals.questions(None).is_empty());
    }

    /// Re-keying a replayed request preserves its answer id and lets the
    /// server's resolution (still under the wire id) withdraw it (#1298).
    #[tokio::test]
    async fn rekeying_a_replayed_request_keeps_its_answer_and_resolution() {
        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Arc::new(Approvals::default());
        let projections = Arc::new(Projections::default());
        approvals
            .ingest(
                &connection,
                &projections,
                json!(0),
                "mcpServer/elicitation/request".into(),
                json!({
                    "serverName": "browser",
                    "threadId": "thread-1",
                    "message": "Sign in",
                    "mode": "form",
                    "requestedSchema": { "type": "object", "properties": {} }
                }),
                TraceMode::Off,
            )
            .await;
        let from = approvals.request_key(&json!(0)).expect("neutral key");
        assert!(approvals.rekey(&from, "n:0@oldtag"));
        let questions = approvals.questions(None);
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].id, "n:0@oldtag");

        approvals.resolve(&json!({ "requestId": 0 }));
        assert!(
            approvals.questions(None).is_empty(),
            "serverRequest/resolved still matches the re-keyed entry by wire key"
        );
    }

    /// A resolution queued before the close removes the request from the
    /// abandoned warning: another client already handled it.
    #[tokio::test]
    async fn a_queued_resolution_is_not_reported_as_abandoned_on_close() {
        use crate::bridge::test_support::capture_logs;

        let approvals = Arc::new(Approvals::default());
        let projections = Arc::new(Projections::default());
        let (sender, mut server_events) = tokio::sync::mpsc::channel(8);
        sender
            .send(ServerEvent::Request {
                id: json!(0),
                method: "mcpServer/elicitation/request".into(),
                params: json!({
                    "serverName": "browser",
                    "threadId": "thread-1",
                    "message": "Sign in",
                    "mode": "form",
                    "requestedSchema": { "type": "object", "properties": {} }
                }),
            })
            .await
            .expect("queue one request");
        sender
            .send(ServerEvent::Resolved {
                params: json!({ "requestId": 0 }),
            })
            .await
            .expect("queue its resolution");
        let weak = Arc::downgrade(&approvals);
        let ((), logs) = capture_logs(async {
            Approvals::drain_and_clear(&weak, &projections, &mut server_events, TraceMode::Off).await;
        })
        .await;
        assert!(
            !logs.contains("unanswered server request"),
            "a resolved queued request is not abandoned: {logs}"
        );
        assert!(approvals.questions(None).is_empty());
    }

    /// A close drain that consumes a queued replay releases the recovery
    /// barrier instead of leaving it waiting forever.
    #[tokio::test]
    async fn a_queued_replay_followed_by_close_releases_the_barrier() {
        let approvals = Arc::new(Approvals::default());
        let projections = Arc::new(Projections::default());
        let (sender, mut server_events) = tokio::sync::mpsc::channel(8);
        sender
            .send(ServerEvent::Request {
                id: json!(0),
                method: "item/tool/requestUserInput".into(),
                params: json!({
                    "threadId": "thread-1",
                    "itemId": "item-1",
                    "questions": [{ "id": "q", "header": "Q", "question": "Pick", "options": [] }],
                }),
            })
            .await
            .expect("queue a replay");
        let mut processed = approvals.server_events_processed.subscribe();
        let waiter = tokio::spawn(async move {
            while *processed.borrow_and_update() < u64::MAX && processed.changed().await.is_ok() {}
            *processed.borrow()
        });
        let weak = Arc::downgrade(&approvals);
        Approvals::drain_and_clear(&weak, &projections, &mut server_events, TraceMode::Off).await;
        let value = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("the barrier wakes when close drains")
            .expect("waiter task");
        assert_eq!(value, u64::MAX);
    }

    /// The abandoned-request warning stays one bounded line and counts the
    /// requests it did not name.
    #[tokio::test]
    async fn the_abandoned_warning_bounds_the_named_list_and_counts_the_rest() {
        use crate::bridge::test_support::{assert_line_level, capture_logs};

        let mut abandoned: Vec<String> = (0..14).map(|index| format!("req-{index:02}")).collect();
        let ((), logs) = capture_logs(async {
            warn_abandoned(&mut abandoned);
        })
        .await;
        let line = assert_line_level(&logs, "14 unanswered server request", "WARN");
        assert!(
            line.contains("req-11") && !line.contains("req-12") && line.contains("+2 more"),
            "the list is bounded and counts the omission: {line}"
        );
    }

    /// An id cola cannot route still gets its decode outcome: the line is a
    /// fact of the payload, and the request is simply not stored.
    #[tokio::test]
    async fn an_unroutable_id_still_logs_the_decode_outcome() {
        use crate::bridge::test_support::capture_logs;

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} }
        });
        let ((), logs) = capture_logs(async {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    Value::Null,
                    "mcpServer/elicitation/request".into(),
                    params,
                    TraceMode::Summary,
                )
                .await;
        })
        .await;
        assert!(logs.contains("id=null"), "the raw id names the request: {logs}");
        assert!(
            logs.contains("decoded: question (uncollectable)"),
            "the outcome is logged before the id check: {logs}"
        );
        assert!(
            approvals.questions(None).is_empty(),
            "an unroutable request is never stored"
        );
    }

    /// The neutral key embeds the server's string id; a newline in it cannot
    /// forge a line through the decode-outcome log.
    #[tokio::test]
    async fn the_decode_outcome_cannot_be_forged_by_a_string_id() {
        use crate::bridge::test_support::capture_logs;

        let (connection, _frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} }
        });
        let ((), logs) = capture_logs(async {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    json!("id\nINFO forged"),
                    "mcpServer/elicitation/request".into(),
                    params,
                    TraceMode::Summary,
                )
                .await;
        })
        .await;
        assert!(
            logs.contains("decoded: question (uncollectable)"),
            "the outcome is still logged: {logs}"
        );
        assert!(
            !logs.contains("\nINFO forged"),
            "the key cannot forge a physical line: {logs}"
        );
    }

    /// A server-supplied value cannot forge a second physical line, and neither
    /// the shown field ids nor the key list may grow without bound.
    #[test]
    fn a_trace_is_bounded_and_single_line() {
        let fields: Vec<Value> = (0..40)
            .map(|index| json!({ "id": format!("field-{index}-{}", "x".repeat(200)) }))
            .collect();
        let params = json!({
            "mode": "form\nsecond line",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": {
                "codex_approval_kind": "browser_auth",
                "reason": "line one\nline two\r\nline three",
                "fields": fields
            }
        });
        let line = trace_summary("mcpServer/elicitation/request", &params);
        assert!(
            !line.contains('\n') && !line.contains('\r'),
            "a newline would fake another log line: {line}"
        );
        assert!(line.contains("mode=form�second line"), "{line}");
        assert!(line.contains("reason=set"), "{line}");
        assert!(
            !line.contains("line one") && !line.contains("line two"),
            "summary mode must not echo the reason value: {line}"
        );
        assert!(
            line.contains("... +28"),
            "40 ids show 12 and count the rest: {line}"
        );
        assert!(line.len() < 4096, "the summary is bounded: {} bytes", line.len());

        let forged = trace_request(
            TraceMode::Summary,
            "mcp\nServer",
            Some("k\n1"),
            &json!("i\n0"),
            &json!({}),
        )
        .expect("a trace line");
        assert!(
            !forged.contains('\n'),
            "method/key/id are wire data too: {forged}"
        );
    }

    /// A `_meta` that is not an object is a shape cola cannot rely on; the
    /// trace says so instead of dropping the request's line.
    #[test]
    fn a_non_object_meta_degrades_to_a_traced_marker() {
        let params = json!({ "mode": "form", "requestedSchema": { "type": "object", "properties": {} }, "_meta": "opaque" });
        let line = trace_summary("mcpServer/elicitation/request", &params);
        assert!(line.contains("mode=form meta=<non-object> fields=0"), "{line}");
    }

    /// #1093 captures `_meta` on the wire struct: the projection is #1094's,
    /// but the shape must already survive decoding.
    #[test]
    fn an_elicitation_keeps_its_meta_payload() {
        let params = json!({
            "serverName": "browser",
            "threadId": "thread-1",
            "message": "Sign in",
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": {} },
            "_meta": { "codex_approval_kind": "browser_auth" }
        });
        let elicitation: Elicitation = serde_json::from_value(params).expect("decodes");
        assert_eq!(
            elicitation.meta,
            Some(json!({ "codex_approval_kind": "browser_auth" }))
        );
    }

    #[test]
    fn a_url_elicitation_cannot_be_expressed() {
        let params = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "Open this",
            "mode": "url",
            "url": "https://example.test/consent",
            "elicitationId": "e-1"
        });
        assert!(matches!(
            decode_request(
                "mcpServer/elicitation/request",
                &params,
                &Projections::default(),
                &pinned_decisions()
            ),
            Err(Decode::CannotExpress(_))
        ));
    }

    #[test]
    fn a_secret_question_becomes_a_refusal_form_not_a_text_field() {
        let params = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "isBlocking": true,
            "questions": [{
                "id": "password",
                "header": "登录",
                "question": "密码？",
                "isSecret": true
            }]
        });
        let Decoded { question, .. } = decode_request(
            "item/tool/requestUserInput",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        let question = question.expect("a refusal form");
        assert_eq!(
            question.uncollectable,
            Some(crate::backend::types::UncollectableReason::SecretInput),
            "the neutral shape carries the reason, not the card copy"
        );
        assert!(
            question.title.is_empty(),
            "the user-facing copy is not in the neutral DTO"
        );
        assert!(
            question.questions.is_empty(),
            "no secret field is rendered, not even a free-text one"
        );
    }

    #[test]
    fn a_profile_with_a_grant_the_card_cannot_show_is_refused() {
        let hidden = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "cwd": "/work/cola",
            "permissions": {
                "fileSystem": {
                    "write": ["/work/cola"],
                    "globScanMaxDepth": 8
                }
            }
        });
        assert!(matches!(
            decode_request(
                "item/permissions/requestApproval",
                &hidden,
                &Projections::default(),
                &pinned_decisions()
            ),
            Err(Decode::CannotExpress(_))
        ));

        let hidden_special = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "cwd": "/work/cola",
            "permissions": {
                "fileSystem": {
                    "entries": [{
                        "access": "read",
                        "path": { "type": "special", "value": { "kind": "project_roots" } }
                    }]
                }
            }
        });
        assert!(matches!(
            decode_request(
                "item/permissions/requestApproval",
                &hidden_special,
                &Projections::default(),
                &pinned_decisions()
            ),
            Err(Decode::CannotExpress(_))
        ));

        let visible = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "cwd": "/work/cola",
            "permissions": {
                "fileSystem": {
                    "write": ["/work/cola"],
                    "entries": [{
                        "access": "read",
                        "path": { "type": "glob_pattern", "pattern": "**/*.rs" }
                    }]
                },
                "network": { "enabled": false }
            }
        });
        assert!(
            decode_request(
                "item/permissions/requestApproval",
                &visible,
                &Projections::default(),
                &pinned_decisions()
            )
            .is_ok(),
            "every rendered field decodes"
        );
    }

    #[test]
    fn session_decisions_follow_the_probed_surface() {
        let decisions = pinned_decisions();
        for method in [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
            "execCommandApproval",
            "applyPatchApproval",
        ] {
            assert!(
                advertises_session_decision(&decisions, method),
                "{method} advertises a session decision"
            );
        }
        for method in [
            "item/permissions/requestApproval",
            "item/tool/requestUserInput",
            "mcpServer/elicitation/request",
        ] {
            assert!(
                !advertises_session_decision(&decisions, method),
                "{method} does not advertise a session decision"
            );
        }

        // The set is the server's answer, not a fixed table: dropping a
        // method's response variant hides the control for that method alone.
        let mut narrowed = decisions.clone();
        narrowed.remove("item/commandExecution/requestApproval");
        assert!(!advertises_session_decision(
            &narrowed,
            "item/commandExecution/requestApproval"
        ));
        assert!(advertises_session_decision(
            &narrowed,
            "item/fileChange/requestApproval"
        ));
    }

    /// Ticket #882's acceptance case: a newer daemon's generated schema that
    /// keeps the method but drops `acceptForSession` must yield a card with no
    /// session control — and a stale `always` reply against it is still
    /// declined rather than approximated.
    #[test]
    fn a_generated_surface_without_the_variant_hides_the_session_control() {
        use crate::codex::schema::{Surface, write_generated_surface, write_response_schema};

        let directory = tempfile::tempdir().expect("tempdir");
        write_generated_surface(
            directory.path(),
            &["thread/start"],
            &["error"],
            &[
                "item/commandExecution/requestApproval",
                "item/fileChange/requestApproval",
            ],
        )
        .expect("write schema fixture");
        write_response_schema(
            directory.path(),
            "CommandExecutionRequestApprovalResponse.json",
            &["accept", "decline"],
        );
        write_response_schema(
            directory.path(),
            "FileChangeRequestApprovalResponse.json",
            &["accept", "acceptForSession", "decline"],
        );
        let surface = Surface::from_generated_dir(directory.path()).expect("generated surface");

        let command = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-1",
            "command": "rm -rf build",
            "cwd": "/work/cola",
        });
        let Decoded { permission, .. } = decode_request(
            "item/commandExecution/requestApproval",
            &command,
            &Projections::default(),
            &surface.session_decisions(),
        )
        .expect("decodes");
        let permission = permission.expect("a permission");
        assert!(
            !permission.always_supported(),
            "the dropped variant must hide the session control"
        );
        let declined = permission_result(
            &pending("item/commandExecution/requestApproval", permission, json!({})),
            "always",
        )
        .expect("a reply");
        assert_eq!(
            declined,
            json!({ "decision": "decline" }),
            "a stale always reply is declined, never approximated"
        );

        let file_change = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "itemId": "item-2",
            "grantRoot": "/work/cola",
        });
        let Decoded { permission, .. } = decode_request(
            "item/fileChange/requestApproval",
            &file_change,
            &Projections::default(),
            &surface.session_decisions(),
        )
        .expect("decodes");
        assert!(
            permission.expect("a permission").always_supported(),
            "the method whose schema kept the variant still offers it"
        );
    }

    /// ADR-0103's secret refusal is owner-agnostic: a Codex elicitation with a
    /// secret-format field is uncollectable too, never projected as a text
    /// field. `secret` is the defensive spelling beside the protocol's
    /// `password`.
    #[test]
    fn a_secret_format_elicitation_is_uncollectable() {
        for format in ["password", "secret"] {
            let params = json!({
                "serverName": "vault",
                "threadId": "thread-1",
                "message": "Sign in",
                "mode": "form",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "token": { "type": "string", "format": format }
                    },
                    "required": ["token"]
                }
            });
            let Decoded { question, .. } = decode_request(
                "mcpServer/elicitation/request",
                &params,
                &Projections::default(),
                &pinned_decisions(),
            )
            .expect("decodes");
            let question = question.expect("a refusal form");
            assert_eq!(
                question.uncollectable,
                Some(UncollectableReason::SecretInput),
                "{format}: the whole form is uncollectable"
            );
            assert!(
                question.questions.iter().any(|field| field.secret),
                "{format}: the field carries the secret marker"
            );
        }
    }

    #[test]
    fn an_elicitation_uses_its_message_as_the_card_title() {
        let params = json!({
            "serverName": "files",
            "threadId": "thread-1",
            "message": "把文件写入工作区？",
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "confirm": { "type": "boolean", "title": "确认" } },
                "required": ["confirm"]
            }
        });
        let Decoded { question, .. } = decode_request(
            "mcpServer/elicitation/request",
            &params,
            &Projections::default(),
            &pinned_decisions(),
        )
        .expect("decodes");
        assert_eq!(
            question.expect("a form").title,
            "把文件写入工作区？",
            "the message explains the request even when the fields are sparse"
        );
    }

    /// A socket close ends the answers too: a pending request must not stay
    /// listed against a dead connection, or a click would fail and consume it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_connection_clears_pending_requests() {
        use crate::backend::Backend;
        use crate::codex::client::{CodexClient, CodexOptions};
        use crate::codex::schema::PinnedProbe;
        use crate::codex::test_server::FakeServer;
        use crate::codex::transport::Endpoint;

        let directory = crate::codex::test_server::socket_tempdir();
        let path = directory.path().join("app-server.sock");
        let server = FakeServer::unix(&path, "codex-tui/0.166.0 (test)").await;
        let endpoint = Endpoint::parse(&format!("unix://{}", path.display())).expect("endpoint");
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint).with_proxy_binary(crate::codex::test_server::proxy_helper()),
            &PinnedProbe,
        )
        .await
        .expect("attach to the scripted server");

        server.request_to_all(
            "item/commandExecution/requestApproval",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-1",
                "command": "ls",
                "cwd": "/work",
            }),
        );
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while client
            .list_permissions(Some("/work"))
            .await
            .expect("the pending list")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the approval was never recorded"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        server.die().await;
        // The real proxy keeps stdout open after the daemon socket closes, so
        // the transport watches the control path; a shut-down daemon removes
        // it, and that is this connection's loss.
        let _ = std::fs::remove_file(&path);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !client
            .list_permissions(None)
            .await
            .expect("the pending list")
            .is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a pending approval outlived its connection"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn the_unanswered_request_kinds_are_unsupported() {
        for method in [
            "account/chatgptAuthTokens/refresh",
            "attestation/generate",
            "item/tool/call",
        ] {
            assert!(matches!(
                decode_request(method, &json!({}), &Projections::default(), &pinned_decisions()),
                Err(Decode::Unsupported)
            ));
        }
    }

    /// Whole-branch re-review #883: unresolved decisions are bounded. A peer
    /// that leaves requests unanswered must not grow the record for the
    /// connection's lifetime; the excess is refused with a named JSON-RPC error
    /// and never retained, while the decisions already waiting stay (one of
    /// them may be the card a user is about to answer).
    #[tokio::test]
    async fn the_pending_cap_refuses_the_excess_by_name() {
        use tokio_tungstenite::tungstenite::Message;

        let (connection, mut frames, _closing) = RpcConnection::test_connection(8);
        let approvals = Approvals::default();
        let projections = Arc::new(Projections::default());
        let params = json!({
            "threadId": "thread-1",
            "itemId": "item-1",
            "command": "ls",
            "cwd": "/work",
        });
        for id in 0..MAX_PENDING {
            approvals
                .ingest(
                    &connection,
                    &projections,
                    json!(id),
                    "item/commandExecution/requestApproval".into(),
                    params.clone(),
                    TraceMode::Off,
                )
                .await;
        }
        assert_eq!(approvals.permissions(None).len(), MAX_PENDING);

        approvals
            .ingest(
                &connection,
                &projections,
                json!(MAX_PENDING),
                "item/commandExecution/requestApproval".into(),
                params,
                TraceMode::Off,
            )
            .await;
        assert_eq!(
            approvals.permissions(None).len(),
            MAX_PENDING,
            "the excess is refused, not retained"
        );

        let Message::Text(text) = frames.try_recv().expect("the named refusal frame") else {
            panic!("the refusal is a text frame");
        };
        let frame: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(
            frame["id"],
            json!(MAX_PENDING),
            "the refusal echoes the server's id"
        );
        assert_eq!(frame["error"]["code"], json!(TOO_MANY_PENDING));
        assert!(
            frame["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("unresolved decisions")),
            "the reason is named: {frame}"
        );
    }
}
