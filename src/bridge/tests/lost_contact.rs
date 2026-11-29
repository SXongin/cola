//! The Lost contact ending (ADR-0120, ticket #1242): cola's own failure to
//! observe a run, not the Turn's. It ends 「📡 已失去联系」 — grey, no failure
//! line, no completion notice — with one 「▶️ 继续」 button, and that click's
//! own read decides: a run that turns out to still be alive is re-attached, never
//! prompted.
//!
//! These tests drive the real Turn drain and the real click seam against the
//! scripted Backend and assert the external facts only: the rendered card, its
//! button payload, the notice, the Backend calls.

use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::backend::types::SessionStatus;
use crate::backend::{SessionTranscript, ToolStatus};
use crate::bridge::test_support::*;
use crate::bridge::turn::{PromptContext, Turn};
use crate::feishu::card::CardState;

use super::drain::{
    ctx, scripted_app, spawn_turn, tool_assistant, user, wait_for_card_header, wait_for_card_text,
};

/// The submitted message: the id cola chose, so the accumulator captures its
/// server time as the Turn anchor and the Continue button carries it.
const ANCHOR: &str = "msg_cola_anchor";

/// The live run the drain loses sight of: the anchor user message and a
/// `bash` call still `⏳` — a run cola believes is working until its reads stop
/// answering.
fn live_window() -> SessionTranscript {
    SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        tool_assistant(2_000, ToolStatus::Running, ""),
    ])
}

/// The turn under test as a GROUP turn with a requester, so a Completion Notice
/// would be sent if the ending announced one — which is what makes "no notice"
/// an assertion rather than a default.
fn group_ctx() -> PromptContext {
    let mut context = ctx("ses_test", "跑一下 CI");
    context.is_group = true;
    context.requester_open_id = Some(TEST_HOST.to_string());
    context
}

/// The card's Continue button, or a panic naming what the card actually says.
fn continue_button(card: &serde_json::Value) -> serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["action"] == "continue")
        .unwrap_or_else(|| panic!("the card must offer Continue: {card}"))["value"]
        .clone()
}

/// The acceptance criterion: a follow that loses BOTH reads past the grace
/// stamps 「📡 已失去联系」 with exactly one 「▶️ 继续」 button and sends no
/// completion notice. The card must not read as a Turn failure: no `**错误**`
/// line, and its state is Lost contact, never Error.
#[tokio::test]
async fn a_lost_contact_ending_offers_one_continue_and_sends_no_notice() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) = scripted_app(vec![live_window()], Some(SessionStatus::Busy)).await;
    app.turn_follow_grace_ms.store(120, Ordering::Relaxed);

    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_text(&platform, "⏳ bash").await;

    // Both legs stop answering: the status read fails and every transcript
    // read hangs, so no tick is a full read pair.
    backend.session_status_fails.store(true, Ordering::SeqCst);
    backend.hang_transcript_reads(100);

    wait_for_card_header(&platform, "已失去联系").await;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the lost-contact grace must end the turn")
        .unwrap()
        .unwrap();

    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::LostContact),
        "cola's blindness is its own ending, not the Turn's failure"
    );
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "📡 已失去联系");
    assert!(
        !card_text(&card).contains("**错误**"),
        "lost contact records no failure line: {card}"
    );
    let buttons = card_buttons(&card);
    assert_eq!(buttons.len(), 1, "exactly one recovery action: {card}");
    assert_eq!(buttons[0]["text"]["content"].as_str().unwrap(), "▶️ 继续");
    let value = &buttons[0]["value"];
    assert_eq!(value["action"], "continue");
    assert_eq!(value["session_id"], "ses_test");
    assert_eq!(
        value_keys(value),
        ["action", "anchor", "directory", "session_id"],
        "the Continue payload is the same one an Error card carries: {value}"
    );
    assert_eq!(value["anchor"]["message_id"], ANCHOR);
    assert_eq!(value["anchor"]["created_ms"], 1_000);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        platform.completion_notices().await.is_empty(),
        "lost contact is silent, never a completion: {:?}",
        platform.completion_notices().await
    );
}

/// The acceptance criterion's second half (spec #1237 AC5): clicking 继续 on a
/// Lost contact card while the session reads live re-attaches — no prompt is
/// submitted, and the card leaves its ending.
#[tokio::test]
async fn continue_on_a_live_session_reattaches_a_lost_contact_card() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) = scripted_app(vec![live_window()], Some(SessionStatus::Busy)).await;
    app.turn_follow_grace_ms.store(120, Ordering::Relaxed);

    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_text(&platform, "⏳ bash").await;
    backend.session_status_fails.store(true, Ordering::SeqCst);
    backend.hang_transcript_reads(100);
    wait_for_card_header(&platform, "已失去联系").await;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the lost-contact grace must end the turn")
        .unwrap()
        .unwrap();

    let card = platform.updated_cards().await.last().cloned().unwrap();
    let value = continue_button(&card);
    let prompt_calls = backend.prompt_calls.clone();

    // The Backend answers again and the run is still alive: the click must
    // re-attach it instead of submitting anything.
    backend.hang_transcript_reads(0);
    backend.session_status_fails.store(false, Ordering::SeqCst);
    let result = app
        .host_action_on_message(value, "msg_reply")
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("已重新接入运行"));

    wait_for_card_update(
        &platform,
        "the re-attached lost-contact card",
        CardUpdates::Latest,
        |card| !card_header(card).contains("已失去联系"),
    )
    .await;
    let live = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_header(&live).contains("bash"),
        "the card follows its still-running tool again: {live}"
    );
    assert_ne!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::LostContact),
        "the card leaves its ending on a re-attach"
    );
    assert_eq!(
        prompt_calls.lock().await.len(),
        1,
        "a live run must never be prompted: {:?}",
        prompt_calls.lock().await
    );
}

/// A card whose anchor is older than the Session's newest user message is
/// refused exactly like an Error card's: the session moved on, so the click
/// submits nothing, returns the stale toast, and the card loses its button while
/// keeping its own ending.
#[tokio::test]
async fn a_stale_lost_contact_card_is_refused_and_keeps_its_ending() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) = scripted_app(vec![live_window()], Some(SessionStatus::Busy)).await;
    app.turn_follow_grace_ms.store(120, Ordering::Relaxed);

    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_text(&platform, "⏳ bash").await;
    backend.session_status_fails.store(true, Ordering::SeqCst);
    backend.hang_transcript_reads(100);
    wait_for_card_header(&platform, "已失去联系").await;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the lost-contact grace must end the turn")
        .unwrap()
        .unwrap();

    let card = platform.updated_cards().await.last().cloned().unwrap();
    let value = continue_button(&card);
    let prompt_calls = backend.prompt_calls.clone();

    // The conversation moved on after the lost-contact card's anchor, and the
    // run is idle now: only the freshness gate decides this click.
    backend.hang_transcript_reads(0);
    backend.session_status_fails.store(false, Ordering::SeqCst);
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    {
        let mut scripts = backend.transcript_scripts.lock().await;
        let mut messages = scripts.get("ses_test").unwrap()[0].messages.clone();
        messages.push(user("msg_cola_newer", 3_000, "后面又问了一句"));
        scripts.get_mut("ses_test").unwrap()[0] = SessionTranscript::new(messages);
    }

    let result = app
        .host_action_on_message(value, "msg_reply")
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));

    wait_for_card_update(
        &platform,
        "the stale lost-contact card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    let repainted = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_header(&repainted),
        "📡 已失去联系",
        "the ending itself is unchanged"
    );
    assert!(
        card_buttons(&repainted).is_empty(),
        "the stale card loses its Continue button: {repainted}"
    );
    assert_eq!(
        prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        prompt_calls.lock().await
    );
}

/// The Lost contact card keeps its controls (ADR-0120's one exception, #1241):
/// a run cola cannot see may still be alive, so an unanswered permission stays
/// answerable — it is NOT retired as it is on every other ending. The Continue
/// button rides the same card.
#[tokio::test]
async fn a_lost_contact_card_keeps_its_permission_controls() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) = scripted_app(vec![live_window()], Some(SessionStatus::Busy)).await;
    app.turn_follow_grace_ms.store(120, Ordering::Relaxed);

    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_text(&platform, "⏳ bash").await;
    assert!(
        Turn::add_permission(
            &app.cards_handle(),
            "ses_test",
            &perm_request("per_1", "ses_test", "rm -rf target"),
            "/work",
        )
        .await,
        "the live card hosts the permission block"
    );
    wait_for_card_update(
        &platform,
        "the permission block's deny button",
        CardUpdates::Any,
        |card| card_text(card).contains("🚫 拒绝"),
    )
    .await;

    backend.session_status_fails.store(true, Ordering::SeqCst);
    backend.hang_transcript_reads(100);
    wait_for_card_header(&platform, "已失去联系").await;
    let _ = turn.await;

    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "📡 已失去联系");
    assert!(
        card_text(&card).contains("🚫 拒绝"),
        "a lost-contact card keeps the permission answerable: {card}"
    );
    assert!(
        !card_text(&card).contains("已随运行结束失效"),
        "the run may still be alive, so nothing is retired: {card}"
    );
    for label in ["✅ 允许一次", "🔁 始终允许", "🚫 拒绝", "⚡ 开启自动授权"] {
        assert!(
            card_buttons(&card)
                .iter()
                .any(|button| button["text"]["content"] == label),
            "the {label} control stays answerable: {card}"
        );
    }
    assert_eq!(continue_button(&card)["action"], "continue");
}
