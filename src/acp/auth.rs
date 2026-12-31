//! ACP agent-method authentication (ADR-0147, ticket #1598).
//!
//! The adapter owns one connection-wide authentication coordinator: pending
//! auth surfaces keyed by connection-scoped id, the pending operation's wait
//! for a successful `authenticate`, and the loopback/timeout fallback rules.
//! Agent-type methods only are ever passed to `authenticate`; terminal methods
//! are shown as instructions and refused before any wire call.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::backend::types::{AuthFallback, AuthMethod, AuthMethodKind, AuthRequest, AuthRetryOutcome};
use crate::error::BridgeError;

use super::error::AcpError;
use super::host::AcpHost;
use super::transport::{AcpProcess, OriginInfo, RequestOrigin, RequestOrigins, WaitStep};

/// The connection-scoped authentication coordinator for one agent generation.
pub(crate) struct AcpAuth {
    nonce: String,
    generation: u64,
    state: Mutex<AuthState>,
    notify: tokio::sync::Notify,
}

struct AuthState {
    methods: Vec<AuthMethod>,
    agent: String,
    status_advertised: bool,
    next_seq: u64,
    epoch: u64,
    aborted: Option<String>,
    requests: BTreeMap<String, AuthEntry>,
}

struct AuthEntry {
    snapshot: AuthRequest,
    directory: String,
    selected_method: Option<String>,
    loopback_detected: bool,
    /// Request-id origins of timed-out `authenticate` calls, retained for the
    /// lifetime of this pending auth request (all of them, never evicting a
    /// still-live attempt) so a late elicitation from any attempt still
    /// attributes to this auth surface. Dropping the entry releases them all.
    retained_origins: Vec<RequestOrigin>,
}

/// A registered pending auth request whose drop removes the snapshot when the
/// operation is cancelled or abandoned before authentication resolves.
pub(crate) struct PendingAuth {
    auth: Arc<AcpAuth>,
    id: String,
    baseline: u64,
    armed: bool,
}

impl PendingAuth {
    pub(crate) fn baseline(&self) -> u64 {
        self.baseline
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingAuth {
    fn drop(&mut self) {
        if self.armed {
            self.auth.remove(&self.id);
        }
    }
}

impl AcpAuth {
    pub(crate) fn new(nonce: &str, generation: u64) -> Self {
        Self {
            nonce: nonce.to_string(),
            generation,
            state: Mutex::new(AuthState {
                methods: Vec::new(),
                agent: String::new(),
                status_advertised: false,
                next_seq: 0,
                epoch: 0,
                aborted: None,
                requests: BTreeMap::new(),
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    pub(crate) fn configure(&self, methods: Vec<AuthMethod>, agent: String, status_advertised: bool) {
        let mut state = self.state.lock().expect("acp auth state");
        state.methods = methods;
        state.agent = agent;
        state.status_advertised = status_advertised;
    }

    pub(crate) fn status_advertised(&self) -> bool {
        self.state.lock().expect("acp auth state").status_advertised
    }

    /// The current authentication epoch. Callers observe it BEFORE the
    /// operation's `auth/status` check or request that may answer
    /// `auth_required`, then pass it to [`Self::register_at`], so a successful
    /// `authenticate` that lands between the check and registration resolves
    /// this waiter immediately instead of waiting for another authentication.
    pub(crate) fn epoch(&self) -> u64 {
        self.state.lock().expect("acp auth state").epoch
    }

    /// Register a pending auth surface only when `observed_epoch` is still the
    /// current epoch. `Ok(None)` means authentication already succeeded after
    /// the operation's check/request: no ghost request is inserted and the
    /// caller should retry/continue its operation. `Err` preserves process
    /// abort semantics.
    pub(crate) fn register_at(
        self: &Arc<Self>,
        session_id: &str,
        directory: &str,
        origin_thread: Option<crate::config::ThreadKey>,
        observed_epoch: u64,
    ) -> Result<Option<PendingAuth>, BridgeError> {
        let mut state = self.state.lock().expect("acp auth state");
        if let Some(detail) = &state.aborted {
            return Err(aborted_error(detail));
        }
        if state.epoch != observed_epoch {
            return Ok(None);
        }
        state.next_seq = state.next_seq.wrapping_add(1);
        let sequence = state.next_seq;
        let id = format!("acp-auth-{}-{}-{sequence}", self.nonce, self.generation);
        let snapshot = AuthRequest {
            id: id.clone(),
            session_id: session_id.to_string(),
            directory: directory.to_string(),
            origin_thread,
            agent: state.agent.clone(),
            methods: state.methods.clone(),
            url: None,
            instructions: None,
            failure: None,
            fallback: None,
            retryable: false,
        };
        state.requests.insert(
            id.clone(),
            AuthEntry {
                snapshot,
                directory: directory.to_string(),
                selected_method: None,
                loopback_detected: false,
                retained_origins: Vec::new(),
            },
        );
        Ok(Some(PendingAuth {
            auth: Arc::clone(self),
            id,
            baseline: observed_epoch,
            armed: true,
        }))
    }

    pub(crate) fn remove(&self, request_id: &str) {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .remove(request_id);
    }

    /// Retain a timed-out authenticate request's origin attribution on the
    /// pending auth entry. Every timed-out attempt stays attributable until the
    /// entry is dropped (resolve/remove/abort/process death); growth is bounded
    /// by the pending auth request's lifecycle rather than evicting a live
    /// attempt that could still emit a late loopback elicitation.
    pub(crate) fn retain_request_origin(&self, request_id: &str, origin: RequestOrigin) {
        let mut state = self.state.lock().expect("acp auth state");
        if let Some(entry) = state.requests.get_mut(request_id) {
            entry.retained_origins.push(origin);
        }
    }

    pub(crate) fn list(&self, directory: Option<&str>) -> Vec<AuthRequest> {
        let state = self.state.lock().expect("acp auth state");
        state
            .requests
            .values()
            .filter(|entry| {
                directory.is_none_or(|directory| super::host::directories_match(&entry.directory, directory))
            })
            .map(|entry| entry.snapshot.clone())
            .collect()
    }

    pub(crate) fn snapshot(&self, request_id: &str) -> Option<AuthRequest> {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .get(request_id)
            .map(|entry| entry.snapshot.clone())
    }

    pub(crate) fn directory(&self, request_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .get(request_id)
            .map(|entry| entry.directory.clone())
    }

    pub(crate) fn session_id(&self, request_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .get(request_id)
            .map(|entry| entry.snapshot.session_id.clone())
    }

    pub(crate) fn selected_method(&self, request_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .get(request_id)
            .and_then(|entry| entry.selected_method.clone())
    }

    pub(crate) fn validate_agent_method(&self, request_id: &str, method_id: &str) -> Result<(), BridgeError> {
        let state = self.state.lock().expect("acp auth state");
        let Some(entry) = state.requests.get(request_id) else {
            return Err(BridgeError::NotFound(format!(
                "ACP auth request `{request_id}` is not pending"
            )));
        };
        let Some(method) = entry
            .snapshot
            .methods
            .iter()
            .find(|method| method.id == method_id)
        else {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!("ACP auth method `{method_id}` is not advertised by this agent"),
            });
        };
        if method.kind != AuthMethodKind::Agent {
            return Err(BridgeError::Client {
                client: "acp",
                detail: format!(
                    "ACP auth method `{method_id}` is terminal-only and must not be passed to authenticate"
                ),
            });
        }
        Ok(())
    }

    pub(crate) fn begin_attempt(&self, request_id: &str, method_id: Option<&str>) {
        let mut state = self.state.lock().expect("acp auth state");
        if let Some(entry) = state.requests.get_mut(request_id) {
            entry.snapshot.failure = None;
            entry.snapshot.fallback = None;
            entry.snapshot.url = None;
            entry.snapshot.instructions = None;
            entry.snapshot.retryable = false;
            entry.loopback_detected = false;
            if let Some(method_id) = method_id {
                entry.selected_method = Some(method_id.to_string());
            }
        }
    }

    pub(crate) fn set_failure(&self, request_id: &str, reason: String) -> Option<AuthRequest> {
        let mut state = self.state.lock().expect("acp auth state");
        let entry = state.requests.get_mut(request_id)?;
        entry.snapshot.failure = Some(reason);
        entry.snapshot.fallback = None;
        entry.snapshot.retryable = true;
        Some(entry.snapshot.clone())
    }

    pub(crate) fn set_fallback(&self, request_id: &str, fallback: AuthFallback) -> Option<AuthRequest> {
        let mut state = self.state.lock().expect("acp auth state");
        let entry = state.requests.get_mut(request_id)?;
        entry.snapshot.fallback = Some(fallback);
        entry.snapshot.failure = None;
        entry.snapshot.retryable = true;
        Some(entry.snapshot.clone())
    }

    pub(crate) fn record_url_instructions(
        &self,
        request_id: &str,
        instructions: Option<String>,
        url: Option<String>,
    ) {
        let mut state = self.state.lock().expect("acp auth state");
        let Some(entry) = state.requests.get_mut(request_id) else {
            return;
        };
        if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
            entry.snapshot.instructions = Some(instructions);
        }
        if let Some(url) = url.filter(|url| !url.trim().is_empty()) {
            entry.snapshot.url = Some(url);
        }
    }

    pub(crate) fn record_loopback(
        &self,
        request_id: &str,
        url: String,
        instructions: Option<String>,
    ) -> Option<AuthRequest> {
        let mut state = self.state.lock().expect("acp auth state");
        let entry = state.requests.get_mut(request_id)?;
        entry.loopback_detected = true;
        entry.snapshot.url = Some(url);
        if let Some(instructions) = instructions.filter(|text| !text.trim().is_empty()) {
            entry.snapshot.instructions = Some(instructions);
        }
        entry.snapshot.fallback = Some(AuthFallback::Loopback);
        entry.snapshot.failure = None;
        entry.snapshot.retryable = true;
        Some(entry.snapshot.clone())
    }

    pub(crate) fn loopback_detected(&self, request_id: &str) -> bool {
        self.state
            .lock()
            .expect("acp auth state")
            .requests
            .get(request_id)
            .is_some_and(|entry| entry.loopback_detected)
    }

    pub(crate) fn resolve_all(&self) {
        let mut state = self.state.lock().expect("acp auth state");
        state.requests.clear();
        state.epoch = state.epoch.wrapping_add(1);
        drop(state);
        self.notify.notify_waiters();
    }

    pub(crate) fn abort(&self, detail: &str) {
        let mut state = self.state.lock().expect("acp auth state");
        if state.aborted.is_none() {
            state.aborted = Some(detail.to_string());
        }
        state.requests.clear();
        drop(state);
        self.notify.notify_waiters();
    }

    /// Wait until an authentication succeeds (the epoch advances) or the
    /// connection aborts. Failure/fallback updates do not resolve the waiter;
    /// the auth card stays live for a retry.
    pub(crate) async fn wait_resolved(&self, baseline: u64) -> Result<(), BridgeError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.state.lock().expect("acp auth state");
                if let Some(detail) = &state.aborted {
                    return Err(aborted_error(detail));
                }
                if state.epoch != baseline {
                    return Ok(());
                }
            }
            notified.await;
        }
    }
}

fn aborted_error(detail: &str) -> BridgeError {
    BridgeError::Client {
        client: "acp",
        detail: format!("ACP agent authentication aborted: {detail}"),
    }
}

/// Parse the `initialize` result's `authMethods` into the neutral method list.
/// An absent `type` or `"agent"` is agent-type; `"terminal"` (and any unknown
/// future discriminator) is instruction-only and never invoked.
pub(crate) fn parse_auth_methods(raw: &[Value]) -> Vec<AuthMethod> {
    let mut methods = Vec::new();
    for value in raw {
        let Some(object) = value.as_object() else {
            continue;
        };
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let (Some(id), Some(name)) = (id, name) else {
            continue;
        };
        let kind = match object.get("type").and_then(Value::as_str) {
            None | Some("agent") => AuthMethodKind::Agent,
            Some("terminal") | Some(_) => AuthMethodKind::Terminal,
        };
        methods.push(AuthMethod {
            id: id.to_string(),
            name: name.to_string(),
            description: object
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.trim().is_empty())
                .map(str::to_string),
            kind,
        });
    }
    methods
}

/// Whether the agent advertises the `auth.status` capability.
pub(crate) fn auth_status_advertised(agent_capabilities: &Value) -> bool {
    agent_capabilities
        .get("auth")
        .and_then(|auth| auth.get("status"))
        .is_some_and(|status| status.is_object())
}

/// Whether an error is ACP's `auth_required` (`-32000` with the authentication
/// required message). The generic `-32000` error is also used by agents for
/// other failures, so the message discriminates.
pub(crate) fn is_auth_required_error(error: &AcpError) -> bool {
    let AcpError::Rpc {
        code: Some(-32000),
        detail,
        ..
    } = error
    else {
        return false;
    };
    let detail = detail.to_ascii_lowercase();
    detail.contains("authentication required")
        || detail.contains("auth required")
        || detail.contains("auth_required")
}

/// Whether a URL targets a loopback host that only a browser on the cola host
/// can reach (`localhost`, `127.0.0.1`, `::1`), including absolute-DNS
/// trailing-dot spellings such as `localhost.` and `127.0.0.1.`.
pub(crate) fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let host = match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.to_ascii_lowercase(),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Ipv6(address)) => address.to_string(),
        None => return false,
    };
    let host = host.trim_end_matches('.');
    host == "localhost" || host == "127.0.0.1" || host == "::1" || host.ends_with(".localhost")
}

/// Query `auth/status` when advertised. `true` means the agent reported
/// `unauthenticated`; a failed or unparseable read is not treated as a definite
/// answer (the operation itself will surface `auth_required` if needed).
pub(crate) async fn status_unauthenticated(process: &AcpProcess, timeout: Duration) -> bool {
    match process
        .request_with_timeout("auth/status", serde_json::json!({}), timeout)
        .await
    {
        Ok(value) => value.get("state").and_then(Value::as_str) == Some("unauthenticated"),
        Err(error) => {
            tracing::warn!("ACP auth/status failed: {error}");
            false
        }
    }
}

/// Register a pending auth surface for a directory-scoped operation and wait
/// until it is resolved.
pub(crate) async fn await_authentication(
    auth: &Arc<AcpAuth>,
    session_id: Option<&str>,
    directory: &str,
    origin_thread: Option<&crate::config::ThreadKey>,
    observed_epoch: u64,
) -> Result<(), BridgeError> {
    let Some(mut pending) = auth.register_at(
        session_id.unwrap_or(""),
        directory,
        origin_thread.cloned(),
        observed_epoch,
    )?
    else {
        return Ok(());
    };
    let result = auth.wait_resolved(pending.baseline()).await;
    if result.is_ok() {
        pending.disarm();
    }
    result
}

/// The connection pieces one authentication action needs.
pub(crate) struct AuthContext<'a> {
    pub(crate) process: &'a AcpProcess,
    pub(crate) host: &'a AcpHost,
    pub(crate) auth: &'a AcpAuth,
    pub(crate) origins: RequestOrigins,
    pub(crate) timeout: Duration,
}

/// Run `authenticate(methodId)` for one pending auth request. Returns
/// `Ok(None)` on success, or `Ok(Some(updated))` for a failure/fallback.
pub(crate) async fn authenticate_method(
    ctx: &AuthContext<'_>,
    request_id: &str,
    method_id: &str,
    directory: &str,
) -> Result<Option<AuthRequest>, BridgeError> {
    let process = ctx.process;
    let host = ctx.host;
    let auth = ctx.auth;
    let origins = ctx.origins.clone();
    let timeout = ctx.timeout;
    auth.validate_agent_method(request_id, method_id)?;
    let session_id = auth.session_id(request_id).unwrap_or_default();
    auth.begin_attempt(request_id, Some(method_id));
    let info = OriginInfo {
        session_id: (!session_id.is_empty()).then(|| session_id.clone()),
        directory: (!directory.is_empty()).then(|| directory.to_string()),
        auth_request_id: Some(request_id.to_string()),
    };
    let started = tokio::time::Instant::now();
    let result = match process
        .start_request_with_origin_info(
            "authenticate",
            serde_json::json!({ "methodId": method_id }),
            origins,
            info,
            timeout,
        )
        .await
    {
        Ok(mut request) => {
            let remaining = timeout.saturating_sub(started.elapsed());
            match request.wait_step(remaining).await {
                WaitStep::Finished(result) => result,
                WaitStep::TimedOut => {
                    let error = request.timeout_error(timeout);
                    if let Some(origin) = request.take_origin() {
                        auth.retain_request_origin(request_id, origin);
                    }
                    drop(request);
                    Err(error)
                }
            }
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(_) => {
            if auth.loopback_detected(request_id) {
                return Ok(auth.snapshot(request_id));
            }
            auth.resolve_all();
            Ok(None)
        }
        Err(AcpError::Timeout { .. }) => {
            host.cancel_auth_elicitations(request_id).await;
            Ok(auth.set_fallback(request_id, AuthFallback::Timeout))
        }
        Err(AcpError::Rpc { detail, .. }) => {
            host.cancel_auth_elicitations(request_id).await;
            if auth.loopback_detected(request_id) {
                return Ok(auth.snapshot(request_id));
            }
            Ok(auth.set_failure(request_id, detail))
        }
        Err(error @ (AcpError::ProcessExited { .. } | AcpError::NotRunning { .. })) => {
            host.cancel_auth_elicitations(request_id).await;
            Err(BridgeError::Client {
                client: "acp",
                detail: error.to_string(),
            })
        }
        Err(error) => {
            host.cancel_auth_elicitations(request_id).await;
            Ok(auth.set_failure(request_id, error.to_string()))
        }
    }
}

/// Retry a pending auth request. With a selected agent method, run
/// `authenticate` again: real success is [`AuthRetryOutcome::Resolved`], while
/// a loopback/timeout fallback or failure stays on the auth surface. An
/// agent-method card with nothing selected yet stays requiring a selection. A
/// terminal-only request has no agent method to invoke, so retry wakes its
/// pending operation to re-check host login ([`AuthRetryOutcome::Resumed`])
/// without calling `authenticate` or claiming success.
pub(crate) async fn retry_authentication(
    ctx: &AuthContext<'_>,
    request_id: &str,
    directory: &str,
) -> Result<AuthRetryOutcome, BridgeError> {
    let auth = ctx.auth;
    let Some(snapshot) = auth.snapshot(request_id) else {
        return Err(BridgeError::NotFound(format!(
            "ACP auth request `{request_id}` is not pending"
        )));
    };
    if let Some(method_id) = auth.selected_method(request_id) {
        return match authenticate_method(ctx, request_id, &method_id, directory).await? {
            None => Ok(AuthRetryOutcome::Resolved),
            Some(updated) => Ok(AuthRetryOutcome::Updated(Box::new(updated))),
        };
    }
    if snapshot
        .methods
        .iter()
        .any(|method| method.kind == AuthMethodKind::Agent)
    {
        return Ok(AuthRetryOutcome::Updated(Box::new(snapshot)));
    }
    auth.resolve_all();
    Ok(AuthRetryOutcome::Resumed)
}
