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
use crate::bridge::restart::{Decided, RestartClaim, card_decision, card_outcome, decide_card};
use crate::feishu::card::restart::{RESTART_CANCEL_OP, build_cancelled_card, build_progress_card};

/// The ack of a click whose restart has just been spawned. The confirmation
/// card already carried the counts; the outcome replaces this card later.
const PROGRESS_LEAD: &str = "正在重启 runtime…";

/// What a card that already decided answers: the same surface its decision
/// produced, with no second action.
fn decided_ack(kind: crate::config::ClientKind, decided: Decided, outcome: Option<&str>) -> CardActionResult {
    let card = match decided {
        Decided::Cancelled => build_cancelled_card(kind),
        Decided::Running => build_progress_card(kind, "已经在重启 runtime 了，稍候…"),
        // A replayed callback after the outcome landed acknowledges with the
        // same result, never a progress card that would overwrite it.
        Decided::Done => {
            crate::feishu::card::restart::build_result_card(kind, outcome.unwrap_or("重启已完成。"))
        }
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
            let outcome = card_outcome(decisions, &clicked);
            return Some(decided_ack(kind, decided, outcome.as_deref()));
        }

        if value.get("op").and_then(|v| v.as_str()) == Some(RESTART_CANCEL_OP) {
            // Cancel decides its OWN card and never takes the restart claim, so
            // it cannot make another card's confirm look like a second restart.
            // The compare-and-set makes cancel/confirm on one card a race with
            // one winner: whoever records first is the decision.
            let decided = decide_card(decisions, &clicked, Decided::Cancelled).unwrap_or(Decided::Cancelled);
            return Some(decided_ack(
                kind,
                decided,
                card_outcome(decisions, &clicked).as_deref(),
            ));
        }

        // Reserve this card before anything that can wait. The claim and the
        // restart run in the spawned task, so the callback always acks inside
        // Feishu's budget even when an in-flight submission makes the claim
        // queue (ADR-0128).
        let decided = decide_card(decisions, &clicked, Decided::Running).unwrap_or(Decided::Running);
        if decided != Decided::Running {
            return Some(decided_ack(
                kind,
                decided,
                card_outcome(decisions, &clicked).as_deref(),
            ));
        }
        // Another restart already holds the claim: answer now instead of queuing
        // a second one behind it. (A claim that frees in the instant between this
        // read and the spawn below is that restart finishing, not this click.)
        if flow
            .waits
            .restart_in_progress
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Some(decided_ack(kind, Decided::Running, None));
        }
        let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
        let decisions = std::sync::Arc::clone(&app.restart_cards);
        tokio::spawn(async move {
            let Some(claim) = RestartClaim::take(&flow).await else {
                // Another card's restart holds the claim; this card closes with
                // that answer, written after the ack like every other patch.
                let card = build_progress_card(kind, "已经在重启 runtime 了，稍候…");
                crate::bridge::restart::patch_after_ack(&flow, &clicked, &card, patch_after).await;
                return;
            };
            // The confirmation's counts were a snapshot: the work may have
            // finished while the card waited. Recount under the claim and say
            // so before the outcome (issue #965's acceptance). A claim that
            // timed out left a submission it could not see finish, so the world
            // is never called idle then — the restart still runs.
            let mut interruption = crate::bridge::restart::count(&flow).await;
            if claim.unsettled() {
                interruption.submitting = interruption.submitting.max(1);
            }
            if interruption.is_empty() {
                let card = build_progress_card(kind, "已无进行中的回合，正在重启…");
                crate::bridge::restart::patch_after_ack(&flow, &clicked, &card, patch_after).await;
            }
            crate::bridge::restart::perform(
                &flow,
                kind,
                &clicked,
                Some(patch_after),
                Some(claim),
                Some(&decisions),
            )
            .await;
        });
        Some(CardActionResult {
            card: Some(build_progress_card(kind, PROGRESS_LEAD)),
            toast: None,
        })
    })
}
