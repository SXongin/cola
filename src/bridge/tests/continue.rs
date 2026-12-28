//! Continue replaces Retry (ADR-0120, ticket #1238): the one recovery action a
//! stopped Turn offers. These tests drive the real click seam (`host_action`)
//! against the scripted Backend and assert the external facts — which prompts
//! reached the Backend (text + id), what the cards say, what was toasted.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::backend::{MessageRole, SessionTranscript, TranscriptMessage};
use crate::bridge::test_support::*;
use crate::bridge::turn::{PromptContext, Turn};
use crate::config::ThreadKey;
use crate::feishu::card::{CONTINUE_PROMPT, CardState, vocab};

use super::drain::{assistant, user};

/// The failed Turn's anchor user message. It is the id cola submitted, so the
/// accumulator captures its server time as the Turn anchor (and the button
/// carries it).
const ANCHOR: &str = "msg_cola_failed";

/// The fallback id the recording platform assigns every replied card.
const CARD_ID: &str = "msg_reply";

/// The failed Turn's assistant message: it rendered content and records the
/// provider failure that ended the card `Error`.
fn failed_message() -> TranscriptMessage {
    let mut message = typed_message(
        "msg_a_failed",
        MessageRole::Assistant,
        Some(2_000),
        vec![text_part("失败之前的内容 FAILED_TEXT")],
    );
    message.error = Some("provider 503".into());
    message
}

/// The scripted window the failed Turn settled in: the anchor user message plus
/// the failed assistant reply.
fn failed_window(anchor: &str) -> SessionTranscript {
    SessionTranscript::new(vec![user(anchor, 1_000, "hi"), failed_message()])
}

/// The context of the attempt under test, with a specific `msg_cola_` id.
fn context(session_id: &str, text: &str, cola_message_id: Option<&str>) -> PromptContext {
    PromptContext {
        session_id: session_id.into(),
        thread_key: ThreadKey::new("chat_1".into(), "chat_1".into()),
        text: text.into(),
        message_id: "msg_1".into(),
        subtitle: "p2p".into(),
        is_recovery: false,
        expected_anchor: None,
        requester_open_id: None,
        is_group: false,
        cola_message_id: cola_message_id.map(str::to_string),
        files: Vec::new(),
        skills: Vec::new(),
        skill_display: crate::feishu::card::skill::SkillDisplay::default(),
        advisory_live: false,
    }
}

/// An app whose `ses_test` Turn already failed, leaving the Error card with a
/// Continue button. The Backend serves [`failed_window`] for every transcript
/// read and the session reads idle unless the test says otherwise.
async fn error_card_app() -> (
    tempfile::TempDir,
    Arc<App>,
    Arc<MockBackend>,
    Arc<RecordingPlatform>,
    Arc<tokio::sync::Semaphore>,
) {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.fail_prompts(1, "Simulated provider failure");
    mock.given_transcript("ses_test", vec![failed_window(ANCHOR)]);
    let gate = mock.hold_prompts();
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    app.turn_follow_read_timeout_ms.store(50, Ordering::Relaxed);

    // The initial failed prompt must run; only the continuation is held.
    gate.add_permits(1);
    Turn::run(&app.turn_handles(), context("ses_test", "hi", Some(ANCHOR)))
        .await
        .unwrap();
    wait_for_card_update(&platform, "the Error card", CardUpdates::Latest, |card| {
        card_header(card) == "❌ 出错" && card_text(card).contains("FAILED_TEXT")
    })
    .await;
    (dir, app, backend, platform, gate)
}

/// The clicked card's rendered JSON as a whole-card read returns it: the failed
/// content, an open Continue button (a whole-card read does not return its
/// callback value, so the restamp must strip it rather than preserve a dead
/// control), and the ending's own header.
fn rendered_ending_view() -> serde_json::Value {
    serde_json::json!({
        "schema": "2.0",
        "config": { "wide_screen_mode": true, "streaming_mode": false },
        "header": {
            "template": "red",
            "title": { "tag": "plain_text", "content": "❌ 出错" }
        },
        "body": { "elements": [
            { "tag": "markdown", "content": "失败之前的内容 FAILED_TEXT" },
            { "tag": "markdown", "content": "**错误**: provider 503" },
            { "tag": "action", "actions": [
                { "tag": "button", "text": { "tag": "plain_text", "content": "▶️ 继续" },
                  "value": { "action": "continue" } }
            ] }
        ] }
    })
}

/// The last rendered Error card's Continue button value.
async fn continue_value(platform: &RecordingPlatform) -> serde_json::Value {
    let card = platform
        .updated_cards()
        .await
        .last()
        .cloned()
        .expect("the failed prompt rendered a card");
    card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "continue")
        .unwrap_or_else(|| panic!("the Error card offers Continue: {card}"))["value"]
        .clone()
}

/// Wait until the Backend recorded `len` prompt ids, returning them.
async fn prompt_ids_at(
    ids: &Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    len: usize,
) -> Vec<Option<String>> {
    wait_for(&format!("the Backend records {len} prompt ids"), || async {
        let current = ids.lock().await.clone();
        (current.len() >= len).then_some(current)
    })
    .await
}

/// AC4: clicking Continue on an idle Session submits exactly one prompt equal to
/// [`CONTINUE_PROMPT`] under a fresh `msg_cola_` id, and the failed card becomes
/// `FollowedUp` with no button and the line pointing at the new card.
#[tokio::test]
async fn continue_on_an_idle_session_submits_the_fixed_prompt_on_a_new_id() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let prompt_calls = backend.prompt_calls.clone();
    let prompt_ids = backend.prompt_message_ids.clone();
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));
    assert!(result.card.is_none(), "the ack must not replace the failed card");

    let ids = prompt_ids_at(&prompt_ids, 2).await;
    assert_eq!(
        prompt_calls.lock().await.clone(),
        vec![
            with_platform_context("hi"),
            with_platform_context(CONTINUE_PROMPT)
        ],
        "exactly one synthetic Continue prompt after the failed original"
    );
    let first = ids[0].clone().expect("the first prompt carries an id");
    let continued = ids[1].clone().expect("the Continue prompt carries an id");
    assert!(
        continued.starts_with("msg_cola_"),
        "Continue self-identifies: {continued}"
    );
    assert_ne!(first, continued, "Continue always mints a fresh id");

    wait_for_card_update(
        &platform,
        "the FollowedUp failed card",
        CardUpdates::Any,
        |card| card_header(card) == "↩️ 已继续",
    )
    .await;
    let followed_up = platform
        .updated_cards()
        .await
        .into_iter()
        .find(|card| card_header(card) == "↩️ 已继续")
        .expect("the FollowedUp card was recorded");
    assert!(
        card_text(&followed_up).contains("已继续，见下方新卡片"),
        "the failed card points at the new one: {followed_up}"
    );
    assert!(
        card_buttons(&followed_up).is_empty(),
        "a FollowedUp card offers no button: {followed_up}"
    );
    gate.add_permits(1);
}

/// #1282 through the real submission path: a Supplement the live Turn's steer
/// actually merged is written onto the Turn Record by the handler, and the
/// Continue click then accepts the card even though the read carries a newer
/// user message (the Supplement).
#[tokio::test]
async fn a_supplement_submitted_through_the_route_keeps_continue_current() {
    let (_dir, app, backend, _platform, gate) = error_card_app().await;
    let cards = app.cards_handle();
    // The ended Turn goes live again for one Supplement: the held guard routes
    // the message as a Supplement, and the chain splits at it.
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    app.inflight.lock().await.insert("ses_test".to_string());
    gate.add_permits(1);
    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;
    app.inflight.lock().await.remove("ses_test");

    let ids = prompt_ids_at(&backend.prompt_message_ids, 2).await;
    let supplement_id = ids[1]
        .clone()
        .expect("the Supplement steer carries cola's submitted id");
    assert!(
        supplement_id.starts_with("msg_cola_"),
        "the submitted Supplement id: {supplement_id}"
    );
    let turn = cards
        .chains
        .turn_record("ses_test")
        .expect("the live Turn wrote its Turn Record");
    assert_eq!(
        turn.absorbed,
        vec![crate::backend::MessageId::new(supplement_id.clone())],
        "the real steer answer recorded the submitted id"
    );

    // The healed read carries the landed Supplement under that id; the failed
    // assistant stays where it was, before the Supplement in read order.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user(&supplement_id, 1_500, "补充一下"),
    ])];
    // The split's continuation keeps the Turn's prompt and anchor; its run then
    // failed, so the card settles Error.
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;

    let value = serde_json::json!({
        "action": "continue",
        "session_id": "ses_test",
        "anchor": { "message_id": ANCHOR, "created_ms": 1_000 },
        "directory": "/work",
    });
    let prompt_calls = backend.prompt_calls.clone();
    gate.add_permits(1);
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("正在继续..."),
        "the absorbed Supplement does not make the card stale"
    );
    wait_for("the Continue prompt", || async {
        (prompt_calls.lock().await.len() >= 3).then_some(())
    })
    .await;
    assert_eq!(
        prompt_calls.lock().await.last().cloned(),
        Some(with_platform_context(CONTINUE_PROMPT)),
        "the continuation was submitted: {:?}",
        prompt_calls.lock().await
    );
}

/// The lost-contact shape is accepted from the same Turn Record: no ending path
/// writes anything (its final read failed), yet the absorbed Supplement decides
/// the click.
#[tokio::test]
async fn a_lost_contact_card_accepts_continue_after_an_absorbed_supplement() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let cards = app.cards_handle();
    let turn = cards
        .chains
        .turn_record("ses_test")
        .expect("the Turn Record from the failed Turn");
    let supplement = crate::backend::MessageId::new("msg_cola_supplement");
    cards
        .chains
        .record_absorbed_supplement("ses_test", &supplement, Some(&turn.anchor));
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_supplement", 1_500, "补充一句"),
    ])];
    assert_eq!(
        cards.chains.turn_record("ses_test").map(|record| record.anchor),
        Some(turn.anchor),
        "the lost contact did not rewrite the Turn"
    );
    Turn::set_card_state(&cards, "ses_test", CardState::LostContact).await;

    let prompt_calls = backend.prompt_calls.clone();
    let value = continue_value(&platform).await;
    gate.add_permits(1);
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));
    wait_for("the Continue prompt", || async {
        (prompt_calls.lock().await.len() >= 2).then_some(())
    })
    .await;
    assert_eq!(
        prompt_calls.lock().await.get(1).cloned(),
        Some(with_platform_context(CONTINUE_PROMPT)),
        "LostContact needs no ending fact: {:?}",
        prompt_calls.lock().await
    );
}

/// A Wake/adopt/abandon-style out-of-turn ending stamps the card without a Turn
/// finalize and without writing any Turn fact; the absorbed set still decides
/// the Continue click.
#[tokio::test]
async fn an_out_of_turn_ending_keeps_continue_current_after_an_absorbed_supplement() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let cards = app.cards_handle();
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new(ANCHOR),
        created_ms: 1_000,
    };
    cards.chains.record_absorbed_supplement(
        "ses_test",
        &crate::backend::MessageId::new("msg_cola_supplement"),
        Some(&anchor),
    );
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_supplement", 1_500, "补充一句"),
    ])];
    assert!(
        Turn::apply_disposition_if_anchor(
            backend.as_ref(),
            &cards,
            "ses_test",
            &anchor,
            &crate::bridge::turn::Disposition::Interrupted,
        )
        .await,
        "the out-of-turn ending applied to the anchored card"
    );
    let turn = cards.chains.turn_record("ses_test").expect("the Turn Record");
    assert_eq!(
        turn.absorbed,
        vec![crate::backend::MessageId::new("msg_cola_supplement")],
        "no ending path rewrites the Turn"
    );

    let prompt_calls = backend.prompt_calls.clone();
    let value = continue_value(&platform).await;
    gate.add_permits(1);
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));
    wait_for("the Continue prompt", || async {
        (prompt_calls.lock().await.len() >= 2).then_some(())
    })
    .await;
    assert_eq!(
        prompt_calls.lock().await.get(1).cloned(),
        Some(with_platform_context(CONTINUE_PROMPT)),
        "an out-of-turn ending needs no Turn write: {:?}",
        prompt_calls.lock().await
    );
}

/// AC6's in-process shape: a genuinely new Turn captures its own anchor
/// through the real route, replacing the record; the old card then refuses as
/// stale when it is clicked in a process that no longer holds it.
#[tokio::test]
async fn a_new_turn_started_in_this_process_replaces_the_record_and_stales_the_old_card() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let value = continue_value(&platform).await;
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_second", 3_000, "再问一句"),
        assistant(4_000, "回答"),
    ])];
    gate.add_permits(1);
    Turn::run(
        &app.turn_handles(),
        context("ses_test", "再问一句", Some("msg_cola_second")),
    )
    .await
    .unwrap();
    wait_for("the new Turn's record", || async {
        app.cards_handle()
            .chains
            .turn_record("ses_test")
            .is_some_and(|turn| turn.anchor.message_id.as_str() == "msg_cola_second")
            .then_some(())
    })
    .await;
    let prompts = backend.prompt_calls.lock().await.len();
    app.cards_handle().remove("ses_test").await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "the new Turn replaced the record"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        prompts,
        "the stale click submits nothing"
    );
}

/// AC6 on a genuinely new Turn: a record naming another anchor refuses the old
/// card even when the read still carries the clicked anchor as the sole user
/// message.
#[tokio::test]
async fn a_card_from_an_older_turn_refuses_once_the_record_moved() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    let cards = app.cards_handle();
    cards.chains.record_turn_anchor(
        "ses_test",
        &crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("msg_cola_newer"),
            created_ms: 3_000,
        },
    );
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "the record names a different Turn"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing"
    );
}

/// A restart between the settle and the click keeps the decision: the Turn
/// Record is durable, so a fresh process with no card and no accumulator still
/// accepts the absorbed Supplement.
#[tokio::test]
async fn an_absorbed_supplement_stays_current_across_a_restart() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let mut mock = MockBackend::new(realistic_parts());
    mock.fail_prompts(1, "Simulated provider failure");
    mock.given_transcript("ses_test", vec![failed_window(ANCHOR)]);
    let gate = mock.hold_prompts();
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(
        App::new(test_config(&session_file), backend.clone(), platform.clone()).expect("the first process"),
    );
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    app.turn_follow_read_timeout_ms.store(50, Ordering::Relaxed);
    gate.add_permits(1);
    Turn::run(&app.turn_handles(), context("ses_test", "hi", Some(ANCHOR)))
        .await
        .unwrap();
    wait_for_card_update(&platform, "the Error card", CardUpdates::Latest, |card| {
        card_header(card) == "❌ 出错"
    })
    .await;
    let turn = app
        .cards_handle()
        .chains
        .turn_record("ses_test")
        .expect("the failed Turn's record");
    app.cards_handle().chains.record_absorbed_supplement(
        "ses_test",
        &crate::backend::MessageId::new("msg_cola_supplement"),
        Some(&turn.anchor),
    );
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_supplement", 1_500, "补充一句"),
    ])];
    let value = continue_value(&platform).await;
    drop(app);

    // A fresh process: only the durable session mapping and the Chain Record
    // survive.
    let app = Arc::new(
        App::new(test_config(&session_file), backend.clone(), platform.clone()).expect("the second process"),
    );
    let prompt_calls = backend.prompt_calls.clone();
    gate.add_permits(1);
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("正在继续..."),
        "the restart still reads the absorbed Supplement from the Turn Record"
    );
    wait_for("the Continue prompt", || async {
        (prompt_calls.lock().await.len() >= 2).then_some(())
    })
    .await;
    assert_eq!(
        prompt_calls.lock().await.last().cloned(),
        Some(with_platform_context(CONTINUE_PROMPT)),
        "the continuation was submitted after the restart: {:?}",
        prompt_calls.lock().await
    );
}

/// The button payload is exactly the action, the session, the Turn anchor and
/// the directory: no prompt, no skills, no reply target (#510 / AC10).
#[tokio::test]
async fn the_continue_button_carries_action_session_anchor_and_directory() {
    let (_dir, _app, _backend, platform, _gate) = error_card_app().await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    let button = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "continue")
        .expect("the Error card offers Continue");
    assert_eq!(button["text"]["content"].as_str().unwrap(), "▶️ 继续");
    assert_eq!(
        value_keys(&button["value"]),
        ["action", "anchor", "directory", "session_id"],
        "the Continue payload is exactly these keys: {}",
        button["value"]
    );
    assert_eq!(button["value"]["session_id"], "ses_test");
    assert_eq!(button["value"]["directory"], fixture_dir("work"));
    assert_eq!(
        value_keys(&button["value"]["anchor"]),
        ["created_ms", "message_id"],
        "the anchor is the Turn's message identity plus its server time: {}",
        button["value"]["anchor"]
    );
    assert_eq!(button["value"]["anchor"]["message_id"], ANCHOR);
    assert_eq!(button["value"]["anchor"]["created_ms"], 1_000);
}

/// AC5: a live Session is re-attached, never prompted, and the card leaves its
/// terminal Error state.
#[tokio::test]
async fn continue_on_a_live_session_reattaches_and_submits_nothing() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(crate::backend::types::SessionStatus::Busy))
        .await;
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("已重新接入运行"));

    wait_for_card_update(
        &platform,
        "the re-attached live card",
        CardUpdates::Latest,
        |card| card_header(card).contains(vocab::PHASE_RESPONDING),
    )
    .await;
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a live run must never be prompted: {:?}",
        backend.prompt_calls.lock().await
    );
    assert_ne!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Error),
        "the card leaves its terminal state on a re-attach"
    );
}

/// AC6: an anchor older than the Session's newest user message submits nothing,
/// returns the stale toast and repaints the card without the button.
#[tokio::test]
async fn continue_with_a_stale_anchor_is_refused_and_repaints_without_the_button() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    // A user message newer than the clicked card's anchor: the conversation
    // has already moved on.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));

    wait_for_card_update(
        &platform,
        "the stale card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    let repainted = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(
        card_header(&repainted),
        "❌ 出错",
        "the ending itself is unchanged"
    );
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

/// AC6 on a fresh process: with no in-memory card to repaint, the stale click's
/// ACK restamps the clicked card's own body — content kept, ending header kept,
/// controls stripped, the refusal line added — so the button goes without the
/// content going too, and nothing is submitted.
#[tokio::test]
async fn a_stale_click_without_an_accumulator_answers_with_a_card_without_the_button() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    // A user message newer than the clicked card's anchor: the conversation
    // has already moved on.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    // The clicked message's rendered card, as a whole-card read returns it.
    platform.given_card_view(CARD_ID, rendered_ending_view());
    let value = continue_value(&platform).await;
    // A fresh process: the in-memory card map is empty, so no repaint can be
    // issued for the clicked message.
    app.cards_handle().remove("ses_test").await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));

    let card = result
        .card
        .expect("the ack replaces the clicked card, so its button goes");
    assert!(
        !card.to_string().contains(r#""action":"continue""#),
        "the stale ack carries no Continue button: {card}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "a stale marker card offers no button at all: {card}"
    );
    assert_eq!(
        card_header(&card),
        "❌ 出错",
        "the stale refusal leaves the ending's own header: {card}"
    );
    assert!(
        card_text(&card).contains("这张卡已经过期，会话已经继续过了"),
        "the stale ack records its refusal on the card: {card}"
    );
    assert!(
        card_text(&card).contains("失败之前的内容 FAILED_TEXT"),
        "the clicked card keeps its content (#1237): {card}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// An unreadable (failed/timed-out) transcript cannot prove the card fresh, so
/// the click must not guess: it refuses with its own toast, releases both
/// claims, and leaves the button usable for a later click.
#[tokio::test]
async fn continue_with_an_unreadable_transcript_refuses_and_keeps_the_button() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let prompt_ids = backend.prompt_message_ids.clone();
    let value = continue_value(&platform).await;
    backend.fail_transcript_for("ses_test").await;
    let (result, logs) = capture_logs(app.host_action_on_message(value.clone(), CARD_ID)).await;
    let result = result.expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("无法确认这张卡是否过期，请稍后再试")
    );
    assert!(
        result.card.is_none(),
        "nothing is repainted on an unreadable read"
    );
    assert!(
        logs.contains("transcript is unreadable"),
        "the refusal is typed: {logs}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "an unreadable transcript submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );

    // Both claims went back: once the read heals, the same button decides and
    // submits (never 「正在继续，请稍候」 forever).
    backend.heal_transcript("ses_test").await;
    let second = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the second click is answered too");
    assert_eq!(
        second.toast.as_deref(),
        Some("正在继续..."),
        "the unreadable read released both claims"
    );
    prompt_ids_at(&prompt_ids, 2).await;
    gate.add_permits(1);
}

/// An unreadable status cannot prove the run idle: submitting blind would
/// duplicate a run that may still be live, so the click refuses and leaves the
/// button usable.
#[tokio::test]
async fn continue_with_an_unreadable_status_refuses_and_keeps_the_button() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let prompt_ids = backend.prompt_message_ids.clone();
    let value = continue_value(&platform).await;
    backend
        .session_status_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (result, logs) = capture_logs(app.host_action_on_message(value.clone(), CARD_ID)).await;
    let result = result.expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("无法确认运行状态，请稍后再试"));
    assert!(
        result.card.is_none(),
        "nothing is repainted on an unreadable read"
    );
    assert!(logs.contains("status is unknown"), "the refusal is typed: {logs}");
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "an unreadable status submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );

    // AC10 survives the new policy: a readable Idle status submits again.
    backend
        .session_status_fails
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let second = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the second click is answered too");
    assert_eq!(
        second.toast.as_deref(),
        Some("正在继续..."),
        "the unknown status released both claims"
    );
    prompt_ids_at(&prompt_ids, 2).await;
    gate.add_permits(1);
}

/// An untimed newest user message cannot be ordered by time, but its identity
/// still proves the conversation moved past the clicked anchor: the click
/// refuses as stale instead of submitting a stray prompt.
#[tokio::test]
async fn a_newer_untimed_user_message_makes_the_card_stale() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        // Read after the anchor but carrying no server time at all.
        typed_message(
            "msg_cola_untimed",
            MessageRole::User,
            None,
            vec![text_part("后面又问了一句")],
        ),
    ])];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "an untimed newer message is still a newer message"
    );

    wait_for_card_update(
        &platform,
        "the stale card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    assert!(
        card_buttons(&platform.updated_cards().await.last().cloned().unwrap()).is_empty(),
        "the stale card loses its Continue button"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// Two user messages can share a millisecond; the freshness check is identity,
/// not time. A newer message with the same `created_ms` but a different id is
/// still newer: the click refuses as stale instead of submitting.
#[tokio::test]
async fn a_newer_user_message_in_the_same_millisecond_makes_the_card_stale() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        // A later message the server stamped with the SAME millisecond.
        user("msg_cola_same_ms", 1_000, "同一毫秒的又问一句"),
    ])];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "an equal-ms later message is still not the anchor"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );

    wait_for_card_update(
        &platform,
        "the stale card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    assert!(
        card_buttons(&platform.updated_cards().await.last().cloned().unwrap()).is_empty(),
        "the stale card loses its Continue button"
    );
}

/// AC5 + AC10 after a restart: no accumulator, a live status read, and nothing
/// to re-arm — the click seeds a card for the clicked message from the button's
/// facts, so the follow renders and settles the live run there. No prompt.
#[tokio::test]
async fn continue_on_a_live_session_after_a_restart_seeds_the_clicked_card() {
    use crate::backend::types::SessionStatus;

    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    let value = continue_value(&platform).await;
    // A fresh process: only the button value and the durable mapping survive.
    app.cards_handle().remove("ses_test").await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("已重新接入运行"));
    assert!(
        result.card.is_none(),
        "the seeded card is flushed, not acked in place"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a live run must never be prompted: {:?}",
        backend.prompt_calls.lock().await
    );

    // The follow renders the live run into the clicked message.
    wait_for_card_update(
        &platform,
        "the re-attached live card",
        CardUpdates::Latest,
        |card| card_header(card).contains(vocab::PHASE_RESPONDING),
    )
    .await;

    // The map gained a live card for the session, pointed at the clicked card.
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some(CARD_ID),
        "the seeded card writes the clicked message"
    );
    let state = Turn::card_state(&cards, "ses_test").await;
    assert_ne!(
        state,
        Some(CardState::Error),
        "the terminal ending is gone after the re-attach"
    );
}

/// #1210: the out-of-turn follow resolves its change index at the card's own
/// user message — the anchor the click carried — and spends no "latest" read.
#[tokio::test]
async fn a_follow_settles_its_change_index_at_the_cards_user_message() {
    use crate::backend::types::SessionStatus;
    use crate::backend::{TurnDiff, TurnDiffFile};

    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    backend.session_diff_available.store(true, Ordering::SeqCst);
    *backend
        .session_diff
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(TurnDiff(vec![TurnDiffFile {
        path: "src/a.rs".into(),
        patch: String::new(),
        additions: 2,
        deletions: 1,
        status: "modified".into(),
    }]));
    let value = continue_value(&platform).await;
    // A fresh process: only the button value and the durable mapping survive.
    app.cards_handle().remove("ses_test").await;
    app.host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");

    // The re-attached follow renders the live run, then the session ends and
    // its own terminal read resolves the index.
    wait_for_card_update(&platform, "the re-attached card", CardUpdates::Latest, |card| {
        card_header(card).contains(vocab::PHASE_RESPONDING)
    })
    .await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    wait_for_card_update(&platform, "the ended follow card", CardUpdates::Latest, |card| {
        card_header(card) == "❌ 出错"
    })
    .await;

    let calls = backend.session_diff_calls.lock().await.clone();
    assert_eq!(
        calls.len(),
        2,
        "the failed Turn's read plus the follow's own settle read: {calls:?}"
    );
    assert_eq!(
        calls[1],
        ("ses_test".to_string(), Some(ANCHOR.to_string()), None, Some(0)),
        "the follow's settle read is scoped at the card's user message: {calls:?}"
    );
}

/// AC6 with a LIVE status: the newer user message wins over the live read —
/// the click refuses as stale instead of re-attaching the older card.
#[tokio::test]
async fn a_live_session_with_a_newer_user_message_is_refused_as_stale() {
    use crate::backend::types::SessionStatus;

    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    // A user message newer than the clicked card's anchor: the conversation
    // has already moved on, even though the Session reads live.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "a newer user message outranks the live status"
    );

    wait_for_card_update(
        &platform,
        "the stale card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Error),
        "the ended card is not re-attached"
    );
    let repainted = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_buttons(&repainted).is_empty(),
        "the stale card loses its Continue button: {repainted}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a live run is never prompted: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// The same refusal after a restart: no card to repaint, so the ack carries the
/// marker and the live run is never attached to the older clicked card.
#[tokio::test]
async fn a_live_session_with_a_newer_user_message_after_a_restart_is_refused_as_stale() {
    use crate::backend::types::SessionStatus;

    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let value = continue_value(&platform).await;
    // A fresh process: only the button value and the durable mapping survive.
    app.cards_handle().remove("ses_test").await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "a newer user message outranks the live status"
    );
    let card = result
        .card
        .expect("the ack replaces the clicked card, so its button goes");
    assert!(
        card_buttons(&card).is_empty(),
        "the stale ack offers no Continue button: {card}"
    );
    assert!(
        !app.cards_handle().has("ses_test").await,
        "no card is seeded for the newer run"
    );
    assert!(
        platform
            .updated_cards()
            .await
            .iter()
            .all(|card| !card_header(card).contains(vocab::PHASE_RESPONDING)),
        "the older card never enters a live phase"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a live run is never prompted: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// A TRUNCATED (paged) transcript cannot prove freshness: V2 returns an
/// oldest-first prefix at its cap, so a newer user message may lie beyond it
/// even when the prefix's newest user is the anchor. The click refuses as
/// stale instead of submitting.
#[tokio::test]
async fn a_truncated_transcript_is_refused_as_stale() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() =
        vec![SessionTranscript::new(vec![user(ANCHOR, 1_000, "hi"), failed_message()]).with_truncated()];
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "an unprovable (truncated) read cannot call the card fresh"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a truncated read submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );

    wait_for_card_update(
        &platform,
        "the stale card's repaint",
        CardUpdates::Latest,
        |card| card_text(card).contains("这张卡已经过期，会话已经继续过了"),
    )
    .await;
    assert!(
        card_buttons(&platform.updated_cards().await.last().cloned().unwrap()).is_empty(),
        "the stale card loses its Continue button"
    );
}

/// AC6 needs the button GONE: when the stale repaint's PATCH is permanently
/// refused, the callback's own marker card is the write that retires it.
#[tokio::test]
async fn a_refused_stale_repaint_still_answers_with_the_marker_card() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    // A newer user message: the click refuses as stale.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    // Every card PATCH is permanently refused, so the repaint never lands.
    platform.fail_update(UpdateFailure::Permanent, ALWAYS);
    let value = continue_value(&platform).await;
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));
    let card = result
        .card
        .expect("a refused repaint falls back to the ack marker card");
    assert!(
        card_buttons(&card).is_empty(),
        "the marker card retires the clicked button: {card}"
    );
    assert!(
        card_text(&card).contains("这张卡已经过期，会话已经继续过了"),
        "the marker card records the refusal: {card}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// A slow subtitle read must not eat the click's ack budget: a wedged
/// `session_info` falls back to an empty subtitle, so the bounded status and
/// transcript reads and the refusal/re-attach toast still answer inside the
/// budget instead of being dropped as a silent click.
#[tokio::test]
async fn a_hanging_subtitle_read_does_not_eat_the_ack_budget() {
    use crate::backend::types::SessionStatus;

    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    let value = continue_value(&platform).await;
    // A fresh process: the click's claim has no accumulator subtitle to reuse
    // and reads one, which now hangs.
    app.cards_handle().remove("ses_test").await;
    backend.hang_session_info_reads(1);
    let started = tokio::time::Instant::now();
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click still acks");
    let elapsed = started.elapsed();
    assert_eq!(result.toast.as_deref(), Some("已重新接入运行"));
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "the click answers inside the ack budget: {elapsed:?}"
    );
}

/// A refused (stale) Continue gives its **card** claim back (ADR-0120): the
/// repaint that retires the button can itself be refused — a rate-limited PATCH
/// leaves the old button on screen — so a held claim would answer its every
/// later click with 「正在继续，请稍候」 and never decide again.
#[tokio::test]
async fn a_stale_continue_refusal_gives_the_card_claim_back() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    // A user message newer than the clicked card's anchor: the conversation
    // has already moved on, so both clicks below refuse as stale.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let value = continue_value(&platform).await;
    let first = app
        .host_action_on_message(value.clone(), CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(first.toast.as_deref(), Some("这张卡已经过期，会话已经继续过了"));

    // The button a refused repaint would leave on screen: its next click must
    // decide again (stale again), never fall into the double-click guard.
    let second = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the second click is answered too");
    assert_eq!(
        second.toast.as_deref(),
        Some("这张卡已经过期，会话已经继续过了"),
        "a stale refusal releases the card claim instead of wedging the button"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a stale click submits nothing: {:?}",
        backend.prompt_calls.lock().await
    );
}

/// A live run on a card that can no longer be re-attached gives its claim back
/// too (ADR-0120): `reattach_run` leaves the release to the caller, and the card
/// stays in its ending with a visible Continue — a held claim would answer the
/// next click with 「正在继续，请稍候」 forever.
#[tokio::test]
async fn a_failed_reattach_gives_the_card_claim_back() {
    use crate::backend::types::SessionStatus;

    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let cards = app.cards_handle();
    backend
        .set_session_status("ses_test", Some(SessionStatus::Busy))
        .await;
    let value = continue_value(&platform).await;

    // Park the click's status read, then let the card move on inside the claim
    // (a new Turn replaced the ending): the live run can no longer be
    // re-attached to THIS card.
    let status = backend.hold_next_status_read();
    let click = {
        let app = Arc::clone(&app);
        let value = value.clone();
        tokio::spawn(async move { app.host_action_on_message(value, CARD_ID).await })
    };
    wait_for("the Continue status read", || async {
        (backend.status_gate_entered.load(Ordering::SeqCst) > 0).then_some(())
    })
    .await;
    Turn::set_card_state(&cards, "ses_test", CardState::Done).await;
    status.add_permits(1);
    let result = click.await.unwrap().expect("the click acks");
    assert_eq!(
        result.toast.as_deref(),
        Some("运行仍在进行，但无法重挂这张卡，请稍后再试")
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "a live run is never prompted"
    );

    // The card is an ending again with a working Continue: its next click must
    // decide (and submit here), not answer 「正在继续，请稍候」. The status is a
    // READABLE Idle — an unknown read refuses by policy now (see
    // `continue_with_an_unreadable_status_refuses_and_keeps_the_button`).
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;
    backend
        .set_session_status("ses_test", Some(SessionStatus::Idle))
        .await;
    let second = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the second click is answered too");
    assert_eq!(
        second.toast.as_deref(),
        Some("正在继续..."),
        "the failed re-attach released the card claim"
    );
    gate.add_permits(1);
}

/// AC4 + AC10: with no accumulator (a fresh process) the click still submits
/// [`CONTINUE_PROMPT`] from the button value and the durable session mapping,
/// and the ack repaints the clicked message `FollowedUp` — header 「↩️ 已继续」,
/// the follow-up line, no Continue button — since `Turn::start` has no
/// in-memory card to mark.
#[tokio::test]
async fn continue_without_an_accumulator_still_submits_the_prompt() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let value = continue_value(&platform).await;
    let prompt_calls = backend.prompt_calls.clone();
    let prompt_ids = backend.prompt_message_ids.clone();
    // A fresh process: the in-memory card map is empty, only the durable
    // session mapping (and the clicked card's own id) survive.
    app.cards_handle().remove("ses_test").await;
    platform.given_card_view(CARD_ID, rendered_ending_view());
    let result = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));

    // AC4 after a restart: `Turn::start` cannot mark a card the map does not
    // hold, so the ack carries the FollowedUp marker itself — over the clicked
    // card's own body, which must keep its content (#1237).
    let card = result
        .card
        .expect("the ack repaints the clicked card after a restart");
    assert_eq!(card_header(&card), "↩️ 已继续");
    assert!(
        card_text(&card).contains("已继续，见下方新卡片"),
        "the failed card points at the new one: {card}"
    );
    assert!(
        card_text(&card).contains("失败之前的内容 FAILED_TEXT"),
        "the failed content is kept (#1237): {card}"
    );
    assert!(
        !card.to_string().contains(r#""action":"continue""#),
        "the FollowedUp marker offers no Continue button: {card}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "the FollowedUp marker offers no button at all: {card}"
    );

    let ids = prompt_ids_at(&prompt_ids, 2).await;
    assert_eq!(
        prompt_calls.lock().await.clone(),
        vec![
            with_platform_context("hi"),
            with_platform_context(CONTINUE_PROMPT)
        ],
        "the click needs only the button value + the durable mapping"
    );
    let first = ids[0].clone().unwrap();
    let continued = ids[1].clone().unwrap();
    assert_ne!(first, continued, "Continue always mints a fresh id");
    gate.add_permits(1);
}

/// AC6's stale-check-to-submit race: the click judged its anchor fresh, but by
/// the time the submission holds the inflight guard a newer user message is the
/// Session's newest. `Turn::start`'s re-check aborts the submission — nothing is
/// prompted or posted — instead of continuing into the newer conversation.
#[tokio::test]
async fn a_recovery_whose_anchor_is_no_longer_newest_submits_nothing() {
    let (_dir, app, backend, _platform, _gate) = error_card_app().await;
    // The transcript has moved on: the anchor is no longer the newest user
    // message, although the click's own read judged it fresh.
    *backend
        .transcript_scripts
        .lock()
        .await
        .get_mut("ses_test")
        .unwrap() = vec![SessionTranscript::new(vec![
        user(ANCHOR, 1_000, "hi"),
        failed_message(),
        user("msg_cola_newer", 3_000, "后面又问了一句"),
    ])];
    let mut recovery = context("ses_test", CONTINUE_PROMPT, None);
    recovery.is_recovery = true;
    recovery.expected_anchor = Some(crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new(ANCHOR),
        created_ms: 1_000,
    });
    let turn = Turn::run(&app.turn_handles(), recovery)
        .await
        .expect("the re-check is answered, not an error");
    assert_eq!(
        turn,
        crate::bridge::turn::PromptOutcome::NotAccepted,
        "a moved-on anchor aborts the recovery"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "only the original prompt ran: {:?}",
        backend.prompt_calls.lock().await
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Error),
        "nothing was marked or posted for the aborted recovery"
    );
}

/// The four-key Continue button cannot carry the group facts (AC4), so a
/// restart's click learns them from the durable SessionEntry: the group Turn
/// persists its requester/is_group, and a click whose claim read them carries
/// them into the new Turn — which re-persists them even after the entry is
/// wiped in between (a group Completion Notice can still fire).
#[tokio::test]
async fn a_group_continue_after_a_restart_keeps_the_requester_facts() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.fail_prompts(1, "Simulated provider failure");
    mock.given_transcript("ses_test", vec![failed_window(ANCHOR)]);
    let gate = mock.hold_prompts();
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    app.turn_follow_read_timeout_ms.store(50, Ordering::Relaxed);

    gate.add_permits(1);
    let mut group = context("ses_test", "hi", Some(ANCHOR));
    group.is_group = true;
    group.requester_open_id = Some("ou_requester".into());
    Turn::run(&app.turn_handles(), group).await.unwrap();
    wait_for_card_update(&platform, "the Error card", CardUpdates::Latest, |card| {
        card_header(card) == "❌ 出错"
    })
    .await;

    // The Turn persisted the prompt origin on the durable entry.
    let entry_facts = |app: &Arc<App>| {
        let app = Arc::clone(app);
        async move {
            let store = app.sessions.lock().await;
            store
                .entry_for_session("ses_test")
                .map(|entry| (entry.requester_open_id.clone(), entry.is_group))
        }
    };
    assert_eq!(
        entry_facts(&app).await,
        Some((Some("ou_requester".into()), true)),
        "a group Turn persists its requester facts"
    );

    // A fresh process: only the button value and the durable mapping survive.
    app.cards_handle().remove("ses_test").await;
    let value = continue_value(&platform).await;

    // Park the click AFTER its claim (which read the durable facts) and before
    // the submission, then wipe the entry: only the click's carried facts can
    // put them back.
    let status = backend.hold_next_status_read();
    let click = {
        let app = Arc::clone(&app);
        tokio::spawn(async move { app.host_action_on_message(value, CARD_ID).await })
    };
    wait_for("the Continue status read", || async {
        (backend.status_gate_entered.load(Ordering::SeqCst) > 0).then_some(())
    })
    .await;
    app.sessions
        .lock()
        .await
        .update("ses_test", |entry| {
            entry.requester_open_id = None;
            entry.is_group = false;
        })
        .unwrap();
    status.add_permits(1);
    let result = click.await.unwrap().expect("the click acks");
    assert_eq!(result.toast.as_deref(), Some("正在继续..."));

    wait_for("the group facts are re-persisted", || async {
        (entry_facts(&app).await == Some((Some("ou_requester".into()), true))).then_some(())
    })
    .await;
    gate.add_permits(1);
}

/// A double click submits once; the second click is refused with its own toast.
#[tokio::test]
async fn a_double_click_submits_only_once() {
    let (_dir, app, backend, platform, gate) = error_card_app().await;
    let prompt_ids = backend.prompt_message_ids.clone();
    let value = continue_value(&platform).await;

    let first = app
        .host_action_on_message(value.clone(), CARD_ID)
        .await
        .expect("the first click acks");
    let second = app
        .host_action_on_message(value, CARD_ID)
        .await
        .expect("the second click is answered too, never silent");
    assert_eq!(first.toast.as_deref(), Some("正在继续..."));
    assert_eq!(second.toast.as_deref(), Some("正在继续，请稍候"));

    let ids = prompt_ids_at(&prompt_ids, 2).await;
    assert_eq!(ids.len(), 2, "exactly one Continue submit: {ids:?}");
    gate.add_permits(1);
}

/// The retired `retry` value on a pre-upgrade card toasts and submits nothing
/// (the bug this ticket removes was its silence).
#[tokio::test]
async fn a_pre_upgrade_retry_callback_toasts_and_submits_nothing() {
    let (_dir, app, backend, _platform, _gate) = error_card_app().await;
    let (result, logs) = capture_logs(app.host_action_on_message(
        serde_json::json!({ "action": "retry", "session_id": "ses_test" }),
        CARD_ID,
    ))
    .await;
    let result = result.expect("a pre-upgrade callback is answered");
    assert_eq!(result.toast.as_deref(), Some("这张卡来自旧版本，请重新发送消息"));
    assert!(logs.contains("pre-upgrade"), "the refusal is logged: {logs}");
    assert_eq!(
        backend.prompt_calls.lock().await.len(),
        1,
        "nothing may be submitted for a pre-upgrade card"
    );
}

/// A Continue callback with no anchor cannot decide freshness; it refuses with
/// its own typed WARN and toast.
#[tokio::test]
async fn continue_without_an_anchor_toasts_and_submits_nothing() {
    let (_dir, app, backend, _platform, _gate) = error_card_app().await;
    let (result, logs) = capture_logs(app.host_action_on_message(
        serde_json::json!({ "action": "continue", "session_id": "ses_test" }),
        CARD_ID,
    ))
    .await;
    let result = result.expect("the click is answered");
    assert_eq!(
        result.toast.as_deref(),
        Some("这张卡缺少继续所需的信息，请重新发送消息")
    );
    assert!(
        logs.contains("carries no usable anchor"),
        "the refusal is typed: {logs}"
    );
    assert_eq!(backend.prompt_calls.lock().await.len(), 1);
}

/// A Continue click on a card that is no longer continuable (here a Done card)
/// toasts its own reason and submits nothing.
#[tokio::test]
async fn continue_on_a_non_terminal_recovery_card_toasts_wrong_state() {
    let (_dir, app, backend, platform, _gate) = error_card_app().await;
    let value = continue_value(&platform).await;
    // The card moved on (a later Turn replaced the ending with a live one).
    Turn::set_card_state(&app.cards_handle(), "ses_test", CardState::Done).await;
    let (result, logs) = capture_logs(app.host_action_on_message(value, CARD_ID)).await;
    let result = result.expect("the click is answered");
    assert_eq!(result.toast.as_deref(), Some("这张卡已经不能继续了"));
    assert!(
        logs.contains("not in a continuable state"),
        "the refusal is typed: {logs}"
    );
    assert_eq!(backend.prompt_calls.lock().await.len(), 1);
}

/// A click naming no routable Session is answered, never dropped.
#[tokio::test]
async fn continue_without_a_session_toasts_and_submits_nothing() {
    let (_dir, app, backend, _platform, _gate) = error_card_app().await;
    let (result, logs) =
        capture_logs(app.host_action_on_message(serde_json::json!({ "action": "continue" }), CARD_ID)).await;
    let result = result.expect("the click is answered");
    assert_eq!(result.toast.as_deref(), Some("无法继续：找不到这个会话"));
    assert!(
        logs.contains("names no routable session"),
        "the refusal is typed: {logs}"
    );
    assert_eq!(backend.prompt_calls.lock().await.len(), 1);
}

/// A promptless external Error offers no Continue button at all (#568): there
/// is nothing to resume from the Host's side.
#[tokio::test]
async fn a_promptless_error_card_offers_no_continue_button() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut failed = assistant(2_000, "外部运行失败");
    failed.error = Some("provider 503".into());
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            user("msg_user", 1_000, "跑一下"),
            failed,
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;

    // An external render: no prompt was recorded on the accumulator.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some(CARD_ID)).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;
    Turn::set_turn_anchor(
        &cards,
        "ses_test",
        &crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("msg_user"),
            created_ms: 1_000,
        },
    )
    .await;
    Turn::flush_card(&cards, "ses_test").await;

    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert_eq!(card_header(&card), "❌ 出错");
    assert!(
        card_buttons(&card).is_empty(),
        "a promptless external Error offers no dead Continue: {card}"
    );
}
