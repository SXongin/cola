//! Card handles (ADR-0038, rule 2): a card that shows a live interaction block
//! stays repaintable — a click acks the clicked card, a remote resolution
//! repaints a non-current card from its cached JSON, and a split moves the
//! handle onto the continuation that carries the block.

use std::sync::Arc;

use crate::backend::ToolStatus;
use crate::bridge::test_support::*;
use crate::feishu::card::CardState;
use crate::feishu::card::tool_render::ToolPanel;

/// Seed the permission block the poller would inline on the old turn's card.
async fn add_permission_block(app: &Arc<App>, request_id: &str, session_id: &str, directory: &str) {
    Turn::add_permission(
        &app.cards_handle(),
        session_id,
        &perm_request(request_id, session_id, "ls -la"),
        directory,
    )
    .await;
}

/// Seed the question block the poller would inline on the old turn's card.
async fn add_question_block(app: &Arc<App>, request_id: &str, session_id: &str, directory: &str) {
    Turn::add_question(
        &app.cards_handle(),
        session_id,
        &question_request(request_id, session_id),
        directory,
        &crate::bridge::question::QuestionPaint::blank(2),
        None,
    )
    .await;
}

/// A two-question request the QUESTION flow can replay and reply to.
fn question_request(request_id: &str, session_id: &str) -> crate::backend::types::QuestionRequest {
    use crate::backend::types::{QuestionInfo, QuestionOption, QuestionRequest};
    let question = |text: &str, header: &str, label: &str| QuestionInfo {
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
    };
    QuestionRequest {
        id: request_id.into(),
        session_id: session_id.into(),
        questions: vec![
            question("选目录", "目录", "/a"),
            question("选分支", "分支", "main"),
        ],
        ..Default::default()
    }
}

/// Seed the old turn's card and let one sweep inline `per_old` onto it — the
/// poller path, so the card handle records the block. Then replace the
/// accumulator, as a new turn does: the block survives only on the OLD card
/// and in its handle. Returns the `seen` set that sweep used, so a caller can
/// run the NEXT sweep with the poll loop's memory intact (a fresh set would
/// surface the request as new instead of re-hosting it).
async fn seed_old_turn_card_with_permission(
    app: &Arc<App>,
) -> (std::collections::HashSet<String>, Option<i64>) {
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_old", Some("om_old")).await;
    Turn::set_title(&cards, "ses_old", "旧回合").await;
    // The old turn was LIVE when its card took the block; only a live card
    // hosts one (ADR-0100). The new turn replaces it below.
    Turn::set_card_state(&cards, "ses_old", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_old", "旧回合的推理。").await;
    Turn::set_reply_target(&cards, "ses_old", "msg_1").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    // The surfacing drain's anchor, before the accumulator is replaced.
    let anchor = Turn::interaction_asked_at_in(&cards, "ses_old", "per_old").await;

    Turn::seed_card(&cards, "ses_old", Some("om_new")).await;
    Turn::set_title(&cards, "ses_old", "新回合").await;
    (seen, anchor)
}

/// How many times the platform patched `message_id` in place.
async fn patches_of(platform: &RecordingPlatform, message_id: &str) -> usize {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { message_id: mid, .. } if mid == message_id))
        .count()
}

/// The latest card the platform sent to `message_id`, as a string.
async fn last_card_of(platform: &RecordingPlatform, message_id: &str) -> String {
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

/// Seed a live turn card that can host an inline interaction block (tests
/// that only need the card state and identity).
async fn seed_term_card(app: &Arc<App>, session_id: &str, message_id: &str, body: &str) {
    let cards = app.cards_handle();
    Turn::seed_card(&cards, session_id, Some(message_id)).await;
    Turn::set_card_state(&cards, session_id, CardState::Streaming).await;
    Turn::push_text(&cards, session_id, body).await;
    Turn::set_reply_target(&cards, session_id, "msg_1").await;
}

/// Move a live card into its ending and flush it once.
async fn end_card(app: &Arc<App>, session_id: &str, state: CardState) {
    let cards = app.cards_handle();
    Turn::set_card_state(&cards, session_id, state).await;
    Turn::flush_card(&cards, session_id).await;
}

/// The click's ack card as a string.
fn ack_text(result: &crate::bridge::handler::CardActionResult) -> String {
    result
        .card
        .as_ref()
        .expect("the ack must carry a card")
        .to_string()
}

/// A click WITH its `open_message_id` (the card the Host actually clicked)
/// updates THAT card through its handle, atomically in the ack — no PATCH race
/// and no dependence on which card the accumulator currently owns.
#[tokio::test]
async fn click_with_open_message_id_acks_the_cached_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_live", "ses_live", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_live", "/work").await;

    // The live card carries an inline permission (the poller path).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_live", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_live", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_live", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_live", "msg_1").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        app.card_handles.lock().await.message_of("per_live"),
        Some("om_live"),
        "the handle records the card that renders the block"
    );
    let patches_before = patches_of(&platform, "om_live").await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_live",
            "directory": "/work",
            "request_id": "per_live",
            "open_message_id": "om_live",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let ack = ack_text(&result);
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {ack}"
    );
    assert!(
        !ack.contains("🔐 **权限请求**") && !ack.contains("始终允许"),
        "the resolved block (and its controls) must be gone: {ack}"
    );
    assert!(
        ack.contains("回合的内容。"),
        "the ack is the clicked card's own JSON: {ack}"
    );
    // Resolving the last live block must clear the waiting header in the ack
    // itself — the cached card's header was captured while the block was
    // still live, and leaving it to the next render-poll flush left the card
    // visibly "still waiting" for ~2 s after the click.
    assert!(
        !ack.contains("等待你的"),
        "the ack must clear the awaiting title: {ack}"
    );
    // This fixture seeds a LIVE card (ADR-0100: a Done card can no longer host a
    // block), so the ack's post-resolution header is the live one. A terminal
    // card's own header is pinned by
    // `feishu::card::shell::tests::a_terminal_state_wins_over_a_pending_wait`.
    assert!(
        ack.contains("✍️ responding"),
        "the ack header must show the live accumulator's post-resolution state: {ack}"
    );
    assert_eq!(
        patches_of(&platform, "om_live").await,
        patches_before,
        "the ack IS the update; no PATCH may race behind it"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no orphaned live block after a resolve");
    assert_eq!(
        handles.cached_count(),
        0,
        "the cache is released with its last block"
    );
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// A click on a card that is NOT the accumulator's current card (a request
/// that outlived its turn) still updates the CLICKED card: the ack carries the
/// old card's JSON with the receipt, never the new accumulator's card.
#[tokio::test]
async fn click_updates_a_non_current_card_through_its_handle() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_old", "ses_old", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_old", "/work").await;
    let _ = seed_old_turn_card_with_permission(&app).await;
    let patches_before = patches_of(&platform, "om_old").await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_old",
            "directory": "/work",
            "request_id": "per_old",
            "open_message_id": "om_old",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let ack = ack_text(&result);
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {ack}"
    );
    assert!(
        !ack.contains("🔐 **权限请求**") && !ack.contains("始终允许"),
        "the resolved block (and its controls) must be gone: {ack}"
    );
    assert!(ack.contains("旧回合的推理。"), "the ack is the OLD card: {ack}");
    assert!(!ack.contains("新回合"), "never the new accumulator's card: {ack}");
    // The restamp is gated on the accumulator actually resolving a block: the
    // new turn never carried this one, so its live header must not leak onto
    // the old card.
    assert!(
        !ack.contains(crate::feishu::card::vocab::PHASE_WAITING),
        "the old card must not wear the NEW turn's live header: {ack}"
    );
    assert_eq!(
        patches_of(&platform, "om_old").await,
        patches_before,
        "the ack IS the update; the old card must not be patched behind it"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no orphaned live block after a resolve");
    assert_eq!(handles.cached_count(), 0);
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// A remote resolution (another client answered) repaints a non-current card
/// from its cached JSON within one sweep — after the turn ended nothing else
/// would.
#[tokio::test]
async fn sweep_repaints_a_non_current_card_from_its_cache() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_old", "ses_old", "ls -la"));
    // The run is still live: another client answered it.
    backend.with_session_status("ses_old", Some(crate::backend::types::SessionStatus::Busy));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_old", "/work").await;
    let _ = seed_old_turn_card_with_permission(&app).await;

    // Resolved by another client: the request leaves the pending list.
    backend.permission_resolved_by_another("per_old").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let calls = platform.calls.lock().await.clone();
    let repaint = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_old" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .expect("the old card must be repainted from its cache");
    assert!(
        repaint.contains("⏱ 已由其他客户端处理：⚡ 执行 Shell 命令 `ls -la`"),
        "neutral receipt missing: {repaint}"
    );
    assert!(
        !repaint.contains("🔐 **权限请求**"),
        "the resolved block must be gone: {repaint}"
    );
    assert!(
        repaint.contains("旧回合的推理。"),
        "the repaint keeps the card's streamed content: {repaint}"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(
        handles.live_count(),
        0,
        "no orphaned live block after a sweep resolve"
    );
    assert_eq!(handles.cached_count(), 0);
}

/// After a split the registry points at the continuation card that carries the
/// block; the finalized slice's cache is released, and a vanished block is
/// repainted on the continuation (never on the frozen slice).
#[tokio::test]
async fn a_split_registers_the_continuation_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());

    // A card far over the component budget with a live permission in its tail:
    // the flush finalizes the filled card and sends a continuation carrying the
    // block.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_split", Some("om_filled")).await;
    Turn::set_card_state(&cards, "ses_split", CardState::Done).await;
    for i in 0..50 {
        Turn::push_tool(
            &cards,
            "ses_split",
            &format!("call_{i}"),
            ToolPanel::for_test(&format!("tool{i}"), ToolStatus::Completed, None, None),
        )
        .await;
    }
    add_permission_block(&app, "per_split", "ses_split", "/work").await;
    Turn::set_reply_target(&cards, "ses_split", "msg_1").await;
    Turn::flush_card(&app.cards_handle(), "ses_split").await;

    {
        let handles = app.card_handles.lock().await;
        assert_eq!(
            handles.message_of("per_split"),
            Some("msg_reply"),
            "the block follows the continuation card"
        );
        assert_eq!(handles.live_count(), 1);
        assert_eq!(
            handles.cached_count(),
            1,
            "only the card that renders the block keeps a cache"
        );
    }
    let calls = platform.calls.lock().await.clone();
    let filled = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_filled" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .expect("the filled card was updated");
    assert!(
        !filled.contains("🔐 **权限请求**"),
        "the finalized slice must not carry the tail: {filled}"
    );
    let continuation = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card.to_string()),
            _ => None,
        })
        .expect("a continuation card was sent");
    assert!(
        continuation.contains("🔐 **权限请求**") && continuation.contains("允许一次"),
        "the continuation carries the still-pending block's controls: {continuation}"
    );
    assert!(
        !continuation.contains("已随运行结束失效"),
        "the pending permission is not retired: {continuation}"
    );

    // The turn is gone (a replaced/aborted turn): the sweep resolves the block
    // from the continuation's cache, not the frozen slice. The run is over, so
    // the receipt names the interruption, not a decision nobody made.
    let filled_patches = patches_of(&platform, "om_filled").await;
    Turn::drop_card(&app.cards_handle(), "ses_split").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::UpdateMessage { message_id, card }
                if message_id == "msg_reply"
                    && card_text(card).contains("⏱ 已随会话中断")
        )),
        "the continuation is repainted with the receipt: {calls:?}"
    );
    assert_eq!(
        patches_of(&platform, "om_filled").await,
        filled_patches,
        "the frozen slice must not be patched again: {calls:?}"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0);
    assert_eq!(handles.cached_count(), 0);
}

/// Spec #602, ticket #607: a size-split terminal write announces AFTER the new
/// Card's send. The continuation create carries no owed Pending Card Update, so
/// the notice's gate answers "delivered now", and the send it follows has
/// already happened — the notice trails the new card rather than preceding it.
/// The repaint delay (#650) is injected small: the ordering property is what
/// this test pins, and its companion below pins the delay itself.
#[tokio::test]
async fn a_size_split_terminal_write_notifies_after_the_new_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_split", Some("om_filled")).await;
    Turn::set_card_state(&cards, "ses_split", CardState::Done).await;
    for i in 0..50 {
        Turn::push_tool(
            &cards,
            "ses_split",
            &format!("call_{i}"),
            ToolPanel::for_test(&format!("tool{i}"), ToolStatus::Completed, None, None),
        )
        .await;
    }
    add_permission_block(&app, "per_split", "ses_split", "/work").await;
    Turn::set_reply_target(&cards, "ses_split", "msg_1").await;
    Turn::set_turn_identity(&cards, "ses_split", TEST_HOST, true, 1).await;

    // The terminal flush finalizes the filled card and sends the continuation
    // carrying the tail. The notice must be bound to the continuation card the
    // ending landed on (spec #602, review finding 6).
    Turn::flush_card(&cards, "ses_split").await;
    let terminal_card = Turn::card_message_id(&cards, "ses_split")
        .await
        .expect("the continuation card is the session's current card");
    // A repaint delay the notice must wait out (#650): its send is spawned, so
    // the ordering assertion below has to await the notice rather than assume it
    // already landed.
    app.completion_notice_delay_ms
        .store(100, std::sync::atomic::Ordering::Relaxed);
    let before = platform.calls.lock().await.len();

    crate::bridge::turn::announce_completion(
        &cards,
        &app.feishu,
        &app.turn_config().notice_rules(),
        "ses_split",
        std::time::Instant::now(),
        &crate::bridge::turn::Disposition::Done,
        Some(&terminal_card),
    )
    .await;
    super::drain::wait_for_notice(&platform).await;

    let calls = platform.calls.lock().await.clone();
    let reply_at = calls
        .iter()
        .position(|c| matches!(c, PlatformCall::ReplyCard { .. }))
        .expect("a continuation card was sent");
    let notice_at = calls[before..]
        .iter()
        .position(|c| matches!(c, PlatformCall::CompletionNotice { .. }))
        .map(|i| i + before)
        .expect("the notice fired");
    assert!(
        reply_at < notice_at,
        "the notice must follow the new card's send: {calls:?}"
    );
}

/// #650 (ADR-0074 §3's amendment): the card's ownership is re-checked AFTER the
/// notice's repaint delay, so a card a newer Turn replaced (or a collect took)
/// while the notice waited never has the old request's ending announced to its
/// requester.
#[tokio::test]
async fn a_card_replaced_during_the_notice_delay_suppresses_the_notice() {
    let _wd = test_work_dir();
    let (_dir, app, platform, cards) = swap_app().await;
    // A delay long enough to place the replacement *inside* it, and long enough
    // that a re-check taken before the sleep (the design this pins against) would
    // have already passed.
    app.completion_notice_delay_ms
        .store(500, std::sync::atomic::Ordering::Relaxed);
    announce_swap(&app, &cards).await;

    // A newer Turn replaces the card while the notice waits its delay out —
    // after any check taken at arm time, before the delay ends.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    Turn::seed_card(&cards, "ses_swap", Some("om_replacement")).await;

    // Past the delay's end: a check taken after it saw the replacement and
    // suppressed the notice, while a check taken before it would have sent one.
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(
        !super::drain::noticed(&platform).await,
        "a replaced card must suppress the old request's notice: {:?}",
        platform.calls.lock().await
    );
}

/// #650: the re-check also covers a card that is GONE. A collect during the
/// delay leaves no card to announce on, so the notice is suppressed rather than
/// sent over a card that has been taken away.
#[tokio::test]
async fn a_collect_during_the_notice_delay_suppresses_the_notice() {
    let _wd = test_work_dir();
    let (_dir, app, platform, cards) = swap_app().await;
    app.completion_notice_delay_ms
        .store(500, std::sync::atomic::Ordering::Relaxed);
    announce_swap(&app, &cards).await;

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    Turn::drop_card(&cards, "ses_swap").await;

    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(
        !super::drain::noticed(&platform).await,
        "a collected card must suppress the old request's notice: {:?}",
        platform.calls.lock().await
    );
}

/// #650: the production default is the constant, wired once in `SharedCore::new`
/// — every other notice test injects its own value or runs on a fixture that
/// zeroes it, so a zeroed or mis-wired default would otherwise go unnoticed.
#[tokio::test]
async fn the_notice_delay_defaults_to_its_constant() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform).unwrap());

    let delay = app
        .completion_notice_delay_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        delay,
        crate::bridge::turn::COMPLETION_NOTICE_DELAY_MS,
        "SharedCore::new wires the notice's repaint delay to its constant"
    );
    assert!(
        delay >= 3_000,
        "the delay is the few seconds ADR-0074 §3's amendment fixes, never a token: {delay} ms"
    );
}

/// A session with a terminal card and the notice's recipient, for the two
/// delay-suppression tests above.
async fn swap_app() -> (
    tempfile::TempDir,
    Arc<App>,
    Arc<RecordingPlatform>,
    crate::bridge::handles::CardsHandle,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_swap", Some("om_filled")).await;
    Turn::set_card_state(&cards, "ses_swap", CardState::Done).await;
    Turn::set_reply_target(&cards, "ses_swap", "msg_1").await;
    Turn::set_turn_identity(&cards, "ses_swap", TEST_HOST, true, 1).await;
    (dir, app, platform, cards)
}

/// Announce the terminal card `swap_app` seeded, as the ending path would.
async fn announce_swap(app: &Arc<App>, cards: &crate::bridge::handles::CardsHandle) {
    crate::bridge::turn::announce_completion(
        cards,
        &app.feishu,
        &app.turn_config().notice_rules(),
        "ses_swap",
        std::time::Instant::now(),
        &crate::bridge::turn::Disposition::Done,
        Some("om_filled"),
    )
    .await;
}

/// A partial answer click on a card that is no longer the accumulator's
/// current card refreshes THAT card's cached JSON (the 已选 markers), carried
/// in the ack.
#[tokio::test]
async fn partial_question_answer_refreshes_the_clicked_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    let request = question_request("que_old", "ses_q");

    // The old turn's card carries the question block (the poller path would
    // flush the same state); then a new turn replaces the accumulator.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_q", Some("om_q")).await;
    Turn::set_title(&cards, "ses_q", "旧问题回合").await;
    Turn::set_card_state(&cards, "ses_q", CardState::Done).await;
    Turn::push_text(&cards, "ses_q", "旧问题回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_q", "msg_1").await;
    add_question_block(&app, "que_old", "ses_q", "/work").await;
    Turn::flush_card(&app.cards_handle(), "ses_q").await;
    app.question.remember_question(&request, "/work").await;
    Turn::seed_card(&cards, "ses_q", Some("om_new")).await;
    Turn::set_title(&cards, "ses_q", "新回合").await;

    let r1 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_old",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
            "open_message_id": "om_q",
        }))
        .await
        .expect("a card-action result");
    let ack1 = ack_text(&r1);
    assert!(ack1.contains("已选：/a"), "marker missing: {ack1}");
    assert!(
        ack1.contains("旧问题回合的内容。"),
        "the ack is the clicked (old) card, refreshed: {ack1}"
    );
    assert!(
        !ack1.contains("新回合"),
        "never the new accumulator's card: {ack1}"
    );
    assert_eq!(
        app.card_handles.lock().await.live_count(),
        1,
        "the block stays live while a question remains open"
    );

    let r2 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_old",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": 1,
            "answer": "main",
            "open_message_id": "om_q",
        }))
        .await
        .expect("a card-action result");
    let ack2 = ack_text(&r2);
    assert!(
        ack2.contains("✅ 已回答：选目录 /a；选分支 main"),
        "receipt missing: {ack2}"
    );
    assert!(
        !ack2.contains("无法回答") && !ack2.contains("已选："),
        "the resolved block (and its controls) must be gone: {ack2}"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no orphaned live block after a resolve");
    assert_eq!(handles.cached_count(), 0);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
}

/// #177 (ADR-0038, rule 1): a still-pending request that outlived its turn
/// re-hosts onto the session's current card on the next sweep — the new card
/// carries its controls, the old card is repainted without them, and the block
/// stays answerable on the new card. No duplicate: the controls render on
/// exactly one card.
#[tokio::test]
async fn sweep_rehosts_a_pending_block_onto_the_new_turn_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_old", "ses_old", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_old", "/work").await;

    // The old turn's card carries the block; a new turn then replaced the
    // accumulator. The poll loop has already seen the request.
    let (mut seen, anchor) = seed_old_turn_card_with_permission(&app).await;
    assert_eq!(
        app.card_handles.lock().await.message_of("per_old"),
        Some("om_old"),
        "precondition: the old card carries the block before the re-host"
    );

    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        app.card_handles.lock().await.message_of("per_old"),
        Some("om_new"),
        "the handle follows the new turn's card"
    );
    assert!(
        anchor.is_some(),
        "precondition: the first surfacing captured an anchor"
    );
    assert_eq!(
        Turn::interaction_asked_at_in(&app.cards_handle(), "ses_old", "per_old").await,
        anchor,
        "the re-hosted block keeps the anchor its first surfacing captured"
    );
    let new_card = last_card_of(&platform, "om_new").await;
    assert!(
        new_card.contains("🔐 **权限请求**") && new_card.contains("允许一次"),
        "the new card carries the controls: {new_card}"
    );
    assert!(
        new_card.contains("新回合"),
        "it is the new turn's card: {new_card}"
    );
    let old_card = last_card_of(&platform, "om_old").await;
    assert!(
        !old_card.contains("🔐 **权限请求**"),
        "the old card lost the controls: {old_card}"
    );
    assert!(
        old_card.contains("旧回合的推理。"),
        "the old card keeps its streamed content: {old_card}"
    );
    assert!(
        !old_card.contains("已允许") && !old_card.contains("已由其他客户端处理"),
        "a moved block leaves no receipt: {old_card}"
    );

    // Answerable on the new card: the click replies and settles the handles.
    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_old",
            "directory": "/work",
            "request_id": "per_old",
            "open_message_id": "om_new",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    assert!(
        ack_text(&result).contains("✅ 已允许一次"),
        "the re-hosted block resolves from the new card"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no orphaned live block after a resolve");
    assert_eq!(handles.cached_count(), 0);
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// #177: re-hosting preserves a question's partial answers — the new turn's
/// card shows the same 已选 markers, the old card loses the controls, and the
/// remaining question stays answerable on the new card.
#[tokio::test]
async fn rehost_preserves_a_questions_partial_answers() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let request = question_request("que_old", "ses_q");
    backend.ask_question(request.clone());
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_q", "/work").await;

    // The old turn's card carries the question block; the Host answers 目录
    // only (the block stays live with its 已选 marker), then a new turn
    // replaces the accumulator.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_q", Some("om_q")).await;
    Turn::set_title(&cards, "ses_q", "旧问题回合").await;
    Turn::set_card_state(&cards, "ses_q", CardState::Done).await;
    Turn::push_text(&cards, "ses_q", "旧问题回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_q", "msg_1").await;
    add_question_block(&app, "que_old", "ses_q", "/work").await;
    Turn::flush_card(&app.cards_handle(), "ses_q").await;
    app.question.remember_question(&request, "/work").await;
    let r1 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_old",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
            "open_message_id": "om_q",
        }))
        .await
        .expect("a card-action result");
    assert!(ack_text(&r1).contains("已选：/a"), "partial answer recorded");
    Turn::seed_card(&cards, "ses_q", Some("om_new")).await;
    Turn::set_title(&cards, "ses_q", "新回合").await;

    // The poll loop has seen the request: the sweep re-hosts instead of
    // surfacing it anew.
    let mut seen: std::collections::HashSet<String> = ["que_old".to_string()].into_iter().collect();
    app.question.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        app.card_handles.lock().await.message_of("que_old"),
        Some("om_new"),
        "the handle follows the new turn's card"
    );
    let new_card = last_card_of(&platform, "om_new").await;
    assert!(
        new_card.contains("已选：/a"),
        "the partial answer survives the move: {new_card}"
    );
    assert!(
        new_card.contains("选分支"),
        "the still-open question moved too: {new_card}"
    );
    let old_card = last_card_of(&platform, "om_q").await;
    assert!(
        !old_card.contains("已选：/a") && !old_card.contains("选目录"),
        "the old card lost the controls: {old_card}"
    );
    assert!(
        old_card.contains("旧问题回合的内容。"),
        "the old card keeps its streamed content: {old_card}"
    );

    // The remaining question stays answerable on the new card.
    let r2 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_old",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": 1,
            "answer": "main",
            "open_message_id": "om_new",
        }))
        .await
        .expect("a card-action result");
    assert!(
        ack_text(&r2).contains("✅ 已回答：选目录 /a；选分支 main"),
        "the receipt names both answers: {}",
        ack_text(&r2)
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no orphaned live block after a resolve");
    assert_eq!(handles.cached_count(), 0);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
}

/// #1297: a pending question that outlives its turn keeps its controls on the
/// terminal card and stays answerable through the request flow.
#[tokio::test]
async fn a_pending_question_on_a_terminal_card_stays_answerable() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_question(question_request("que_term", "ses_term"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_term", "/work").await;
    seed_term_card(&app, "ses_term", "om_term", "回合内容。").await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    end_card(&app, "ses_term", CardState::Done).await;
    let card = last_card_of(&platform, "om_term").await;
    assert!(
        card.contains("\"action\":\"question\"") && card.contains("\"tag\":\"form\""),
        "the Done card keeps the pending question's controls: {card}"
    );
    assert!(
        !card.contains("已随运行结束失效"),
        "a pending question is not retired: {card}"
    );

    let r1 = app
        .host_action_on_message(
            serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": "que_term",
                "session_id": "ses_term",
                "directory": "/work",
                "question_index": 0,
                "answer": "/a",
            }),
            "om_term",
        )
        .await
        .expect("a partial answer on the terminal card");
    assert!(
        ack_text(&r1).contains("已选：/a"),
        "the terminal card still answers the question: {}",
        ack_text(&r1)
    );
    let r2 = app
        .host_action_on_message(
            serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": "que_term",
                "session_id": "ses_term",
                "directory": "/work",
                "question_index": 1,
                "answer": "main",
            }),
            "om_term",
        )
        .await
        .expect("the final answer on the terminal card");
    assert!(
        ack_text(&r2).contains("✅ 已回答"),
        "the final answer completes through the request flow: {}",
        ack_text(&r2)
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
}

/// #1297: a pending permission stays answerable on its terminal card too.
#[tokio::test]
async fn a_pending_permission_on_a_terminal_card_stays_answerable() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_term", "ses_perm", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_perm", "/work").await;
    seed_term_card(&app, "ses_perm", "om_perm", "回合内容。").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    end_card(&app, "ses_perm", CardState::Done).await;
    let card = last_card_of(&platform, "om_perm").await;
    assert!(
        card.contains("\"action\":\"perm\"") && card.contains("允许一次"),
        "the Done card keeps the pending permission's controls: {card}"
    );
    assert!(
        !card.contains("已随运行结束失效"),
        "a pending permission is not retired: {card}"
    );

    let result = app
        .host_action_on_message(
            serde_json::json!({
                "action": "perm",
                "reply": "once",
                "session_id": "ses_perm",
                "directory": "/work",
                "request_id": "per_term",
                "perm_label": "✅ 已允许一次",
                "perm_color": "green",
            }),
            "om_perm",
        )
        .await
        .expect("a permission click on the terminal card");
    assert!(
        ack_text(&result).contains("✅ 已允许一次"),
        "the terminal permission card resolves through the request flow: {}",
        ack_text(&result)
    );
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// #1297 / ADR-0144: an ending deferred while a typed answer box is open lands
/// its full terminal body (error line, recovery furniture) when the answer
/// resolves, instead of stranding the old cached card.
#[tokio::test]
async fn a_deferred_terminal_ending_lands_after_the_typed_answer_resolves() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_question(question_request("que_defer", "ses_defer"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_defer", "/work").await;
    seed_term_card(&app, "ses_defer", "om_defer", "回合内容。").await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    let cards = app.cards_handle();
    assert!(
        Turn::awaits_typed_answer(&cards, "ses_defer").await,
        "the inline question form has a typed box"
    );
    let anchor = turn_anchor(4_000);
    Turn::set_turn_anchor(&cards, "ses_defer", &anchor).await;
    assert!(
        Turn::apply_disposition_if_anchor(
            backend.as_ref(),
            &cards,
            "ses_defer",
            &anchor,
            &crate::bridge::turn::Disposition::Failed("boom".into()),
        )
        .await
    );
    let updates_before = platform.updated_cards().await.len();
    assert_eq!(
        platform.updated_cards().await.len(),
        updates_before,
        "the ending flush stood down for the open typed box"
    );

    let r1 = app
        .host_action_on_message(
            serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": "que_defer",
                "session_id": "ses_defer",
                "directory": "/work",
                "question_index": 0,
                "answer": "/a",
            }),
            "om_defer",
        )
        .await
        .expect("a partial answer");
    assert!(ack_text(&r1).contains("已选：/a"), "{}", ack_text(&r1));

    let r2 = app
        .host_action_on_message(
            serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": "que_defer",
                "session_id": "ses_defer",
                "directory": "/work",
                "question_index": 1,
                "answer": "main",
            }),
            "om_defer",
        )
        .await
        .expect("the final answer");
    let final_ack = ack_text(&r2);
    assert!(
        final_ack.contains("boom") && final_ack.contains("错误"),
        "the resolved ack carries the deferred terminal body: {final_ack}"
    );
    assert!(
        final_ack.contains("✅ 已回答") || final_ack.contains("请确认"),
        "the resolved card carries its receipt/ending furniture: {final_ack}"
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
}

/// #1297 / ADR-0144: an oversized deferred terminal body is not returned as
/// one callback card; the split-capable flush fallback lands the terminal
/// continuation instead.
#[tokio::test]
async fn an_oversized_deferred_ending_falls_back_to_the_split_flush() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_question(question_request("que_long", "ses_long"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_long", "/work").await;
    seed_term_card(&app, "ses_long", "om_long", "回合内容。").await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    let cards = app.cards_handle();
    Turn::push_text(&cards, "ses_long", &"很长的回答。".repeat(1500)).await;
    let anchor = turn_anchor(5_000);
    Turn::set_turn_anchor(&cards, "ses_long", &anchor).await;
    assert!(
        Turn::apply_disposition_if_anchor(
            backend.as_ref(),
            &cards,
            "ses_long",
            &anchor,
            &crate::bridge::turn::Disposition::Failed("boom".into()),
        )
        .await
    );
    for (index, answer) in [(0, "/a"), (1, "main")] {
        app.host_action_on_message(
            serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": "que_long",
                "session_id": "ses_long",
                "directory": "/work",
                "question_index": index,
                "answer": answer,
            }),
            "om_long",
        )
        .await
        .expect("the answer click is acknowledged");
    }

    let calls = platform.calls.lock().await.clone();
    let terminal_landed = calls.iter().any(|call| match call {
        PlatformCall::ReplyCard { card, .. } | PlatformCall::SendCard { card, .. } => {
            card_text(card).contains("boom")
        }
        PlatformCall::UpdateMessage { card, .. } => card_text(card).contains("boom"),
        _ => false,
    });
    assert!(
        terminal_landed,
        "the split flush lands the deferred terminal body on a card: {calls:?}"
    );
}

/// #1297: a partial question selection survives the turn ending and stays
/// visible beside the remaining controls on the terminal card.
#[tokio::test]
async fn a_terminal_card_keeps_a_questions_partial_selection() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_question(question_request("que_part", "ses_part"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_part", "/work").await;
    seed_term_card(&app, "ses_part", "om_part", "回合内容。").await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    app.host_action_on_message(
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_part",
            "session_id": "ses_part",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
        }),
        "om_part",
    )
    .await
    .expect("a partial answer on the live card");
    end_card(&app, "ses_part", CardState::Done).await;

    let card = last_card_of(&platform, "om_part").await;
    assert!(
        card.contains("已选：/a"),
        "the terminal card keeps the partial selection: {card}"
    );
    assert!(
        card.contains("选分支") && card.contains("\"action\":\"question\""),
        "the remaining question keeps its controls: {card}"
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);
}

/// Two flushes racing a split (`flush_card` is called from the render poll,
/// the request poller and click acks) must not duplicate a card. Freezing the
/// first flush's continuation send leaves the window: the second flush builds
/// the continuation slice (`render_from` is already advanced) while the card
/// id still names the finalized card, and PATCHes that slice onto it — two
/// identical messages with live controls, only one of them tracked.
#[tokio::test]
async fn a_concurrent_flush_leaves_the_tail_on_one_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());

    // A card far over the component budget with a live permission in its tail:
    // a flush finalizes it and sends the continuation that carries the block.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_split", Some("om_filled")).await;
    Turn::set_card_state(&cards, "ses_split", CardState::Done).await;
    for i in 0..50 {
        Turn::push_tool(
            &cards,
            "ses_split",
            &format!("call_{i}"),
            ToolPanel::for_test(&format!("tool{i}"), ToolStatus::Completed, None, None),
        )
        .await;
    }
    add_permission_block(&app, "per_split", "ses_split", "/work").await;
    Turn::set_reply_target(&cards, "ses_split", "msg_1").await;

    // Freeze the continuation send: the finalized patch has been sent, the
    // continuation is not yet registered as the session's card.
    let (entered, release) = platform.pause("reply", "msg_1");
    let first = {
        let app = app.clone();
        tokio::spawn(
            async move { crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_split").await },
        )
    };
    entered.notified().await;

    // The render poll's flush now races the request poller's. Without a
    // serialized card write it completes against the stale card id; with one
    // it parks until the first flush is done.
    let finished = Arc::new(tokio::sync::Notify::new());
    let second = {
        let app = app.clone();
        let finished = finished.clone();
        tokio::spawn(async move {
            crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_split").await;
            finished.notify_one();
        })
    };
    let parked = tokio::time::timeout(std::time::Duration::from_millis(200), finished.notified()).await;
    release.notify_one();
    first.await.unwrap();
    if parked.is_err() {
        finished.notified().await;
    }
    second.await.unwrap();

    // The finalized card must end WITHOUT the tail: the racing flush PATCHed
    // the continuation's content (the block) onto it.
    let finalized = last_card_of(&platform, "om_filled").await;
    assert!(
        !finalized.contains("🔐 **权限请求**"),
        "the finalized card was overwritten with the continuation's tail: {finalized}"
    );
    // The block renders on exactly one card: the continuation.
    let continuations = platform.replied_cards().await;
    assert_eq!(continuations.len(), 1, "exactly one continuation card");
    assert!(
        card_text(&continuations[0]).contains("🔐 **权限请求**"),
        "the continuation carries the block: {}",
        continuations[0]
    );
    assert_eq!(
        app.card_handles.lock().await.message_of("per_split"),
        Some("msg_reply"),
        "the handle follows the continuation"
    );
}

/// A resolution racing an in-flight flush must not be resurrected: freezing
/// the flush inside its PATCH, then letting the click resolve, leaves the
/// stale snapshot to record and re-PATCH the just-resolved block — which the
/// sweep reads as "another client handled it". That was the auto-accept
/// sequence the Host saw (a `⏱` line before the mode receipt).
#[tokio::test]
async fn a_resolution_racing_an_in_flight_flush_is_not_resurrected() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_live", "ses_live", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_live", "/work").await;

    // The live card carries the inline permission (the poller path).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_live", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_live", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_live", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_live", "msg_1").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // A render-poll flush takes its snapshot (the block is live) and parks in
    // the PATCH.
    let (entered, release) = platform.pause("update", "om_live");
    let flush = {
        let app = app.clone();
        tokio::spawn(
            async move { crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_live").await },
        )
    };
    entered.notified().await;

    // The Host clicks 允许一次 while that PATCH is in flight. Without the lock
    // the click resolves immediately; with it the click waits its turn.
    let click = {
        let app = app.clone();
        tokio::spawn(async move {
            app.host_action(serde_json::json!({
                "action": "perm",
                "reply": "once",
                "session_id": "ses_live",
                "directory": "/work",
                "request_id": "per_live",
                "open_message_id": "om_live",
                "perm_label": "✅ 已允许一次",
                "perm_color": "green",
            }))
            .await
        })
    };
    release.notify_one();
    flush.await.unwrap();
    let result = click.await.unwrap().expect("a card-action result");
    assert!(
        ack_text(&result).contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "the click ack carries the decision: {}",
        ack_text(&result)
    );

    // The request left the pending list when cola replied: the next sweep must
    // NOT read that as another client's resolution and stamp the neutral line.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let neutral = platform.calls.lock().await.iter().any(|c| {
        matches!(
            c,
            PlatformCall::UpdateMessage { message_id, card }
                if message_id == "om_live" && card_text(card).contains("⏱ 已由其他客户端处理")
        )
    });
    assert!(
        !neutral,
        "cola's own decision must not be reported as handled elsewhere"
    );
    let handles = app.card_handles.lock().await;
    assert_eq!(handles.live_count(), 0, "no live block survives the resolution");
    assert_eq!(handles.cached_count(), 0, "no cache survives the resolution");
}
