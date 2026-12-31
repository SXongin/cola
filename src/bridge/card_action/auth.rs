//! The `auth` click's adapter: the auth flow owns the body.

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::App;

/// An authentication card click. The body stays in the auth request flow, so
/// the dispatch and the flow cannot drift.
pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        app.auth
            .handle_auth_action(&app.flow_handles(), value, deadline)
            .await
    })
}
