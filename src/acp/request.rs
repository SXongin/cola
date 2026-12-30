//! Classified ACP request admission and wait handling, including permission
//! cancellation-window completion.

use std::time::Duration;

use serde_json::Value;

use super::error::AcpError;
use super::host::AcpHost;
use super::transport::{AcpProcess, RequestOrigins, WaitStep};

pub(crate) enum RpcFailure {
    /// The request was refused before it entered the outgoing queue.
    NotSent(AcpError),
    /// The request may have reached the agent before the error or timeout.
    Ambiguous(AcpError),
}

/// Send a classified request while attributing it to the Session that
/// initiated it, so a request-scoped elicitation tied to this request id routes
/// back to that Chat.
pub(crate) async fn request_classified_with_origin(
    process: &AcpProcess,
    method: &str,
    params: Value,
    origins: RequestOrigins,
    session_id: &str,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    request_classified_inner(
        process,
        method,
        params,
        None,
        Some((origins, session_id.to_string())),
        timeout,
    )
    .await
}

pub(crate) async fn request_classified_after_permissions_with_origin(
    process: &AcpProcess,
    method: &str,
    params: Value,
    permissions_session: &str,
    origins: RequestOrigins,
    session_id: &str,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    request_classified_inner(
        process,
        method,
        params,
        Some(permissions_session),
        Some((origins, session_id.to_string())),
        timeout,
    )
    .await
}

async fn request_classified_inner(
    process: &AcpProcess,
    method: &str,
    params: Value,
    permissions_session: Option<&str>,
    origin: Option<(RequestOrigins, String)>,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    let started = tokio::time::Instant::now();
    let queued = match (permissions_session, origin) {
        (Some(session), Some((origins, session_id))) => {
            process
                .start_request_after_permissions_with_origin(
                    method,
                    params,
                    session,
                    origins,
                    &session_id,
                    timeout,
                )
                .await
        }
        (Some(session), None) => {
            process
                .start_request_after_permissions(method, params, session, timeout)
                .await
        }
        (None, Some((origins, session_id))) => {
            process
                .start_request_with_origin(method, params, origins, &session_id, timeout)
                .await
        }
        (None, None) => process.start_request(method, params, timeout).await,
    };
    let mut request = match queued {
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

pub(crate) async fn finish_cancellation_window_after_control(host: &AcpHost, session_id: &str) {
    if let Err(error) = host.finish_cancellation_window(session_id).await {
        tracing::warn!(
            session = %session_id,
            "ACP permission cancellation cleanup after control failed: {error}"
        );
    }
}
