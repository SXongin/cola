//! A terminal card retires its live permission/question controls (ADR-0120 §4,
//! #1241). These tests pin the bridge seam that retirement must not break: a
//! click that races the ending still reaches the request it names and gets its
//! typed result — never a silent drop. They drive the real render and click
//! seams against the scripted Backend and assert external facts only: the
//! rendered card and the Backend call.

use std::sync::Arc;

use crate::bridge::test_support::*;
use crate::bridge::turn::{ContinuationFacts, Turn};
use crate::feishu::card::CardState;

/// One two-field question the flow can replay and reply to.
fn question_request(id: &str, session_id: &str) -> crate::backend::types::QuestionRequest {
    use crate::backend::types::{QuestionInfo, QuestionOption, QuestionRequest};
    QuestionRequest {
        id: id.into(),
        session_id: session_id.into(),
        questions: vec![QuestionInfo {
            question: "选择目录".into(),
            header: "目录".into(),
            options: vec![QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// A permission block on a card whose step has already ended renders prose only,
/// and a click still replies to the request it names (the existing gate's
/// racing-click answer).
#[tokio::test]
async fn a_permission_click_racing_a_terminal_ending_still_replies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "msg_live").await;

    let cards = app.cards_handle();
    assert!(
        Turn::add_permission(
            &cards,
            "ses_test",
            &perm_request("per_1", "ses_test", "rm -rf target"),
            "/work",
        )
        .await,
        "the live card hosts the permission block"
    );
    Turn::flush_card(&cards, "ses_test").await;
    // The step ends while the request is still pending: the card retires the
    // control it had already painted, but a click that was on screen must still
    // answer the request.
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;
    let rendered = Turn::rendered_card(&cards, "ses_test")
        .await
        .expect("the card is still resident")
        .to_string();
    assert!(
        rendered.contains("已随运行结束失效"),
        "the ended card says the controls died with the step: {rendered}"
    );
    assert!(
        !rendered.contains("\"action\":\"perm\""),
        "the ended card renders no permission control: {rendered}"
    );

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "reject",
            "session_id": "ses_test",
            "request_id": "per_1",
            "directory": "/work",
            "perm_label": "🚫 已拒绝",
            "perm_color": "red",
        }))
        .await
        .expect("a card-action result");
    assert!(
        result.toast.is_some() || result.card.is_some(),
        "the racing click is never a silent drop"
    );
    let calls = backend.reply_permission_calls.lock().await.clone();
    assert_eq!(
        calls,
        vec![("per_1".to_string(), "reject".to_string())],
        "the racing click still reaches the request: {calls:?}"
    );
}

/// The same seam for a question: the ended card renders the question's prose
/// with no form or input, and a racing click still submits the answer.
#[tokio::test]
async fn a_question_click_racing_a_terminal_ending_still_answers() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "msg_live").await;

    let request = question_request("que_race", "ses_test");
    let cards = app.cards_handle();
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            None,
        )
        .await,
        "the live card hosts the question block"
    );
    Turn::flush_card(&cards, "ses_test").await;
    app.question.remember_question(&request, "/work").await;
    // The step ends while the request is still live.
    Turn::set_card_state(&cards, "ses_test", CardState::Interrupted).await;
    let rendered = Turn::rendered_card(&cards, "ses_test")
        .await
        .expect("the card is still resident")
        .to_string();
    assert!(
        rendered.contains("选择目录") && rendered.contains("已随运行结束失效"),
        "the ended card keeps the dead request's prose: {rendered}"
    );
    assert!(
        !rendered.contains("\"tag\":\"form\"") && !rendered.contains("\"tag\":\"input\""),
        "the ended card renders no question control: {rendered}"
    );

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_race",
            "session_id": "ses_test",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("a card-action result");
    assert!(
        result.toast.is_some() || result.card.is_some(),
        "the racing click is never a silent drop"
    );
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(
        calls,
        vec![("que_race".to_string(), vec![vec!["/a".to_string()]])],
        "the racing click still submits the typed answer: {calls:?}"
    );
}

/// An ended card that still carries a live question block: `set_card_state`
/// leaves the accumulator's request id behind, which is exactly what ADR-0100's
/// gates read.
async fn ended_card_with_a_live_question(app: &Arc<App>, card_id: &str, state: CardState) {
    seed_live_card(app, "ses_test", card_id).await;
    let cards = app.cards_handle();
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &question_request("que_retired", "ses_test"),
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            None,
        )
        .await,
        "the live card hosts the question block"
    );
    Turn::flush_card(&cards, "ses_test").await;
    Turn::set_card_state(&cards, "ses_test", state).await;
}

/// ADR-0120's amendment to ADR-0100: only `LostContact` keeps its live controls
/// answerable, so only it stays un-supersedable and defers a Wake. An
/// `Interrupted` card whose pending question was retired to prose (#1241) still
/// carries the request id, but its step is over — the gates must let its Wake
/// completion through and let `/card` replace it.
#[tokio::test]
async fn a_retired_request_blocks_neither_a_wake_nor_a_replacement() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform).unwrap());
    let cards = app.cards_handle();
    let anchor = turn_anchor(3_000);
    let facts = || ContinuationFacts {
        reply_to: Some("msg_user"),
        chat_id: "chat_1",
        subtitle: "test",
        directory: "/work",
        variant: None,
    };
    let capabilities = app.client.capabilities();
    let transcript = crate::backend::SessionTranscript::new(Vec::new());

    // The Wake completion: an Interrupted card no longer defers it forever.
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert!(
        Turn::arm_wake_continuation(&cards, "ses_test", &anchor, &transcript, facts(), capabilities)
            .await
            .is_some(),
        "a retired request must not defer a Wake completion"
    );

    // `/card` may replace it, and so may a read: the request behind it is dead.
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert_eq!(
        Turn::card_to_supersede(&cards, "ses_test").await.as_deref(),
        Some("om_interrupted"),
        "an Interrupted card with only retired requests is supersedable"
    );
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert!(
        Turn::record_idle_card(&cards, "ses_test", "om_read", "msg_card", capabilities).await,
        "a retired request must not refuse the read"
    );

    // `LostContact` is the exception: its run may be alive, so the request it
    // carries is still answerable and every gate keeps refusing.
    ended_card_with_a_live_question(&app, "om_lost", CardState::LostContact).await;
    assert!(
        Turn::arm_wake_continuation(&cards, "ses_test", &anchor, &transcript, facts(), capabilities)
            .await
            .is_none(),
        "a LostContact card keeps deferring the Wake: its controls may still work"
    );
    assert!(
        Turn::card_to_supersede(&cards, "ses_test").await.is_none(),
        "a LostContact card is still un-supersedable"
    );
    assert!(
        !Turn::record_idle_card(&cards, "ses_test", "om_read", "msg_card", capabilities).await,
        "a LostContact card still refuses the read"
    );
}
