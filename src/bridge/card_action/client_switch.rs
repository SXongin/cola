//! `/client`'s busy-switch confirmation click (ADR-0145).
//!
//! `取消` answers with the cancelled card and changes nothing. `确认切换` acks
//! immediately with a progress card, then the spawned task takes the shared
//! [`RestartClaim`], revalidates the target against the config file under it,
//! writes only `bridge.default_client`, clears Pending Sessions, writes the
//! successor notice and invokes the restart action once. The clicked card is
//! PATCHed with the result only after the ack budget, because a PATCH issued
//! inside the handler is undone by the ack (pitfall `card-repaints`).

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::card_action::client_select::sync_selector_replay_card;
use crate::bridge::client_switch::{
    CLAIM_HELD_CARD_LEAD, DECLARATION_BUSY_TEXT, SwitchExecution, SwitchOrigin, already_active_text,
    execute_switch_under_claim, request_restart, switched_result_text,
};
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::restart::{
    CardClaim, CardDecisions, Decided, RestartClaim, SwitchClaim, card_outcome, claim_card_decision,
    mark_done, patch_after_ack,
};
use crate::feishu::card::client_switch::{
    CLIENT_SWITCH_CANCEL_OP, CLIENT_SWITCH_CONFIRM_OP, CLIENT_SWITCH_REPAIR_FILE_FIELD, build_cancelled_card,
    build_progress_card, build_result_card, display_target,
};

/// The action tag's target id, accepting the payload spellings a persisted or
/// hand-built callback might carry.
pub(crate) fn clicked_target(value: &serde_json::Value) -> String {
    for key in [
        "target_client",
        "target_id",
        "target",
        "client_id",
        "client",
        "id",
    ] {
        if let Some(id) = value
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
        {
            return id.to_string();
        }
    }
    String::new()
}

/// What a card that already decided answers: the same surface its decision
/// produced, with no second action.
fn decided_ack(target_id: &str, decided: Decided, outcome: Option<&str>) -> CardActionResult {
    let card = match decided {
        Decided::Cancelled => build_cancelled_card(target_id),
        Decided::Running => build_progress_card(target_id, CLAIM_HELD_CARD_LEAD),
        // A replay after the outcome landed acknowledges with the same result,
        // never a progress card that would overwrite it.
        Decided::Done => build_result_card(target_id, outcome.unwrap_or("Agent Client 切换已完成。")),
    };
    CardActionResult {
        card: Some(card),
        toast: None,
    }
}

/// Follow a settled confirmation surface into the selector record on the same
/// message id, so a late selector-card replay cannot resurrect old controls.
fn sync_selector_ack(decisions: &CardDecisions, message_id: &str, ack: CardActionResult) -> CardActionResult {
    if let Some(card) = ack.card.clone() {
        sync_selector_replay_card(decisions, message_id, card);
    }
    ack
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
        let clicked = value
            .get("open_message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let target_id = clicked_target(value);
        // Only a confirmation created for the busy text-command switch-back
        // recovery may repair the config file back to the running active
        // client; normal, selector, stale and older cards (missing the flag)
        // keep the running-active no-op check so a stale click never rewrites
        // a hand-edited file.
        let repair_file = value
            .get(CLIENT_SWITCH_REPAIR_FILE_FIELD)
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let origin = if repair_file {
            SwitchOrigin::Text
        } else {
            SwitchOrigin::Selector
        };
        let decisions = &app.restart_cards;

        match value.get("op").and_then(|v| v.as_str()).unwrap_or("") {
            CLIENT_SWITCH_CANCEL_OP => {
                // Cancel decides its own card and never takes the restart
                // claim. The atomic claim makes cancel/confirm on one card a
                // race with one winner: whoever records first is the decision.
                let decided = match claim_card_decision(decisions, &clicked, Decided::Cancelled) {
                    CardClaim::Claimed(decided) | CardClaim::Already(decided) => decided,
                };
                let ack = decided_ack(&target_id, decided, card_outcome(decisions, &clicked).as_deref());
                return Some(sync_selector_ack(decisions, &clicked, ack));
            }
            CLIENT_SWITCH_CONFIRM_OP => {}
            _ => return None,
        }

        // Reserve this card before anything that can wait; or accept the
        // decision already standing. Only the callback that inserts `Running`
        // owns the action; a concurrent confirm that finds an existing Running
        // (or any later decision) acks it and spawns nothing.
        let decided = match claim_card_decision(decisions, &clicked, Decided::Running) {
            CardClaim::Claimed(decided) => decided,
            CardClaim::Already(decided) => {
                let ack = decided_ack(&target_id, decided, card_outcome(decisions, &clicked).as_deref());
                return Some(sync_selector_ack(decisions, &clicked, ack));
            }
        };
        debug_assert_eq!(decided, Decided::Running);
        // Another restart/switch already holds the claim: answer now instead
        // of queuing a second one behind it.
        if flow
            .waits
            .restart_in_progress
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let ack = decided_ack(&target_id, Decided::Running, None);
            return Some(sync_selector_ack(decisions, &clicked, ack));
        }

        let progress_lead = format!(
            "正在切换到 Agent Client `{}` 并重启 cola，稍候…",
            display_target(&target_id)
        );
        let progress = build_progress_card(&target_id, &progress_lead);
        sync_selector_replay_card(decisions, &clicked, progress.clone());
        let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
        let decisions = Arc::clone(&app.restart_cards);
        let thread_key = thread_key_from_value(value);
        let target_for_task = target_id.clone();
        tokio::spawn(async move {
            let claim = match RestartClaim::take_for_switch(&flow).await {
                SwitchClaim::Claimed(claim) => claim,
                SwitchClaim::Held => {
                    let card = build_progress_card(&target_for_task, CLAIM_HELD_CARD_LEAD);
                    sync_selector_replay_card(decisions.as_ref(), &clicked, card.clone());
                    patch_after_ack(&flow, &clicked, &card, patch_after).await;
                    return;
                }
                SwitchClaim::DeclarationsBusy => {
                    let card = build_result_card(&target_for_task, DECLARATION_BUSY_TEXT);
                    sync_selector_replay_card(decisions.as_ref(), &clicked, card.clone());
                    patch_after_ack(&flow, &clicked, &card, patch_after).await;
                    mark_done(&decisions, &clicked, DECLARATION_BUSY_TEXT);
                    return;
                }
            };
            let execution =
                execute_switch_under_claim(&handles, &thread_key, &clicked, &target_for_task, origin).await;
            let text = match execution {
                SwitchExecution::Switched {
                    target_id,
                    kind,
                    hints,
                } => match request_restart(&handles).await {
                    Ok(()) => switched_result_text(&target_id, kind, &hints),
                    Err(error) => error,
                },
                SwitchExecution::AlreadyActive { target_id, kind } => already_active_text(&target_id, kind),
                SwitchExecution::Failed(failure) => failure.message(),
            };
            // Release admission as soon as the switch/restart work is done;
            // only the card write waits for the ack budget.
            drop(claim);
            let card = build_result_card(&target_for_task, &text);
            sync_selector_replay_card(decisions.as_ref(), &clicked, card.clone());
            patch_after_ack(&flow, &clicked, &card, patch_after).await;
            // Recorded even when the write failed: a replay's ack re-writes
            // the result, the one channel that cannot be lost.
            mark_done(&decisions, &clicked, &text);
        });
        Some(CardActionResult {
            card: Some(progress),
            toast: None,
        })
    })
}
