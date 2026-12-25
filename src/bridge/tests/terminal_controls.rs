//! A pending permission/question stays answerable on a terminal card
//! (ADR-0144). These tests pin the bridge seam: the ended card keeps its live
//! controls, a click reaches the request it names, and the card stays current
//! until the request resolves.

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

/// A permission block whose turn ends keeps its answerable controls on the
/// card (ADR-0144), and a click still replies to the request it names.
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
    // The step ends while the request is still pending: the card keeps the
    // live controls so the request stays answerable.
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;
    let rendered = Turn::rendered_card(&cards, "ses_test")
        .await
        .expect("the card is still resident")
        .to_string();
    assert!(
        rendered.contains("\"action\":\"perm\""),
        "the ended card keeps the permission control: {rendered}"
    );
    assert!(
        !rendered.contains("已随运行结束失效"),
        "a still-pending request is not retired: {rendered}"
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

/// The same seam for a question: the ended card keeps its form and input, and
/// a click still submits the answer.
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
        rendered.contains("选择目录") && rendered.contains("\"tag\":\"form\""),
        "the ended card keeps the pending question's controls: {rendered}"
    );
    assert!(
        rendered.contains("\"tag\":\"input\""),
        "the ended card keeps the question input: {rendered}"
    );
    assert!(
        !rendered.contains("已随运行结束失效"),
        "a still-pending request is not retired: {rendered}"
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

/// ADR-0144: a terminal card carrying a live Permission/Question keeps its
/// answerable controls, so neither a Wake completion nor `/card` may replace
/// it. A terminal card with no live request still yields to both.
#[tokio::test]
async fn a_live_request_on_a_terminal_card_still_blocks_a_wake_and_replacement() {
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

    // The Wake completion: an Interrupted card with a live request defers it.
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert!(
        Turn::arm_wake_continuation(&cards, "ses_test", &anchor, &transcript, facts(), capabilities)
            .await
            .is_none(),
        "an answerable request must defer a Wake completion"
    );

    // `/card` may not replace it either: the request is still answerable.
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert_eq!(
        Turn::card_to_supersede(&cards, "ses_test").await,
        None,
        "a card with a live request is not supersedable"
    );
    ended_card_with_a_live_question(&app, "om_interrupted", CardState::Interrupted).await;
    assert!(
        !Turn::record_idle_card(&cards, "ses_test", "om_read", "msg_card", capabilities).await,
        "a live request must refuse the replacement read"
    );

    // Without a live request, the same terminal state still yields.
    seed_live_card(&app, "ses_test", "om_bare").await;
    Turn::set_card_state(&cards, "ses_test", CardState::Interrupted).await;
    assert_eq!(
        Turn::card_to_supersede(&cards, "ses_test").await.as_deref(),
        Some("om_bare"),
        "an Interrupted card with no live request is supersedable"
    );
    assert!(
        Turn::record_idle_card(&cards, "ses_test", "om_read", "msg_card", capabilities).await,
        "an Interrupted card with no live request yields to the read"
    );
}
