//! ACP host callbacks (ADR-0147 decision 4, tickets #1592, #1594): fs and
//! terminal methods, Root Set enforcement, cola-initiated confirmations and
//! agent-driven `session/request_permission`, all routed through the neutral
//! Permission model.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::backend::types::{
    FormAnswer, PermissionDecision, PermissionOption, PermissionOptionKind, PermissionRequest,
    PermissionToolContext, QuestionRequest, RequestScope, default_permission_options,
};
use crate::error::BridgeError;

use super::auth::AcpAuth;
use super::elicitation::{self, ElicitationKind, ElicitationScope, FormSchema};
use super::paths::RootSet;
use super::session::AcpSessionStore;
use super::terminal::{HostTerminals, TerminalCreate};
use super::transport::{
    RequestArrival, RequestHandler, RequestOrigins, ResponseDelivery, RpcError, UrlArrival,
};

/// What an agent-driven permission request's JSON-RPC handler receives back.
enum AgentPermissionAnswer {
    Selected(String),
    Cancelled,
}

fn selected_permission_outcome(option_id: &str) -> Value {
    json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
}

fn cancelled_permission_outcome() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

/// The synchronous outcome of registering a permission request: either an
/// immediate JSON-RPC result/error (already cancelled, malformed, shutting
/// down) or the answer channel the handler future waits on.
enum StartedPermission {
    Immediate(Result<Value, RpcError>),
    Waiting(oneshot::Receiver<AgentPermissionAnswer>),
}

enum PermissionResponder {
    /// A cola-initiated Root Set or high-risk confirmation.
    Host(oneshot::Sender<bool>),
    /// An agent's `session/request_permission`, waiting for its JSON-RPC result.
    Agent(oneshot::Sender<AgentPermissionAnswer>),
}
/// What an elicitation JSON-RPC handler receives back from the UI.
enum ElicitationAnswer {
    Accept(Option<serde_json::Map<String, Value>>),
    Decline,
    Cancel,
}

/// The synchronous outcome of registering an `elicitation/create` request.
enum StartedElicitation {
    Immediate(Result<Value, RpcError>),
    Waiting(oneshot::Receiver<ElicitationAnswer>),
}

enum ElicitationRoute {
    Cancelled,
    Resolved {
        scope: RequestScope,
        session_id: Option<String>,
        wire_session_id: Option<String>,
        directory: Option<String>,
    },
}

struct RoutedElicitation {
    parsed: elicitation::ParsedElicitation,
    scope: RequestScope,
    session_id: Option<String>,
    wire_session_id: Option<String>,
    directory: Option<String>,
}

struct PendingElicitation {
    request: QuestionRequest,
    form: Option<FormSchema>,
    elicitation_id: Option<String>,
    directory: Option<String>,
    auth_request_id: Option<String>,
    responder: oneshot::Sender<ElicitationAnswer>,
    delivery: ResponseDelivery,
}

#[derive(Default)]
struct Elicitations {
    pending: BTreeMap<String, PendingElicitation>,
    /// Role/connection-unique URL elicitation ids still awaiting
    /// `elicitation/complete`. Completing an unknown or already-completed id
    /// is a no-op.
    outstanding_urls: HashSet<String>,
    /// URL elicitation ids with handler registration still in flight, each
    /// carrying the exact arrival tokens that reserved them. A same-burst
    /// `elicitation/complete` marks those tokens completed early so a delayed
    /// registration cannot leave a stale card; rejection cleanup removes only
    /// its own token.
    arrived_urls: HashMap<String, HashSet<u64>>,
    completed_early: HashMap<String, HashSet<u64>>,
    next_arrival_token: u64,
    closed: bool,
}

impl Elicitations {
    fn reserve_url_arrival(&mut self, elicitation_id: &str) -> u64 {
        self.next_arrival_token = self.next_arrival_token.wrapping_add(1);
        let token = self.next_arrival_token;
        self.arrived_urls
            .entry(elicitation_id.to_string())
            .or_default()
            .insert(token);
        token
    }

    fn release_url_arrival(&mut self, arrival: &UrlArrival) {
        if let Some(tokens) = self.arrived_urls.get_mut(&arrival.elicitation_id) {
            tokens.remove(&arrival.token);
            if tokens.is_empty() {
                self.arrived_urls.remove(&arrival.elicitation_id);
            }
        }
        if let Some(tokens) = self.completed_early.get_mut(&arrival.elicitation_id) {
            tokens.remove(&arrival.token);
            if tokens.is_empty() {
                self.completed_early.remove(&arrival.elicitation_id);
            }
        }
    }

    fn completed_early(&self, arrival: &UrlArrival) -> bool {
        self.completed_early
            .get(&arrival.elicitation_id)
            .is_some_and(|tokens| tokens.contains(&arrival.token))
    }

    fn release_arrival(&mut self, arrival: &RequestArrival) {
        if let Some(url_arrival) = &arrival.url_arrival {
            self.release_url_arrival(url_arrival);
        }
    }
}

struct PendingPermission {
    request: PermissionRequest,
    responder: PermissionResponder,
    /// Resolves once the transport writer has flushed this request's JSON-RPC
    /// response to the agent (or failed on process/connection loss).
    delivery: ResponseDelivery,
}

/// One open cancellation window for a Session. New permission and elicitation
/// requests that arrive while it is open are answered cancelled/cancel
/// immediately and their response deliveries are tracked here so the
/// cancellation caller can await them before sending `session/cancel` or
/// `session/close`.
#[derive(Default)]
struct CancellingSession {
    deliveries: Vec<(String, ResponseDelivery)>,
    elicitation_deliveries: Vec<(String, ResponseDelivery)>,
}

pub(crate) struct CancellationWindowGuard {
    host: Arc<AcpHost>,
    session_id: String,
}

impl Drop for CancellationWindowGuard {
    fn drop(&mut self) {
        self.host.abort_cancellation_window(&self.session_id);
    }
}

#[derive(Default)]
struct Confirmations {
    pending: BTreeMap<String, PendingPermission>,
    closed: bool,
    /// Per-Session cancellation epoch, incremented whenever pending
    /// permissions are cancelled for that Session. A request stamps its epoch
    /// at transport arrival, so a handler that registers after the cancel still
    /// answers `cancelled` instead of leaving a stale pending entry.
    cancel_epochs: HashMap<String, u64>,
    /// The same cancelled epoch recorded by wire Session id, so a late
    /// handler whose route was already detached/abandoned still answers
    /// `cancelled` instead of failing session resolution.
    wire_cancel_epochs: HashMap<String, u64>,
    cancelling: HashMap<String, CancellingSession>,
}

/// The validated URL-mode `elicitationId` carried by an `elicitation/create`
/// frame. Malformed URL requests reserve nothing, so a later unknown
/// completion cannot tombstone an id that will be reused by a valid create.
/// A random namespace for one ACP Agent Client connection. Cola persists
/// standalone permission cards across process restarts, so request ids must
/// never repeat across a fresh connection (or a later connection could
/// re-adopt an old card as its own; see the Codex approvals namespace).
pub(crate) fn connection_nonce() -> String {
    let uuid = uuid::Uuid::new_v4().simple().to_string();
    uuid[..12].to_string()
}

/// State shared by the ACP transport request handler and the backend's
/// permission seams for one agent process generation.
pub(crate) struct AcpHost {
    sessions: Arc<AcpSessionStore>,
    generation: u64,
    nonce: String,
    confirmations: Mutex<Confirmations>,
    cancel_clock: AtomicU64,
    next_confirmation: AtomicU64,
    next_elicitation: AtomicU64,
    elicitations: Mutex<Elicitations>,
    /// Outgoing client-request id → initiating neutral Session id, so a
    /// request-scoped elicitation carrying that `requestId` can route to the
    /// Chat that started the operation. Shared with the client's request
    /// starts.
    request_origins: RequestOrigins,
    auth: Arc<AcpAuth>,
    terminals: HostTerminals,
    /// Optional test seam: pauses one permission step deterministically —
    /// either a reply/close after the pending entry is removed and before its
    /// answer oneshot is sent, or the handler returning a selected/cancelled
    /// outcome. `None` in production.
    pub(crate) permission_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl AcpHost {
    #[allow(dead_code)]
    pub(crate) fn with_nonce(sessions: Arc<AcpSessionStore>, generation: u64, nonce: &str) -> Self {
        Self::with_nonce_and_origins_and_auth(
            sessions,
            generation,
            nonce,
            Default::default(),
            Arc::new(AcpAuth::new(nonce, generation)),
        )
    }

    pub(crate) fn with_nonce_and_origins_and_auth(
        sessions: Arc<AcpSessionStore>,
        generation: u64,
        nonce: &str,
        request_origins: RequestOrigins,
        auth: Arc<AcpAuth>,
    ) -> Self {
        Self {
            sessions,
            generation,
            nonce: nonce.to_string(),
            confirmations: Mutex::new(Confirmations::default()),
            cancel_clock: AtomicU64::new(0),
            next_confirmation: AtomicU64::new(0),
            next_elicitation: AtomicU64::new(0),
            elicitations: Mutex::new(Elicitations::default()),
            request_origins,
            auth,
            terminals: HostTerminals::new(generation),
            permission_gate: Mutex::new(None),
        }
    }

    async fn pause_permission_gate(&self) {
        let gate = self.permission_gate.lock().expect("acp permission gate").take();
        let Some((reached, release)) = gate else {
            return;
        };
        let _ = reached.send(());
        let _ = release.await;
    }

    async fn await_permission_answer(
        &self,
        answer: oneshot::Receiver<AgentPermissionAnswer>,
    ) -> Result<Value, RpcError> {
        let result = match answer.await {
            Ok(AgentPermissionAnswer::Selected(option_id)) => Ok(selected_permission_outcome(&option_id)),
            Ok(AgentPermissionAnswer::Cancelled) => Ok(cancelled_permission_outcome()),
            Err(_) => Err(RpcError::failed(
                "ACP permission request was cancelled before an answer",
            )),
        };
        self.pause_permission_gate().await;
        result
    }

    async fn await_elicitation_answer(
        &self,
        answer: oneshot::Receiver<ElicitationAnswer>,
    ) -> Result<Value, RpcError> {
        match answer.await {
            Ok(ElicitationAnswer::Accept(Some(content))) => {
                Ok(json!({ "action": "accept", "content": content }))
            }
            Ok(ElicitationAnswer::Accept(None)) => Ok(json!({ "action": "accept" })),
            Ok(ElicitationAnswer::Decline) => Ok(json!({ "action": "decline" })),
            Ok(ElicitationAnswer::Cancel) => Ok(json!({ "action": "cancel" })),
            Err(_) => Err(RpcError::failed(
                "ACP elicitation request was cancelled before an answer",
            )),
        }
    }

    fn release_url_arrival(&self, arrival: &RequestArrival) {
        let Some(url_arrival) = &arrival.url_arrival else {
            return;
        };
        let mut state = self.elicitations.lock().expect("acp elicitations");
        state.release_url_arrival(url_arrival);
    }

    fn route_elicitation(
        &self,
        scope: ElicitationScope,
        arrival: &RequestArrival,
    ) -> Result<ElicitationRoute, RpcError> {
        match scope {
            ElicitationScope::Session(wire_id) => {
                if self.wire_cancelled_since(&wire_id, arrival.epoch) {
                    return Ok(ElicitationRoute::Cancelled);
                }
                match self.sessions.neutral_for_wire(self.generation, &wire_id) {
                    Some((neutral, _cwd)) => Ok(ElicitationRoute::Resolved {
                        scope: RequestScope::Session,
                        session_id: Some(neutral),
                        wire_session_id: Some(wire_id),
                        directory: None,
                    }),
                    None => Err(RpcError::invalid_params(format!(
                        "unknown ACP session `{wire_id}`"
                    ))),
                }
            }
            ElicitationScope::Request(request_id) => {
                let origin = request_id
                    .as_deref()
                    .and_then(|id| self.request_origins.lookup_origin(id));
                let neutral = arrival
                    .origin_session
                    .clone()
                    .filter(|session| !session.is_empty())
                    .or_else(|| origin.as_ref().and_then(|info| info.session_id.clone()));
                let directory = arrival
                    .origin_directory
                    .clone()
                    .filter(|directory| !directory.is_empty())
                    .or_else(|| origin.as_ref().and_then(|info| info.directory.clone()));
                if let Some(neutral) = neutral {
                    Ok(ElicitationRoute::Resolved {
                        scope: RequestScope::Request,
                        session_id: Some(neutral),
                        wire_session_id: None,
                        directory,
                    })
                } else if let Some(directory) = directory {
                    Ok(ElicitationRoute::Resolved {
                        scope: RequestScope::Directory,
                        session_id: None,
                        wire_session_id: None,
                        directory: Some(directory),
                    })
                } else {
                    Ok(ElicitationRoute::Resolved {
                        scope: RequestScope::Request,
                        session_id: None,
                        wire_session_id: None,
                        directory: None,
                    })
                }
            }
        }
    }

    /// Validate and route one create before any tombstone is consumed,
    /// releasing this exact arrival reservation on every rejection path.
    fn validate_and_route_elicitation(
        &self,
        params: &Value,
        arrival: &RequestArrival,
    ) -> Result<RoutedElicitation, StartedElicitation> {
        if self.elicitations.lock().expect("acp elicitations").closed {
            self.release_url_arrival(arrival);
            return Err(StartedElicitation::Immediate(Err(RpcError::failed(
                "ACP host is shutting down",
            ))));
        }
        let parsed = match elicitation::decode(params) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.release_url_arrival(arrival);
                return Err(StartedElicitation::Immediate(Err(error)));
            }
        };
        if let ElicitationKind::Url { url, .. } = &parsed.mode
            && let Some(auth_request_id) = arrival.origin_auth_request_id.as_deref()
        {
            if crate::acp::auth::is_loopback_url(url) {
                self.release_url_arrival(arrival);
                if !arrival.loopback_recorded {
                    self.auth
                        .record_loopback(auth_request_id, url.clone(), Some(parsed.message.clone()));
                }
                return Err(StartedElicitation::Immediate(Ok(json!({ "action": "cancel" }))));
            }
            self.auth.record_url_instructions(
                auth_request_id,
                Some(parsed.message.clone()),
                Some(url.clone()),
            );
        }
        let (scope, session_id, wire_session_id, directory) =
            match self.route_elicitation(parsed.scope.clone(), arrival) {
                Ok(ElicitationRoute::Cancelled) => {
                    self.release_url_arrival(arrival);
                    return Err(StartedElicitation::Immediate(Ok(json!({ "action": "cancel" }))));
                }
                Ok(ElicitationRoute::Resolved {
                    scope,
                    session_id,
                    wire_session_id,
                    directory,
                }) => (scope, session_id, wire_session_id, directory),
                Err(error) => {
                    self.release_url_arrival(arrival);
                    return Err(StartedElicitation::Immediate(Err(error)));
                }
            };
        Ok(RoutedElicitation {
            parsed,
            scope,
            session_id,
            wire_session_id,
            directory,
        })
    }

    fn build_elicitation_request(
        &self,
        routed: RoutedElicitation,
        request_id: String,
    ) -> (QuestionRequest, Option<FormSchema>, Option<String>) {
        let RoutedElicitation {
            parsed,
            scope,
            session_id,
            directory: _,
            wire_session_id: _,
        } = routed;
        let (questions, form, url, elicitation_id, uncollectable) = match parsed.mode {
            ElicitationKind::Form(schema) => {
                let questions = schema.fields.iter().map(|field| field.info.clone()).collect();
                (questions, Some(schema), None, None, None)
            }
            ElicitationKind::Url { elicitation_id, url } => {
                (Vec::new(), None, Some(url), Some(elicitation_id), None)
            }
        };
        let request = if scope == RequestScope::Directory {
            QuestionRequest::directory_scoped(request_id, parsed.message, questions, url, uncollectable)
        } else {
            QuestionRequest {
                id: request_id,
                session_id: session_id.unwrap_or_default(),
                title: parsed.message,
                questions,
                uncollectable,
                scope,
                server: None,
                message: None,
                url,
                supports_cancel: true,
            }
        };
        (request, form, elicitation_id)
    }

    fn validate_url_card(
        &self,
        request: &QuestionRequest,
        session_id: Option<&str>,
        arrival: &RequestArrival,
    ) -> Result<(), StartedElicitation> {
        if request.url.is_none() {
            return Ok(());
        }
        let (directory, session_title) = session_id
            .and_then(|id| self.sessions.session_info(id))
            .map(|info| (info.directory, info.title))
            .unwrap_or_default();
        if crate::feishu::card::question::url_elicitation_fits_card(
            request,
            &directory,
            session_title.as_deref(),
        ) {
            return Ok(());
        }
        self.release_url_arrival(arrival);
        Err(StartedElicitation::Immediate(Err(RpcError::invalid_params(
            "URL elicitation `url` is too long to display in full on the consent card",
        ))))
    }

    fn start_elicitation(
        &self,
        params: &Value,
        arrival: &RequestArrival,
        delivery: ResponseDelivery,
    ) -> StartedElicitation {
        let routed = match self.validate_and_route_elicitation(params, arrival) {
            Ok(routed) => routed,
            Err(started) => return started,
        };
        let session_id = routed.session_id.clone();
        let wire_session_id = routed.wire_session_id.clone();
        let directory = routed.directory.clone();
        let sequence = self.next_elicitation.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("acp-elicitation-{}-{}-{sequence}", self.nonce, self.generation);
        let (request, form, elicitation_id) = self.build_elicitation_request(routed, request_id.clone());
        if let Err(started) = self.validate_url_card(&request, session_id.as_deref(), arrival) {
            return started;
        }
        let (reply, answer) = oneshot::channel();
        let mut cancel_without_registering = false;
        let mut delivery = Some(delivery);
        {
            let mut confirmations = self.confirmations.lock().expect("acp host confirmations");
            if let Some(session_id) = &session_id {
                if let Some(cancelling) = confirmations.cancelling.get_mut(session_id) {
                    cancelling.elicitation_deliveries.push((
                        request_id.clone(),
                        delivery.take().expect("elicitation delivery available"),
                    ));
                    cancel_without_registering = true;
                } else {
                    let neutral_epoch = confirmations.cancel_epochs.get(session_id).copied().unwrap_or(0);
                    let wire_epoch = wire_session_id
                        .as_deref()
                        .and_then(|wire_id| confirmations.wire_cancel_epochs.get(wire_id).copied())
                        .unwrap_or(0);
                    if neutral_epoch.max(wire_epoch) > arrival.epoch {
                        cancel_without_registering = true;
                    }
                }
            }
            if !cancel_without_registering {
                let mut state = self.elicitations.lock().expect("acp elicitations");
                if state.closed {
                    state.release_arrival(arrival);
                    return StartedElicitation::Immediate(Err(RpcError::failed("ACP host is shutting down")));
                }
                if let Some(id) = &elicitation_id
                    && state.outstanding_urls.contains(id)
                {
                    state.release_arrival(arrival);
                    return StartedElicitation::Immediate(Err(RpcError::invalid_params(format!(
                        "elicitationId `{id}` is already outstanding"
                    ))));
                }
                // Only a validated, uniquely registrable create may consume its
                // early-completion tombstone.
                let early_completed = elicitation_id.as_ref().is_some_and(|id| {
                    arrival.url_arrival.as_ref().is_some_and(|url_arrival| {
                        url_arrival.elicitation_id == *id && state.completed_early(url_arrival)
                    })
                });
                if early_completed {
                    state.release_arrival(arrival);
                    return StartedElicitation::Immediate(Ok(json!({ "action": "cancel" })));
                }
                if let Some(id) = &elicitation_id {
                    state.outstanding_urls.insert(id.clone());
                }
                state.release_arrival(arrival);
                state.pending.insert(
                    request_id,
                    PendingElicitation {
                        request,
                        form,
                        elicitation_id,
                        directory,
                        auth_request_id: arrival.origin_auth_request_id.clone(),
                        responder: reply,
                        delivery: delivery.take().expect("elicitation delivery available"),
                    },
                );
            }
        }
        if cancel_without_registering {
            self.release_url_arrival(arrival);
            return StartedElicitation::Immediate(Ok(json!({ "action": "cancel" })));
        }
        StartedElicitation::Waiting(answer)
    }

    /// Pending elicitation requests for the poll sweep (same directory routing
    /// as agent permissions: a request with a Session is visible only through
    /// that Session's directory; a session-less request-scoped one is visible
    /// through any listed directory so the Host main conversation can receive
    /// it).
    pub(crate) fn list_questions(&self, directory: Option<&str>) -> Vec<QuestionRequest> {
        let pending: Vec<(QuestionRequest, Option<String>)> = self
            .elicitations
            .lock()
            .expect("acp elicitations")
            .pending
            .values()
            .map(|pending| (pending.request.clone(), pending.directory.clone()))
            .collect();
        let Some(directory) = directory else {
            return pending.into_iter().map(|(request, _)| request).collect();
        };
        pending
            .into_iter()
            .filter(|(request, pending_directory)| {
                if request.session_id.is_empty() {
                    if request.is_directory() {
                        pending_directory
                            .as_deref()
                            .is_some_and(|pending_dir| directories_match(pending_dir, directory))
                    } else {
                        request.scope == RequestScope::Request
                    }
                } else {
                    match self.sessions.session_info(&request.session_id) {
                        Some(_) => self.session_in_directory(&request.session_id, directory),
                        // A request-scoped elicitation can outlive the local
                        // session record (e.g. during session/delete); keep it
                        // listable so its initiating Chat still receives it.
                        None => request.is_request(),
                    }
                }
            })
            .map(|(request, _)| request)
            .collect()
    }

    /// Cancel every pending elicitation tied to one `authenticate` request
    /// (best effort), replying ACP's `cancel` action.
    pub(crate) async fn cancel_auth_elicitations(&self, auth_request_id: &str) -> usize {
        let drained: Vec<(String, PendingElicitation)> = {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            let ids: Vec<String> = state
                .pending
                .iter()
                .filter(|(_, pending)| pending.auth_request_id.as_deref() == Some(auth_request_id))
                .map(|(id, _)| id.clone())
                .collect();
            let mut drained = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(pending) = state.pending.remove(&id) {
                    if let Some(elicitation_id) = &pending.elicitation_id {
                        state.outstanding_urls.remove(elicitation_id);
                    }
                    drained.push((id, pending));
                }
            }
            drained
        };
        let count = drained.len();
        for (request_id, pending) in drained {
            let _ = pending.responder.send(ElicitationAnswer::Cancel);
            let _ = await_elicitation_delivery(&request_id, pending.delivery).await;
        }
        count
    }

    pub(crate) async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
    ) -> Result<(), BridgeError> {
        let (pending, answer) = {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            if state.closed {
                return Err(unanswerable_elicitation(request_id));
            }
            let Some(pending) = state.pending.get(request_id) else {
                return Err(not_pending_question(request_id));
            };
            if !pending.request.session_id.is_empty() && pending.request.session_id != session_id {
                return Err(BridgeError::NotFound(format!(
                    "ACP elicitation `{request_id}` does not belong to session `{session_id}`"
                )));
            }
            let answer = if pending.request.is_url() {
                ElicitationAnswer::Accept(None)
            } else {
                let Some(schema) = pending.form.as_ref() else {
                    return Err(not_pending_question(request_id));
                };
                let content =
                    elicitation::accept_content(schema, answers).map_err(|detail| BridgeError::Client {
                        client: "acp",
                        detail: format!("ACP elicitation `{request_id}` answer is invalid: {detail}"),
                    })?;
                ElicitationAnswer::Accept(Some(content))
            };
            let pending = state
                .pending
                .remove(request_id)
                .ok_or_else(|| not_pending_question(request_id))?;
            (pending, answer)
        };
        pending.responder.send(answer).map_err(|_| {
            BridgeError::NotFound(format!(
                "ACP elicitation `{request_id}` is no longer waiting for an answer"
            ))
        })?;
        await_elicitation_delivery(request_id, pending.delivery).await
    }

    pub(crate) async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<(), BridgeError> {
        self.settle_elicitation(session_id, request_id, false, ElicitationAnswer::Decline)
            .await
    }

    pub(crate) async fn cancel_question(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<(), BridgeError> {
        self.settle_elicitation(session_id, request_id, false, ElicitationAnswer::Cancel)
            .await
    }

    async fn settle_elicitation(
        &self,
        session_id: &str,
        request_id: &str,
        _accept: bool,
        answer: ElicitationAnswer,
    ) -> Result<(), BridgeError> {
        let pending = {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            if state.closed {
                return Err(unanswerable_elicitation(request_id));
            }
            let Some(pending) = state.pending.get(request_id) else {
                return Err(not_pending_question(request_id));
            };
            if !pending.request.session_id.is_empty() && pending.request.session_id != session_id {
                return Err(BridgeError::NotFound(format!(
                    "ACP elicitation `{request_id}` does not belong to session `{session_id}`"
                )));
            }
            let pending = state
                .pending
                .remove(request_id)
                .ok_or_else(|| not_pending_question(request_id))?;
            if let Some(id) = &pending.elicitation_id {
                state.outstanding_urls.remove(id);
            }
            pending
        };
        pending.responder.send(answer).map_err(|_| {
            BridgeError::NotFound(format!(
                "ACP elicitation `{request_id}` is no longer waiting for an answer"
            ))
        })?;
        await_elicitation_delivery(request_id, pending.delivery).await
    }

    /// Cancel every pending elicitation belonging to one Session (session
    /// cancel/close/timeout), replying with ACP's `cancel` action. Returns the
    /// number of requests cancelled.
    pub(crate) async fn cancel_session_elicitations(&self, session_id: &str) -> Result<usize, BridgeError> {
        let owns_window = !self
            .confirmations
            .lock()
            .expect("acp host confirmations")
            .cancelling
            .contains_key(session_id);
        if owns_window {
            self.begin_cancellation_window(session_id);
        }
        let drained = self.drain_cancelled_elicitations(session_id).await;
        if !owns_window {
            return drained;
        }
        let finished = self.finish_cancellation_window(session_id).await;
        match (drained, finished) {
            (Err(error), _) => Err(error),
            (Ok(count), Err(error)) => {
                let _ = count;
                Err(error)
            }
            (Ok(count), Ok(_)) => Ok(count),
        }
    }

    async fn drain_cancelled_elicitations(&self, session_id: &str) -> Result<usize, BridgeError> {
        let drained: Vec<(String, PendingElicitation)> = {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            let ids: Vec<String> = state
                .pending
                .iter()
                .filter(|(_, pending)| {
                    !pending.request.session_id.is_empty() && pending.request.session_id == session_id
                })
                .map(|(id, _)| id.clone())
                .collect();
            let mut drained = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(pending) = state.pending.remove(&id) {
                    if let Some(elicitation_id) = &pending.elicitation_id {
                        state.outstanding_urls.remove(elicitation_id);
                    }
                    drained.push((id, pending));
                }
            }
            drained
        };
        let count = drained.len();
        let mut first_error = None;
        for (request_id, pending) in drained {
            let sent = pending.responder.send(ElicitationAnswer::Cancel).map_err(|_| {
                BridgeError::NotFound(format!(
                    "ACP elicitation `{request_id}` is no longer waiting for an answer"
                ))
            });
            let delivered = await_elicitation_delivery(&request_id, pending.delivery).await;
            if let Err(error) = sent.and(delivered)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(count),
        }
    }

    /// Clear one URL elicitation by its agent-chosen `elicitationId`. Unknown
    /// and already-completed ids are ignored, as ACP requires.
    pub(crate) fn complete_elicitation(&self, elicitation_id: Option<&str>) {
        let Some(elicitation_id) = elicitation_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let cancel = {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            // Any arrival still waiting to register belongs to this completed
            // id, even when an outstanding request is also being cancelled:
            // tombstone all of them so a delayed duplicate cannot register a
            // fresh card after completion.
            if let Some(tokens) = state.arrived_urls.get(elicitation_id) {
                let tokens = tokens.clone();
                state
                    .completed_early
                    .entry(elicitation_id.to_string())
                    .or_default()
                    .extend(tokens);
            }
            if state.outstanding_urls.remove(elicitation_id) {
                let key = state
                    .pending
                    .iter()
                    .find(|(_, pending)| pending.elicitation_id.as_deref() == Some(elicitation_id))
                    .map(|(key, _)| key.clone());
                key.and_then(|key| state.pending.remove(&key))
            } else {
                None
            }
        };
        if let Some(pending) = cancel {
            let _ = pending.responder.send(ElicitationAnswer::Cancel);
        }
    }

    /// Handle an agent notification addressed to this host.
    pub(crate) fn handle_notification(&self, method: &str, params: &Value) {
        if method == "elicitation/complete" {
            self.complete_elicitation(params.get("elicitationId").and_then(Value::as_str));
        }
    }

    /// Whether `request_id` was minted by this exact connection generation.
    /// A current-generation id that has left the pending map is `NotFound`;
    /// an id from an older connection/generation is unanswerable.
    pub(crate) fn owns_request_id(&self, request_id: &str) -> bool {
        request_id.starts_with(&format!("acp-permission-{}-{}-", self.nonce, self.generation))
            || request_id.starts_with(&format!("acp-host-{}-{}-", self.nonce, self.generation))
            || request_id.starts_with(&format!("acp-elicitation-{}-{}-", self.nonce, self.generation))
    }

    /// Stamp a `session/request_permission` frame's arrival at the transport
    /// frame receipt. The atomic clock is read FIRST, before any Session
    /// lookup or lock, so a concurrent cancellation can never be overtaken by
    /// a lookup between the arrival stamp and the cancellation epoch.
    pub(crate) fn request_arrival_epoch(&self, method: &str, params: &Value) -> RequestArrival {
        if method == "elicitation/create" {
            let parsed = elicitation::decode(params).ok();
            let url_arrival = parsed.as_ref().and_then(|parsed| match &parsed.mode {
                ElicitationKind::Url { elicitation_id, .. } => {
                    let token = self
                        .elicitations
                        .lock()
                        .expect("acp elicitations")
                        .reserve_url_arrival(elicitation_id);
                    Some(UrlArrival {
                        elicitation_id: elicitation_id.clone(),
                        token,
                    })
                }
                ElicitationKind::Form(_) => None,
            });
            let request_id = match params.get("requestId") {
                Some(Value::String(id)) => Some(id.clone()),
                Some(Value::Number(id)) => Some(id.to_string()),
                _ => None,
            };
            let origin = request_id.and_then(|id| self.request_origins.lookup_origin(&id));
            let origin_session = origin.as_ref().and_then(|info| info.session_id.clone());
            let origin_directory = origin.as_ref().and_then(|info| info.directory.clone());
            let origin_auth_request_id = origin.and_then(|info| info.auth_request_id);
            let mut loopback_recorded = false;
            if let Some(auth_request_id) = origin_auth_request_id.as_deref()
                && let Some(parsed) = &parsed
                && let ElicitationKind::Url { url, .. } = &parsed.mode
                && crate::acp::auth::is_loopback_url(url)
            {
                loopback_recorded = self
                    .auth
                    .record_loopback(auth_request_id, url.clone(), Some(parsed.message.clone()))
                    .is_some();
            }
            return RequestArrival {
                epoch: self.cancel_clock.load(Ordering::SeqCst),
                origin_session,
                origin_directory,
                origin_auth_request_id,
                url_arrival,
                loopback_recorded,
            };
        }
        if method != "session/request_permission" {
            return RequestArrival::default();
        }
        RequestArrival {
            epoch: self.cancel_clock.load(Ordering::SeqCst),
            origin_session: None,
            origin_directory: None,
            origin_auth_request_id: None,
            url_arrival: None,
            loopback_recorded: false,
        }
    }

    /// Answer one agent-initiated request with the arrival stamp captured by
    /// the transport, so a cancellation before handler registration is not lost.
    pub(crate) async fn handle_request_at(
        &self,
        method: &str,
        params: Value,
        arrival: RequestArrival,
        delivery: ResponseDelivery,
    ) -> Result<Value, RpcError> {
        if self.confirmations.lock().expect("acp host confirmations").closed {
            return Err(RpcError::failed("ACP host is shutting down"));
        }
        match method {
            "fs/read_text_file" => self.read_text_file(&params, delivery).await,
            "fs/write_text_file" => self.write_text_file(&params, delivery).await,
            "terminal/create" => self.terminal_create(&params, delivery).await,
            "terminal/output" => self.terminal_output(&params).await,
            "terminal/wait_for_exit" => self.terminal_wait_for_exit(&params).await,
            "terminal/kill" => self.terminal_kill(&params).await,
            "terminal/release" => self.terminal_release(&params).await,
            "session/request_permission" => match self.start_permission_request(&params, arrival, delivery) {
                StartedPermission::Immediate(result) => result,
                StartedPermission::Waiting(answer) => self.await_permission_answer(answer).await,
            },
            "elicitation/create" => match self.start_elicitation(&params, &arrival, delivery) {
                StartedElicitation::Immediate(result) => result,
                StartedElicitation::Waiting(answer) => self.await_elicitation_answer(answer).await,
            },
            "elicitation/complete" => {
                self.complete_elicitation(params.get("elicitationId").and_then(Value::as_str));
                Ok(json!({}))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    pub(crate) fn list_permissions(&self, directory: Option<&str>) -> Vec<PermissionRequest> {
        let requests: Vec<PermissionRequest> = self
            .confirmations
            .lock()
            .expect("acp host confirmations")
            .pending
            .values()
            .map(|pending| pending.request.clone())
            .collect();
        let Some(directory) = directory else {
            return requests;
        };
        requests
            .into_iter()
            .filter(|request| {
                request
                    .session_id
                    .as_deref()
                    .is_some_and(|session_id| self.session_in_directory(session_id, directory))
            })
            .collect()
    }

    /// Answer one pending permission with an offered option id. A host
    /// confirmation maps the option to allow/deny; an agent permission replies
    /// the exact id through ACP's selected outcome.
    pub(crate) async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
    ) -> Result<(), BridgeError> {
        let (option, pending) = {
            let mut confirmations = self.confirmations.lock().expect("acp host confirmations");
            if confirmations.closed {
                return Err(unanswerable_permission(request_id));
            }
            let Some(pending) = confirmations.pending.get(request_id) else {
                return Err(not_pending(request_id));
            };
            if let Some(expected) = pending.request.session_id.as_deref()
                && expected != session_id
            {
                return Err(BridgeError::NotFound(format!(
                    "ACP permission request `{request_id}` does not belong to session `{session_id}`"
                )));
            }
            let option = pending
                .request
                .options
                .iter()
                .find(|option| option.option_id == reply)
                .cloned()
                .ok_or_else(|| BridgeError::Client {
                    client: "acp",
                    detail: format!("unknown permission reply `{reply}` for ACP permission request"),
                })?;
            let Some(pending) = confirmations.pending.remove(request_id) else {
                return Err(not_pending(request_id));
            };
            (option, pending)
        };
        self.pause_permission_gate().await;
        match pending.responder {
            PermissionResponder::Host(answer) => answer.send(option.kind.is_allow()).map_err(|_| {
                BridgeError::NotFound(format!(
                    "ACP permission request `{request_id}` is no longer waiting for an answer"
                ))
            })?,
            PermissionResponder::Agent(answer) => answer
                .send(AgentPermissionAnswer::Selected(option.option_id))
                .map_err(|_| {
                    BridgeError::NotFound(format!(
                        "ACP permission request `{request_id}` is no longer waiting for an answer"
                    ))
                })?,
        }
        await_permission_delivery(request_id, pending.delivery).await
    }

    /// Cancel one pending permission without selecting an option id. ACP's
    /// agent permission responds with the protocol's cancelled outcome.
    pub(crate) async fn cancel_permission(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<(), BridgeError> {
        let pending = {
            let mut confirmations = self.confirmations.lock().expect("acp host confirmations");
            if confirmations.closed {
                return Err(unanswerable_permission(request_id));
            }
            let Some(pending) = confirmations.pending.get(request_id) else {
                return Err(not_pending(request_id));
            };
            if let Some(expected) = pending.request.session_id.as_deref()
                && expected != session_id
            {
                return Err(BridgeError::NotFound(format!(
                    "ACP permission request `{request_id}` does not belong to session `{session_id}`"
                )));
            }
            let Some(pending) = confirmations.pending.remove(request_id) else {
                return Err(not_pending(request_id));
            };
            pending
        };
        deliver_cancel(pending.responder, request_id)?;
        await_permission_delivery(request_id, pending.delivery).await
    }

    /// Cancellation-safe guard for a cancellation window: if the owning future
    /// is dropped before `finish_cancellation_window`, removing the window here
    /// keeps later permissions from being cancelled forever.
    pub(crate) fn begin_cancellation_window_guard(
        self: &Arc<Self>,
        session_id: &str,
    ) -> CancellationWindowGuard {
        self.begin_cancellation_window(session_id);
        CancellationWindowGuard {
            host: Arc::clone(self),
            session_id: session_id.to_string(),
        }
    }

    fn abort_cancellation_window(&self, session_id: &str) {
        let mut state = self.confirmations.lock().expect("acp host confirmations");
        self.seal_cancellation_window(&mut state, session_id);
    }

    /// Open a cancellation window for `session_id`: any permission arriving
    /// until [`Self::finish_cancellation_window`] is answered `cancelled`
    /// immediately instead of being admitted pending. Returns whether this call
    /// created the window.
    pub(crate) fn begin_cancellation_window(&self, session_id: &str) -> bool {
        let mut state = self.confirmations.lock().expect("acp host confirmations");
        let epoch = self.cancel_clock.fetch_add(1, Ordering::SeqCst) + 1;
        state.cancel_epochs.insert(session_id.to_string(), epoch);
        if let Some((wire_id, _)) = self.sessions.identity(session_id) {
            state.wire_cancel_epochs.insert(wire_id, epoch);
        }
        if let std::collections::hash_map::Entry::Vacant(entry) =
            state.cancelling.entry(session_id.to_string())
        {
            entry.insert(CancellingSession::default());
            true
        } else {
            false
        }
    }

    /// Close an open cancellation window and advance the Session's cancel
    /// epoch, so a request that captured the old clock while the window was
    /// open is still rejected after the window closes while a fresh request
    /// starts at the new clock value and registers normally.
    fn seal_cancellation_window(&self, state: &mut Confirmations, session_id: &str) {
        if state.cancelling.remove(session_id).is_none() {
            return;
        }
        let epoch = self.cancel_clock.fetch_add(1, Ordering::SeqCst) + 1;
        state.cancel_epochs.insert(session_id.to_string(), epoch);
        if let Some((wire_id, _)) = self.sessions.identity(session_id) {
            state.wire_cancel_epochs.insert(wire_id, epoch);
        }
    }

    /// Cancel every pending (or newly arrived, while the window is open)
    /// permission for one Session and await its cancelled response delivery.
    pub(crate) async fn cancel_session_permissions(&self, session_id: &str) -> Result<usize, BridgeError> {
        let owns_window = !self
            .confirmations
            .lock()
            .expect("acp host confirmations")
            .cancelling
            .contains_key(session_id);
        if owns_window {
            self.begin_cancellation_window(session_id);
        }
        let drained = self.drain_cancelled_permissions(session_id).await;
        if !owns_window {
            return drained;
        }
        let finished = self.finish_cancellation_window(session_id).await;
        match (drained, finished) {
            (Err(error), _) => Err(error),
            (Ok(count), Err(error)) => {
                let _ = count;
                Err(error)
            }
            (Ok(count), Ok(_)) => Ok(count),
        }
    }

    /// Close a cancellation window once the session control frame has been
    /// sent/settled, awaiting any late cancelled responses tracked meanwhile.
    pub(crate) async fn finish_cancellation_window(&self, session_id: &str) -> Result<usize, BridgeError> {
        let mut total = 0usize;
        let mut first_error = None;
        loop {
            let tracked = {
                let mut state = self.confirmations.lock().expect("acp host confirmations");
                let empty = state.cancelling.get(session_id).is_some_and(|entry| {
                    entry.deliveries.is_empty() && entry.elicitation_deliveries.is_empty()
                });
                if empty {
                    self.seal_cancellation_window(&mut state, session_id);
                    None
                } else {
                    state.cancelling.get_mut(session_id).map(|entry| {
                        (
                            std::mem::take(&mut entry.deliveries),
                            std::mem::take(&mut entry.elicitation_deliveries),
                        )
                    })
                }
            };
            let Some((permissions, elicitations)) = tracked else {
                return match first_error {
                    Some(error) => Err(error),
                    None => Ok(total),
                };
            };
            total += permissions.len() + elicitations.len();
            let permission_results = futures_util::future::join_all(
                permissions.into_iter().map(|(request_id, delivery)| async move {
                    await_permission_delivery(&request_id, delivery).await
                }),
            );
            let elicitation_results = futures_util::future::join_all(
                elicitations.into_iter().map(|(request_id, delivery)| async move {
                    await_elicitation_delivery(&request_id, delivery).await
                }),
            );
            let (permission_results, elicitation_results) =
                futures_util::future::join(permission_results, elicitation_results).await;
            for result in permission_results.into_iter().chain(elicitation_results) {
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            }
        }
    }

    async fn drain_cancelled_permissions(&self, session_id: &str) -> Result<usize, BridgeError> {
        let mut total = 0usize;
        let mut first_error = None;
        loop {
            let (pending, tracked) = {
                let mut state = self.confirmations.lock().expect("acp host confirmations");
                let ids: Vec<String> = state
                    .pending
                    .iter()
                    .filter(|(_, pending)| pending.request.session_id.as_deref() == Some(session_id))
                    .map(|(id, _)| id.clone())
                    .collect();
                let pending: Vec<(String, PendingPermission)> = ids
                    .into_iter()
                    .filter_map(|id| {
                        let pending = state.pending.remove(&id)?;
                        Some((id, pending))
                    })
                    .collect();
                let tracked = state
                    .cancelling
                    .get_mut(session_id)
                    .map(|entry| std::mem::take(&mut entry.deliveries))
                    .unwrap_or_default();
                (pending, tracked)
            };
            let batch = pending.len() + tracked.len();
            if batch == 0 {
                return match first_error {
                    Some(error) => Err(error),
                    None => Ok(total),
                };
            }
            total += batch;
            let pending_results =
                futures_util::future::join_all(pending.into_iter().map(|(request_id, pending)| async move {
                    let cancelled = deliver_cancel(pending.responder, &request_id);
                    let delivered = await_permission_delivery(&request_id, pending.delivery).await;
                    cancelled.and(delivered)
                }));
            let tracked_results = futures_util::future::join_all(
                tracked.into_iter().map(|(request_id, delivery)| async move {
                    await_permission_delivery(&request_id, delivery).await
                }),
            );
            let (pending_results, tracked_results) =
                futures_util::future::join(pending_results, tracked_results).await;
            for result in pending_results.into_iter().chain(tracked_results) {
                if let Err(error) = result {
                    first_error.get_or_insert(error);
                }
            }
        }
    }

    /// The current output of a terminal embedded in one of `session_id`'s tool
    /// calls (live, or the retained snapshot after release).
    pub(crate) fn terminal_snapshot(&self, session_id: &str, terminal_id: &str) -> Option<(String, bool)> {
        self.terminals.snapshot(terminal_id, session_id)
    }

    /// Clear pending permissions and reap every terminal owned by this process.
    pub(crate) async fn shutdown(&self) {
        {
            let mut state = self.confirmations.lock().expect("acp host confirmations");
            state.closed = true;
            state.pending.clear();
            state.cancelling.clear();
        }
        {
            let mut state = self.elicitations.lock().expect("acp elicitations");
            state.closed = true;
            state.pending.clear();
            state.outstanding_urls.clear();
            state.arrived_urls.clear();
            state.completed_early.clear();
        }
        self.terminals.shutdown_all().await;
    }

    fn start_permission_request(
        &self,
        params: &Value,
        arrival: RequestArrival,
        delivery: ResponseDelivery,
    ) -> StartedPermission {
        if self.confirmations.lock().expect("acp host confirmations").closed {
            return StartedPermission::Immediate(Err(RpcError::failed("ACP host is shutting down")));
        }
        let object = match params.as_object() {
            Some(object) => object,
            None => {
                return StartedPermission::Immediate(Err(RpcError::invalid_params(
                    "params must be a JSON object",
                )));
            }
        };
        let wire_id = match object
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            Some(id) => id,
            None => {
                return StartedPermission::Immediate(Err(RpcError::invalid_params(
                    "missing string `sessionId`",
                )));
            }
        };
        if self.wire_cancelled_since(wire_id, arrival.epoch) {
            return StartedPermission::Immediate(Ok(cancelled_permission_outcome()));
        }
        let (session_id, _cwd) = match self.session_context(params) {
            Ok(context) => context,
            Err(error) => {
                if self.wire_cancelled_since(wire_id, arrival.epoch) {
                    return StartedPermission::Immediate(Ok(cancelled_permission_outcome()));
                }
                return StartedPermission::Immediate(Err(error));
            }
        };
        let request = match self.build_permission_request(&session_id, object) {
            Ok(request) => request,
            Err(error) => return StartedPermission::Immediate(Err(error)),
        };
        let request_id = request.request_id.clone();
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.confirmations.lock().expect("acp host confirmations");
            if state.closed {
                return StartedPermission::Immediate(Err(RpcError::failed("ACP host is shutting down")));
            }
            if let Some(cancelling) = state.cancelling.get_mut(&session_id) {
                cancelling.deliveries.push((request_id, delivery));
                return StartedPermission::Immediate(Ok(cancelled_permission_outcome()));
            }
            let neutral_epoch = state.cancel_epochs.get(&session_id).copied().unwrap_or(0);
            let wire_epoch = state.wire_cancel_epochs.get(wire_id).copied().unwrap_or(0);
            if neutral_epoch.max(wire_epoch) > arrival.epoch {
                return StartedPermission::Immediate(Ok(cancelled_permission_outcome()));
            }
            state.pending.insert(
                request_id,
                PendingPermission {
                    request,
                    responder: PermissionResponder::Agent(reply),
                    delivery,
                },
            );
        }
        StartedPermission::Waiting(answer)
    }

    fn build_permission_request(
        &self,
        session_id: &str,
        object: &serde_json::Map<String, Value>,
    ) -> Result<PermissionRequest, RpcError> {
        let options = parse_permission_options(object.get("options"))?;
        let tool_call = object
            .get("toolCall")
            .filter(|value| value.is_object())
            .ok_or_else(|| RpcError::invalid_params("missing object `toolCall`"))?;
        let call_id = tool_call
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                RpcError::invalid_params("`toolCall` must carry a non-empty string `toolCallId`")
            })?;
        let mut call = self
            .permission_tool_call(session_id, tool_call, call_id)
            .ok_or_else(|| {
                RpcError::invalid_params("`toolCall` must carry a non-empty string `toolCallId`")
            })?;
        self.refresh_permission_terminals(session_id, &mut call);
        let context = PermissionToolContext::from_tool_call(&call);
        if context.targets().is_empty() {
            return Err(RpcError::invalid_params(
                "`toolCall` has no usable context (title, locations, detail or content) and no recorded tool call is available",
            ));
        }
        let sequence = self.next_confirmation.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("acp-permission-{}-{}-{sequence}", self.nonce, self.generation);
        Ok(PermissionRequest {
            request_id,
            session_id: Some(session_id.to_string()),
            permission: None,
            patterns: context.targets(),
            metadata: None,
            always: Vec::new(),
            options,
            decision: PermissionDecision::Ordinary,
            tool: Some(Box::new(context)),
        })
    }

    fn permission_tool_call(
        &self,
        session_id: &str,
        tool_call: &Value,
        call_id: &str,
    ) -> Option<crate::backend::ToolCall> {
        if let Some(mut recorded) = self
            .sessions
            .tool_call_context(session_id, self.generation, call_id)
        {
            super::tool::apply_tool_update(&mut recorded, tool_call);
            Some(recorded)
        } else {
            super::tool::decode_tool_call(tool_call, jiff::Timestamp::now().as_millisecond())
        }
    }

    /// A terminal content block arrives from the agent carrying only its
    /// reference id; fill its output from this host's live (or retained)
    /// terminal snapshot, exactly as the transcript view does.
    fn refresh_permission_terminals(&self, session_id: &str, call: &mut crate::backend::ToolCall) {
        for block in &mut call.output.blocks {
            let crate::backend::ContentBlock::Terminal {
                terminal_id,
                output,
                truncated,
            } = block
            else {
                continue;
            };
            if let Some((next, cut)) = self.terminal_snapshot(session_id, terminal_id) {
                *output = next;
                *truncated = cut;
            }
        }
    }

    fn wire_cancelled_since(&self, wire_id: &str, arrival_epoch: u64) -> bool {
        let state = self.confirmations.lock().expect("acp host confirmations");
        state.wire_cancel_epochs.get(wire_id).copied().unwrap_or(0) > arrival_epoch
    }

    fn session_context(&self, params: &Value) -> Result<(String, String), RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let wire_id = object
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid_params("missing string `sessionId`"))?;
        let (neutral, cwd) = self
            .sessions
            .neutral_for_wire(self.generation, wire_id)
            .ok_or_else(|| RpcError::failed(format!("unknown ACP session `{wire_id}`")))?;
        Ok((neutral, cwd))
    }

    fn session_in_directory(&self, session_id: &str, directory: &str) -> bool {
        let mut current = Some(session_id.to_string());
        for _ in 0..32 {
            let Some(id) = current else { return false };
            let Some(info) = self.sessions.session_info(&id) else {
                return false;
            };
            if directories_match(&info.directory, directory) {
                return true;
            }
            current = info.parent_id;
        }
        false
    }

    fn resolve_session(&self, params: &Value) -> Result<(String, RootSet), RpcError> {
        let (neutral, cwd) = self.session_context(params)?;
        let additional = self
            .sessions
            .workspace_for(&neutral)
            .map(|(_, directories)| directories)
            .unwrap_or_default();
        let roots = if additional.is_empty() {
            RootSet::new(&cwd)
        } else {
            RootSet::new_with_additional(&cwd, &additional)
        }
        .map_err(RpcError::failed)?;
        Ok((neutral, roots))
    }

    async fn confirm(
        &self,
        session_id: &str,
        action: &str,
        target: String,
        metadata: Value,
        detail: String,
        delivery: ResponseDelivery,
    ) -> Result<(), RpcError> {
        let sequence = self.next_confirmation.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("acp-host-{}-{}-{sequence}", self.nonce, self.generation);
        let request = PermissionRequest {
            request_id: request_id.clone(),
            session_id: Some(session_id.to_string()),
            permission: Some(action.to_string()),
            patterns: vec![target],
            metadata: Some(metadata),
            always: Vec::new(),
            options: default_permission_options(false),
            decision: PermissionDecision::Explicit,
            tool: None,
        };
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.confirmations.lock().expect("acp host confirmations");
            if state.closed {
                return Err(RpcError::failed("ACP host is shutting down"));
            }
            state.pending.insert(
                request_id.clone(),
                PendingPermission {
                    request,
                    responder: PermissionResponder::Host(reply),
                    delivery,
                },
            );
        }
        match answer.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RpcError::failed(format!("permission rejected by user: {detail}"))),
            Err(_) => Err(RpcError::failed(format!(
                "permission request cancelled before an answer: {detail}"
            ))),
        }
    }

    async fn read_text_file(&self, params: &Value, delivery: ResponseDelivery) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let raw_path = required_string(object, "path")?;
        let line = optional_usize(object, "line")?;
        let limit = optional_usize(object, "limit")?;
        let resolved = roots.resolve(raw_path).map_err(RpcError::failed)?;
        let display = resolved.path.to_string_lossy().into_owned();
        let mut target = resolved.path.clone();
        if !resolved.in_root {
            self.confirm(
                &session_id,
                "read",
                display.clone(),
                json!({
                    "path": display,
                    "reason": "path is outside the session root set",
                }),
                format!("read `{display}`"),
                delivery,
            )
            .await?;
            let rechecked = roots.resolve(raw_path).map_err(RpcError::failed)?;
            if rechecked.path != resolved.path || rechecked.in_root != resolved.in_root {
                return Err(RpcError::failed(format!(
                    "path `{display}` changed after confirmation"
                )));
            }
            target = rechecked.path;
        }
        let anchor = roots.anchor_for(&target);
        let content =
            super::safe_fs::read_file_verified(&anchor, &target, line, limit).map_err(RpcError::failed)?;
        Ok(json!({ "content": content }))
    }

    async fn write_text_file(&self, params: &Value, delivery: ResponseDelivery) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let raw_path = required_string(object, "path")?;
        let content = required_string(object, "content")?;
        let resolved = roots.resolve(raw_path).map_err(RpcError::failed)?;
        let display = resolved.path.to_string_lossy().into_owned();
        let controlling = roots.is_execution_controlling(&resolved.path);
        let mut target = resolved.path.clone();
        if !resolved.in_root || controlling {
            let reason = if !resolved.in_root {
                "path is outside the session root set"
            } else {
                "writes an execution-controlling file"
            };
            self.confirm(
                &session_id,
                "write",
                display.clone(),
                json!({
                    "path": display,
                    "reason": reason,
                }),
                format!("write `{display}`"),
                delivery,
            )
            .await?;
            let rechecked = roots.resolve(raw_path).map_err(RpcError::failed)?;
            if rechecked.path != resolved.path
                || rechecked.in_root != resolved.in_root
                || roots.is_execution_controlling(&rechecked.path) != controlling
            {
                return Err(RpcError::failed(format!(
                    "path `{display}` changed after confirmation"
                )));
            }
            target = rechecked.path;
        }
        let anchor = roots.anchor_for(&target);
        super::safe_fs::write_file_verified(&anchor, &target, content).map_err(RpcError::failed)?;
        Ok(json!({}))
    }

    async fn terminal_create(&self, params: &Value, delivery: ResponseDelivery) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let command = required_string(object, "command")?.to_string();
        if command.trim().is_empty() {
            return Err(RpcError::invalid_params("terminal `command` must not be empty"));
        }
        let args = optional_string_array(object, "args")?;
        let env = parse_env(object.get("env"))?;
        let output_byte_limit = optional_u64(object, "outputByteLimit")?;
        let cwd = match optional_string(object, "cwd")? {
            Some(raw_cwd) => {
                let resolved = roots.resolve(raw_cwd).map_err(RpcError::failed)?;
                let display = resolved.path.to_string_lossy().into_owned();
                if !resolved.in_root {
                    self.confirm(
                        &session_id,
                        "command",
                        command.clone(),
                        json!({
                            "command": command,
                            "cwd": display,
                            "reason": "terminal cwd is outside the session root set",
                        }),
                        format!("run `{command}` in `{display}`"),
                        delivery,
                    )
                    .await?;
                    let (_, rechecked_roots) = self.resolve_session(params)?;
                    let rechecked = rechecked_roots.resolve(raw_cwd).map_err(RpcError::failed)?;
                    if rechecked.path != resolved.path || rechecked.in_root != resolved.in_root {
                        return Err(RpcError::failed(format!(
                            "terminal cwd `{display}` changed after confirmation"
                        )));
                    }
                    rechecked.path
                } else {
                    resolved.path
                }
            }
            None => roots.resolve(".").map_err(RpcError::failed)?.path,
        };
        let anchor = roots.anchor_for(&cwd);
        let terminal_id = self
            .terminals
            .spawn(TerminalCreate {
                owner: session_id,
                anchor,
                command,
                args,
                env,
                cwd,
                output_byte_limit,
            })
            .map_err(RpcError::failed)?;
        Ok(json!({ "terminalId": terminal_id }))
    }

    fn terminal_id<'a>(&self, params: &'a Value) -> Result<(&'a str, String), RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        // Terminal control only validates the session route; the Session cwd
        // may have been removed by the terminal command itself.
        let (session_id, _cwd) = self.session_context(params)?;
        let terminal_id = required_string(object, "terminalId")?;
        Ok((terminal_id, session_id))
    }

    async fn terminal_output(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .output(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_wait_for_exit(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .wait_for_exit(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_kill(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .kill(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_release(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .release(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }
}

/// Build the transport handler pair for one ACP host: arrival stamps are
/// captured synchronously before the async handler is spawned.
pub(crate) fn request_handler(host: Arc<AcpHost>) -> RequestHandler {
    let arrival_host = Arc::clone(&host);
    let handle_host = host;
    RequestHandler {
        arrival: Arc::new(move |method, params| arrival_host.request_arrival_epoch(method, params)),
        handle: Arc::new(move |_id, method, params, arrival, delivery| {
            let host = Arc::clone(&handle_host);
            if method == "session/request_permission" {
                let started = host.start_permission_request(&params, arrival, delivery);
                Box::pin(async move {
                    match started {
                        StartedPermission::Immediate(result) => {
                            host.pause_permission_gate().await;
                            result
                        }
                        StartedPermission::Waiting(answer) => host.await_permission_answer(answer).await,
                    }
                })
            } else if method == "elicitation/create" {
                // Register synchronously in the reader loop before the handler
                // is spawned, so an `elicitation/complete` notification in the
                // same read burst always sees the pending URL record.
                let started = host.start_elicitation(&params, &arrival, delivery);
                Box::pin(async move {
                    match started {
                        StartedElicitation::Immediate(result) => result,
                        StartedElicitation::Waiting(answer) => host.await_elicitation_answer(answer).await,
                    }
                })
            } else {
                Box::pin(async move { host.handle_request_at(&method, params, arrival, delivery).await })
            }
        }),
    }
}

async fn await_permission_delivery(request_id: &str, delivery: ResponseDelivery) -> Result<(), BridgeError> {
    delivery.wait().await.map_err(|detail| BridgeError::Client {
        client: "acp",
        detail: format!(
            "ACP permission request `{request_id}` answer was not delivered to the agent: {detail}"
        ),
    })
}

fn deliver_cancel(responder: PermissionResponder, request_id: &str) -> Result<(), BridgeError> {
    match responder {
        PermissionResponder::Host(answer) => answer.send(false).map_err(|_| {
            BridgeError::NotFound(format!(
                "ACP permission request `{request_id}` is no longer waiting for an answer"
            ))
        }),
        PermissionResponder::Agent(answer) => answer.send(AgentPermissionAnswer::Cancelled).map_err(|_| {
            BridgeError::NotFound(format!(
                "ACP permission request `{request_id}` is no longer waiting for an answer"
            ))
        }),
    }
}

fn not_pending(request_id: &str) -> BridgeError {
    BridgeError::NotFound(format!("ACP permission request `{request_id}` is not pending"))
}

async fn await_elicitation_delivery(request_id: &str, delivery: ResponseDelivery) -> Result<(), BridgeError> {
    delivery.wait().await.map_err(|detail| BridgeError::Client {
        client: "acp",
        detail: format!("ACP elicitation `{request_id}` answer was not delivered to the agent: {detail}"),
    })
}

fn not_pending_question(request_id: &str) -> BridgeError {
    BridgeError::NotFound(format!("ACP elicitation `{request_id}` is not pending"))
}

fn unanswerable_elicitation(request_id: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!(
            "ACP agent process exited; pending elicitation `{request_id}` is no longer answerable"
        ),
    }
}

fn unanswerable_permission(request_id: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!(
            "ACP agent process exited; pending permission `{request_id}` is no longer answerable"
        ),
    }
}

fn parse_permission_options(value: Option<&Value>) -> Result<Vec<PermissionOption>, RpcError> {
    let Some(Value::Array(items)) = value else {
        return Err(RpcError::invalid_params("missing array `options`"));
    };
    let mut options: Vec<PermissionOption> = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(option_id) = object
            .get("optionId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        if options.iter().any(|option| option.option_id == option_id) {
            continue;
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(option_id)
            .to_string();
        // ACP's option kinds are a closed enum. An unknown future kind degrades
        // to the least-privilege reject decision instead of failing the whole
        // request; it can never be auto-accepted.
        let kind = match object.get("kind").and_then(Value::as_str) {
            Some("allow_once") => PermissionOptionKind::AllowOnce,
            Some("allow_always") => PermissionOptionKind::AllowAlways,
            Some("reject_once") => PermissionOptionKind::RejectOnce,
            Some("reject_always") => PermissionOptionKind::RejectAlways,
            Some(_) | None => PermissionOptionKind::RejectOnce,
        };
        options.push(PermissionOption {
            option_id: option_id.to_string(),
            name,
            kind,
        });
    }
    if options.is_empty() {
        return Err(RpcError::invalid_params(
            "`options` must contain at least one usable Permission Option",
        ));
    }
    Ok(options)
}

pub(crate) fn directories_match(left: &str, right: &str) -> bool {
    if crate::bridge::session::same_directory(left, right) {
        return true;
    }
    let (left, right) = (Path::new(left), Path::new(right));
    let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left == right
}

fn required_string<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("missing string `{key}`")))
}

fn optional_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a string"))),
    }
}

fn optional_u64(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a non-negative integer"))),
    }
}

fn optional_usize(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<usize>, RpcError> {
    match optional_u64(object, key)? {
        None => Ok(None),
        Some(value) => usize::try_from(value)
            .map(Some)
            .map_err(|_| RpcError::invalid_params(format!("`{key}` is out of range"))),
    }
}

fn optional_string_array(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| RpcError::invalid_params(format!("`{key}` entries must be strings")))
            })
            .collect(),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`{key}` must be an array of strings"
        ))),
    }
}

fn parse_env(value: Option<&Value>) -> Result<Vec<(String, String)>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let object = item
                    .as_object()
                    .ok_or_else(|| RpcError::invalid_params("`env` entries must be objects"))?;
                let name = required_string(object, "name")?.to_string();
                let value = required_string(object, "value")?.to_string();
                Ok((name, value))
            })
            .collect(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
                    .ok_or_else(|| RpcError::invalid_params("`env` values must be strings"))
            })
            .collect(),
        Some(_) => Err(RpcError::invalid_params(
            "`env` must be an object of string values or an array of name/value objects",
        )),
    }
}
