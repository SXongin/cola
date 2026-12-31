//! The ACP prompt waiter: settles one `session/prompt` Turn, cancels and times
//! out it, and pauses for agent authentication before retrying the pending
//! prompt (ticket #1598).

use std::sync::Arc;

use serde_json::{Value, json};

use crate::backend::MessageError;

use super::auth::{self, AcpAuth, PendingAuth};
use super::error::{AcpError, Result};
use super::host::AcpHost;
use super::request::finish_cancellation_window_after_control;
use super::session::{AcpSessionStore, PromptTimeoutOutcome};
use super::timeouts::AcpTimeouts;
use super::transport::{AcpProcess, AcpRequest, RequestOrigins, WaitStep};

pub(crate) struct PromptStart {
    pub(crate) store: Arc<AcpSessionStore>,
    pub(crate) session_lock: Arc<tokio::sync::Mutex<()>>,
    pub(crate) session: String,
    pub(crate) generation: u64,
    pub(crate) turn_id: u64,
    pub(crate) wire_session_id: String,
    pub(crate) params: Value,
    pub(crate) origins: RequestOrigins,
    pub(crate) process: Arc<AcpProcess>,
    pub(crate) host: Arc<AcpHost>,
    pub(crate) auth: Arc<AcpAuth>,
    pub(crate) directory: String,
    pub(crate) timeouts: AcpTimeouts,
    pub(crate) cancel_rx: tokio::sync::watch::Receiver<bool>,
}

pub(crate) fn spawn_waiter(start: PromptStart, pending: AcpRequest, request_epoch: u64) {
    let waiter = PromptWaiter::new(start, pending, request_epoch);
    tokio::spawn(waiter.run());
}

/// Spawn a prompt that first waits for an already-registered authentication
/// request (the agent's advertised `auth/status` was unauthenticated).
pub(crate) fn spawn_after_auth(start: PromptStart, pending: PendingAuth) {
    tokio::spawn(async move {
        let mut cancel_rx = start.cancel_rx.clone();
        match wait_auth_or_cancel(&start.auth, pending.baseline(), &mut cancel_rx).await {
            AuthWait::Resolved => {
                drop(pending);
            }
            AuthWait::Cancelled => {
                drop(pending);
                let _operation = start.session_lock.lock().await;
                start
                    .store
                    .settle_cancelled_prompt(&start.session, start.generation, start.turn_id);
                return;
            }
            AuthWait::Failed(error) => {
                drop(pending);
                let _operation = start.session_lock.lock().await;
                start.store.fail_prompt(
                    &start.session,
                    start.generation,
                    start.turn_id,
                    MessageError::unclassified(error.to_string()),
                );
                return;
            }
        }
        let request_epoch = start.auth.epoch();
        let pending = match start
            .process
            .start_request_with_origin(
                "session/prompt",
                start.params.clone(),
                Arc::clone(&start.origins),
                &start.session,
                start.timeouts.request,
            )
            .await
        {
            Ok(pending) => pending,
            Err(error) => {
                let _operation = start.session_lock.lock().await;
                start.store.fail_prompt(
                    &start.session,
                    start.generation,
                    start.turn_id,
                    MessageError::unclassified(AcpClientError(error).to_string()),
                );
                return;
            }
        };
        PromptWaiter::new(start, pending, request_epoch).run().await;
    });
}

struct AcpClientError(AcpError);
impl std::fmt::Display for AcpClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "acp error: {}", self.0)
    }
}

enum AuthWait {
    Resolved,
    Cancelled,
    Failed(crate::error::BridgeError),
}

async fn wait_auth_or_cancel(
    auth: &AcpAuth,
    baseline: u64,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> AuthWait {
    let resolved = auth.wait_resolved(baseline);
    tokio::pin!(resolved);
    loop {
        tokio::select! {
            biased;
            changed = cancel_rx.changed() => match changed {
                Ok(()) if *cancel_rx.borrow() => return AuthWait::Cancelled,
                Ok(()) => continue,
                Err(_) => {}
            },
            result = &mut resolved => return match result {
                Ok(()) => AuthWait::Resolved,
                Err(error) => AuthWait::Failed(error),
            },
        }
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
    params: Value,
    origins: RequestOrigins,
    process: Arc<AcpProcess>,
    host: Arc<AcpHost>,
    auth: Arc<AcpAuth>,
    directory: String,
    timeouts: AcpTimeouts,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
    request_epoch: u64,
}

impl PromptWaiter {
    fn new(start: PromptStart, pending: AcpRequest, request_epoch: u64) -> Self {
        Self {
            pending,
            store: start.store,
            session_lock: start.session_lock,
            session: start.session,
            generation: start.generation,
            turn_id: start.turn_id,
            wire_session_id: start.wire_session_id,
            params: start.params,
            origins: start.origins,
            process: start.process,
            host: start.host,
            auth: start.auth,
            directory: start.directory,
            timeouts: start.timeouts,
            cancel_rx: start.cancel_rx,
            request_epoch,
        }
    }

    async fn run(mut self) {
        let mut deadline = tokio::time::Instant::now() + self.timeouts.prompt;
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
                WaitStep::Finished(Ok(value)) => {
                    self.finish(Ok(value)).await;
                    return;
                }
                WaitStep::Finished(Err(error)) if auth::is_auth_required_error(&error) => {
                    if !self.handle_auth_required(self.request_epoch).await {
                        return;
                    }
                    deadline = tokio::time::Instant::now() + self.timeouts.prompt;
                }
                WaitStep::Finished(Err(error)) => {
                    self.finish(Err(error)).await;
                    return;
                }
                WaitStep::TimedOut => {
                    self.timeout().await;
                    return;
                }
            }
        }
    }

    /// The agent answered `auth_required`: register a pending auth surface,
    /// wait for a successful authentication (cancellation-aware), then resend
    /// the same prompt request. Returns `true` when a new pending request is
    /// in flight; `false` when the turn was settled (cancelled, aborted or
    /// request-start failure).
    async fn handle_auth_required(&mut self, observed_epoch: u64) -> bool {
        let pending = match self
            .auth
            .register_at(&self.session, &self.directory, None, observed_epoch)
        {
            Ok(pending) => pending,
            Err(error) => {
                let _operation = self.session_lock.lock().await;
                self.store.fail_prompt(
                    &self.session,
                    self.generation,
                    self.turn_id,
                    MessageError::unclassified(error.to_string()),
                );
                return false;
            }
        };
        let baseline = pending
            .as_ref()
            .map_or(observed_epoch, |pending| pending.baseline());
        match wait_auth_or_cancel(&self.auth, baseline, &mut self.cancel_rx).await {
            AuthWait::Resolved => {
                drop(pending);
            }
            AuthWait::Cancelled => {
                drop(pending);
                let _operation = self.session_lock.lock().await;
                self.store
                    .settle_cancelled_prompt(&self.session, self.generation, self.turn_id);
                return false;
            }
            AuthWait::Failed(error) => {
                drop(pending);
                let _operation = self.session_lock.lock().await;
                self.store.fail_prompt(
                    &self.session,
                    self.generation,
                    self.turn_id,
                    MessageError::unclassified(error.to_string()),
                );
                return false;
            }
        }
        let request_epoch = self.auth.epoch();
        match self
            .process
            .start_request_with_origin(
                "session/prompt",
                self.params.clone(),
                Arc::clone(&self.origins),
                &self.session,
                self.timeouts.request,
            )
            .await
        {
            Ok(pending) => {
                self.pending = pending;
                self.request_epoch = request_epoch;
                true
            }
            Err(error) => {
                let _operation = self.session_lock.lock().await;
                self.store.fail_prompt(
                    &self.session,
                    self.generation,
                    self.turn_id,
                    MessageError::unclassified(AcpClientError(error).to_string()),
                );
                false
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
        let _window = host.begin_cancellation_window_guard(&session);
        let permissions_cancelled = match host.cancel_session_permissions(&session).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(
                    session = %session,
                    "ACP timed-out prompt permission cancel failed: {error}"
                );
                false
            }
        };
        if let Err(error) = host.cancel_session_elicitations(&session).await {
            tracing::warn!(
                session = %session,
                "ACP timed-out prompt elicitation cancel failed: {error}"
            );
        }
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
                    .notify_after_permissions(
                        "session/cancel",
                        json!({ "sessionId": &wire_session_id }),
                        &wire_session_id,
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
        finish_cancellation_window_after_control(&host, &session).await;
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
