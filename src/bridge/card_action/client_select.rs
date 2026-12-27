//! Bare `/client`'s selector-card click (ADR-0145): runs the same shared
//! switch flow as `/client <id>` — idle switches immediately, busy patches
//! the shared confirmation card after the ack budget, and invalid/current
//! targets refuse without mutation. Selector decisions use a prefixed key so
//! they cannot collide with the confirmation card's own decision record on
//! the same message id.

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::card_action::client_switch::clicked_target;
use crate::bridge::client_switch::{
    CLAIM_HELD_CARD_LEAD, SwitchExecution, SwitchOrigin, SwitchPlan, already_active_text,
    execute_switch_under_claim, plan_switch, request_restart, selector_cards_for, switched_result_text,
};
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::CommandHandles;
use crate::bridge::restart::{
    CardClaim, CardDecisions, Decided, card_decision, card_outcome, card_replay_card, claim_card_decision,
    mark_done_with_card, patch_after_ack, set_replay_card,
};
use crate::config::ThreadKey;
use crate::feishu::card::client_switch::{
    CLIENT_SELECT_PAGE_OP, build_confirm_card, build_progress_card, build_result_card,
    build_selector_notice_card,
};

const SELECTOR_PROGRESS_LEAD: &str = "正在切换到 Agent Client，稍候…";
const SELECTOR_ALREADY_LEAD: &str = "已经在处理这个 Agent Client 切换了，稍候…";
const SELECTOR_CONFIRM_DONE: &str = "已发出 Agent Client 切换确认。";

fn selector_decision_key(message_id: &str) -> String {
    format!("client_select:{message_id}")
}

/// Keep the selector record's replay surface in step with a plain confirmation
/// card settling on the same message id (progress, cancelled, or result).
pub(crate) fn sync_selector_replay_card(
    decisions: &CardDecisions,
    message_id: &str,
    card: serde_json::Value,
) {
    set_replay_card(decisions, &selector_decision_key(message_id), card);
}

fn decided_ack(
    decisions: &CardDecisions,
    key: &str,
    value: &serde_json::Value,
    decided: Decided,
) -> CardActionResult {
    if decided == Decided::Running {
        let card = card_replay_card(decisions, key)
            .unwrap_or_else(|| build_progress_card(&clicked_target(value), SELECTOR_ALREADY_LEAD));
        return CardActionResult {
            card: Some(card),
            toast: None,
        };
    }
    let target_id = clicked_target(value);
    let card = card_replay_card(decisions, key).unwrap_or_else(|| {
        let outcome = card_outcome(decisions, key);
        build_result_card(
            &target_id,
            outcome.as_deref().unwrap_or("Agent Client 切换已完成。"),
        )
    });
    CardActionResult {
        card: Some(card),
        toast: None,
    }
}

async fn plan_and_execute(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    clicked: &str,
    target_id: &str,
) -> (serde_json::Value, String) {
    match plan_switch(handles, target_id, SwitchOrigin::Selector).await {
        SwitchPlan::Refused(text) => (build_result_card(target_id, &text), text),
        SwitchPlan::AlreadyActive { target_id, kind } => {
            let text = already_active_text(&target_id, kind);
            (build_result_card(&target_id, &text), text)
        }
        SwitchPlan::ClaimHeld => (
            build_progress_card(target_id, CLAIM_HELD_CARD_LEAD),
            CLAIM_HELD_CARD_LEAD.to_string(),
        ),
        SwitchPlan::NeedsConfirm {
            target_id,
            kind,
            interruption,
            ..
        } => (
            build_confirm_card(&target_id, kind, &interruption, thread_key, false),
            SELECTOR_CONFIRM_DONE.to_string(),
        ),
        SwitchPlan::Ready { target_id, claim } => {
            let execution =
                execute_switch_under_claim(handles, thread_key, clicked, &target_id, SwitchOrigin::Selector)
                    .await;
            let text = match execution {
                SwitchExecution::Switched {
                    target_id,
                    kind,
                    hints,
                } => match request_restart(handles).await {
                    Ok(()) => switched_result_text(&target_id, kind, &hints),
                    Err(error) => error,
                },
                SwitchExecution::AlreadyActive { target_id, kind } => already_active_text(&target_id, kind),
                SwitchExecution::Failed(failure) => failure.message(),
            };
            drop(claim);
            (build_result_card(&target_id, &text), text)
        }
    }
}

/// Ack a pager click immediately with a buttonless loading card, rebuild the
/// requested page off the callback path, and PATCH it after the ack budget.
/// The callback itself reads no config and renders no page, so a large valid
/// config cannot spend Feishu's ack budget before the ack lands.
fn spawn_page_patch(
    app: &Arc<App>,
    value: &serde_json::Value,
    page: usize,
    callback_started: Instant,
) -> CardActionResult {
    let clicked = value
        .get("open_message_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let key = selector_decision_key(&clicked);
    let handles = app.command_handles();
    let flow = handles.flow.clone();
    let thread_key = thread_key_from_value(value);
    let decisions = Arc::clone(&app.restart_cards);
    let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
    tokio::spawn(async move {
        let card = match selector_cards_for(&handles, &thread_key) {
            Ok(mut cards) => {
                let page = page.clamp(1, cards.len());
                cards.remove(page - 1)
            }
            Err(text) => build_selector_notice_card(&text),
        };
        if patch_after > Instant::now() {
            tokio::time::sleep_until(patch_after).await;
        }
        // A selector decision that started while the page rebuilt owns the
        // surface; never overwrite its progress/result with a fresh page.
        if card_decision(&decisions, &key).is_some() {
            return;
        }
        patch_after_ack(&flow, &clicked, &card, patch_after).await;
    });
    CardActionResult {
        card: Some(build_selector_notice_card(&format!("⏳ 正在加载第 {page} 页…"))),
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
        let clicked = value
            .get("open_message_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let key = selector_decision_key(&clicked);
        let decisions = &app.restart_cards;
        if let Some(decided) = card_decision(decisions, &key) {
            return Some(decided_ack(decisions, &key, value, decided));
        }
        if value.get("op").and_then(|v| v.as_str()) == Some(CLIENT_SELECT_PAGE_OP) {
            let page = value.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize;
            let ack = spawn_page_patch(app, value, page, callback_started);
            if let Some(decided) = card_decision(decisions, &key) {
                return Some(decided_ack(decisions, &key, value, decided));
            }
            return Some(ack);
        }
        let handles = app.command_handles();
        let flow = handles.flow.clone();
        if let CardClaim::Already(decided) = claim_card_decision(decisions, &key, Decided::Running) {
            return Some(decided_ack(decisions, &key, value, decided));
        }
        let target_id = clicked_target(value);
        // Remember the target on the Running surface so a pager callback (which
        // carries no target id) cannot replace it with a `?` title.
        let running_replay = build_progress_card(&target_id, SELECTOR_ALREADY_LEAD);
        sync_selector_replay_card(decisions, &clicked, running_replay);
        let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
        let decisions = Arc::clone(&app.restart_cards);
        let thread_key = thread_key_from_value(value);
        let target_for_task = target_id.clone();
        tokio::spawn(async move {
            let (card, outcome) = plan_and_execute(&handles, &thread_key, &clicked, &target_for_task).await;
            // Store the planned surface (confirmation controls or result)
            // before the post-ack PATCH: a replay arriving while that PATCH is
            // in flight must acknowledge the same card being written, never
            // the earlier buttonless progress card that would overwrite the
            // controls once its ack lands.
            sync_selector_replay_card(&decisions, &clicked, card.clone());
            patch_after_ack(&flow, &clicked, &card, patch_after).await;
            mark_done_with_card(&decisions, &key, &outcome, Some(card));
        });
        Some(CardActionResult {
            card: Some(build_progress_card(&target_id, SELECTOR_PROGRESS_LEAD)),
            toast: None,
        })
    })
}
