//! `/restart-runtime`'s confirmation click (ADR-0128).
//!
//! The card's body is a snapshot; the click recounts under a [`RestartClaim`]
//! before it acts. `取消` answers with the cancelled card. `重启` acks with the
//! progress card and spawns the restart — the Shared Service wait is up to 30 s,
//! far past the ack budget — and the spawned task PATCHes the clicked card with
//! the outcome only after that budget has passed, because a PATCH issued inside
//! the handler is undone by the ack (pitfall `card-repaints`).
//!
//! Both buttons are one card with one decision: the card's message id records
//! `Cancelled` or `Running` for ten minutes, so a replayed callback cannot
//! reverse or repeat the click — including a replay that arrives after the
//! restart finished but before its outcome replaced the buttons.

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult};
use crate::bridge::restart::{Decided, RestartClaim, card_decision, decide_card};
use crate::feishu::card::restart::{RESTART_CANCEL_OP, build_cancelled_card, build_progress_card};

/// What a card that already decided answers: the same surface its decision
/// produced, with no second action.
fn decided_ack(kind: crate::config::ClientKind, decided: Decided) -> CardActionResult {
    let card = match decided {
        Decided::Cancelled => build_cancelled_card(kind),
        Decided::Running => build_progress_card(kind, "已经在重启 runtime 了，稍候…"),
    };
    CardActionResult {
        card: Some(card),
        toast: None,
    }
}

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    _deadline: Instant,
    callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        let handles = app.command_handles();
        let flow = handles.flow.clone();
        let kind = flow.backend.client_kind();
        let clicked = value
            .get("open_message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let decisions = &app.restart_cards;

        // A card that already decided is terminal, whatever arrives now.
        if let Some(decided) = card_decision(decisions, &clicked) {
            return Some(decided_ack(kind, decided));
        }

        if value.get("op").and_then(|v| v.as_str()) == Some(RESTART_CANCEL_OP) {
            // Cancel decides its OWN card and never takes the restart claim, so
            // it cannot make another card's confirm look like a second restart.
            // The compare-and-set makes cancel/confirm on one card a race with
            // one winner: whoever records first is the decision.
            let decided = decide_card(decisions, &clicked, Decided::Cancelled).unwrap_or(Decided::Cancelled);
            return Some(decided_ack(kind, decided));
        }

        // One restart at a time: a replayed callback (Feishu does not dedupe
        // these) or a second card finds the claim taken and changes nothing.
        let Some(claim) = RestartClaim::take(&flow).await else {
            // Another card's restart holds the claim. Close this card as well,
            // so its own redelivery after that restart finishes starts nothing.
            let decided = decide_card(decisions, &clicked, Decided::Running).unwrap_or(Decided::Running);
            return Some(decided_ack(kind, decided));
        };
        // The claim is the ordering point: a cancel may have decided this card
        // while the claim was being taken. Record the decision here and stand
        // down unless it is this click's.
        let decided = decide_card(decisions, &clicked, Decided::Running).unwrap_or(Decided::Running);
        if decided != Decided::Running {
            drop(claim);
            return Some(decided_ack(kind, decided));
        }
        // The confirmation's numbers were a snapshot; recount under the claim,
        // so the ack states what this restart actually takes.
        let interruption = crate::bridge::restart::count(&flow).await;
        let lead = crate::bridge::restart::progress_lead(interruption);
        // The clicked card is PATCHed only once the click's ack has certainly
        // landed: a write before that is restored over by the ack (pitfall
        // `card-repaints`). The restart itself starts now — the claim is held
        // only while the runtime is actually restarting.
        let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
        tokio::spawn(async move {
            crate::bridge::restart::perform(&flow, kind, &clicked, Some(patch_after), Some(claim)).await;
        });
        Some(CardActionResult {
            card: Some(build_progress_card(kind, &lead)),
            toast: None,
        })
    })
}
