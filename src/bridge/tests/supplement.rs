//! The Supplement routing decision (ADR-0062) and the Card Chain splits it
//! selects (ADR-0043): a message that lands below a session's live card while
//! cola OWNS the live chain (the in-flight guard a Turn holds or its follow
//! inherits, or a chain a live renderer owns) splits the chain at that message
//! — the previous card keeps everything before the split, and the continuation
//! card is the supplement's reply, carrying the receipt line plus only the
//! content that arrives after it (a delta handoff, like a size split). The old
//! text acknowledgement is gone; commands never split the chain. With no owned
//! chain the message starts a new Turn instead, and the Backend's advisory
//! status read only picks that card's opening line — a stale "live" can never
//! strand the message in a split that has no owned card to continue.

use std::sync::Arc;

use crate::backend::{MessageRole, SessionTranscript, ToolStatus};
use crate::bridge::test_support::*;
use crate::feishu::card::CardState;

/// One question with a single option, for the two-question fixtures below.
fn question_fixture(text: &str, header: &str, label: &str) -> crate::backend::types::QuestionInfo {
    use crate::backend::types::{QuestionInfo, QuestionOption};
    QuestionInfo {
        question: text.into(),
        header: header.into(),
        options: vec![QuestionOption {
            label: label.into(),
            description: String::new(),
            ..Default::default()
        }],
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    }
}

/// The question request the question flow replays and replies to.
fn question_request(request_id: &str, session_id: &str) -> crate::backend::types::QuestionRequest {
    crate::backend::types::QuestionRequest {
        id: request_id.into(),
        session_id: session_id.into(),
        questions: vec![
            question_fixture("选目录", "目录", "/a"),
            question_fixture("选分支", "分支", "main"),
        ],
        ..Default::default()
    }
}

/// Seed the session's live card (content `text`, id `om_live`) and the in-flight
/// guard, so the next message takes the supplement path.
async fn seed_live_turn(app: &Arc<App>, session_id: &str, text: &str) {
    let cards = app.cards_handle();
    Turn::seed_card(&cards, session_id, Some("om_live")).await;
    Turn::set_card_state(&cards, session_id, CardState::Streaming).await;
    Turn::push_text(&cards, session_id, text).await;
    Turn::set_reply_target(&cards, session_id, "msg_1").await;
    app.inflight.lock().await.insert(session_id.to_string());
}

/// `count` segments of exactly one card's text budget, each stamped with a
/// unique marker, so one segment lands on one card and assertions can name the
/// slice they expect.
fn marked_slices(count: usize) -> String {
    let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
    (0..count)
        .map(|i| {
            let marker = format!("【S{i:02}】");
            format!("{marker}{}", "长".repeat(max - marker.chars().count()))
        })
        .collect()
}

/// The latest continuation card (`ReplyCard`) the platform recorded.
async fn continuation(platform: &RecordingPlatform) -> (String, serde_json::Value) {
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::ReplyCard { reply_to, card } => Some((reply_to.clone(), card.clone())),
            _ => None,
        })
        .expect("a continuation card must have been sent")
}

/// The latest in-place update of `message_id`, as a string.
async fn last_update_of(platform: &RecordingPlatform, message_id: &str) -> String {
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage {
                message_id: mid,
                card,
            } if mid == message_id => Some(card.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no update for {message_id}"))
}

fn has(card: &serde_json::Value, needle: &str) -> bool {
    card_text(card).contains(needle)
}

/// Every continuation card that replied to a supplement message, in call order.
fn supplement_continuations(calls: &[PlatformCall]) -> Vec<serde_json::Value> {
    calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { reply_to, card } if reply_to.starts_with("msg_sup") => {
                Some(card.clone())
            }
            _ => None,
        })
        .collect()
}

/// The supplement is sent to the Backend fire-and-forget, and the live card
/// splits at it: the previous card is finalized with everything before the
/// split, the continuation replies to the supplement with the receipt (and
/// only later content), and becomes the tracked live card — no separate
/// acknowledgement message.
#[tokio::test]
async fn supplement_splits_the_chain_and_the_continuation_takes_over() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下，改用方案 B".into(),
        None,
    ))
    .await;

    // No acknowledgement message: only the previous card's finalization and
    // the continuation.
    assert!(
        platform.texts().await.is_empty(),
        "no reply_text acknowledgement may be sent: {:?}",
        platform.calls.lock().await
    );

    // The previous card ends with the standard split header and KEEPS the
    // content shown before the split (the handoff is a delta, not a copy).
    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        finalized.contains("部分完成，继续中"),
        "the previous card must wear the standard split header: {finalized}"
    );
    assert!(
        finalized.contains("第一段进度。"),
        "the previous card keeps everything before the split: {finalized}"
    );
    assert!(
        !finalized.contains("📨 已收到补充"),
        "the receipt records the supplement on the continuation only: {finalized}"
    );

    // The continuation replies to the supplement and carries ONLY the delta:
    // the receipt, never the content already finalized on the previous card.
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(
        reply_to, "msg_sup",
        "the continuation must reply to the supplement message"
    );
    assert!(
        !has(&card, "第一段进度。"),
        "the continuation must not re-render the finalized content: {card}"
    );
    assert!(
        has(&card, "📨 已收到补充"),
        "the receipt must ride the continuation: {card}"
    );

    // The chain is re-anchored: the continuation is the tracked live card and
    // the split is consumed.
    {
        let cards = app.cards_handle();
        assert_eq!(
            Turn::card_message_id(&cards, "ses_test").await.as_deref(),
            Some("msg_reply")
        );
        assert_eq!(
            Turn::reply_target(&cards, "ses_test").await.as_deref(),
            Some("msg_sup")
        );
        assert!(
            !Turn::has_pending_split(&cards, "ses_test").await,
            "the split must be consumed"
        );
        assert!(
            Turn::card_is_live(&cards, "ses_test").await,
            "a continuation that fits is the new live card"
        );
    }

    // Later flushes target the continuation, not the finalized card.
    Turn::push_text(&app.cards_handle(), "ses_test", "后续进度。").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    let last_update = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } => Some((message_id.clone(), card.clone())),
            _ => None,
        })
        .expect("a later flush");
    assert_eq!(
        last_update.0, "msg_reply",
        "later updates must target the continuation: {calls:?}"
    );
    assert!(has(&last_update.1, "后续进度。"));
}

/// ADR-0062 (spec #434, ticket #435): the Backend's status read is ADVISORY,
/// never the routing key. A stale `Busy` while cola owns no live chain must
/// NOT route the message as a Supplement: `split_card_chain` would find no
/// owned card to continue and the message would be silently absorbed. The
/// message starts a new Turn instead, whose card replies to it and opens with
/// the merge line; the V2 prompt still carries the steer delivery, so a
/// genuinely live run merges it exactly as a Supplement would.
///
/// Both unowned shapes are covered: a terminal card from a finished turn (a
/// chain no renderer owns) and no card at all — the #428 incident, where the
/// card died with the restart. The ownership verdict classifies them
/// differently (an ended card vs the absent key), so both must reach the same
/// route.
#[tokio::test]
async fn a_stale_live_read_with_no_owned_chain_starts_a_turn_with_the_merge_line() {
    for seed_terminal_card in [true, false] {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = MockBackend::new(realistic_parts());
        // The stale read: the advisory read (the first one) says Busy, while
        // every read after it serves the map — idle. The scenario is a stale
        // status, not a live run cola must observe.
        backend.busy_then_idle_once();
        let backend = Arc::new(backend);
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        seed_session(&app, "ses_test", &fixture_dir("work")).await;

        let cards = app.cards_handle();
        if seed_terminal_card {
            // An old, settled card: a chain no renderer owns.
            Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
            Turn::set_card_state(&cards, "ses_test", CardState::Done).await;
            Turn::push_text(&cards, "ses_test", "上一轮回答。").await;
            Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
        }
        assert!(!app.inflight.lock().await.contains("ses_test"));

        app.handle_message(incoming(
            "msg_sup".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "补充一下，改用方案 B".into(),
            None,
        ))
        .await;

        // The advisory status was read...
        assert!(
            backend
                .session_status_reads
                .lock()
                .await
                .iter()
                .any(|sid| sid == "ses_test"),
            "seed_terminal_card={seed_terminal_card}: the advisory status must be read: {:?}",
            backend.session_status_reads.lock().await
        );
        // ...and did NOT route: the message was submitted as a new Turn, never
        // answered busy (the routing decision is cola's, not the guard's).
        assert!(
            backend
                .prompt_calls
                .lock()
                .await
                .iter()
                .any(|text| text == &with_platform_context("补充一下，改用方案 B")),
            "seed_terminal_card={seed_terminal_card}: the message must ride a new Turn's prompt: {:?}",
            backend.prompt_calls.lock().await
        );
        assert!(
            !platform
                .texts()
                .await
                .iter()
                .any(|text| text.contains("还在处理中")),
            "seed_terminal_card={seed_terminal_card}: the new Turn must not be refused busy: {:?}",
            platform.calls.lock().await
        );
        // The new card replies to the message and opens with the merge line.
        let (reply_to, card) = continuation(&platform).await;
        assert_eq!(reply_to, "msg_sup", "the new Turn's card replies to the message");
        assert!(
            has(&card, "📨 已收到，将并入当前运行"),
            "seed_terminal_card={seed_terminal_card}: the advisory-live card opens with the merge line: {card}"
        );
        // The line persists across the Turn's own flushes: the card owns the
        // message from its first send to its settle.
        let settled = last_update_of(&platform, "msg_reply").await;
        assert!(
            settled.contains("📨 已收到，将并入当前运行"),
            "seed_terminal_card={seed_terminal_card}: the merge line stays on the Turn's card: {settled}"
        );
        // Nothing owned the chain a supplement split would have continued: the
        // old card (when one exists) was never split and no continuation with
        // the supplement receipt was sent.
        let calls = platform.calls.lock().await.clone();
        if seed_terminal_card {
            assert!(
                !calls.iter().any(|c| matches!(
                    c,
                    PlatformCall::UpdateMessage { message_id, card }
                        if message_id == "om_live" && card_text(card).contains("部分完成，继续中")
                )),
                "the unowned card must not be finalized by a supplement split: {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c, PlatformCall::ReplyCard { card, .. } if has(card, "📨 已收到补充"))),
            "no supplement continuation may be sent: {calls:?}"
        );
        // The new Turn took the session's card chain over; its guard was
        // released when it settled.
        assert_eq!(
            Turn::card_message_id(&cards, "ses_test").await.as_deref(),
            Some("msg_reply"),
            "seed_terminal_card={seed_terminal_card}: the new Turn's card is the tracked live card"
        );
        assert!(
            !app.inflight.lock().await.contains("ses_test"),
            "seed_terminal_card={seed_terminal_card}: the guard is released when the Turn settles"
        );
    }
}

/// ADR-0062: with no owned chain and an advisory read that is NOT live — idle,
/// or unreadable (a failed read) — the new Turn's card is an ordinary loading
/// card. The merge line would promise a merge that is not happening.
#[tokio::test]
async fn a_non_live_advisory_read_starts_a_turn_with_an_ordinary_card() {
    for unreadable in [false, true] {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        if unreadable {
            backend.status_read_fails("session status read down");
        }
        let backend = Arc::new(backend);
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        seed_session(&app, "ses_test", &fixture_dir("work")).await;

        // The `unreadable` arm's status read fails for the whole turn, so a
        // Settled ending keeps observing until the lost-contact grace (spec
        // #602 review); bound it and the render poll (as the migrated lifecycle
        // tests do) so the inline handler returns promptly. The card assertions
        // are unchanged — the ordinary loading card still lands.
        app.turn_render_poll_ms
            .store(5, std::sync::atomic::Ordering::Relaxed);
        app.turn_follow_grace_ms
            .store(50, std::sync::atomic::Ordering::Relaxed);

        app.handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "普通提问".into(),
            None,
        ))
        .await;

        assert!(
            backend
                .prompt_calls
                .lock()
                .await
                .iter()
                .any(|text| text == &with_platform_context("普通提问")),
            "unreadable={unreadable}: the message must still run: {:?}",
            backend.prompt_calls.lock().await
        );
        // EVERY card this Turn sends to the message is ordinary — the FIRST
        // one (the loading card the criterion means) included, not only the
        // settled one.
        let cards: Vec<serde_json::Value> = platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::ReplyCard { reply_to, card } if reply_to == "msg_1" => Some(card.clone()),
                _ => None,
            })
            .collect();
        assert!(!cards.is_empty(), "the Turn must send its loading card");
        assert!(
            card_header(&cards[0]).contains(crate::feishu::card::vocab::PHASE_WAITING),
            "unreadable={unreadable}: the first card is the ordinary loading card: {}",
            cards[0]
        );
        for (i, card) in cards.iter().enumerate() {
            assert!(
                !has(card, "📨 已收到，将并入当前运行"),
                "unreadable={unreadable}: card {i} must not carry the merge line: {card}"
            );
        }
    }
}

/// A split while a tool is running: the panel is live tail content (ADR-0045),
/// so the finalized card finalizes WITHOUT it and the continuation — the new
/// live card — carries it, its header still naming the Turn's running tool
/// instead of falling back to "✍️ responding". A tool that already finished is not
/// running, so it does not leak into the continuation's header.
#[tokio::test]
async fn a_split_continuation_takes_the_running_tool_panel_over() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let bash = |status: ToolStatus| {
        crate::feishu::card::tool_render::ToolPanel::for_test(
            "bash",
            status,
            Some(serde_json::json!({"command": "sleep 30"})),
            None,
        )
    };
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "开始分析。").await;
    Turn::push_tool(&cards, "ses_test", "call_bash", bash(ToolStatus::Running)).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // A running panel must never freeze on a finalized card...
    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        !finalized.contains("bash"),
        "a finalized card must not carry a running panel: {finalized}"
    );
    // ...it continues on the live continuation, whose header still says the
    // Turn is executing it — not the bare streaming label.
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(
        has(&card, "bash"),
        "the continuation must carry the running panel: {card}"
    );
    let header = card["header"]["title"]["content"].as_str().unwrap();
    assert!(
        header.starts_with("⏳ bash"),
        "the continuation header must show the Turn's running tool: {card}"
    );
}

/// #243 / ADR-0045: the tool completes after the split. Its result renders on
/// the continuation — the live card — never on the finalized one, and never
/// nowhere (the bug this fixes).
#[tokio::test]
async fn a_tool_completing_after_the_split_renders_on_the_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "开始分析。").await;
    Turn::push_tool(
        &cards,
        "ses_test",
        "call_bash",
        crate::feishu::card::tool_render::ToolPanel::for_test(
            "bash",
            ToolStatus::Running,
            Some(serde_json::json!({"command": "sleep 30"})),
            None,
        ),
    )
    .await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    Turn::set_turn_anchor(&cards, "ses_test", &turn_anchor(0)).await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // The tool settles through the render path the poll uses: `sleep 30`
    // completes and its output lands.
    let transcript = SessionTranscript::new(vec![typed_message(
        "a1",
        MessageRole::Assistant,
        Some(1),
        vec![tool_part(
            "bash",
            "call_bash",
            ToolStatus::Completed,
            serde_json::json!({ "command": "sleep 30" }),
            "done",
        )],
    )]);
    crate::bridge::turn::Turn::render_and_flush(
        &app.cards_handle(),
        &app.sessions_handle(),
        &app.client,
        &app.requests_handle(),
        "ses_test",
        &transcript,
    )
    .await;

    // The completion renders on the continuation, in its live tail...
    let updated = last_update_of(&platform, "msg_reply").await;
    assert!(
        updated.contains("done") && updated.contains("✅ bash"),
        "the completion must render on the continuation: {updated}"
    );
    // ...and the finalized card stays frozen without it.
    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        !finalized.contains("done"),
        "the finalized card must keep its pre-split slice: {finalized}"
    );
}

/// The same split with the tool already finished: the continuation's header
/// falls back to the streaming label — the override is the live selection, so
/// a finished tool disappears naturally.
#[tokio::test]
async fn a_finished_tool_does_not_leak_into_the_continuation_header() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "开始分析。").await;
    Turn::push_tool(
        &cards,
        "ses_test",
        "call_bash",
        crate::feishu::card::tool_render::ToolPanel::for_test(
            "bash",
            ToolStatus::Completed,
            Some(serde_json::json!({"command": "sleep 30"})),
            Some("done"),
        ),
    )
    .await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let (_, card) = continuation(&platform).await;
    let header = card["header"]["title"]["content"].as_str().unwrap();
    assert!(
        header.starts_with("✍️ responding"),
        "a finished tool must not show in the continuation header: {card}"
    );
}

/// A supplement that lands while the loading card's reply is still in flight
/// (the turn-startup window) is not lost: the live card session already exists,
/// the split is requested on it, and the first flush after the card id lands
/// serves the continuation.
#[tokio::test]
async fn supplement_during_the_loading_card_round_trip_still_splits() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    // The session is created at the default directory and then prompted.
    cfg.bridge.work_dir = Some(fixture_work_dir());
    let backend = MockBackend::new(realistic_parts());
    let async_calls = backend.prompt_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    // Park the loading card's reply: the turn holds the inflight guard and its
    // card session, but the card id has not landed yet.
    let (entered, release) = platform.pause("reply", "msg_1");
    let prompt = {
        let app = app.clone();
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_1".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "分析一下目录".into(),
                None,
            ))
            .await;
        })
    };
    entered.notified().await;

    // The supplement arrives in that window.
    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // The split could not be served yet (no card id), but it is not dropped.
    {
        let cards = app.cards_handle();
        assert!(
            Turn::card_message_id(&cards, "ses_test").await.is_none(),
            "the loading reply is still parked"
        );
        assert!(
            Turn::has_pending_split(&cards, "ses_test").await,
            "the split waits for the card id instead of being lost"
        );
    }
    assert!(
        async_calls.lock().await.iter().any(|c| c.contains("补充一下")),
        "the supplement must still reach the backend"
    );

    release.notify_one();
    prompt.await.unwrap();

    // Once the id lands, the turn's flush serves the deferred split: the
    // previous card is finalized with the answer that had rendered before the
    // split, and the continuation carries only the receipt.
    let calls = platform.calls.lock().await.clone();
    let continuation = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::ReplyCard { reply_to, card } if reply_to == "msg_sup" => Some(card.clone()),
            _ => None,
        })
        .expect("the deferred split must be served");
    assert!(
        has(&continuation, "📨 已收到补充"),
        "the receipt must ride the continuation: {continuation}"
    );
    assert!(
        !has(&continuation, "当前目录有 src/ 和 Cargo.toml。"),
        "content finalized before the split must not be repeated: {continuation}"
    );
    let finalized = last_update_of(&platform, "msg_reply").await;
    assert!(
        finalized.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the answer stays on the finalized card: {finalized}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::ReplyText { text, .. } if text.contains("已收到补充"))),
        "no text acknowledgement may be sent: {calls:?}"
    );
    assert!(
        matches!(calls.last(), Some(PlatformCall::ReplyCard { .. })),
        "the continuation stays the newest message: {calls:?}"
    );
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("msg_reply")
    );
    assert!(!Turn::has_pending_split(&cards, "ses_test").await);
    assert!(
        Turn::card_is_live(&cards, "ses_test").await,
        "the continuation is the live card"
    );
}

/// Several supplements queued while the card id is still absent (the startup
/// window) are served by exactly ONE continuation: it replies to the NEWEST
/// queued supplement and carries one receipt per supplement, in arrival order.
/// No supplement is coalesced away and no busy notice is sent.
#[tokio::test]
async fn supplements_queued_in_the_startup_window_share_one_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    // The session is created at the default directory and then prompted.
    cfg.bridge.work_dir = Some(fixture_work_dir());
    let backend = MockBackend::new(realistic_parts());
    let async_calls = backend.prompt_calls.clone();
    let async_ids = backend.prompt_message_ids.clone();
    let (app, platform) = build_app(cfg, backend).await;

    // Park the loading card's reply: the turn holds the inflight guard and its
    // card session, but the card id has not landed yet.
    let (entered, release) = platform.pause("reply", "msg_1");
    let prompt = {
        let app = app.clone();
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_1".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "分析一下目录".into(),
                None,
            ))
            .await;
        })
    };
    entered.notified().await;

    // Two supplements arrive in that window and queue in arrival order.
    app.handle_message(incoming(
        "msg_sup_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一".into(),
        None,
    ))
    .await;
    app.handle_message(incoming(
        "msg_sup_2".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充二".into(),
        None,
    ))
    .await;
    {
        let cards = app.cards_handle();
        assert!(
            Turn::card_message_id(&cards, "ses_test").await.is_none(),
            "the loading reply is still parked"
        );
        assert!(
            cards.chains.turn_record("ses_test").is_none(),
            "the anchor is not captured in this window"
        );
        let queued: Vec<String> = Turn::pending_splits(&cards, "ses_test")
            .await
            .into_iter()
            .map(|(reply_to, _)| reply_to)
            .collect();
        assert_eq!(
            queued,
            vec!["msg_sup_1", "msg_sup_2"],
            "both supplements queue, in arrival order"
        );
    }

    release.notify_one();
    prompt.await.unwrap();

    // ONE continuation serves the batch, anchored at the newest supplement,
    // with one receipt per queued supplement.
    let calls = platform.calls.lock().await.clone();
    let continuations: Vec<(String, serde_json::Value)> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { reply_to, card } if reply_to.starts_with("msg_sup") => {
                Some((reply_to.clone(), card.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        continuations.len(),
        1,
        "exactly one continuation serves the batch: {calls:?}"
    );
    let (reply_to, card) = &continuations[0];
    assert_eq!(
        reply_to, "msg_sup_2",
        "the continuation replies to the newest supplement"
    );
    assert_eq!(
        card.to_string().matches("📨 已收到补充").count(),
        2,
        "one receipt per queued supplement: {card}"
    );
    assert!(
        !has(card, "当前目录有 src/ 和 Cargo.toml。"),
        "the continuation carries the delta only, not the finalized answer: {card}"
    );
    let finalized = last_update_of(&platform, "msg_reply").await;
    assert!(
        finalized.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the answer stays on the card finalized before the split: {finalized}"
    );

    // Both supplements reached the backend, and no busy notice was sent.
    let sent = async_calls.lock().await.clone();
    assert!(sent.iter().any(|c| c.contains("补充一")), "missing: {sent:?}");
    assert!(sent.iter().any(|c| c.contains("补充二")), "missing: {sent:?}");
    assert!(
        !platform
            .texts()
            .await
            .iter()
            .any(|t| t.contains("上一条消息还在处理中")),
        "a supplement is never answered busy: {:?}",
        platform.calls.lock().await
    );

    // The chain re-anchors at the continuation: later flushes target it.
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    let (message_id, later) = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } => Some((message_id.clone(), card.clone())),
            _ => None,
        })
        .expect("a later flush");
    assert_eq!(message_id, "msg_reply", "later updates target the continuation");
    assert!(has(&later, "📨 已收到补充"), "the receipts stay on it: {later}");
    {
        let cards = app.cards_handle();
        assert!(
            !Turn::has_pending_split(&cards, "ses_test").await,
            "the batch is served"
        );
        assert!(Turn::card_is_live(&cards, "ses_test").await);
        assert_eq!(
            Turn::reply_target(&cards, "ses_test").await.as_deref(),
            Some("msg_sup_2")
        );
        // Both Supplements were steered before any read captured the anchor:
        // the first capture drains the in-memory queue into the Turn Record.
        let texts = async_calls.lock().await.clone();
        let ids = async_ids.lock().await.clone();
        let expected: Vec<crate::backend::MessageId> = texts
            .iter()
            .zip(ids.iter())
            .filter(|(text, _)| text.contains("补充"))
            .map(|(_, id)| {
                crate::backend::MessageId::new(id.clone().expect("each Supplement steer carries cola's id"))
            })
            .collect();
        assert_eq!(expected.len(), 2, "both Supplement ids are known");
        let record = cards
            .chains
            .turn_record("ses_test")
            .expect("the first anchor capture wrote the Turn Record");
        assert_eq!(
            record.absorbed, expected,
            "the startup-window ids drain into the record, in arrival order"
        );
    }
}

/// Every supplement splits — there is no coalescing window: a second one
/// anchors its own continuation to itself and re-points the chain again.
#[tokio::test]
async fn every_supplement_splits_the_chain() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    app.handle_message(incoming(
        "msg_sup_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一".into(),
        None,
    ))
    .await;
    app.handle_message(incoming(
        "msg_sup_2".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充二".into(),
        None,
    ))
    .await;

    let continuations: Vec<(String, serde_json::Value)> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { reply_to, card } if reply_to.starts_with("msg_sup") => {
                Some((reply_to.clone(), card.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        continuations
            .iter()
            .map(|(reply_to, _)| reply_to.as_str())
            .collect::<Vec<_>>(),
        vec!["msg_sup_1", "msg_sup_2"],
        "each supplement must anchor its own continuation"
    );
    // Delta: each continuation carries exactly its own supplement's receipt —
    // if a later one accumulated, it would carry both — and none re-renders
    // the content finalized before the split.
    for (i, (_, card)) in continuations.iter().enumerate() {
        assert_eq!(
            card.to_string().matches("📨 已收到补充").count(),
            1,
            "continuation {i} carries exactly one receipt: {card}"
        );
        assert!(
            !has(card, "第一段进度。"),
            "continuation {i} must not re-render finalized content: {card}"
        );
    }
    let cards = app.cards_handle();
    assert_eq!(
        Turn::reply_target(&cards, "ses_test").await.as_deref(),
        Some("msg_sup_2"),
        "the chain re-anchors at the newest supplement"
    );
    assert!(!Turn::has_pending_split(&cards, "ses_test").await);
}

/// A failed supplement send while a Turn holds the guard still splits: the
/// continuation is the chain's newest card, so the live Turn keeps rendering at
/// the bottom, and it carries the FAILURE receipt — the steer never merged, so
/// 「已收到补充」 would lie (#1056). The card is the one honest failure; no
/// separate notice repeats it.
#[tokio::test]
async fn failed_supplement_send_splits_with_a_failure_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.fail_prompts(1, "provider 503");
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyText { text, .. } if text.contains("未确认送达")
        )),
        "the continuation carries the failure; no separate notice: {calls:?}"
    );
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(
        has(&card, "⚠️ 补充消息未确认送达"),
        "the failure rides the continuation: {card}"
    );
    assert!(
        !has(&card, "📨 已收到补充"),
        "nothing may claim a merge that failed: {card}"
    );
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the live Turn still owns the chain it must render"
    );
}

/// A continuation send that FAILS keeps the split queued: the next flush
/// retries it (a later supplement arriving first queues behind it), and the
/// receipts are written exactly once per supplement — never duplicated, never
/// lost, anchored at the newest queued supplement.
#[tokio::test]
async fn a_failed_continuation_send_retries_without_duplicating_receipts() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(
        App::new(
            cfg,
            Arc::new(MockBackend::new(realistic_parts())),
            platform.clone(),
        )
        .unwrap(),
    );
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    // The first continuation send fails: its receipt was written and the split
    // stays queued for a retry.
    platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);
    app.handle_message(incoming(
        "msg_sup_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一".into(),
        None,
    ))
    .await;
    assert!(
        platform.replied_cards().await.is_empty(),
        "the failed send must not record a card"
    );
    {
        let cards = app.cards_handle();
        let queued = Turn::pending_splits(&cards, "ses_test").await;
        assert_eq!(queued.len(), 1, "the failed split stays queued");
        assert!(queued[0].1, "its receipt was written exactly once");
        assert!(
            !Turn::card_is_live(&cards, "ses_test").await,
            "the card is finalized, owing its continuation"
        );
    }

    // A second supplement arrives before the retry.
    app.handle_message(incoming(
        "msg_sup_2".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充二".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    let continuations = supplement_continuations(&calls);
    assert_eq!(
        continuations.len(),
        1,
        "one retried continuation serves both supplements: {calls:?}"
    );
    let card = &continuations[0];
    assert_eq!(
        card.to_string().matches("📨 已收到补充").count(),
        2,
        "exactly one receipt per supplement, no duplicates: {card}"
    );
    assert!(
        !has(card, "第一段进度。"),
        "the retry must not re-render the content finalized on the previous card: {card}"
    );
    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        finalized.contains("第一段进度。"),
        "the content stays on the card finalized before the failed send: {finalized}"
    );
    assert!(
        matches!(
            calls.last(),
            Some(PlatformCall::ReplyCard { reply_to, .. }) if reply_to == "msg_sup_2"
        ),
        "it replies to the newest queued supplement: {calls:?}"
    );
    {
        let cards = app.cards_handle();
        assert!(
            !Turn::has_pending_split(&cards, "ses_test").await,
            "the queue is served"
        );
        assert!(
            Turn::card_is_live(&cards, "ses_test").await,
            "the continuation is live"
        );
        assert_eq!(
            Turn::reply_target(&cards, "ses_test").await.as_deref(),
            Some("msg_sup_2")
        );
    }

    // Later updates target the retried continuation.
    Turn::push_text(&app.cards_handle(), "ses_test", "后续进度。").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    let (message_id, later) = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } => Some((message_id.clone(), card.clone())),
            _ => None,
        })
        .expect("a later flush");
    assert_eq!(message_id, "msg_reply");
    assert!(has(&later, "后续进度。"));
}

/// A continuation that is itself over the budget advances `render_from` while
/// it is built; if its send FAILS, the boundary must be restored so the retry
/// re-renders that same slice. Without the restore the failed slice reaches no
/// card and the chain silently skips it.
#[tokio::test]
async fn a_failed_full_continuation_send_retries_the_same_slice() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(
        App::new(
            cfg,
            Arc::new(MockBackend::new(realistic_parts())),
            platform.clone(),
        )
        .unwrap(),
    );
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // Three uniquely marked slices: the supplement flush finalizes S00, builds
    // S01 as a FULL continuation (advancing `render_from` to S02) and fails
    // that send.
    let long = marked_slices(3);
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", &long).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());
    platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;
    assert!(
        platform.replied_cards().await.is_empty(),
        "the first (full) continuation send failed and recorded nothing"
    );
    {
        let cards = app.cards_handle();
        assert!(
            !Turn::card_is_live(&cards, "ses_test").await,
            "the chain owes its continuation"
        );
        assert_eq!(
            Turn::render_from(&cards, "ses_test").await,
            Some(1),
            "the failed slice must stay at the boundary"
        );
    }

    // The retry re-renders S01, then continues with S02 + the receipt: nothing
    // is skipped or duplicated.
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    let cards = supplement_continuations(&calls);
    assert_eq!(cards.len(), 2, "the failed slice then the remainder: {calls:?}");
    assert!(
        !has(&cards[0], "【S00】") && has(&cards[0], "【S01】"),
        "the retry re-renders exactly the failed slice: {}",
        cards[0]
    );
    assert!(
        has(&cards[1], "【S02】") && has(&cards[1], "📨 已收到补充"),
        "the remainder and the receipt follow: {}",
        cards[1]
    );

    let finalized = last_update_of(&platform, "om_live").await;
    let mut delivered = finalized;
    for card in &cards {
        delivered.push_str(&card.to_string());
    }
    for i in 0..3 {
        let marker = format!("【S{i:02}】");
        assert_eq!(
            delivered.matches(&marker).count(),
            1,
            "{marker} must appear exactly once across the chain"
        );
    }
}

/// A command run mid-turn does not split the chain: its reply is the user's
/// current interaction and stays the newest message.
#[tokio::test]
async fn command_mid_turn_does_not_split_the_chain() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    app.handle_message(incoming(
        "msg_cmd".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "/help".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    // The command's own reply (here `/help`'s card) is the newest message —
    // replied to the command, not to the supplement, and never a chain
    // continuation of the live card.
    assert!(
        matches!(
            calls.last(),
            Some(PlatformCall::ReplyCard { reply_to, .. }) if reply_to == "msg_cmd"
        ),
        "the command reply stays the newest message: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::UpdateMessage { message_id, card }
                if message_id == "om_live" && card_text(card).contains("部分完成，继续中")
        )),
        "a command must never split the chain: {calls:?}"
    );
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("om_live"),
        "the command must not re-point the live card"
    );
    assert!(!Turn::has_pending_split(&cards, "ses_test").await);
}

/// A pending permission inlined on the live card migrates to the continuation:
/// the previous card's controls are settled (it renders no tail), the block
/// stays live on the continuation, and it is still answerable there.
#[tokio::test]
async fn supplement_split_migrates_a_pending_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_live", "ses_test", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // The live card carries the inline permission (the poller path), so the
    // card handle records the block before the split.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        app.card_handles.lock().await.message_of("per_live"),
        Some("om_live"),
        "precondition: the live card shows the block"
    );

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // The old card keeps its content but loses the controls (the header is the
    // accumulator's awaiting-action override, exactly as a size split does
    // while the block is still live).
    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        !finalized.contains("🔐 **权限请求**") && !finalized.contains("允许一次"),
        "the previous card's controls must be settled, not left dead: {finalized}"
    );
    assert!(
        finalized.contains("回合的内容。"),
        "the finalized card keeps its streamed content: {finalized}"
    );

    // The continuation carries the live block and its handle points at it.
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(
        has(&card, "🔐 **权限请求**") && has(&card, "允许一次"),
        "the live block must ride the continuation: {card}"
    );
    assert!(has(&card, "📨 已收到补充"));
    assert!(
        !has(&card, "回合的内容。"),
        "the continuation carries the delta, not the finalized content: {card}"
    );
    assert_eq!(
        app.card_handles.lock().await.message_of("per_live"),
        Some("msg_reply"),
        "the handle follows the continuation"
    );

    // And it is answerable there: the click resolves on the continuation.
    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "directory": fixture_dir("work"),
            "request_id": "per_live",
            "open_message_id": "msg_reply",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let ack = result
        .card
        .as_ref()
        .expect("the ack carries the card")
        .to_string();
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "the migrated block must resolve: {ack}"
    );
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "the resolved block's controls must be gone: {ack}"
    );
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// The same handoff for an inline question: the continuation carries the
/// controls, the previous card's are settled, and a partial answer still
/// refreshes the continuation.
#[tokio::test]
async fn supplement_split_migrates_a_pending_question() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    Turn::add_question(
        &cards,
        "ses_test",
        &question_request("que_live", "ses_test"),
        &fixture_dir("work"),
        &crate::bridge::question::QuestionPaint::blank(2),
        None,
    )
    .await;
    app.inflight.lock().await.insert("ses_test".to_string());
    Turn::flush_card(&app.cards_handle(), "ses_test").await;
    app.question
        .remember_question(&question_request("que_live", "ses_test"), &fixture_dir("work"))
        .await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let finalized = last_update_of(&platform, "om_live").await;
    assert!(
        !finalized.contains("选目录") && !finalized.contains("选分支"),
        "the previous card's question controls must be settled: {finalized}"
    );
    assert!(
        finalized.contains("回合的内容。"),
        "the previous card keeps the content finalized before the split: {finalized}"
    );
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(
        has(&card, "选目录") && has(&card, "选分支"),
        "the question must ride the continuation: {card}"
    );
    assert!(
        !has(&card, "回合的内容。"),
        "the continuation carries the delta, not the finalized content: {card}"
    );

    // A partial answer on the continuation still lands there (已选 marker in
    // the ack), proving the moved block is live, not a dead copy.
    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_live",
            "session_id": "ses_test",
            "directory": fixture_dir("work"),
            "question_index": 0,
            "answer": "/a",
            "open_message_id": "msg_reply",
        }))
        .await
        .expect("a card-action result");
    let ack = result
        .card
        .as_ref()
        .expect("the ack carries the card")
        .to_string();
    assert!(ack.contains("已选：/a"), "marker missing: {ack}");
    assert!(
        ack.contains("📨 已收到补充") && !ack.contains("回合的内容。"),
        "the ack is the continuation's delta: {ack}"
    );
}

/// When a size split and a supplement split coincide, exactly one continuation
/// is sent — replied to the supplement, with the receipt on it — and no content
/// is lost: the finalized card keeps its slice and the continuation carries the
/// remainder.
#[tokio::test]
async fn size_and_supplement_split_collide_with_one_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // A card far over the component budget (the card_handles split fixture):
    // a plain flush would already split it, and the supplement lands at the
    // same moment.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_filled")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    for i in 0..50 {
        Turn::push_tool(
            &cards,
            "ses_test",
            &format!("call_{i}"),
            crate::feishu::card::tool_render::ToolPanel::for_test(
                &format!("tool{i}"),
                ToolStatus::Completed,
                None,
                None,
            ),
        )
        .await;
    }
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(has(&card, "📨 已收到补充"), "the receipt rides it: {card}");
    assert_eq!(
        platform.replied_cards().await.len(),
        1,
        "exactly one continuation: {:?}",
        platform.calls.lock().await
    );

    // No content is lost and none is re-rendered: the finalized card keeps the
    // first slice, the continuation carries the remainder only (a delta split
    // either way), and every tool appears exactly once across the chain.
    let finalized = last_update_of(&platform, "om_filled").await;
    assert!(finalized.contains("tool0"), "the first slice stays: {finalized}");
    assert!(
        !has(&card, "tool0"),
        "the continuation must not re-render the finalized slice: {card}"
    );
    let mut all = finalized;
    all.push_str(&card.to_string());
    for i in 0..50 {
        assert!(all.contains(&format!("tool{i}")), "tool{i} vanished");
    }
}

/// The `MAX_CARD_CHAIN` size bound never refuses a supplement split: content
/// needing more slices than the cap still ends with the continuation sent (the
/// live card is the newest message), and any remaining slice is reconciled on
/// the next flush.
#[tokio::test]
async fn the_chain_bound_never_refuses_a_supplement_split() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // Ten slices of text (60000 chars, each card holds 6000): more
    // continuations than the per-flush cap of 8.
    let long = "很长的回答。".repeat(10_000);
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", &long).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // The supplement split was not refused: a continuation replied to it, and
    // the live card is the newest message.
    let (reply_to, _) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup", "the supplement continuation must be sent");
    assert!(
        matches!(
            platform.calls.lock().await.last(),
            Some(PlatformCall::ReplyCard { .. })
        ),
        "the live card must be the newest message: {:?}",
        platform.calls.lock().await
    );
    {
        let cards = app.cards_handle();
        assert_eq!(
            Turn::card_message_id(&cards, "ses_test").await.as_deref(),
            Some("msg_reply")
        );
        assert!(
            !Turn::has_pending_split(&cards, "ses_test").await,
            "the split is consumed"
        );
    }

    // The remaining slice is reconciled on the next flush: the full text
    // eventually renders across the chain.
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let delivered: String = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::UpdateMessage { card, .. } => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect();
    let chars = delivered.chars().filter(|c| *c != '"').count();
    assert!(
        chars >= long.chars().count(),
        "all text must be delivered across the chain: {chars} < {}",
        long.chars().count()
    );
}

/// A chain that exhausts the bound must resume on the FOLLOW-UP flush by
/// sending the remaining slice as a NEW continuation — never by patching the
/// finalized slice the bound left tracked (the mock reuses one reply id, so an
/// in-place overwrite shows up as an `UpdateMessage` on the tracked card).
#[tokio::test]
async fn bound_exhaustion_does_not_overwrite_the_finalized_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // Ten uniquely marked slices; each fills exactly one card.
    let long = marked_slices(10);
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", &long).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    // The supplement flush stops at the bound (`MAX_CARD_CHAIN` continuations),
    // leaving the last slice (S09) unsent and the tracked card a finalized
    // slice carrying S08.
    let calls = platform.calls.lock().await.clone();
    let before = supplement_continuations(&calls);
    assert_eq!(
        before.len(),
        crate::bridge::turn::MAX_CARD_CHAIN,
        "the supplement flush ends at the chain bound: {:?}",
        platform.calls.lock().await
    );
    assert!(
        has(before.last().unwrap(), "【S08】"),
        "the last finalized continuation carries its own slice: {:?}",
        before.last()
    );
    assert!(
        !before.iter().any(|c| has(c, "【S09】")),
        "the remaining slice must not have been sent yet"
    );

    // The follow-up flush reconciles S09 on a NEW continuation.
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    let after = supplement_continuations(&calls);
    assert_eq!(
        after.len(),
        crate::bridge::turn::MAX_CARD_CHAIN + 1,
        "the remainder must land on a new continuation: {calls:?}"
    );
    let last = after.last().unwrap();
    assert!(
        has(last, "【S09】"),
        "the new continuation carries the remaining slice: {last}"
    );
    assert!(
        has(last, "📨 已收到补充"),
        "the supplement receipt rides the live card: {last}"
    );
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_reply"
        )),
        "a finalized continuation must never be patched in place: {calls:?}"
    );
    // Every slice is on the chain, and the chain ends live.
    let delivered: String = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::UpdateMessage { card, .. } => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect();
    for i in 0..10 {
        let marker = format!("【S{i:02}】");
        assert!(delivered.contains(&marker), "{marker} vanished");
    }
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("msg_reply")
    );
    assert!(
        Turn::card_is_live(&cards, "ses_test").await,
        "the new continuation is the live card"
    );
}

/// #1056: the stale shape a failed supplement can leave — a non-terminal chain
/// card with no in-process guard and no live run — must not keep routing later
/// prompts as Supplements. The backend reads idle, so the next message starts a
/// Turn that owns and settles the card instead of being absorbed into a chain
/// nobody renders.
#[tokio::test]
async fn a_stale_render_owned_chain_with_an_idle_backend_starts_a_new_turn() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // The stale chain: a render-owned card and no guard — no Turn, follow or
    // external renderer is in this process.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;

    app.handle_message(incoming(
        "msg_next".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "新问题".into(),
        None,
    ))
    .await;

    let delivered: String = platform
        .updated_cards()
        .await
        .iter()
        .map(card_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the message must start a Turn that renders its answer: {delivered}"
    );
    let all_calls = platform.calls.lock().await.clone();
    assert!(
        !all_calls.iter().any(|call| matches!(
            call,
            PlatformCall::ReplyCard { card, .. } if has(card, "📨 已收到补充")
        )),
        "nothing may claim the message was merged: {all_calls:?}"
    );
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Done),
        "the Turn settles the card"
    );
}

/// A Supplement whose steer fails AFTER its Turn released the guard must not
/// split: the continuation would be handed to nobody. The chain keeps its card,
/// the failure is a plain notice, and a later message starts a Turn (#1056).
#[tokio::test]
async fn failed_supplement_without_a_guard_after_the_steer_keeps_the_chain() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let gate = backend.hold_prompts();
    backend.fail_prompts(1, "provider 503");
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    let sup = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_sup".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "补充一下".into(),
                None,
            ))
            .await;
        })
    };
    // The steer is inside the gate (recorded before it parks), so the test can
    // release the Turn's guard first: the settle then proves no writer.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        wait_for("the supplement's steer reaches the Backend", || async {
            if backend.prompt_calls.lock().await.iter().any(|t| t == "补充一下") {
                Some(())
            } else {
                None
            }
        })
        .await
    })
    .await
    .expect("the supplement's steer reaches the Backend");
    app.inflight.lock().await.remove("ses_test");
    gate.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), sup)
        .await
        .expect("the handler must finish")
        .unwrap();

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyCard { reply_to, .. } if reply_to == "msg_sup"
        )),
        "no continuation may be handed to nobody: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyText { text, .. } if text.contains("补充消息未确认送达")
        )),
        "the failure is visible: {calls:?}"
    );
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("om_live"),
        "the chain did not move"
    );

    // No guard remains: the next message starts a Turn of its own.
    gate.add_permits(1);
    app.handle_message(incoming(
        "msg_next".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "新问题".into(),
        None,
    ))
    .await;

    let delivered: String = platform
        .updated_cards()
        .await
        .iter()
        .map(card_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the next message must be answered by a Turn: {delivered}"
    );
}

/// #1056's closed criterion: a card-only chain with no held guard starts a Turn
/// EVEN when the advisory read still reports a live run — the stale
/// `Busy`/`Retry` shape of ADR-0062's #428 limit. The card is a display state;
/// the held guard is the only proof of a writer (ADR-0109).
#[tokio::test]
async fn a_card_only_chain_with_a_stale_live_status_starts_a_new_turn() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    // The routing read sees a stale live run; every read after it serves the
    // map (idle), so the Turn's own settle read can finish.
    backend.busy_then_idle_once();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;

    app.handle_message(incoming(
        "msg_next".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "新问题".into(),
        None,
    ))
    .await;

    let delivered: String = platform
        .updated_cards()
        .await
        .iter()
        .map(card_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the message must start a Turn even on a stale live read: {delivered}"
    );
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Done),
        "the Turn settles the card"
    );
}

/// A failed Supplement's split refuses an ENDED card: the ending is applied
/// under the same cards lock, so a Turn that settles in the window between the
/// ownership read and the split leaves the chain alone — the caller reports the
/// failure instead of opening a continuation nobody renders (#1056, ADR-0109).
#[tokio::test]
async fn a_supplement_failed_split_refuses_an_ended_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Error).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;

    let admitted = Turn::split_card_chain(
        &cards,
        "ses_test",
        "msg_sup",
        crate::bridge::turn::SplitKind::SupplementFailed,
        &Default::default(),
    )
    .await;

    assert!(!admitted, "an ended chain is not split");
    assert_eq!(
        Turn::card_message_id(&cards, "ses_test").await.as_deref(),
        Some("om_live"),
        "the chain keeps its card"
    );
    assert!(
        !Turn::has_pending_split(&cards, "ses_test").await,
        "no continuation is queued"
    );
    assert!(
        !platform
            .calls
            .lock()
            .await
            .iter()
            .any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "no card is sent"
    );
}

/// ADR-0109 render leases: a replacement renderer joining a retiring one keeps
/// the guard, the last release gives it back, and a guard a Turn already holds
/// is never released by a lease's exit.
#[tokio::test]
async fn render_leases_share_the_guard_and_never_release_a_turns_claim() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let waits = app.waits_handle();

    waits.acquire_render_lease("ses_test").await;
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the first renderer claims the guard"
    );
    waits.acquire_render_lease("ses_test").await;
    waits.release_render_lease("ses_test").await;
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the surviving renderer keeps the lease"
    );
    waits.release_render_lease("ses_test").await;
    assert!(
        !app.inflight.lock().await.contains("ses_test"),
        "the last release gives the guard back"
    );

    // A Turn's own guard is not the lease's to release.
    app.inflight.lock().await.insert("ses_held".into());
    waits.acquire_render_lease("ses_held").await;
    waits.release_render_lease("ses_held").await;
    assert!(
        app.inflight.lock().await.contains("ses_held"),
        "a Turn's guard survives a lease's exit"
    );

    // A release with no lease is a no-op.
    waits.release_render_lease("ses_none").await;
    assert!(!app.inflight.lock().await.contains("ses_none"));

    // A renderer that joined while a follow held the guard keeps it when the
    // follow releases: the guard transfers instead of vanishing.
    app.inflight.lock().await.insert("ses_follow".into());
    waits.acquire_render_lease("ses_follow").await;
    waits.release_guard("ses_follow").await;
    assert!(
        app.inflight.lock().await.contains("ses_follow"),
        "the renderer's lease keeps the guard after the follow releases"
    );
    waits.release_render_lease("ses_follow").await;
    assert!(!app.inflight.lock().await.contains("ses_follow"));
}

/// A submitted Supplement whose chain has no card to continue on (the loading
/// card never landed) is reported, not swallowed: the steer merged, but no
/// continuation can carry the reply (#1056, ADR-0109).
#[tokio::test]
async fn a_submitted_supplement_with_no_card_to_continue_reports_it() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    // The guard is held but no card exists: the split finds nothing to
    // continue.
    app.inflight.lock().await.insert("ses_test".into());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyText { text, .. } if text.contains("补充消息已提交")
        )),
        "the delivered message must not disappear without a word: {calls:?}"
    );
}

/// #1056's reap criterion: the recorded card of a card-only chain is collected
/// BEFORE the next prompt is classified, so the stale card cannot linger under
/// the new Turn's card.
#[tokio::test]
async fn a_stale_card_is_collected_before_the_next_prompt_is_classified() {
    use crate::bridge::tests::reap::realistic_card_view;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    // The Chain Record a failed Supplement left behind, loaded at construction
    // exactly like a restart.
    let sidecar = crate::state::StateLayout::beside(&session_file, "chain_records.json");
    crate::bridge::chain::ChainRecords::load(sidecar).track(
        "ses_test",
        "om_live",
        crate::backend::MessageId::new("msg_cola_anchor"),
        Some(1_000),
        Some(&fixture_dir("work")),
        None,
    );
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    platform.given_card_view("om_live", realistic_card_view());

    app.handle_message(incoming(
        "msg_next".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "新问题".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::UpdateMessage { message_id, card }
                if message_id == "om_live" && card_text(card).contains("已由新卡片接管")
        )),
        "the orphan is collected before classification: {calls:?}"
    );
    let delivered: String = platform
        .updated_cards()
        .await
        .iter()
        .map(card_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the new Turn still answers: {delivered}"
    );
}

/// An adapter that breaks the merge-only contract by reporting
/// `StartedTurn` after submitting is treated as unconfirmed: the guard-held
/// chain splits with the FAILURE receipt, never the "received" one (#1056,
/// ADR-0109).
#[tokio::test]
async fn an_adapter_that_starts_a_turn_for_a_merge_only_steer_is_reported() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.report_started_turn_once();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_live_turn(&app, "ses_test", "第一段进度。").await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup");
    assert!(
        has(&card, "⚠️ 补充消息未确认送达"),
        "the broken contract is reported as unconfirmed: {card}"
    );
    assert!(!has(&card, "📨 已收到补充"), "nothing may claim a merge: {card}");
}

/// Every text the platform sent as a plain message.
async fn sent_texts(platform: &RecordingPlatform) -> Vec<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// No message may be answered as merely busy (#1086 acceptance): the busy
/// notice is for the self-admitting callers the handshake cannot serve.
async fn assert_no_busy_notice(platform: &RecordingPlatform) {
    assert!(
        !sent_texts(platform)
            .await
            .iter()
            .any(|t| t.contains("上一条消息还在处理中")),
        "no spurious busy notice: {:?}",
        platform.calls.lock().await
    );
}

/// A restart-armed / retiring renderer: a backend whose next merge-only steer
/// answers the typed refusal, and the signal that fires as that steer begins so
/// a test retires the lease at the exact point.
fn backend_with_typed_refusal() -> (MockBackend, Arc<tokio::sync::Notify>) {
    let mut backend = MockBackend::new(realistic_parts());
    backend.refuse_steer_no_live_run_once();
    let refused = Arc::new(tokio::sync::Notify::new());
    backend.on_steer({
        let refused = Arc::clone(&refused);
        move || refused.notify_one()
    });
    (backend, refused)
}

/// The app over an owned mock, with the completion notice's delay zeroed (the
/// tests here assert the Turn's own card, not the notice).
fn app_over(cfg: crate::config::Config, backend: Arc<MockBackend>) -> (Arc<App>, Arc<RecordingPlatform>) {
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    app.completion_notice_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    (app, platform)
}

/// Seed the restart-armed shape: a non-terminal chain card whose guard is a
/// render LEASE, not a Turn's own claim (ADR-0113).
async fn seed_leased_renderer(app: &Arc<App>, state: CardState) {
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", state).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.remove("ses_test");
    app.waits_handle().acquire_render_lease("ses_test").await;
}

/// #1086 window 2, the acquiring renderer: a renderer that leases the guard
/// BETWEEN the router's decision and the Turn's admission captures the message
/// as a Supplement — it is never answered busy, and it reaches the Backend
/// exactly once (ADR-0113).
#[tokio::test]
async fn a_lease_taken_between_routing_and_admission_merges_as_a_supplement() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    // The renderer's live-looking chain card: the Supplement splits at it.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;

    // Park the routing read: the router has decided a Turn (no guard), and the
    // handler's admission has not run yet.
    let gate = backend.hold_next_status_read();
    let handler = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_sup".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "补充一下".into(),
                None,
            ))
            .await;
        })
    };
    wait_for("the routing status read", || async {
        (backend
            .status_gate_entered
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0)
        .then_some(())
    })
    .await;
    // The renderer leases the guard in exactly that window, then the route
    // finishes. The router had already chosen a Turn; the handshake must
    // re-route.
    app.waits_handle().acquire_render_lease("ses_test").await;
    gate.add_permits(1);
    wait_for_handler(
        handler,
        "the handshaken message",
        std::time::Duration::from_secs(5),
    )
    .await;

    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(
        reply_to, "msg_sup",
        "the message was captured as a Supplement, not refused busy"
    );
    assert!(has(&card, "📨 已收到补充"), "the merge is claimed: {card}");
    assert_no_busy_notice(&platform).await;
    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec!["补充一下".to_string()],
        "submitted exactly once, through the steer"
    );
    app.waits_handle().release_render_lease("ses_test").await;
}

/// #1086, the restart-armed Wake continuation (the live 2026-11-24 report): the
/// rehydrated card holds the guard but no run exists behind it, so the steer
/// answers the typed refusal. The message must become the Turn that renders it
/// once that window closes — never the failed-supplement receipt over a dropped
/// message — and it is submitted exactly once (ADR-0113).
#[tokio::test]
async fn a_typed_steer_refusal_starts_the_turn_that_renders_the_message() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (backend, refused) = backend_with_typed_refusal();
    let backend = Arc::new(backend);
    let (app, platform) = app_over(cfg, backend.clone());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_leased_renderer(&app, CardState::Streaming).await;

    let handler = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_sup".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "编译到本地的 release 目标了吗？".into(),
                None,
            ))
            .await;
        })
    };
    // The steer refused (nothing was submitted); the handshake is waiting. The
    // renderer retires — exactly what the Wake settle loop does 100 ms later.
    refused.notified().await;
    app.waits_handle().release_render_lease("ses_test").await;
    wait_for_handler(
        handler,
        "the handshaken message",
        std::time::Duration::from_secs(5),
    )
    .await;

    // Exactly one submission, and it is the message: the steer submitted
    // nothing and the Turn submitted it once.
    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec![with_platform_context("编译到本地的 release 目标了吗？")],
        "the message is submitted exactly once"
    );
    // The Turn's card carried the answer, and nothing claimed an unconfirmed
    // supplement.
    let cards = app.cards_handle();
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(CardState::Done),
        "the Turn rendered and settled the message"
    );
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyCard { reply_to, card }
                if reply_to == "msg_sup" && has(card, "补充消息未确认送达")
        )),
        "no failed-supplement receipt over a message that ran: {calls:?}"
    );
    assert_no_busy_notice(&platform).await;
}

/// #1086 window 1, the retiring renderer: its card is already TERMINAL but the
/// lease is still held. The typed refusal must still end in a new Turn that
/// renders the next prompt — not only a notice (ADR-0113).
#[tokio::test]
async fn a_retiring_renderer_with_a_terminal_card_still_starts_the_turn() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (backend, refused) = backend_with_typed_refusal();
    let backend = Arc::new(backend);
    let (app, platform) = app_over(cfg, backend.clone());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_leased_renderer(&app, CardState::Done).await;

    let handler = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_next".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "新问题".into(),
                None,
            ))
            .await;
        })
    };
    refused.notified().await;
    app.waits_handle().release_render_lease("ses_test").await;
    wait_for_handler(
        handler,
        "the handshaken message",
        std::time::Duration::from_secs(5),
    )
    .await;

    let delivered: String = platform
        .updated_cards()
        .await
        .iter()
        .map(card_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        delivered.contains("当前目录有 src/ 和 Cargo.toml。"),
        "the new Turn renders the prompt: {delivered}"
    );
    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec![with_platform_context("新问题")],
        "submitted exactly once"
    );
    assert!(
        !sent_texts(&platform)
            .await
            .iter()
            .any(|t| t.contains("补充消息未确认送达")),
        "no failed continuation over a message that ran: {:?}",
        platform.calls.lock().await
    );
    assert_no_busy_notice(&platform).await;
}

/// #1086 with a lease that owns the guard: the typed refusal ASKS the
/// renderer to yield (ADR-0113) instead of waiting out a deadline. The message
/// starts the Turn the moment the renderer releases — exactly once, with no
/// "not submitted" notice.
#[tokio::test]
async fn a_refusal_asks_a_lease_to_yield_and_then_submits() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.refuse_steer_no_live_run_once();
    let backend = Arc::new(backend);
    let (app, platform) = app_over(cfg, backend.clone());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_leased_renderer(&app, CardState::Streaming).await;

    let handler = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_sup".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "补充一下".into(),
                None,
            ))
            .await;
        })
    };
    // The refusal asks the lease to yield; a real render loop releases on its
    // next tick. Nothing has been submitted yet.
    wait_for("the renderer's yield request", || async {
        app.waits_handle()
            .render_lease_retire_requested("ses_test")
            .await
            .then_some(())
    })
    .await;
    assert!(
        backend.prompt_calls.lock().await.is_empty(),
        "the message waits for the yield; it is not submitted twice"
    );
    app.waits_handle().release_render_lease("ses_test").await;
    wait_for_handler(handler, "the yielding message", std::time::Duration::from_secs(5)).await;

    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec![with_platform_context("补充一下")],
        "the message is submitted exactly once when the lease yields"
    );
    assert!(
        !sent_texts(&platform)
            .await
            .iter()
            .any(|t| t.contains("这条消息未被提交")),
        "a yielding message is never reported unsubmitted: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_test").await,
        Some(CardState::Done),
        "the Turn rendered and settled the message"
    );
    assert_no_busy_notice(&platform).await;
}

/// ADR-0113: a yield request targets the CURRENT render window only. A
/// replacement window (the first acquire after the last release) starts fresh,
/// so a late request never kills a successor renderer.
#[tokio::test]
async fn a_yield_request_targets_the_current_render_window_only() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let waits = app.waits_handle();

    waits.acquire_render_lease("ses_test").await;
    assert!(
        !waits.render_lease_retire_requested("ses_test").await,
        "a fresh window yields nothing"
    );
    waits.retire_render_lease("ses_test").await;
    assert!(
        waits.render_lease_retire_requested("ses_test").await,
        "the request targets the window in place"
    );
    // A renderer joining the SAME window shares the request, so the whole
    // window goes rather than leaving a joiner holding the guard.
    waits.acquire_render_lease("ses_test").await;
    waits.release_render_lease("ses_test").await;
    assert!(
        waits.render_lease_retire_requested("ses_test").await,
        "the surviving renderer still sees the request"
    );
    waits.release_render_lease("ses_test").await;
    assert!(
        !waits.render_lease_retire_requested("ses_test").await,
        "the closed window carries no request"
    );
    // A replacement window is never retired for the previous window's request.
    waits.acquire_render_lease("ses_test").await;
    assert!(
        !waits.render_lease_retire_requested("ses_test").await,
        "a replacement renderer is not killed by a stale request"
    );
    waits.release_render_lease("ses_test").await;
}

/// #1086's "stop counting a restart-armed continuation as a writer": an
/// AMBIGUOUS steer failure (not the typed refusal) while only a renderer LEASE
/// holds the guard must not open a failure continuation. The lease proves a
/// renderer is in its window, not that a run exists behind the card — the
/// restart-armed continuation renders nothing new, so the continuation would be
/// handed to nobody (ADR-0109, ADR-0113). The chain keeps its card and the
/// unconfirmed notice is the one visible failure.
#[tokio::test]
async fn an_ambiguous_steer_failure_under_a_lease_keeps_the_chain() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // The steer's submit fails, which the bridge must treat as ambiguous
    // (ADR-0092): it may still have landed.
    backend.fail_prompts(1, "provider 503");
    let backend = Arc::new(backend);
    let (app, platform) = app_over(cfg, backend);
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    seed_leased_renderer(&app, CardState::Streaming).await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyCard { reply_to, .. } if reply_to == "msg_sup"
        )),
        "no continuation may be handed to a lease-only renderer: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyText { text, .. } if text.contains("补充消息未确认送达")
        )),
        "the failure is visible and stays ambiguous: {calls:?}"
    );
    assert_eq!(
        Turn::card_message_id(&app.cards_handle(), "ses_test")
            .await
            .as_deref(),
        Some("om_live"),
        "the chain did not move"
    );
    app.waits_handle().release_render_lease("ses_test").await;
}

/// #1086 acceptance 3 for the concurrent handshake: while a **writer** holds
/// the guard (another message's Turn, whose run has not registered yet), the
/// refused message retries the merge until it lands, so it joins that run
/// instead of being reported unsubmitted. Submitted exactly once — every
/// refusal before the merge submitted nothing.
#[tokio::test]
async fn a_refusal_retries_the_merge_while_a_writer_holds_the_guard() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // The first steer refuses; the retry (a writer holds the guard) merges.
    backend.refuse_steer_no_live_run_once();
    let backend = Arc::new(backend);
    let (app, platform) = app_over(cfg, backend.clone());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    // A Turn's own guard: no out-of-turn renderer OWNS a lease, so the guard
    // proves a writer the message can merge into (ADR-0113 §3a).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_cola_anchor"),
        created_ms: 1_000,
    };
    cards.chains.record_turn_anchor("ses_test", &anchor);
    Turn::set_turn_anchor(&cards, "ses_test", &anchor).await;
    app.inflight.lock().await.insert("ses_test".into());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec!["补充一下".to_string()],
        "the message reaches the Backend exactly once"
    );
    let submitted = backend
        .prompt_message_ids
        .lock()
        .await
        .last()
        .cloned()
        .flatten()
        .expect("the merged Supplement carries cola's submitted id");
    assert_eq!(
        cards
            .chains
            .turn_record("ses_test")
            .expect("the Turn Record")
            .absorbed,
        vec![crate::backend::MessageId::new(submitted)],
        "the retry records the absorbed id on the Turn"
    );
    let (reply_to, card) = continuation(&platform).await;
    assert_eq!(reply_to, "msg_sup", "the retry splits the chain at the message");
    assert!(has(&card, "📨 已收到补充"), "the merge is claimed: {card}");
    assert!(
        !sent_texts(&platform)
            .await
            .iter()
            .any(|t| t.contains("这条消息未被提交")),
        "the message was submitted; no unsubmitted notice: {:?}",
        platform.calls.lock().await
    );
    assert_no_busy_notice(&platform).await;
    app.inflight.lock().await.remove("ses_test");
}

/// ADR-0127 §3 on the ambiguous retry: a merge whose answer is
/// `SteerOutcome::StartedTurn` is **Unconfirmed**, so the id is recorded too —
/// it may have landed, and an unrecorded Supplement would refuse a later
/// Continue even though the Turn took it.
#[tokio::test]
async fn a_retry_that_is_unconfirmed_still_records_the_absorbed_supplement() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // The first steer is refused (nothing submitted); the retry breaks the
    // merge-only contract, which is the adapter's ambiguous "may have landed".
    backend.refuse_steer_no_live_run_once();
    backend.report_started_turn_once();
    let backend = Arc::new(backend);
    let (app, _platform) = app_over(cfg, backend.clone());
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_cola_anchor"),
        created_ms: 1_000,
    };
    cards.chains.record_turn_anchor("ses_test", &anchor);
    Turn::set_turn_anchor(&cards, "ses_test", &anchor).await;
    app.inflight.lock().await.insert("ses_test".into());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let submitted = backend
        .prompt_message_ids
        .lock()
        .await
        .last()
        .cloned()
        .flatten()
        .expect("the unconfirmed steer carries cola's submitted id");
    assert_eq!(
        cards
            .chains
            .turn_record("ses_test")
            .expect("the Turn Record")
            .absorbed,
        vec![crate::backend::MessageId::new(submitted)],
        "an unconfirmed retry is recorded like the primary path"
    );
    app.inflight.lock().await.remove("ses_test");
}

/// ADR-0113: the lease is RAII, so a renderer that panics without ever
/// observing a yield request releases it on unwind. A waiting message is not
/// stranded by a dead loop: the guard comes back and the next poll admits it.
#[tokio::test]
async fn a_panicking_renderer_releases_its_lease() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let waits = app.waits_handle();

    let lease = waits.lease_render("ses_test").await;
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the lease owns the guard while held"
    );
    // A renderer dying mid-window: the guard value is dropped during unwind.
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _lease = lease;
        panic!("renderer task died");
    }));
    assert!(died.is_err(), "the simulated renderer panicked");

    wait_for("the dead renderer's lease to be released", || async {
        (!app.inflight.lock().await.contains("ses_test")).then_some(())
    })
    .await;
    assert!(
        !waits.render_lease_retire_requested("ses_test").await,
        "no lease entry survives the panic"
    );
}
