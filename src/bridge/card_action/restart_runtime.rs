//! `/restart-runtime`'s confirmation click (ADR-0128).
//!
//! The card's body is a snapshot; the click recounts before it acts. `取消`
//! answers with the cancelled card. `重启` acks with the progress card and
//! spawns the restart, because the Shared Service path waits up to 30 s — far
//! past the ack budget — and the ack is the one write Feishu keeps (a PATCH
//! issued inside the handler is undone by the ack, pitfall `card-repaints`).
//! The spawned task PATCHes the clicked card with the outcome.

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult};
use crate::feishu::card::restart::{RESTART_CANCEL_OP, build_cancelled_card, build_progress_card};

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    _deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        let handles = app.command_handles();
        let flow = handles.flow.clone();
        let kind = flow.backend.client_kind();
        if value.get("op").and_then(|v| v.as_str()) == Some(RESTART_CANCEL_OP) {
            return Some(CardActionResult {
                card: Some(build_cancelled_card(kind)),
                toast: None,
            });
        }
        // The confirmation's numbers are a snapshot; recount what is live now.
        let interruption = crate::bridge::restart::count(&flow).await;
        let lead = crate::bridge::restart::progress_lead(interruption);
        let clicked = value
            .get("open_message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        tokio::spawn(async move {
            crate::bridge::restart::perform(&flow, kind, &clicked).await;
        });
        Some(CardActionResult {
            card: Some(build_progress_card(kind, &lead)),
            toast: None,
        })
    })
}
