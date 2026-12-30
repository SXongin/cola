//! Classified ACP request admission and wait handling, including permission
//! cancellation-window completion.

use std::time::Duration;

use serde_json::Value;

use super::error::AcpError;
use super::host::AcpHost;
use super::transport::{AcpProcess, WaitStep};
use crate::error::Result as BridgeResult;

pub(crate) enum RpcFailure {
    /// The request was refused before it entered the outgoing queue.
    NotSent(AcpError),
    /// The request may have reached the agent before the error or timeout.
    Ambiguous(AcpError),
}

pub(crate) async fn request_classified(
    process: &AcpProcess,
    method: &str,
    params: Value,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    request_classified_inner(process, method, params, None, timeout).await
}

pub(crate) async fn request_classified_after_permissions(
    process: &AcpProcess,
    method: &str,
    params: Value,
    permissions_session: &str,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    request_classified_inner(process, method, params, Some(permissions_session), timeout).await
}

pub(crate) async fn request_classified_inner(
    process: &AcpProcess,
    method: &str,
    params: Value,
    permissions_session: Option<&str>,
    timeout: Duration,
) -> std::result::Result<Value, RpcFailure> {
    let started = tokio::time::Instant::now();
    let queued = match permissions_session {
        Some(session) => {
            process
                .start_request_after_permissions(method, params, session, timeout)
                .await
        }
        None => process.start_request(method, params, timeout).await,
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

pub(crate) async fn finish_cancellation_window_result<T>(
    host: &AcpHost,
    session_id: &str,
    result: BridgeResult<T>,
) -> BridgeResult<T> {
    let finished = host.finish_cancellation_window(session_id).await;
    match result {
        Err(error) => Err(error),
        Ok(value) => finished.map(|_| value),
    }
}
