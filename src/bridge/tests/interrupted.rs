//! The Interrupted ending (ADR-0120, ticket #1239): a step that was interrupted
//! rather than failing — another client's interrupt, a declined permission, a
//! dismissed question, which upstream all mark with the same `STEP_INTERRUPTED`
//! shape. It ends 「⏸ 已中断」 with one 「▶️ 继续」 button and sends no completion
//! notice; every other error kind keeps the ❌ failure ending and its neutral
//! notice.
//!
//! These tests drive the real Turn drain against the scripted Backend and assert
//! the external facts only: the rendered card, its button payload, the notice,
//! and the Backend calls.

use std::time::Duration;

use crate::backend::types::SessionStatus;
use crate::backend::{
    FinishReason, MessageError, MessageErrorKind, MessageRole, Part, SessionTranscript, StepFinish,
    TranscriptMessage,
};
use crate::bridge::test_support::*;
use crate::bridge::turn::{PromptContext, Turn};
use crate::feishu::card::{CONTINUE_PROMPT, CardState};

use super::drain::{
    assistant, ctx, scripted_app, scripted_app_prepared, spawn_turn, tool_assistant, user,
    wait_for_card_header,
};

/// The submitted message: the id cola chose, so the accumulator captures its
/// server time as the Turn anchor and the Continue button carries it.
const ANCHOR: &str = "msg_cola_anchor";

/// The assistant message the server settles an interrupted step on: V2's
/// `{type: "aborted", message: "Step interrupted"}` — what upstream writes for
/// another client's interrupt, a declined permission and a dismissed question —
/// plus the neutral terminal finish that closes the step.
fn interrupted_assistant(created: i64, text: &str) -> TranscriptMessage {
    let mut message = typed_message(
        &format!("msg_a_{created}"),
        MessageRole::Assistant,
        Some(created),
        vec![
            text_part(text),
            Part::StepFinish(StepFinish {
                reason: FinishReason::Other("interrupted".into()),
            }),
        ],
    );
    message.error = Some(MessageError::aborted("Step interrupted"));
    message
}

/// The Turn whose step was interrupted: the anchor user message and the
/// interrupted assistant reply.
fn interrupted_window() -> SessionTranscript {
    SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        interrupted_assistant(2_000, "做到一半的内容"),
    ])
}

/// The message a declined permission's run settles on: the tool call the
/// server interrupted (an errored part, so the card's live panel resolves with
/// it) carrying the same `STEP_INTERRUPTED` abort.
fn interrupted_tool_assistant(created: i64) -> TranscriptMessage {
    let mut message = tool_assistant(
        created,
        crate::backend::ToolStatus::Error,
        "Tool execution interrupted",
    );
    message.error = Some(MessageError::aborted("Step interrupted"));
    message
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

/// AC1 (ADR-0120): a Turn whose newest assistant message is an aborted step ends
/// 「⏸ 已中断」 — terminal, grey, with no failure line — carries exactly one
/// 「▶️ 继续」 button carrying the Turn's anchor, and sends no completion notice.
#[tokio::test]
async fn an_aborted_step_ends_interrupted_with_one_continue_and_no_notice() {
    let _wd = test_work_dir();
    let (_dir, app, _backend, platform) =
        scripted_app(vec![interrupted_window()], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), group_ctx()).await.unwrap();

    wait_for_card_header(&platform, "已中断").await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Interrupted),
        "the ending is Interrupted, not Error and not Done"
    );
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "⏸ 已中断");
    assert!(
        card_text(&card).contains("做到一半的内容"),
        "the interrupted content stays on the card: {card}"
    );
    assert!(
        !card_text(&card).contains("**错误**"),
        "an interruption records no failure line: {card}"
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
        "an interrupted step is silent, never a completion: {:?}",
        platform.completion_notices().await
    );
}

/// The widened Continue claim (#1239): the button the interrupted card renders is
/// a working action, not decoration — the click submits the fixed Continue prompt
/// on a fresh `msg_cola_` id and the card becomes FollowedUp.
#[tokio::test]
async fn continue_on_an_interrupted_card_submits_the_fixed_prompt() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) =
        scripted_app(vec![interrupted_window()], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), group_ctx()).await.unwrap();
    wait_for_card_header(&platform, "已中断").await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    let value = continue_button(&card);

    let prompt_calls = backend.prompt_calls.clone();
    let prompt_ids = backend.prompt_message_ids.clone();
    let result = app
        .host_action_on_message(value, "msg_reply")
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));

    let calls = wait_for("the Backend records the Continue prompt", || async {
        let current = prompt_calls.lock().await.clone();
        (current.len() >= 2).then_some(current)
    })
    .await;
    assert_eq!(
        calls,
        vec![with_platform_context("跑一下 CI"), CONTINUE_PROMPT.to_string()],
        "one synthetic Continue prompt follows the original, never a re-ask"
    );
    let ids = prompt_ids.lock().await.clone();
    let original = ids[0].clone().expect("the original prompt carries an id");
    let continued = ids[1].clone().expect("the Continue prompt carries an id");
    assert!(continued.starts_with("msg_cola_"));
    assert_ne!(original, continued, "Continue always mints a fresh id");

    wait_for_card_update(
        &platform,
        "the followed-up interrupted card",
        CardUpdates::Any,
        |card| card_header(card) == "↩️ 已继续",
    )
    .await;
}

/// A declined permission ends Interrupted (#1239, ADR-0120): upstream records
/// the decline as the SAME `STEP_INTERRUPTED` abort, so once the run settles the
/// card reads 已中断 with Continue — not a red failure over a decision the
/// operator made themselves. The deny itself still reaches the Backend.
#[tokio::test]
async fn a_declined_permission_ends_interrupted() {
    let _wd = test_work_dir();
    // The run is live with a running tool while the permission waits, so only
    // the server-side abort can end it — exactly the shape a decline produces.
    let live = SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        tool_assistant(2_000, crate::backend::ToolStatus::Running, ""),
    ]);
    let (_dir, app, backend, platform) = scripted_app(vec![live], Some(SessionStatus::Busy)).await;
    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_header(&platform, "bash").await;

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

    app.host_action(serde_json::json!({
        "action": "perm",
        "reply": "reject",
        "session_id": "ses_test",
        "request_id": "per_1",
        "perm_label": "🚫 已拒绝",
        "perm_color": "green",
    }))
    .await
    .expect("the deny click acks");
    assert_eq!(
        backend.reply_permission_calls.lock().await.as_slice(),
        &[("per_1".to_string(), "reject".to_string())],
        "the decline reaches the Backend"
    );

    // The server settles the declined step as `STEP_INTERRUPTED` and idles.
    // The interrupted tool call settles too (upstream records it as a
    // `tool.interrupted` error part), so the card's `⏳` panel resolves with it.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        interrupted_tool_assistant(30_000),
    ])];
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    turn.await.unwrap().unwrap();

    wait_for_card_header(&platform, "已中断").await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "⏸ 已中断");
    assert!(
        card_text(&card).contains("🚫 已拒绝"),
        "the operator's decision stays on the card as its receipt: {card}"
    );
    assert!(
        !card_text(&card).contains("**错误**"),
        "a decline is not a failure: {card}"
    );
    assert_eq!(card_buttons(&card).len(), 1, "one Continue action: {card}");
    assert_eq!(continue_button(&card)["action"], "continue");

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        platform.completion_notices().await.is_empty(),
        "the interruption is silent: {:?}",
        platform.completion_notices().await
    );
}

/// A dismissed question ends Interrupted too (#1239, ADR-0120): upstream marks a
/// cancelled question with the SAME `STEP_INTERRUPTED` abort it uses for a
/// decline, so the settled card reads 已中断 with Continue, and the operator's
/// rejection stays on the card as its receipt.
#[tokio::test]
async fn a_dismissed_question_ends_interrupted() {
    let _wd = test_work_dir();
    let live = SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        tool_assistant(2_000, crate::backend::ToolStatus::Running, ""),
    ]);
    let question = crate::backend::types::QuestionRequest {
        id: "que_1".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "继续吗？".into(),
            header: "下一步".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "继续".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    };
    // The question arrives through the real poll, so the click has the pending
    // request the handler records; only the transcript's abort is scripted.
    let (_dir, app, backend, platform) = scripted_app_prepared(
        vec![live],
        Some(SessionStatus::Busy),
        |_| {},
        move |mock| {
            mock.ask_questions(vec![question]);
        },
    )
    .await;
    let turn = spawn_turn(&app, group_ctx());
    wait_for_card_header(&platform, "bash").await;
    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_card_update(&platform, "the question block", CardUpdates::Any, |card| {
        card_text(card).contains("继续吗？")
    })
    .await;

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "reject",
            "request_id": "que_1",
            "session_id": "ses_test",
        }))
        .await
        .expect("the dismiss click acks");
    assert_eq!(result.toast.as_deref(), Some("已拒绝回答"));
    assert_eq!(
        backend
            .reply_question_calls
            .lock()
            .await
            .iter()
            .map(|(request_id, answers)| (request_id.as_str(), answers.clone()))
            .collect::<Vec<_>>(),
        vec![("que_1", vec![vec!["__reject__".to_string()]])],
        "the dismissal reaches the Backend"
    );

    // The server settles the cancelled question as `STEP_INTERRUPTED` and idles.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        interrupted_tool_assistant(30_000),
    ])];
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    turn.await.unwrap().unwrap();

    wait_for_card_header(&platform, "已中断").await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "⏸ 已中断");
    assert!(
        !card_text(&card).contains("**错误**"),
        "a dismissed question is not a failure: {card}"
    );
    assert_eq!(
        card_buttons(&card).len(),
        1,
        "one Continue action, no leftover question controls: {card}"
    );
    assert_eq!(continue_button(&card)["action"], "continue");

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        platform.completion_notices().await.is_empty(),
        "the interruption is silent: {:?}",
        platform.completion_notices().await
    );
}

/// Every other error kind stays a FAILURE (ADR-0120): `provider.auth` ends
/// 「❌ 出错」 with its own message, one Continue button and the neutral notice.
#[tokio::test]
async fn a_provider_error_still_ends_error_with_the_neutral_notice() {
    let _wd = test_work_dir();
    let mut failed = assistant(2_000, "失败之前的内容");
    failed.error = Some(MessageError::new(
        MessageErrorKind::Other("provider.auth".to_string()),
        "no credential for this provider",
    ));
    let window = SessionTranscript::new(vec![user(ANCHOR, 1_000, "跑一下 CI"), failed]);
    let (_dir, app, _backend, platform) = scripted_app(vec![window], Some(SessionStatus::Idle)).await;

    Turn::run(&app.turn_handles(), group_ctx()).await.unwrap();

    wait_for_card_header(&platform, "出错").await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Error),
        "a provider failure is never an interruption"
    );
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "❌ 出错");
    assert!(
        card_text(&card).contains("no credential for this provider"),
        "the provider's own message reaches the card: {card}"
    );
    assert_eq!(card_buttons(&card).len(), 1, "one Continue action: {card}");

    tokio::time::sleep(Duration::from_millis(50)).await;
    let notices = platform.completion_notices().await;
    assert_eq!(notices.len(), 1, "the failure notifies once: {notices:?}");
    assert_eq!(notices[0].3, "❌ 上一条请求处理出错了。");
}

/// The Continue claim on an interrupted card is the SAME claim an Error card
/// gets: a card whose anchor no longer matches the Session's newest user message
/// is refused with the stale toast and repainted without the button (ADR-0120).
#[tokio::test]
async fn a_stale_interrupted_card_is_refused_and_loses_its_button() {
    let _wd = test_work_dir();
    let (_dir, app, backend, platform) =
        scripted_app(vec![interrupted_window()], Some(SessionStatus::Idle)).await;
    Turn::run(&app.turn_handles(), group_ctx()).await.unwrap();
    wait_for_card_header(&platform, "已中断").await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    let value = continue_button(&card);

    // The conversation moved on after the interrupted card's anchor.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "跑一下 CI"),
        interrupted_assistant(2_000, "做到一半的内容"),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let result = app
        .host_action_on_message(value, "msg_reply")
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));

    wait_for_card_update(
        &platform,
        "the stale interrupted card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    let repainted = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&repainted), "⏸ 已中断");
    assert!(
        card_buttons(&repainted).is_empty(),
        "the stale card loses its Continue button: {repainted}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );
}
