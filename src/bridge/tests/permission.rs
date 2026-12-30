use crate::backend::ToolStatus;
use crate::bridge::test_support::*;

#[tokio::test]
async fn permission_poller_sends_card_and_card_action_replies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_1".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, _platform) = build_app(cfg, backend).await;

    // Seed a session + accumulator so the poller has a reply target.
    seed_live_card(&app, "ses_test", "om_live").await;

    // Run the permission poller briefly.
    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    // The session has an active streaming card, so the permission is surfaced
    // INLINE on it (one-card-per-turn) — not as a separate card.
    let perm_inline = Turn::live_permissions(&app.cards_handle(), "ses_test").await;
    assert_eq!(perm_inline.len(), 1, "permission should be inlined");
    assert_eq!(perm_inline[0].0, "per_1");
    // The streaming card itself renders the inline permission section.
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("card renders");
    let card_text = card.to_string();
    assert!(
        card_text.contains("权限请求"),
        "inline section missing: {}",
        card_text
    );
    assert!(
        card_text.contains("ls -la"),
        "permission body missing: {}",
        card_text
    );
    assert_eq!(
        card_text.matches("ls -la").count(),
        1,
        "the short inline summary is shown once, not repeated below the controls: {card_text}"
    );
    assert!(
        !card_text.contains("**执行 Shell 命令**"),
        "the action heading is not repeated below the controls: {card_text}"
    );
    assert!(
        card_text.contains("允许一次"),
        "allow button missing: {}",
        card_text
    );

    // Simulate the user clicking "允许一次" — answered inline, so the ack
    // carries the CLICKED card with the block replaced by an Interaction
    // Receipt (ADR-0038), not a replacement card.
    let value = serde_json::json!({
        "action": "perm",
        "reply": "once",
        "session_id": "ses_test",
        "request_id": "per_1",
        "perm_label": "✅ 已允许一次",
        "perm_color": "green",
    });
    let result = app.host_action(value).await;
    assert!(result.is_some());
    let result = result.unwrap();
    let ack = result
        .card
        .as_ref()
        .expect("inline click must carry the updated card in the ack")
        .to_string();
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {}",
        ack
    );
    assert!(
        !ack.contains("🔐 **权限请求**") && !ack.contains("始终允许"),
        "the resolved block (and its controls) must be gone: {}",
        ack
    );
    // A toast gives the client instant feedback on the button press.
    assert_eq!(result.toast.as_deref(), Some("已允许本次执行"));
    // The block is resolved in the accumulator too: not live, receipt kept.
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty()
    );
}

/// A click on a STANDALONE request card stays standalone even when the
/// Session's card map still holds a finished card (ADR-0100): the map entry is
/// not a live card, so the click must return its replacement result card
/// rather than being routed down the inline path — whose ack carries no card
/// because no live accumulator renders the block.
#[tokio::test]
async fn a_standalone_click_ignores_a_finished_card_in_the_map() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;

    // No live card: the request is surfaced on its own card.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(platform.sent_cards().await.len(), 1, "one standalone card");
    let standalone = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_1")
        .expect("the standalone card is recorded")
        .message_id
        .clone();

    // The Turn finished, but its card stays in the map and still names a reply
    // target: neither fact makes it a live host.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_1", Some("om_finished")).await;
    Turn::set_reply_target(&cards, "ses_1", "msg_1").await;
    Turn::set_card_state(&cards, "ses_1", crate::feishu::card::CardState::Done).await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_1",
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": standalone,
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let ack = card_text(
        result
            .card
            .as_ref()
            .expect("a standalone click returns its replacement result card"),
    );
    assert!(ack.contains("✅ 已允许一次"), "receipt missing: {ack}");
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "the result card carries no live block: {ack}"
    );
}

/// The result body is rebuilt at click time, never read from the callback. An
/// allow click re-reads the pending request to run the completeness proof, so
/// that same request is what the result card describes.
#[tokio::test]
async fn a_permission_result_card_rebuilds_its_body_from_the_verified_request() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(platform.sent_cards().await.len(), 1, "one standalone card");
    let standalone = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_1")
        .expect("the standalone card is recorded")
        .message_id
        .clone();

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_1",
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": standalone,
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
            // An older build's persisted card still carries the body; it must
            // be ignored, not echoed into the result.
            "perm_body": "STALE CALLBACK BODY",
        }))
        .await
        .expect("a card-action result");
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("执行 Shell 命令") && text.contains("ls -la"),
        "the result names the request re-read from the server: {text}"
    );
    assert!(
        !text.contains("STALE CALLBACK BODY"),
        "a callback body from an older build is ignored: {text}"
    );
}

/// A rejection runs no verification read, so its result card names what the
/// click showed: the callback's display label (plus the block's recorded target
/// when one is registered) — never a body echoed through the callback.
#[tokio::test]
async fn a_reject_result_card_names_the_callback_label_and_ignores_a_stale_body() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let standalone = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_1")
        .expect("the standalone card is recorded")
        .message_id
        .clone();

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "reject",
            "session_id": "ses_1",
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": standalone,
            "perm_label": "🚫 已拒绝",
            "perm_color": "red",
            "perm_body": "STALE CALLBACK BODY",
        }))
        .await
        .expect("a card-action result");
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("🚫 已拒绝"),
        "the result names the callback label: {text}"
    );
    assert!(
        text.contains("ls -la") && text.contains("执行 Shell 命令"),
        "the result names the standalone card's summary: {text}"
    );
    assert!(
        !text.contains("STALE CALLBACK BODY"),
        "a callback body from an older build is ignored: {text}"
    );
}

/// An allow click whose request is no longer in the pending list (the server
/// raced past it) still replies, and the result body comes from the card's
/// recorded summary rather than a `permission:` placeholder.
#[tokio::test]
async fn an_allow_click_without_a_pending_request_uses_the_recorded_summary() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // Nothing pending on the server: the verification read finds no request.
    let backend = MockBackend::new(realistic_parts());
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    app.permission.sent_cards.lock().await.insert(
        "per_1".into(),
        crate::bridge::request::flow::SentCard {
            message_id: "om_card".into(),
            summary: "⚡ **执行 Shell 命令**\n- `ls -la`".into(),
            directory: "/work".into(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_1",
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": "om_card",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("ls -la") && text.contains("执行 Shell 命令"),
        "the result names the summary the card showed: {text}"
    );
    assert!(
        !text.contains("Permission: once"),
        "the placeholder never appears: {text}"
    );
}

/// The idle Session Card is equally not an inline host (ADR-0100): a standalone
/// click must still return its own replacement result card, never the empty ack
/// the inline path would imply.
#[tokio::test]
async fn a_standalone_click_ignores_an_idle_card_in_the_map() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;

    // No live card: the request is surfaced on its own card.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(platform.sent_cards().await.len(), 1, "one standalone card");
    let standalone = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_1")
        .expect("the standalone card is recorded")
        .message_id
        .clone();

    // The idle read is terminal and carries no live block; a click must not be
    // routed down its (non-existent) inline path.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_1", Some("om_idle")).await;
    Turn::set_reply_target(&cards, "ses_1", "msg_1").await;
    Turn::set_card_state(&cards, "ses_1", crate::feishu::card::CardState::Idle).await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_1",
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": standalone,
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let ack = card_text(
        result
            .card
            .as_ref()
            .expect("a standalone click returns its replacement result card"),
    );
    assert!(ack.contains("✅ 已允许一次"), "receipt missing: {ack}");
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "the result card carries no live block: {ack}"
    );
}

/// Resolving an INLINE permission updates the clicked card ATOMICALLY in the
/// callback ack (ADR-0038, rule 3): the block becomes an Interaction Receipt
/// on the returned card, so there is no toast-then-PATCH lag and no
/// dependence on which card is current. No separate PATCH is needed — that
/// disappearance path is gone for inline clicks.
#[tokio::test]
async fn inline_permission_click_carries_the_receipt_in_the_ack() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_1".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, platform) = build_app(cfg, backend).await;

    seed_live_card(&app, "ses_test", "om_live").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;
    assert!(
        !Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "permission should be inlined on the streaming card"
    );

    let updates_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { .. }))
        .count();

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "request_id": "per_1",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await;
    let ack = result
        .expect("a card-action result")
        .card
        .expect("the ack must carry the clicked card")
        .to_string();
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {}",
        ack
    );
    assert!(
        !ack.contains("🔐 **权限请求**") && !ack.contains("始终允许"),
        "the block (and its controls) must be replaced by the receipt: {}",
        ack
    );

    // The ack IS the update: no PATCH raced behind it.
    let calls = platform.calls.lock().await.clone();
    let new_updates = calls
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { .. }))
        .skip(updates_before)
        .count();
    assert_eq!(
        new_updates, 0,
        "the ack carries the card; no separate PATCH may fire: {:?}",
        calls
    );
}

/// Two near-simultaneous clicks on the same permission card must reach the
/// backend exactly once. The test holds the answered-set lock so both
/// clicks queue on the guard and are released together — reproducing the
/// check-then-act window the atomic guard closes.
#[tokio::test]
async fn concurrent_permission_clicks_reply_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let value = serde_json::json!({
        "action": "perm",
        "reply": "once",
        "session_id": "ses_1",
        "request_id": "per_1",
        "perm_label": "✅ 已允许一次",
        "perm_color": "green",
    });

    // Hold the guard lock, start both clicks, let them queue on it, then
    // release: with the old check-then-act pair both pass the check before
    // either records, so both reply.
    let guard = app.answered_requests.lock().await;
    let a = {
        let app = app.clone();
        let value = value.clone();
        tokio::spawn(async move { app.host_action(value).await })
    };
    let b = {
        let app = app.clone();
        tokio::spawn(async move { app.host_action(value).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    drop(guard);
    let (ra, rb) = tokio::join!(a, b);
    assert!(ra.is_ok() && rb.is_ok(), "both clicks must be handled");

    let calls = backend.reply_permission_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "two clicks must reply exactly once: {:?}", calls);
}

/// A 404 from the backend means the permission was already resolved (by
/// another client, or by a click replayed after a cola restart cleared the
/// in-memory guard). That is a benign outcome: a neutral "已处理" card, not
/// the red failure card.
#[tokio::test]
async fn permission_reply_404_renders_neutral_already_handled() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.permission_resolved_elsewhere();
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let value = serde_json::json!({
        "action": "perm",
        "reply": "once",
        "session_id": "ses_1",
        "request_id": "per_1",
        "perm_label": "✅ 已允许一次",
        "perm_color": "green",
    });
    let result = app.host_action(value).await.expect("a result card");
    let card = result.card.expect("standalone card").to_string();
    assert!(card.contains("已处理"), "neutral card expected: {}", card);
    assert!(
        !card.contains("处理失败"),
        "a 404 must not render as a failure: {}",
        card
    );
    assert_eq!(result.toast.as_deref(), Some("该权限已处理"));
    // The request did reach the backend once (it was this click that got
    // the 404) — the point is only that the outcome is neutral.
    assert_eq!(backend.reply_permission_calls.lock().await.len(), 1);
}

/// A genuine (non-404) failure must roll the answered mark back, so a
/// retry click replies to the backend again instead of replaying a
/// decision that never reached it.
#[tokio::test]
async fn permission_reply_failure_rolls_back_so_retry_replies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    backend.fail_permission_replies(1);
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let value = serde_json::json!({
        "action": "perm",
        "reply": "once",
        "session_id": "ses_1",
        "request_id": "per_1",
        "perm_label": "✅ 已允许一次",
        "perm_color": "green",
    });
    let first = app.host_action(value.clone()).await.expect("a result card");
    let first_card = first.card.expect("standalone card").to_string();
    assert!(
        first_card.contains("处理失败"),
        "genuine failure still shows the failure card: {}",
        first_card
    );

    let second = app.host_action(value).await.expect("a result card");
    assert!(
        second.card.is_some(),
        "retry must be handled, not silently dropped"
    );
    let calls = backend.reply_permission_calls.lock().await.clone();
    assert_eq!(
        calls.len(),
        2,
        "retry after a failure must reply again: {:?}",
        calls
    );
}

/// A second click on a DIFFERENT permission button must re-serve the first
/// click's result, not its own. Otherwise the card would show a decision
/// the backend never received (the winner sent "once", the loser picked
/// "always") — the "card state flips to the last click" bug.
#[tokio::test]
async fn second_permission_click_reserves_the_first_result() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let value_for = |reply: &str, label: &str| {
        serde_json::json!({
            "action": "perm",
            "reply": reply,
            "session_id": "ses_1",
            "request_id": "per_1",
            "perm_label": label,
            "perm_color": "green",
        })
    };
    let first = app
        .host_action(value_for("once", "✅ 已允许一次"))
        .await
        .expect("a result card");
    let second = app
        .host_action(value_for("always", "✅ 已允许（总是）"))
        .await
        .expect("a result card");

    assert_eq!(
        first.card, second.card,
        "the losing click must re-serve the winning result card"
    );
    assert_eq!(first.toast, second.toast);
    let calls = backend.reply_permission_calls.lock().await.clone();
    assert_eq!(calls, vec![("per_1".to_string(), "once".to_string())]);
}

/// A poll that hangs on the backend list call (a half-open connection left
/// by a server restart) must not freeze the poller forever: the list call
/// is bounded, so a later poll still surfaces pending requests.
#[tokio::test]
async fn permission_poller_recovers_when_a_list_call_hangs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_hung".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    // The first list call hangs forever, like a request in flight when the
    // server was SIGTERM'd; later calls serve normally.
    backend.hang_permission_lists(1);
    let (app, _platform) = build_app(cfg, backend).await;

    // Seed a session + accumulator so the poller has a reply target.
    seed_live_card(&app, "ses_test", "om_live").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(20, std::sync::atomic::Ordering::Relaxed);
            app.permission
                .list_timeout_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });

    // Without a bound on the list call the poller sits on the first hung
    // call forever and the permission never surfaces.
    wait_for("the poller recovers from the hung list call", || async {
        let surfaced = Turn::has_interaction_in(&app.cards_handle(), "ses_test", "per_hung").await;
        if surfaced { Some(()) } else { None }
    })
    .await
}

/// Clicking "开启自动授权" on a permission card turns on the session's
/// Auto-Accept (cola-side `/autoaccept`) AND approves the current pending
/// permission — all without posting a new message. The backend sees the
/// normal "once" reply, never "autoaccept".
#[tokio::test]
async fn autoaccept_toggle_on_permission_card_flips_flag_and_approves() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![
        crate::backend::types::PermissionRequest {
            request_id: "per_aa_toggle".into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls -la".into()],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        },
        // A second, already-pending request for the same session — the
        // toggle approves it too and must drop its inline section in the
        // same interaction, not leave it lingering until the next poll.
        crate::backend::types::PermissionRequest {
            request_id: "per_aa_other".into(),
            session_id: Some("ses_test".into()),
            permission: Some("edit".into()),
            // An edit is about its file: the receipt must name the filepath,
            // not the looser pattern.
            patterns: vec!["*.rs".into()],
            metadata: Some(serde_json::json!({ "filepath": "src/main.rs" })),
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        },
    ]);
    let perm_calls = backend.reply_permission_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    // Seed a session (auto_accept defaults to false) + a live streaming card
    // so the poller surfaces the permission INLINE.
    seed_live_card(&app, "ses_test", "om_live").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    // Permission inlined on the streaming card, auto_accept still off.
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        2
    );
    assert!(
        !app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .unwrap()
            .auto_accept
    );

    // Click the toggle.
    let value = serde_json::json!({
        "action": "perm",
        "reply": "autoaccept",
        "session_id": "ses_test",
        "request_id": "per_aa_toggle",
        "perm_label": "✅ 已开启自动授权",
        "perm_color": "blue",
    });
    let result = app.host_action(value).await.expect("toggle result");
    let ack = result
        .card
        .as_ref()
        .expect("inline toggle must carry the updated card in the ack")
        .to_string();
    assert_eq!(result.toast.as_deref(), Some("已开启自动授权"));
    // ONE receipt for the whole mode change, in the same ack — not one per
    // approved request: naming a command made the line read as "only this
    // command is now auto-approved".
    assert_eq!(
        ack.matches("🔄 已开启自动授权").count(),
        1,
        "one receipt for the toggle, not one per block: {}",
        ack
    );
    assert!(
        ack.contains("🔄 已开启自动授权：后续权限请求将自动批准"),
        "the receipt explains the MODE change: {}",
        ack
    );
    assert!(
        !ack.contains("🔄 已开启自动授权：⚡ 执行 Shell 命令 `ls -la`")
            && !ack.contains("🔄 已开启自动授权：✏️ 编辑文件 `src/main.rs`"),
        "the receipt must not name the requests it approved: {}",
        ack
    );
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "no block may survive the toggle: {}",
        ack
    );

    // Both pending permissions approved with "once"; flag flipped.
    let mut calls = perm_calls.lock().await.clone();
    calls.sort();
    assert_eq!(
        calls,
        vec![
            ("per_aa_other".to_string(), "once".to_string()),
            ("per_aa_toggle".to_string(), "once".to_string()),
        ],
        "the toggle should approve the current AND other pending permissions"
    );
    assert!(
        app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .unwrap()
            .auto_accept,
        "auto_accept flag should flip on"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "ALL inline sections removed after the toggle, not just the clicked one"
    );
    // No NEW message: only the loading card + final card, no text reply.
    let sent = platform.calls.lock().await.clone();
    assert!(
        !sent.iter().any(|c| matches!(c, PlatformCall::ReplyText { .. })),
        "toggle must not send a new message"
    );
}

/// `/autoaccept on` (the command, not the card button) leaves the SAME mode
/// receipt on the live card. Without it the sweep resolves the blocks cola
/// itself just approved as `⏱ 已由其他客户端处理` — a lie (#193 follow-up).
#[tokio::test]
async fn autoaccept_command_leaves_the_mode_receipt_on_the_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;
    // Render once so the block is on the card AND its handle is registered.
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_1").await;
    let card_id = app
        .card_handles
        .lock()
        .await
        .message_of("per_1")
        .expect("the flush registers the card that renders the block")
        .to_string();
    // An older copy of the same block (a re-host leaves one behind): the
    // command path must repaint it too — nothing else would.
    {
        let stale_card = serde_json::json!({
            "schema": "2.0",
            "body": { "elements": [
                { "tag": "markdown", "content": "🔐 **权限请求**" },
                { "tag": "button", "text": { "tag": "plain_text", "content": "✅ 允许一次" },
                  "type": "primary", "value": { "action": "perm", "request_id": "per_1" } },
            ] },
        });
        let mut handles = app.card_handles.lock().await;
        handles.record(
            "msg_stale",
            &stale_card,
            vec![crate::bridge::card_handles::RenderedBlock {
                request_id: "per_1".into(),
                start: 0,
                end: 2,
                kind: crate::bridge::request::kind::InteractionKind::Permission,
                session_id: "ses_1".into(),
                directory: "/work".into(),
                target: "⚡ 执行 Shell 命令 `ls -la`".into(),
                asked_at: None,
            }],
        );
    }

    send_command(&app, "/autoaccept on", "msg_cmd").await;

    let patches: Vec<String> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == &card_id => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect();
    let repaint = patches.last().expect("the command must patch the card");
    assert_eq!(
        repaint.matches("🔄 已开启自动授权").count(),
        1,
        "one mode receipt: {repaint}"
    );
    assert!(
        repaint.contains("后续权限请求将自动批准"),
        "the receipt explains the MODE change: {repaint}"
    );
    assert!(
        !repaint.contains("⏱ 已由其他客户端处理"),
        "cola approved it itself — never 'handled elsewhere': {repaint}"
    );
    assert!(
        !repaint.contains("🔐 **权限请求**"),
        "the approved block must be gone: {repaint}"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_1")
            .await
            .is_empty(),
        "the accumulator must not keep the block live"
    );
    // The stale copy gets the mode receipt without a header restamp (it may
    // belong to an older turn; only the registered card is restamped).
    let stale = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_stale" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .expect("the stale copy of the block must be repainted too");
    assert!(
        stale.contains("后续权限请求将自动批准")
            && !stale.contains("🔐 **权限请求**")
            && !stale.contains("✅ 允许一次"),
        "the stale copy gets the mode receipt, not the live block: {stale}"
    );

    // The sweep after the command finds nothing left to resolve: no second
    // receipt may appear on the card.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { message_id, .. } if message_id == &card_id))
        .count();
    assert_eq!(after, patches.len(), "the sweep must not repaint again");
}

/// The `/autoaccept` toggle CARD's "on" button (not the command, not the
/// permission card's own button) leaves the same mode receipt on a pending
/// permission: the approval settles the block itself and never lets the sweep
/// report it as another client's work.
#[tokio::test]
async fn autoaccept_toggle_card_settles_pending_permissions() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_1").await;
    let card_id = app
        .card_handles
        .lock()
        .await
        .message_of("per_1")
        .expect("the flush registers the card that renders the block")
        .to_string();

    let result = app
        .host_action(serde_json::json!({
            "action": "autoaccept",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "value": "on",
        }))
        .await
        .expect("the toggle card acks");
    assert!(result.card.is_some(), "the refreshed toggle card is returned");
    assert!(
        app.sessions
            .lock()
            .await
            .entry_for_session("ses_1")
            .unwrap()
            .auto_accept
    );

    let patches: Vec<String> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == &card_id => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect();
    let repaint = patches.last().expect("the toggle must patch the permission card");
    assert!(
        repaint.contains("🔄 已开启自动授权"),
        "the mode receipt must render: {repaint}"
    );
    assert!(
        !repaint.contains("⏱ 已由其他客户端处理") && !repaint.contains("🔐 **权限请求**"),
        "the approved block leaves the mode receipt, not the neutral line: {repaint}"
    );
    assert!(
        app.core.settling_requests.lock().await.is_empty(),
        "the settlement released its in-flight claim"
    );

    // The sweep after the toggle finds nothing left to resolve.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { message_id, .. } if message_id == &card_id))
        .count();
    assert_eq!(after, patches.len(), "the sweep must not repaint again");
}

/// An auto-accept approval replies to the server BEFORE its block settles: a
/// sweep landing in that window must leave the claimed block to its own
/// settlement instead of reporting "handled elsewhere". That gap is what the
/// Host saw — the pending permission card flipped to
/// `⏱ 已由其他客户端处理` the moment auto-accept was enabled from that card.
#[tokio::test]
async fn sweep_leaves_a_claimed_approval_to_its_settlement() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_1").await;
    assert_eq!(
        app.card_handles.lock().await.message_of("per_1"),
        Some("msg_live"),
        "precondition: the block's handle is recorded"
    );

    // cola took the answer claim (a click, or the auto-accept approval) and the
    // reply landed: the request is off the pending list, its settlement has not
    // run yet.
    assert!(
        app.permission
            .try_mark_answered(&app.requests_handle(), "per_1")
            .await
    );
    backend.permission_resolved_by_another("per_1").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // The sweep left it alone: no neutral receipt reached the card, the handle
    // and the accumulator still carry the block for the in-flight settlement.
    let neutral = platform.calls.lock().await.iter().any(|c| {
        matches!(
            c,
            PlatformCall::UpdateMessage { card, .. }
                if card_text(card).contains("⏱ 已由其他客户端处理")
        )
    });
    assert!(!neutral, "a claimed approval must not be settled by the sweep");
    assert_eq!(
        app.card_handles.lock().await.message_of("per_1"),
        Some("msg_live"),
        "the handle still names the card the settlement will repaint"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_1")
            .await
            .iter()
            .any(|(id, _)| id == "per_1"),
        "the accumulator keeps the claimed block live for its own settlement"
    );
}

/// `/autoaccept on` (and the picker toggle) marks the requests it approves
/// before they leave the pending list, so the sweep's claimed-approval check
/// has something to honour. Without the mark the sweep races the settlement.
#[tokio::test]
async fn autoaccept_approval_claims_the_requests_it_answers() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let approved = app.core.approve_pending_for_session("ses_1", "/work").await;

    assert_eq!(approved, vec!["per_1".to_string()]);
    assert!(backend.replied_permissions.lock().await.contains("per_1"));
    assert!(
        app.core.settling_requests.lock().await.contains_key("per_1"),
        "the approval must take the claim its settlement owns"
    );
}

/// #1094: `/autoaccept on` answers the pending requests it may answer, but a
/// host-only / user-only decision (an Explicit browser authorization) stays
/// pending for its card.
#[tokio::test]
async fn autoaccept_skips_an_explicit_pending_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_explicit".into(),
        session_id: Some("ses_1".into()),
        permission: Some("browser_auth".into()),
        patterns: vec!["https://example.com".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(false),
        decision: crate::backend::types::PermissionDecision::Explicit,
        tool: None,
    }]);
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let approved = app.core.approve_pending_for_session("ses_1", "/work").await;

    assert!(
        approved.is_empty(),
        "an Explicit request is never approved by enabling the flag"
    );
    assert!(
        !backend.replied_permissions.lock().await.contains("per_explicit"),
        "the request must stay pending"
    );
}

/// A standalone permission card (no accumulator, no card handle) must keep its
/// `sent_cards` entry when `/autoaccept on` approves it: clearing it would
/// strand the card's live buttons. `mark_stale_cards` owns that lifecycle and
/// repaints it, as ADR-0038 rule 6 says.
#[tokio::test]
async fn autoaccept_command_keeps_the_standalone_card_for_the_sweep() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    // The session is still live (an external/other-client run): the stale copy
    // keeps the neutral vocabulary.
    backend.with_session_status("ses_1", Some(crate::backend::types::SessionStatus::Busy));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    // The poller surfaced this one as a standalone card (no live turn card).
    app.permission.sent_cards.lock().await.insert(
        "per_1".into(),
        crate::bridge::request::flow::SentCard {
            message_id: "om_sent".into(),
            summary: "bash ls -la".into(),
            directory: "/work".into(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );

    send_command(&app, "/autoaccept on", "msg_cmd").await;

    // Approved server-side, but this seam has nothing inline to settle: the
    // entry survives so the sweep can repaint the card.
    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_1"),
        "a standalone card's entry must survive the command"
    );

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let stale = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_sent" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .expect("the sweep marks the standalone card handled");
    assert!(
        stale.contains("已处理"),
        "standalone card shows as handled: {stale}"
    );
    assert!(
        !app.permission.sent_cards.lock().await.contains_key("per_1"),
        "the sweep owns the standalone entry"
    );
}

#[tokio::test]
async fn auto_accept_session_answers_permission_without_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_aa".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let perm_calls = mock.reply_permission_calls.clone();
    let reply_sessions = mock.reply_permission_sessions.clone();
    let (app, platform) = build_app(cfg, mock).await;

    // Enable `/autoaccept` on the session.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/tmp/aa".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    // Auto-accepted: reply_permission called with "once", no card sent.
    let calls = perm_calls.lock().await.clone();
    assert_eq!(
        calls,
        vec![("per_aa".to_string(), "once".to_string())],
        "auto-accept should reply once"
    );
    // The auto-accept reply is session-scoped on V2: it must carry the
    // request's own session id.
    assert_eq!(
        reply_sessions.lock().await.as_slice(),
        &["ses_test".to_string()],
        "auto-accept must route via the request's session id"
    );
    let sent = platform.calls.lock().await.clone();
    assert!(
        !sent.iter().any(|c| {
            if let PlatformCall::ReplyCard { card, .. } = c {
                card_text(card).contains("权限请求")
            } else {
                false
            }
        }),
        "no permission card should be sent for an auto-accept session: {:?}",
        sent
    );
}

/// `/autoaccept on` must also approve requests that were ALREADY pending
/// (seen before the flag existed), not just future ones. Otherwise the
/// poller's `seen` set leaves old permission cards hanging forever.
#[tokio::test]
async fn autoaccept_on_approves_already_pending_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_pending".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let perm_calls = mock.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;

    // Session already mapped but autoaccept OFF — the permission would have
    // been surfaced as a card before the user enabled it.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/tmp/aa".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    // Now the user turns autoaccept on via the command.
    send_command(&app, "/autoaccept on", "msg_cmd").await;

    // The already-pending request was approved with "once" immediately.
    let calls = perm_calls.lock().await.clone();
    assert_eq!(
        calls,
        vec![("per_pending".to_string(), "once".to_string())],
        "turning autoaccept on should approve already-pending requests"
    );
    // The flag is persisted for future requests.
    let entry = {
        let store = app.sessions.lock().await;
        store
            .get_active(&crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()))
            .cloned()
    };
    assert!(entry.unwrap().auto_accept, "autoaccept flag should persist");
}

/// Sub-task child sessions carry their own sessionID; `/autoaccept on` on
/// the parent must reach through the parent chain and approve their
/// pending permissions too.
#[tokio::test]
async fn autoaccept_on_approves_child_session_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_child".into(),
        session_id: Some("ses_child".into()),
        permission: Some("bash".into()),
        patterns: vec!["rm -rf x".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    mock.with_session_parent("ses_child", "ses_test");
    let perm_calls = mock.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/tmp/aa".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    send_command(&app, "/autoaccept on", "msg_cmd").await;

    let calls = perm_calls.lock().await.clone();
    assert_eq!(
        calls,
        vec![("per_child".to_string(), "once".to_string())],
        "child-session permission should be approved via the parent chain"
    );
}

/// Pitfall `child-session-permissions` after the AgentRun change (spec
/// #1057's P4): a child's approval still re-homes to the PARENT's live card.
/// The run fact is a display and settlement layer, not a request route — the
/// child session id the run names is the same id the request carries.
#[tokio::test]
async fn a_childs_approval_still_rehomes_to_the_parents_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(crate::backend::types::PermissionRequest {
        request_id: "per_child".into(),
        session_id: Some("ses_child".into()),
        permission: Some("bash".into()),
        patterns: vec!["rm -rf build".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    });
    backend.with_session_parent("ses_child", "ses_test");
    // The parent's read names the child as a launched run: the run's identity
    // IS the child session id the approval arrives for.
    backend.given_transcript(
        "ses_test",
        vec![crate::backend::SessionTranscript::new(vec![typed_message(
            "msg_launch",
            crate::backend::MessageRole::Assistant,
            Some(1_000),
            vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                identity: crate::backend::ToolIdentity {
                    name: "task".into(),
                    call_id: "call_task".into(),
                },
                status: crate::backend::ToolStatus::Running,
                started_at: Some(1_000),
                metadata: Some(serde_json::json!({ "sessionId": "ses_child" })),
                detail: crate::backend::ToolDetail::Delegation {
                    runs: vec![crate::backend::AgentRunRef {
                        run_id: "ses_child".into(),
                        status: None,
                    }],
                    effect: crate::backend::DelegationEffect::Launch,
                },
                ..crate::backend::ToolCall::default()
            })],
        )])],
    );
    let (app, platform) = build_app(cfg, backend).await;

    // The parent holds the live card; the child has none of its own.
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let inline = Turn::live_permissions(&app.cards_handle(), "ses_test").await;
    assert_eq!(inline.len(), 1, "the child's request lands inline on the parent");
    assert_eq!(inline[0].0, "per_child");
    assert!(
        platform.sent_cards().await.is_empty(),
        "a re-homed child request opens no standalone card: {:?}",
        platform.calls.lock().await
    );
    // The run the parent's read carries names exactly that child.
    let read = crate::backend::Backend::transcript(app.client.as_ref(), "ses_test")
        .await
        .unwrap();
    assert_eq!(
        read.run_children(),
        vec![("ses_child".to_string(), "ses_child".to_string())],
        "the run's identity is the child session the approval arrived for"
    );
}

#[tokio::test]
async fn stale_permission_card_marked_handled_when_resolved_elsewhere() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // No pending permissions on the server — the card cola sent is stale —
    // and the run is still live: another client answered it.
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_1", Some(crate::backend::types::SessionStatus::Busy));
    let (app, platform) = build_app(cfg, backend).await;
    // A stale card is only provable for a directory this sweep actually
    // listed; map it so `/work` is in the successful-listing set.
    seed_session(&app, "ses_1", "/work").await;
    app.permission.sent_cards.lock().await.insert(
        "per_stale".into(),
        crate::bridge::request::flow::SentCard {
            message_id: "om_sent_card".into(),
            summary: "bash ls -la".into(),
            directory: "/work".into(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    let calls = platform.calls.lock().await.clone();
    let stale = calls.iter().find_map(|c| match c {
        PlatformCall::UpdateMessage { message_id, card } if message_id == "om_sent_card" => {
            Some(card.clone())
        }
        _ => None,
    });
    let stale = stale.expect("stale permission card should be marked");
    assert!(
        card_text(&stale).contains("已处理"),
        "stale card should show as handled: {}",
        stale
    );
    assert!(
        card_text(&stale).contains("bash ls -la"),
        "stale card should keep the original request text: {}",
        stale
    );
}

/// #144: a directory whose list call fails must not clear its live permission
/// surfaces — the standalone card and the inline section both survive until a
/// SUCCESSFUL list proves the request gone.
#[tokio::test]
async fn failed_directory_list_keeps_permission_surfaces() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // The requests are resolved elsewhere while the run stays live, so the
    // healed directory's cleanup leaves the neutral receipt.
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_1", Some(crate::backend::types::SessionStatus::Busy));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    assert_failed_dir_keeps_surfaces(
        &app,
        &app.permission,
        &backend.hang_list_permissions,
        &platform,
        FailedDirSurfaces {
            card_id: "per_card",
            card_message_id: "om_card",
            inline_id: "per_inline",
            inline_request: crate::bridge::request::kind::PendingRequest::Permission(perm_request(
                "per_inline",
                "ses_1",
                "ls -la",
            )),
        },
    )
    .await;
}

/// #421 × #130: a directory whose list failed while it was already gone is
/// skipped after one WARN — but a skipped directory still counts as a failed
/// one, so its live permission surfaces are never read as resolved.
#[tokio::test]
async fn skipped_dead_directory_keeps_live_permission_surfaces() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());

    // Mapped while it existed, then gone from disk; every list fails.
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let work = work.to_str().unwrap().to_string();
    seed_session(&app, "ses_1", &work).await;
    app.permission.sent_cards.lock().await.insert(
        "per_card".into(),
        crate::bridge::request::flow::SentCard {
            message_id: "om_card".into(),
            summary: "待处理的请求".into(),
            directory: work.clone(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );
    std::fs::remove_dir(&work).unwrap();
    backend
        .fail_list_permissions
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let mut seen = std::collections::HashSet::new();
    // The failing sweep marks the directory dead; the skipped sweep must
    // still read it as failed (#130), not as "the request left the list".
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_card"),
        "a skipped dead directory must not mark its card stale"
    );
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().all(|c| !matches!(
            c,
            PlatformCall::UpdateMessage { message_id, .. } if message_id == "om_card"
        )),
        "a skipped dead directory must not re-render its surfaces: {calls:?}"
    );
}

/// A topic-backed session with no streaming card falls back to a separate
/// permission card. The card replies to the session's topic anchor (a
/// message inside the topic), which keeps it inside the topic — the create
/// API rejects `thread_id` as a receive target, so replying to the anchor is
/// the reliable way to reach the topic.
#[tokio::test]
async fn separate_permission_card_sent_into_topic_for_topic_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_topic".into(),
        session_id: Some("ses_topic".into()),
        permission: Some("bash".into()),
        patterns: vec!["cargo build".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, platform) = build_app(cfg, backend).await;

    // Map the session to a TOPIC (thread_id != chat_id) with an anchor
    // message inside the topic, no accumulator.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "omt_topic_1".into()),
            session_id: "ses_topic".into(),
            directory: "/tmp/topic".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: Some("msg_in_topic_anchor".into()),
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    // The separate card must be reply'd to the topic anchor (not sent to
    // the chat top level).
    let calls = platform.calls.lock().await.clone();
    let perm_card = calls.iter().find_map(|c| match c {
        PlatformCall::ReplyCard { reply_to, card }
            if reply_to == "msg_in_topic_anchor" && card_text(card).contains("cargo build") =>
        {
            Some(card.clone())
        }
        _ => None,
    });
    assert!(
        perm_card.is_some(),
        "topic permission card should reply to the topic anchor, got: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::SendCard { receive_id, .. } if receive_id == "chat_1")),
        "permission card must NOT go to the chat top level: {calls:?}"
    );
}

// ===== Interaction Receipts (ADR-0038) =====

fn perm_req(id: &str, session: &str, pattern: &str) -> crate::backend::types::PermissionRequest {
    crate::backend::types::PermissionRequest {
        request_id: id.into(),
        session_id: Some(session.into()),
        permission: Some("bash".into()),
        patterns: vec![pattern.into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }
}

/// An over-budget bash request: `echo ` plus `chars` x's.
fn long_permission(id: &str, session: &str, chars: usize) -> crate::backend::types::PermissionRequest {
    perm_req(id, session, &format!("echo {}", "x".repeat(chars)))
}

/// Every Rich Text companion the platform recorded, in call order. The
/// companion lane is the one `post` reply the permission flow sends.
async fn posted_companions(platform: &RecordingPlatform) -> Vec<serde_json::Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendMessageReply {
                msg_type, content, ..
            } if msg_type == "post" => Some(content.clone()),
            _ => None,
        })
        .collect()
}

/// Click a permission button as the Host and return the ack card's text.
async fn click_perm(app: &Arc<App>, reply: &str, req: &str, label: &str) -> String {
    let value = serde_json::json!({
        "action": "perm",
        "reply": reply,
        "session_id": "ses_test",
        "request_id": req,
        "perm_label": label,
        "perm_color": "green",
    });
    app.host_action(value)
        .await
        .expect("a card-action result")
        .card
        .expect("an inline click must carry the updated card in the ack")
        .to_string()
}

/// The button on `card` whose visible label is `label`, as its callback value.
fn button_with_label(card: &serde_json::Value, label: &str) -> serde_json::Value {
    fn walk<'a>(value: &'a serde_json::Value, label: &str) -> Option<&'a serde_json::Value> {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("tag").and_then(|tag| tag.as_str()) == Some("button")
                    && map
                        .get("text")
                        .and_then(|text| text.get("content"))
                        .and_then(|content| content.as_str())
                        == Some(label)
                {
                    return map.get("value");
                }
                map.values().find_map(|value| walk(value, label))
            }
            serde_json::Value::Array(items) => items.iter().find_map(|value| walk(value, label)),
            _ => None,
        }
    }
    walk(card, label)
        .cloned()
        .unwrap_or_else(|| panic!("button `{label}` missing from card: {card}"))
}

/// The standalone fallback card the app sent for `req`, and its message id.
async fn fallback_surface(
    app: &Arc<App>,
    platform: &RecordingPlatform,
    req: &str,
) -> (String, serde_json::Value) {
    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get(req)
        .expect("the fallback card is recorded")
        .message_id
        .clone();
    let header = crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::SendCard { card, .. }
                if card_text(card).contains(header) =>
            {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("the fallback card was posted");
    (message_id, card)
}

/// An over-budget permission whose companion cannot be delivered (both the
/// Rich Text and File lanes fail definitely) on a session with a live card.
/// Returns the app, the platform, the captured reply calls, and the temp dir
/// that must outlive the test.
async fn fallback_app() -> (
    Arc<App>,
    Arc<RecordingPlatform>,
    Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    tempfile::TempDir,
) {
    fallback_app_for(long_permission("per_long", "ses_test", 5_000)).await
}

/// [`fallback_app`] with a caller-supplied request (e.g. one whose backend does
/// not advertise the session-scoped always grant).
async fn fallback_app_for(
    request: crate::backend::types::PermissionRequest,
) -> (
    Arc<App>,
    Arc<RecordingPlatform>,
    Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    tempfile::TempDir,
) {
    let (app, platform, replies, _pending, dir) = fallback_app_with_pending(request).await;
    (app, platform, replies, dir)
}

/// [`fallback_app_for`] that also returns the pending-request list, so a test
/// can mutate the server's target after the surface exists.
async fn fallback_app_with_pending(
    request: crate::backend::types::PermissionRequest,
) -> (
    Arc<App>,
    Arc<RecordingPlatform>,
    Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    Arc<tokio::sync::Mutex<Vec<crate::backend::types::PermissionRequest>>>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(2, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    (app, platform, replies, pending, dir)
}

/// Neither companion lane delivering must NOT decline the request. The fresh
/// path surfaces a standalone fallback card that names the risk, the target
/// summary and the way back to the original client.
#[tokio::test]
async fn a_failed_companion_surfaces_a_fallback_card_instead_of_rejecting() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;

    assert!(
        replies.lock().await.is_empty(),
        "a failed companion must not reply reject"
    );
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let text = card_text(&card);
    assert_eq!(
        message_id,
        app.permission
            .sent_cards
            .lock()
            .await
            .get("per_long")
            .unwrap()
            .message_id,
        "the fallback card is the recorded standalone surface"
    );
    assert!(
        text.contains(crate::feishu::card::permission::fallback_permission_risk_note()),
        "the card names the risk: {text}"
    );
    assert!(text.contains("目标长度"), "the target summary is shown: {text}");
    assert!(
        text.contains("**完整内容**: 未能送达。"),
        "a definite failure says the content was not delivered: {text}"
    );
    assert!(
        text.contains("原始客户端"),
        "and points at the original client: {text}"
    );
    let once = button_with_label(&card, "✅ 允许一次");
    let digest = once["target_digest"]
        .as_str()
        .expect("the digest rides the callback as a string");
    assert!(
        once["target_digest"].is_string(),
        "a 64-bit digest is a hex string, not a JSON number: {once}"
    );
    assert!(
        u64::from_str_radix(digest, 16).is_ok(),
        "the hex digest parses back: {digest}"
    );
    for label in ["✅ 允许一次", "🔁 始终允许", "🚫 拒绝", "⚡ 开启自动授权"] {
        assert!(
            text.contains(label),
            "the fallback card carries the `{label}` control: {text}"
        );
    }
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "the fallback is not an inline block"
    );
    let streaming = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card still renders");
    assert!(
        !card_text(&streaming).contains("目标未完整展示"),
        "the streaming card never carries the fallback surface: {}",
        card_text(&streaming)
    );
}

/// The first click on either allow button is only a UI step: it returns the
/// confirmation card and must not reply, claim the request, or touch any block.
#[tokio::test]
async fn a_fallback_allow_first_click_only_confirms() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let once = button_with_label(&card, "✅ 允许一次");

    let result = app
        .host_action_on_message(once.clone(), &message_id)
        .await
        .expect("the first step returns a card");
    let confirmation = card_text(result.card.as_ref().expect("the confirmation card"));
    assert!(
        confirmation.contains(crate::feishu::card::permission::FALLBACK_PERMISSION_CONFIRM_HEADER),
        "the ack replaces the fallback card with the confirmation: {confirmation}"
    );
    assert!(
        confirmation.contains("✅ 确认批准") && confirmation.contains("取消"),
        "the confirmation carries its two controls: {confirmation}"
    );
    assert!(
        confirmation.contains(crate::feishu::card::permission::fallback_permission_risk_note()),
        "and repeats the risk: {confirmation}"
    );
    assert!(
        replies.lock().await.is_empty(),
        "the first step never replies to the backend"
    );
    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_long"),
        "and does not claim or resolve the request"
    );

    // A second click is still possible: the request stayed pending.
    let confirm = button_with_label(result.card.as_ref().unwrap(), "✅ 确认批准");
    let second = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation click produces a result");
    assert!(second.card.is_some(), "the second click returns the result card");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the second click reaches the backend exactly once"
    );
}

/// 确认批准 with a matching digest approves the request, logs at WARN with the
/// request id and target length, and the result names the target as not fully
/// shown.
#[tokio::test]
async fn a_fallback_confirmation_click_approves_and_audits() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;

    let once = button_with_label(&card, "✅ 允许一次");
    let digest = once["target_digest"].clone();
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    assert_eq!(confirm["risk_confirmed"], true);
    assert_eq!(
        confirm["target_digest"], digest,
        "the confirmation carries the digest the fallback card showed"
    );

    let (result, logs) = capture_logs(async { app.host_action_on_message(confirm, &message_id).await }).await;
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the confirmation replies once"
    );
    let text = card_text(result.expect("the result card").card.as_ref().unwrap());
    assert!(
        text.contains("✅ 已允许一次（目标未完整展示）"),
        "the result says the target was not fully shown: {text}"
    );
    assert!(
        text.contains("目标长度") && text.contains("5005"),
        "and names the target summary: {text}"
    );
    let line = assert_line_level(&logs, "risk-confirmed permission approval", "WARN");
    assert!(line.contains("per_long"), "the WARN names the request: {line}");
    assert!(line.contains("target_len=5005"), "and its length: {line}");
    assert!(
        line.contains("confirmed unseen text"),
        "and that the user confirmed unseen text: {line}"
    );
}

/// A confirmation whose digest is not the re-read request's is refused WITHOUT
/// a reply — but the request stays actionable: the ack rebuilds the fallback
/// card with the changed-target note and a fresh digest, and a subsequent
/// correct confirmation succeeds.
#[tokio::test]
async fn a_fallback_confirmation_with_a_stale_digest_keeps_the_request_actionable() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;

    let once = button_with_label(&card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let mut confirm = button_with_label(&confirmation, "✅ 确认批准");
    confirm["target_digest"] = serde_json::json!("0");

    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the stale confirmation returns a result");
    assert!(
        replies.lock().await.is_empty(),
        "a stale digest reaches no backend reply"
    );
    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_long"),
        "and does not claim the request"
    );
    let rebuilt = result.card.as_ref().expect("the rebuilt fallback card");
    let text = card_text(rebuilt);
    assert!(
        text.contains("目标已变化"),
        "the rebuilt card says the target changed: {text}"
    );
    assert!(
        text.contains("重新查看并再次确认"),
        "and asks the user to confirm again: {text}"
    );
    for label in ["✅ 允许一次", "🔁 始终允许", "🚫 拒绝", "⚡ 开启自动授权"] {
        assert!(
            text.contains(label),
            "the rebuilt card keeps the `{label}` control: {text}"
        );
    }

    // The fresh card's digest is the current target's: confirming again works.
    let once = button_with_label(rebuilt, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the rebuilt card's first step returns the confirmation")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the corrected confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the rebuilt fallback card recovers the decision"
    );
}

/// A genuinely changed target: the server now holds a shorter, in-budget
/// request under the same id. The old confirmation digest must still be
/// compared even though the request no longer overflows — otherwise the click
/// would approve text the user never saw.
#[tokio::test]
async fn a_fallback_confirmation_refuses_a_shrunk_target() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(2, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let once = button_with_label(&card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");

    // The server now holds a completely different, in-budget target.
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }

    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the stale confirmation returns a result");
    assert!(
        replies.lock().await.is_empty(),
        "the shrunk target must never borrow the old confirmation"
    );
    let rebuilt = result.card.as_ref().expect("the rebuilt fallback card");
    let text = card_text(rebuilt);
    assert!(text.contains("目标已变化"), "the card says why: {text}");
    assert!(text.contains("✅ 允许一次"), "and stays actionable: {text}");

    // The rebuilt card's fresh digest matches the current target.
    let once = button_with_label(rebuilt, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the rebuilt card's first step")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the corrected confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the user can still approve the target they were shown"
    );
}

/// The same bypass on a plain allow from a companion-summary card: the request
/// shrinks to an in-budget target after the summary was shown, so the guard
/// must compare the summary button's digest instead of trusting the current
/// (non-)overflow.
#[tokio::test]
async fn a_summary_allow_refuses_a_target_that_shrank() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // The summary block is on the streaming card; its allow button carries the
    // surface digest.
    let streaming = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let allow = button_with_label(&streaming, "✅ 允许一次");
    assert_eq!(allow["summary"], true, "the summary surface is marked");

    // The server now holds a shorter, in-budget target under the same id.
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }

    let result = app
        .host_action_on_message(allow, "om_live")
        .await
        .expect("the summary allow returns a result");
    assert_eq!(
        result.toast.as_deref(),
        Some("目标已变化，请查看新的确认卡片"),
        "the ack points at the new fallback card"
    );
    assert!(
        replies.lock().await.is_empty(),
        "the summary surface must not approve the shrunk target"
    );
    assert!(
        platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::ReplyCard { card, .. }
                | PlatformCall::SendCard { card, .. }
                if card_text(card)
                    .contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER)
        )),
        "the click posts a fresh fallback card"
    );
    assert!(
        Turn::rendered_card(&app.cards_handle(), "ses_test")
            .await
            .is_some_and(|card| card_text(&card)
                .contains(crate::feishu::card::permission::FALLBACK_PERMISSION_MOVED_RECEIPT)),
        "the old summary block is withdrawn to its move receipt"
    );

    let (message_id, fallback) = fallback_surface(&app, &platform, "per_long").await;
    let fallback_text = card_text(&fallback);
    assert!(
        fallback_text.contains("之前的目标已完整送达"),
        "a confirmed summary is not described as an unknown send: {fallback_text}"
    );
    assert!(
        !fallback_text.contains("发送结果未知"),
        "the confirmed companion must not be called unknown: {fallback_text}"
    );
    let once = button_with_label(&fallback, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the fallback first step")
        .card
        .expect("the confirmation card");
    let confirmation_text = card_text(&confirmation);
    assert!(
        confirmation_text.contains("之前的目标已完整送达"),
        "the confirmation keeps the previous-target copy: {confirmation_text}"
    );
    assert!(
        !confirmation_text.contains("发送结果未知"),
        "the confirmation must not call a confirmed companion unknown: {confirmation_text}"
    );
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    let result_text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        result_text.contains("之前的目标已完整送达"),
        "the result keeps the previous-target copy: {result_text}"
    );
    assert!(
        !result_text.contains("发送结果未知"),
        "the result must not call a confirmed companion unknown: {result_text}"
    );
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the fallback lets the user approve the new target after confirming it"
    );
}

/// A legacy numeric digest (the previous build's callback) cannot be compared:
/// the first step must re-read the request and rebuild an actionable fallback
/// card, never a buttonless failure ack.
#[tokio::test]
async fn a_legacy_numeric_digest_rebuilds_the_fallback_card() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let mut once = button_with_label(&card, "✅ 允许一次");
    once["target_digest"] = serde_json::json!(42);

    let result = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the legacy first step returns a result");
    assert!(
        replies.lock().await.is_empty(),
        "the legacy first step never replies"
    );
    let rebuilt = result.card.as_ref().expect("the rebuilt fallback card");
    let text = card_text(rebuilt);
    assert!(
        text.contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER),
        "the ack is a fallback card, not a failure card: {text}"
    );
    assert!(text.contains("✅ 允许一次"), "the card stays actionable: {text}");

    let once = button_with_label(rebuilt, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the rebuilt card's first step")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the rebuilt card has a usable hex digest"
    );
}

/// The unknown-outcome copy must travel through the confirmation and the
/// result card, not revert to the definite-failure wording on the second step.
#[tokio::test]
async fn an_uncertain_fallback_keeps_the_unknown_copy_through_confirmation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .ambiguous_send_message_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    assert!(
        card_text(&card).contains("发送结果未知，可能已送达"),
        "the fallback names the unknown outcome"
    );
    let once = button_with_label(&card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let confirmation_text = card_text(&confirmation);
    assert!(
        confirmation_text.contains("发送结果未知，可能已送达"),
        "the confirmation keeps the unknown copy: {confirmation_text}"
    );
    assert!(
        !confirmation_text.contains("**完整内容**: 未能送达。"),
        "the confirmation must not turn the unknown send into a definite failure: {confirmation_text}"
    );

    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    let result_text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        result_text.contains("发送结果未知，可能已送达"),
        "the result keeps the unknown copy: {result_text}"
    );
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the unknown-outcome fallback can still be approved after confirmation"
    );
}

/// A request that was over budget (with a confirmed companion record) but
/// shrank before its card was surfaced must not inherit a summary surface: the
/// stale record is pruned, the card is ordinary, and its allow is not bounced
/// into a fallback.
#[tokio::test]
async fn a_shrink_before_surfacing_prunes_the_stale_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = long_permission("per_long", "ses_test", 5_000);
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request.clone()]);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    app.permission.surfaces.set_companion(
        "per_long",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_old".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: crate::bridge::request::companion::companion_target_digest(&request),
        },
    );
    // The server shrinks the target before the card is ever surfaced.
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        app.permission.surfaces.companion("per_long").is_none(),
        "an in-budget request has no companion surface"
    );
    let streaming = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let allow = button_with_label(&streaming, "✅ 允许一次");
    assert!(
        allow.get("summary").is_none(),
        "the ordinary card must not claim a summary surface: {allow}"
    );
    app.host_action_on_message(allow, "om_live")
        .await
        .expect("the ordinary allow returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "a fully-shown in-budget target is approved normally"
    );
    assert!(
        !platform.replied_cards().await.iter().any(|card| {
            card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER)
        }),
        "no fallback card is invented for a fully-shown target"
    );
}

/// A rebuilt fallback whose standalone record is gone must not loop: its first
/// step posts a fresh card instead of re-entering rebuild forever.
#[tokio::test]
async fn a_rebuilt_fallback_without_a_record_posts_a_fresh_card() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    // Simulate a lost record: the click has no `sent_cards` entry to seed the
    // confirmation, so the rebuild must post a real new card.
    app.permission.sent_cards.lock().await.remove("per_long");
    app.permission.surfaces.remove_standalone("per_long");
    let before = platform
        .replied_cards()
        .await
        .iter()
        .filter(|card| card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER))
        .count();
    let once = button_with_label(&card, "✅ 允许一次");

    let result = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns a result");
    assert!(
        result.card.is_none(),
        "the ack must not replace the old card with an unusable one"
    );
    assert!(replies.lock().await.is_empty(), "no decision is made");
    let after = platform
        .replied_cards()
        .await
        .iter()
        .filter(|card| card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER))
        .count();
    assert_eq!(after, before + 1, "a fresh card is posted");
    let (new_message, new_card) = fallback_surface(&app, &platform, "per_long").await;
    let once = button_with_label(&new_card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &new_message)
        .await
        .expect("the fresh card's first step")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &new_message)
        .await
        .expect("the confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the fresh card restores the decision path"
    );
}

/// Deny is not an approval: a changed target must not bounce it into a rebuilt
/// fallback card. The one-click reject must reach the backend.
#[tokio::test]
async fn a_fallback_deny_ignores_a_changed_target() {
    let _wd = test_work_dir();
    let (app, platform, replies, pending, _dir) =
        fallback_app_with_pending(long_permission("per_long", "ses_test", 5_000)).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let deny = button_with_label(&card, "🚫 拒绝");
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }

    let result = app
        .host_action_on_message(deny, &message_id)
        .await
        .expect("the deny click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "reject".to_string())],
        "deny still replies reject on one click"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("已拒绝"),
        "the result is the deny, not a rebuilt fallback card: {text}"
    );
}

/// Auto-Accept is not an approval of the card's text: a changed target must not
/// bounce the toggle. It still enables the mode and approves the pending request.
#[tokio::test]
async fn a_fallback_autoaccept_ignores_a_changed_target() {
    let _wd = test_work_dir();
    let (app, platform, replies, pending, _dir) =
        fallback_app_with_pending(long_permission("per_long", "ses_test", 5_000)).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let autoaccept = button_with_label(&card, "⚡ 开启自动授权");
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }

    app.host_action_on_message(autoaccept, &message_id)
        .await
        .expect("the Auto-Accept click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "Auto-Accept still approves the pending request"
    );
    assert!(
        app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .is_some_and(|entry| entry.auto_accept),
        "the mode is on"
    );
}

/// A summary-surface fixture whose server target has already shrunk back into
/// budget: the streaming card still shows the old summary and its allow button,
/// but a confirmation must see the mismatch. Returns the app, platform, reply
/// calls, the stale allow button value, and the temp dir.
async fn shrunk_summary_fixture() -> (
    Arc<App>,
    Arc<RecordingPlatform>,
    Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    serde_json::Value,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let streaming = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let allow = button_with_label(&streaming, "✅ 允许一次");
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo short".into()];
        pending[0].metadata = None;
    }
    (app, platform, replies, allow, dir)
}

/// A summary-surface recovery whose replacement card cannot be posted must not
/// withdraw the old block first: the request keeps its actionable surface.
#[tokio::test]
async fn an_inline_recovery_post_failure_keeps_the_old_block() {
    let _wd = test_work_dir();
    let (app, platform, replies, allow, _dir) = shrunk_summary_fixture().await;
    platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    let result = app
        .host_action_on_message(allow, "om_live")
        .await
        .expect("the summary allow returns a result");
    assert_eq!(
        result.toast.as_deref(),
        Some("无法发送新的权限卡片"),
        "a failed post asks for a retry"
    );
    assert!(
        replies.lock().await.is_empty(),
        "the failed recovery never decides the request"
    );
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1,
        "the old summary block stays live"
    );
}

/// A recovery that posts the replacement card but cannot withdraw the old block
/// keeps the new card as the actionable surface and reports the partial state.
#[tokio::test]
async fn an_inline_recovery_keeps_the_new_card_when_withdrawal_fails() {
    let _wd = test_work_dir();
    let (app, platform, replies, allow, _dir) = shrunk_summary_fixture().await;
    platform.fail_update(UpdateFailure::Permanent, 1);

    let result = app
        .host_action_on_message(allow, "om_live")
        .await
        .expect("the summary allow returns a result");
    assert_eq!(
        result.toast.as_deref(),
        Some("目标已变化，请查看新的确认卡片"),
        "the ack points at the new card"
    );
    assert!(
        replies.lock().await.is_empty(),
        "the recovery never decides the request"
    );
    assert!(
        platform.replied_cards().await.iter().any(|card| {
            card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER)
        }),
        "the replacement fallback card was posted"
    );
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1,
        "the old block remains until its withdrawal retries"
    );
}

/// 拒绝 on the fallback card stays one click.
#[tokio::test]
async fn a_fallback_deny_replies_on_one_click() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let deny = button_with_label(&card, "🚫 拒绝");

    let result = app
        .host_action_on_message(deny, &message_id)
        .await
        .expect("the deny click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "reject".to_string())],
        "deny replies reject on the first click"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("🚫 已拒绝（目标未完整展示）"),
        "the result says the target was not fully shown: {text}"
    );
}

/// 取消 on the confirmation card returns to the fallback card without replying
/// or claiming, and the request remains confirmable.
#[tokio::test]
async fn a_fallback_confirmation_cancel_returns_to_the_fallback_card() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;

    let once = button_with_label(&card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let cancel = button_with_label(&confirmation, "取消");

    let result = app
        .host_action_on_message(cancel, &message_id)
        .await
        .expect("cancel returns a card");
    assert!(replies.lock().await.is_empty(), "cancel never replies");
    let rebuilt = result.card.as_ref().expect("the fallback card again");
    let text = card_text(rebuilt);
    assert!(
        text.contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER),
        "cancel restores the fallback card: {text}"
    );
    for label in ["✅ 允许一次", "🔁 始终允许", "🚫 拒绝", "⚡ 开启自动授权"] {
        assert!(text.contains(label), "cancel keeps `{label}`: {text}");
    }

    // Cancelling claimed nothing: the ordinary two-step decision still works.
    let once = button_with_label(rebuilt, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the restored card's first step returns the confirmation")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the restored card can still be confirmed"
    );
}

/// A failed verification read must not replace the fallback card with a
/// buttonless result: that is the request's only surface and `seen` keeps it
/// from being resurfaced. Ack with no card and a retry toast, leaving the
/// controls in place.
#[tokio::test]
async fn a_failed_verification_read_keeps_the_fallback_controls() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let fail_list = std::sync::Arc::clone(&backend.fail_list_permissions);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(2, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let once = button_with_label(&card, "✅ 允许一次");
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");

    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(confirm.clone(), &message_id)
        .await
        .expect("the failed verification returns a result");
    assert!(
        result.card.is_none(),
        "the confirmation stays the live surface, not a buttonless failure card"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("无法校验目标，未批准"),
        "the ack asks for a retry"
    );
    assert!(
        replies.lock().await.is_empty(),
        "nothing was approved or declined"
    );

    // The request is still actionable: clear the failure and confirm again.
    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the retried confirmation returns a result");
    assert!(
        result.card.is_some(),
        "the retry produces the ordinary decision result"
    );
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the retry approves the still-pending request"
    );
}

/// 始终允许 goes through the same confirmation step and carries the original
/// `always` decision once confirmed.
#[tokio::test]
async fn a_fallback_always_decision_confirms_before_reply() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;

    let always = button_with_label(&card, "🔁 始终允许");
    let confirmation = app
        .host_action_on_message(always, &message_id)
        .await
        .expect("the always first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    assert!(
        replies.lock().await.is_empty(),
        "the always first step never replies"
    );
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("the always confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "always".to_string())],
        "the confirmation carries the original always decision"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("✅ 已始终允许（目标未完整展示）"),
        "the result names the always decision and the unseen target: {text}"
    );
}

/// A backend that does not advertise the session-scoped always grant gets a
/// fallback card without the 始终允许 control (the same rule as the ordinary
/// permission card).
#[tokio::test]
async fn a_fallback_card_hides_always_when_not_advertised() {
    let _wd = test_work_dir();
    let mut request = long_permission("per_long", "ses_test", 5_000);
    request.options = crate::backend::types::default_permission_options(false);
    let (app, platform, _replies, _dir) = fallback_app_for(request).await;
    let (_message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let text = card_text(&card);

    assert!(text.contains("✅ 允许一次"), "once is offered: {text}");
    assert!(text.contains("🚫 拒绝"), "deny is offered: {text}");
    assert!(text.contains("⚡ 开启自动授权"), "Auto-Accept is offered: {text}");
    assert!(
        !text.contains("始终允许"),
        "the unsupported always grant is not offered: {text}"
    );
}

/// An existing inline block is withdrawn to a neutral "moved" receipt before
/// the standalone fallback card lands, so exactly one surface carries controls.
#[tokio::test]
async fn a_fallback_withdraws_an_existing_block_to_its_move_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = long_permission("per_long", "ses_test", 5_000);
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request.clone()]);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(4, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    assert!(
        Turn::add_permission(&app.cards_handle(), "ses_test", &request, "/work").await,
        "the fixture inlines the request first"
    );
    Turn::flush_card(&app.cards_handle(), "ses_test").await;

    // The first withdrawal PATCH fails: the old block and its handle stay, no
    // fallback card is posted, and the request stays retryable.
    platform.fail_update(UpdateFailure::Permanent, 1);
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "the failed withdrawal never decides the request"
    );
    assert!(
        !app.permission.sent_cards.lock().await.contains_key("per_long"),
        "no fallback surface is recorded before the withdrawal lands"
    );
    assert!(
        !platform.replied_cards().await.iter().any(|card| {
            card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER)
        }),
        "no fallback card is posted before the withdrawal lands"
    );
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1,
        "the old block is still live for the retry"
    );

    // The retry lands the withdrawal, then the standalone fallback card.
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "the old block is no longer live"
    );
    let streaming = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&streaming);
    assert!(
        text.contains(crate::feishu::card::permission::FALLBACK_PERMISSION_MOVED_RECEIPT),
        "the streaming card carries the move receipt: {text}"
    );
    assert!(
        !text.contains("✅ 允许一次"),
        "no old control survives on the streaming card: {text}"
    );
    fallback_surface(&app, &platform, "per_long").await;
}

#[tokio::test]
async fn a_fallback_autoaccept_enables_the_mode_on_one_click() {
    let _wd = test_work_dir();
    let (app, platform, replies, _dir) = fallback_app().await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let autoaccept = button_with_label(&card, "⚡ 开启自动授权");

    let result = app
        .host_action_on_message(autoaccept, &message_id)
        .await
        .expect("the Auto-Accept click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "Auto-Accept approves the pending request in the same click"
    );
    assert!(
        app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .is_some_and(|entry| entry.auto_accept),
        "the mode is on"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("已开启自动授权"),
        "the result names the mode: {text}"
    );
}

/// A fallback decision's ack replaces the standalone fallback card, never the
/// streaming card — even though the session has a live card. Without the
/// `fallback`/`risk_confirmed` override `settle_ack` would return the streaming
/// card's body and the deny result would never reach the clicked card.
#[tokio::test]
async fn a_fallback_decision_never_replaces_a_streaming_card() {
    let _wd = test_work_dir();
    let (app, platform, _replies, _dir) = fallback_app().await;
    let streaming_before = card_text(
        &Turn::rendered_card(&app.cards_handle(), "ses_test")
            .await
            .expect("the streaming card renders"),
    );
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let deny = button_with_label(&card, "🚫 拒绝");

    let result = app
        .host_action_on_message(deny, &message_id)
        .await
        .expect("the deny click returns a result");
    let ack = card_text(result.card.as_ref().expect("the deny result card"));
    assert!(
        ack.contains("🚫 已拒绝（目标未完整展示）"),
        "the ack is the deny result, not the streaming card: {ack}"
    );
    assert!(
        !ack.contains("权限请求（目标未完整展示）"),
        "the ack must not be a fallback card either: {ack}"
    );

    let streaming_after = card_text(
        &Turn::rendered_card(&app.cards_handle(), "ses_test")
            .await
            .expect("the streaming card still renders"),
    );
    assert_eq!(
        streaming_before, streaming_after,
        "the deny ack must not touch the streaming card"
    );
    assert!(
        !platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::UpdateMessage { card, .. }
                if card_text(card).contains("🚫 已拒绝（目标未完整展示）")
        )),
        "no PATCH carries the deny result onto another card"
    );
}

/// Every permission decision — allow once, allow always, deny — replaces the
/// clicked block with its own Interaction Receipt and carries the updated card
/// in the ack; the accumulator keeps the receipts (ADR-0038, rules 3+4).
#[tokio::test]
async fn permission_click_variants_leave_their_receipts() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![
        perm_req("per_once", "ses_test", "ls -la"),
        perm_req("per_always", "ses_test", "cargo build"),
        perm_req("per_deny", "ses_test", "rm -rf target"),
    ]);
    let perm_calls = backend.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        3,
        "all three permissions inlined"
    );

    let ack = click_perm(&app, "once", "per_once", "✅ 已允许一次").await;
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "once receipt: {}",
        ack
    );
    // The click resolves only its own block; the others stay live.
    assert!(ack.contains("🔐 **权限请求**"), "other blocks stay: {}", ack);

    let ack = click_perm(&app, "always", "per_always", "✅ 已始终允许").await;
    assert!(
        ack.contains("✅ 已始终允许：⚡ 执行 Shell 命令 `cargo build`"),
        "always receipt: {}",
        ack
    );

    let ack = click_perm(&app, "reject", "per_deny", "🚫 已拒绝").await;
    assert!(
        ack.contains("🚫 已拒绝：⚡ 执行 Shell 命令 `rm -rf target`"),
        "deny receipt: {}",
        ack
    );
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "every block is resolved: {}",
        ack
    );

    // The accumulator is the render source of truth: no live block, three
    // receipts.
    let cards = app.cards_handle();
    assert!(Turn::live_permissions(&cards, "ses_test").await.is_empty());
    let rendered = Turn::rendered_card(&cards, "ses_test").await.unwrap().to_string();
    assert_eq!(rendered.matches("已允许一次：").count(), 1, "{}", rendered);
    assert!(
        rendered.contains("✅ 已始终允许：⚡ 执行 Shell 命令 `cargo build`"),
        "{}",
        rendered
    );
    assert!(
        rendered.contains("🚫 已拒绝：⚡ 执行 Shell 命令 `rm -rf target`"),
        "{}",
        rendered
    );

    let calls = perm_calls.lock().await.clone();
    assert_eq!(calls.len(), 3, "each click replied once: {:?}", calls);
}

/// A receipt is rendered from the accumulator, so it survives every later
/// flush — a new part arriving, and a split (ADR-0038). It belongs to the card
/// that owns its anchor: exactly one card of the chain carries it.
#[tokio::test]
async fn interaction_receipt_survives_later_flushes() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;

    // A live card with two transcript items and an inlined permission (the
    // poll loop is what inlines in production; seeding it keeps this test
    // deterministic — no background render poll splitting underneath us).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("msg_live")).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    Turn::push_reasoning(&cards, "ses_test", "用户想让我分析目录。").await;
    Turn::push_text(&cards, "ses_test", "当前目录有 src/ 和 Cargo.toml。").await;
    Turn::add_permission(
        &cards,
        "ses_test",
        &perm_request("per_1", "ses_test", "ls -la"),
        "/work",
    )
    .await;

    let ack = click_perm(&app, "once", "per_1", "✅ 已允许一次").await;
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {}",
        ack
    );

    // A new part arrives: the flush re-renders the receipt from the
    // accumulator (the render source of truth), not just into the ack.
    Turn::push_text(&app.cards_handle(), "ses_test", "新的进展。").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let flushed = latest_card(&platform).await.to_string();
    assert!(
        flushed.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt dropped by a later flush: {}",
        flushed
    );
    assert!(
        !flushed.contains("🔐 **权限请求**"),
        "the block must not come back: {}",
        flushed
    );

    // Force a multi-card split: the receipt is anchored in the transcript, so
    // exactly one card of the chain carries it — and the split loop must not
    // overwrite that card with a later slice.
    Turn::push_text(&app.cards_handle(), "ses_test", &"很长的回答。".repeat(2000)).await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::UpdateMessage { card, .. } | PlatformCall::ReplyCard { card, .. }
                if card_text(card).contains("已允许一次")
        )),
        "the receipt must survive the split on the card that owns its anchor: {:?}",
        calls
    );

    // Regression for the split-loop overwrite this test caught: a finalized
    // continuation card carries its own slice (and could carry a receipt) and
    // must never be patched again — the mock's continuation id is "msg_reply".
    let continuation_updates = calls
        .iter()
        .filter(|c| matches!(c, PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_reply"))
        .count();
    assert_eq!(
        continuation_updates, 0,
        "a finalized continuation must never be overwritten: {:?}",
        calls
    );
}

/// A click that finds the request already resolved by another client still
/// updates the clicked card — with the neutral "handled elsewhere" receipt —
/// delivered in the same ack (ADR-0038, rule 4).
#[tokio::test]
async fn inline_permission_click_after_remote_resolution_gets_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_req("per_1", "ses_test", "ls -la"));
    backend.permission_resolved_elsewhere();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    tokio::spawn({
        let app = app.clone();
        async move {
            app.permission
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.permission.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.permission.poll_passes, "the request sweep").await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "request_id": "per_1",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    assert_eq!(result.toast.as_deref(), Some("该权限已处理"));
    let ack = result
        .card
        .expect("the ack must carry the clicked card")
        .to_string();
    assert!(
        ack.contains("⏱ 已由其他客户端处理：⚡ 执行 Shell 命令 `ls -la`"),
        "neutral receipt missing: {}",
        ack
    );
    assert!(
        !ack.contains("🔐 **权限请求**"),
        "the resolved block must be gone: {}",
        ack
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty()
    );
}

/// Seed the state the permission poller leaves behind (#175): one session
/// whose live card carries an inline permission block. The tests drive the
/// sweep by hand, so no background poll or render tick can repaint underneath
/// them — the sweep alone must put the receipt on the card.
async fn seed_inline_permission_card(app: &Arc<App>, session_id: &str, request_id: &str) {
    let cards = app.cards_handle();
    Turn::seed_card(&cards, session_id, Some("msg_live")).await;
    Turn::set_reply_target(&cards, session_id, "msg_trigger").await;
    Turn::add_permission(
        &cards,
        session_id,
        &perm_request(request_id, session_id, "ls -la"),
        "/work",
    )
    .await;
}

/// Drive one sweep over a session whose block vanished and assert the hosting
/// card was repainted with `receipt` — the render poll is never spawned, so
/// the sweep is the only thing that can have done it.
async fn sweep_and_assert_receipt_on_the_card(
    app: &Arc<App>,
    platform: &Arc<RecordingPlatform>,
    receipt: &str,
) {
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_live" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .next_back()
        .expect("the sweep itself must repaint the hosting card");
    assert!(
        patched.contains(receipt),
        "the receipt must be on the repainted card: {patched}"
    );
    assert!(
        !patched.contains("🔐 **权限请求**"),
        "the live block must be gone from the card: {patched}"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_1")
            .await
            .is_empty(),
        "the accumulator must not keep the block live"
    );
}

/// #175: a request resolved by another client (OpenChamber, CLI) becomes its
/// neutral Interaction Receipt on the live turn's card within ONE sweep — no
/// reliance on the ~1.5 s render tick. The session is still running, which is
/// what makes the neutral line the truth.
#[tokio::test]
async fn sweep_repaints_a_live_turn_card_when_the_request_resolves_elsewhere() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // The server no longer lists the request AND the run is still live:
    // another client resolved it while the turn continued.
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_1", Some(crate::backend::types::SessionStatus::Busy));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;

    sweep_and_assert_receipt_on_the_card(
        &app,
        &platform,
        "⏱ 已由其他客户端处理：⚡ 执行 Shell 命令 `ls -la`",
    )
    .await;
}

/// A request that vanished while its session no longer runs (an interrupted
/// execution, a location eviction, a server restart) died with its run:
/// nobody decided it, so the receipt must say so — never the neutral
/// "another client handled it" line. The session is idle, the render poll is
/// gone, and only the sweep can repaint the card.
#[tokio::test]
async fn sweep_stamps_the_interrupted_receipt_when_the_run_is_gone() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // MockBackend's absent status entry reads Idle: the run is over.
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;
    // The turn ended: the poll loop is gone and the card shows its final
    // state. Nothing except the request sweep can still touch it.
    let cards = app.cards_handle();
    Turn::set_card_state(&cards, "ses_1", crate::feishu::card::CardState::Done).await;
    Turn::clear_phase(&cards, "ses_1").await;

    sweep_and_assert_receipt_on_the_card(&app, &platform, "⏱ 已随会话中断：⚡ 执行 Shell 命令 `ls -la`")
        .await;
    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_live" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .next_back()
        .expect("the repaint is recorded");
    assert!(
        !patched.contains("已由其他客户端处理"),
        "an idle run must not claim another client handled the request: {patched}"
    );
}

/// A failed status read is UNKNOWN, never read as an interruption: the
/// receipt stays the neutral one, exactly as before the classifier existed.
#[tokio::test]
async fn sweep_keeps_the_neutral_receipt_when_the_status_read_fails() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.status_read_fails("simulated session_status failure");
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;

    sweep_and_assert_receipt_on_the_card(
        &app,
        &platform,
        "⏱ 已由其他客户端处理：⚡ 执行 Shell 命令 `ls -la`",
    )
    .await;
}

/// One sweep reads a vanished session's status at most once, even when the
/// session carries candidates on several surfaces (an inline block and a
/// standalone card): the classification is per session, not per block.
#[tokio::test]
async fn a_sweep_reads_each_vanished_sessions_status_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;
    seed_inline_permission_card(&app, "ses_1", "per_1").await;
    // A second vanished request of the SAME session, on the standalone surface.
    app.permission.sent_cards.lock().await.insert(
        "per_2".into(),
        crate::bridge::request::flow::SentCard {
            message_id: "om_sent".into(),
            summary: "bash ls".into(),
            directory: "/work".into(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        backend.session_status_reads.lock().await.as_slice(),
        ["ses_1".to_string()],
        "one read per distinct session per pass"
    );
}

/// The classifier reads a session's status ONLY for requests that actually
/// vanished: a sweep where every request is still pending makes no status
/// read at all.
#[tokio::test]
async fn a_sweep_without_a_vanished_request_reads_no_session_status() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(perm_request("per_1", "ses_1", "ls -la"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        backend.session_status_reads.lock().await.is_empty(),
        "a pending request is not a vanished one: {:?}",
        backend.session_status_reads.lock().await
    );
}

/// A click whose card is over the split budget cannot ride the ack (Feishu
/// would reject the oversized card): the fallback flush finalizes the card and
/// sends the continuation, and the receipt rides the continuation — still
/// rendered from the accumulator, never lost.
#[tokio::test]
async fn permission_click_at_the_split_limit_falls_back_to_the_flushed_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_1", "/work").await;

    // A live card carrying the block and a timeline already past the split
    // budget (a poll rendered parts, then the click raced the next flush).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_1", Some("msg_live")).await;
    Turn::set_reply_target(&cards, "ses_1", "msg_1").await;
    Turn::add_permission(
        &cards,
        "ses_1",
        &perm_request("per_1", "ses_1", "ls -la"),
        "/work",
    )
    .await;
    Turn::push_text(&cards, "ses_1", &"很长的回答。".repeat(2000)).await;

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_1",
            "request_id": "per_1",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    assert!(
        result.card.is_none(),
        "an over-budget card degrades to the PATCH flush, not an oversized ack"
    );

    // The fallback flushed: the receipt is keyed at the click, which came
    // after the timeline content, so it rides after it — one card carries it,
    // and the resolved block does not come back.
    let continuation = latest_card(&platform).await.to_string();
    assert!(
        continuation.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "the receipt must survive the split: {}",
        continuation
    );
    assert!(
        !continuation.contains("🔐 **权限请求**"),
        "the resolved block must not come back: {}",
        continuation
    );
    let all_cards: Vec<String> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        all_cards.iter().filter(|c| c.contains("已允许一次")).count(),
        1,
        "the receipt must render exactly once across the chain: {:?}",
        all_cards
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_1")
            .await
            .is_empty()
    );
}

/// A receipt is keyed at the moment of resolution: it renders below the content
/// that preceded the click and above content streamed after it — not at the
/// bottom of the card with the tail (ADR-0038, rule 4).
#[tokio::test]
async fn interaction_receipt_renders_at_the_interaction_position() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;

    // 第一段 → [permission A] → a reasoning panel → [permission B]
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("msg_live")).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    Turn::push_text(&cards, "ses_test", "第一段。").await;
    Turn::add_permission(
        &cards,
        "ses_test",
        &perm_request("per_1", "ses_test", "ls -la"),
        "/work",
    )
    .await;
    Turn::push_reasoning(&cards, "ses_test", "正在思考。").await;
    Turn::add_permission(
        &cards,
        "ses_test",
        &perm_request("per_2", "ses_test", "cargo build"),
        "/work",
    )
    .await;

    let ack = click_perm(&app, "once", "per_1", "✅ 已允许一次").await;
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {}",
        ack
    );
    let ack = click_perm(&app, "reject", "per_2", "🚫 已拒绝").await;
    assert!(
        ack.contains("🚫 已拒绝：⚡ 执行 Shell 命令 `cargo build`"),
        "receipt missing: {}",
        ack
    );

    // ... then the AI keeps streaming: 第二段 must land BELOW both receipts.
    Turn::push_text(&app.cards_handle(), "ses_test", "第二段。").await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;

    let card = final_card(&platform).await;
    let elements = card["body"]["elements"].as_array().expect("elements");
    let index_of = |needle: &str| {
        elements
            .iter()
            .position(|e| {
                e["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(needle))
            })
            .unwrap_or_else(|| panic!("{} not on the card: {}", needle, card))
    };
    let first = index_of("第一段。");
    let receipt_a = index_of("已允许一次");
    let receipt_b = index_of("已拒绝");
    let second = index_of("第二段。");
    assert!(
        first < receipt_a && receipt_a < receipt_b && receipt_b < second,
        "receipts must anchor in interaction order, between 第一段 and 第二段: {}",
        card
    );
}

/// A part the render poll delivers LATE — the server wrote it before the click,
/// but cola only renders it afterwards — still lands ABOVE the receipt: the
/// timeline is ordered by each part's own start time, not by when cola
/// rendered it. This is the "bash and the thinking ran behind the receipt"
/// report (ADR-0038, rule 4).
#[tokio::test]
async fn late_rendered_command_lands_above_the_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;

    // The request poll surfaces the permission before ANY of the turn's parts
    // have been rendered (the race that put receipts above their command).
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("msg_live")).await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    Turn::add_permission(
        &cards,
        "ses_test",
        &perm_request("per_1", "ses_test", "ls -la"),
        "/work",
    )
    .await;

    // The operator clicks Allow; the receipt is keyed at this moment.
    let clicked_at = jiff::Timestamp::now().as_millisecond();
    let ack = click_perm(&app, "once", "per_1", "✅ 已允许一次").await;
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令 `ls -la`"),
        "receipt missing: {}",
        ack
    );

    // The render poll then catches up with the parts the server had already
    // written BEFORE the click: the reasoning behind the command, and the
    // command's own panel.
    Turn::push_reasoning_at(
        &app.cards_handle(),
        "ses_test",
        clicked_at - 300,
        "先看一下目录里有什么。",
    )
    .await;
    Turn::push_tool_at(
        &app.cards_handle(),
        "ses_test",
        clicked_at - 200,
        "call_1",
        crate::feishu::card::tool_render::ToolPanel::for_test(
            "bash",
            ToolStatus::Running,
            Some(serde_json::json!({ "command": "ls -la" })),
            None,
        ),
    )
    .await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;

    // While the command runs, its panel is live tail content (ADR-0045): it
    // renders on the live card, below the timeline — the receipt included.
    let live = final_card(&platform).await;
    assert!(
        card_text(&live).contains("ls -la"),
        "the running panel must ride the live card: {live}"
    );

    // Settling moves it into the timeline at its OWN start time, so it lands
    // above the receipt that resolved its permission despite rendering late.
    Turn::push_tool_at(
        &app.cards_handle(),
        "ses_test",
        clicked_at - 200,
        "call_1",
        crate::feishu::card::tool_render::ToolPanel::for_test(
            "bash",
            ToolStatus::Completed,
            Some(serde_json::json!({ "command": "ls -la" })),
            Some("src"),
        ),
    )
    .await;
    crate::bridge::turn::Turn::flush_card(&app.cards_handle(), "ses_test").await;

    let card = final_card(&platform).await;
    let elements = card["body"]["elements"].as_array().expect("elements");
    let index_of = |needle: &str| {
        elements
            .iter()
            .position(|e| {
                e["content"].as_str().is_some_and(|c| c.contains(needle))
                    || e["header"]["title"]["content"]
                        .as_str()
                        .is_some_and(|t| t.contains(needle))
            })
            .unwrap_or_else(|| panic!("{} not on the card: {}", needle, card))
    };
    let reasoning = index_of("推理过程");
    let command = index_of("bash");
    let receipt = index_of("已允许一次");
    assert!(
        reasoning < command && command < receipt,
        "parts written before the click must stay above the receipt even when \
         rendered late: {}",
        card
    );
}

/// The sweep lists pending requests once per known DIRECTORY, never once per
/// session: V2's location-scoped list covers every session in a location, so a
/// store with several sessions sharing one directory still makes exactly one
/// pending-list call per kind per sweep (the no-iteration-storm contract).
#[tokio::test]
async fn sweep_lists_once_per_directory_not_per_session() {
    use std::sync::atomic::Ordering;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let permission_lists = backend.list_permission_calls.clone();
    let question_lists = backend.list_question_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    // Three sessions mapped into the same directory: `directories()` dedupes
    // them to one location.
    for (thread, session) in [("chat_1", "ses_a"), ("chat_2", "ses_b"), ("chat_3", "ses_c")] {
        seed_entry(
            &app,
            crate::config::SessionEntry::new(
                crate::config::ThreadKey::new(thread.into(), thread.into()),
                session,
                "/work/shared",
            ),
        )
        .await;
    }

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        permission_lists.load(Ordering::SeqCst),
        1,
        "one permission list per directory, not one per session"
    );
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        question_lists.load(Ordering::SeqCst),
        1,
        "one form list per directory, not one per session"
    );
}

/// ADR-0102 (parent spec #1010): an over-budget permission is no longer
/// refused. The sweep delivers the full target as a Rich Text Message
/// companion FIRST, then surfaces the request with a summary; the click guard
/// trusts the delivered record. The companion lands before the card, so there
/// is no window where a button approves text the user never saw.
#[tokio::test]
async fn an_over_budget_permission_surfaces_with_a_post_companion_and_approves() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;

    // A live card is the reply target the companion rides under.
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // One companion, delivered as a `post` with an `md` tag carrying the full
    // target — not one per surface.
    let posts = posted_companions(&platform).await;
    assert_eq!(posts.len(), 1, "the companion is sent once per request");
    let md = posts[0]["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .expect("the companion carries a markdown element");
    assert!(
        md.contains(&command),
        "the companion carries the full target: {md}"
    );
    assert!(
        md.contains("执行 Shell 命令"),
        "the companion names the action: {md}"
    );

    // The card is a summary: action, total count, the first 120 characters and
    // where the full target went — never the full command.
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1,
        "the request is offered for approval"
    );
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(text.contains("执行 Shell 命令"), "action missing: {text}");
    assert_eq!(
        text.matches("⚡ 执行 Shell 命令").count(),
        1,
        "the inline block names its target summary once, not above and below the controls: {text}"
    );
    assert!(
        text.contains(&format!("{} 字符", command.chars().count())),
        "the summary names the total length: {text}"
    );
    let excerpt: String = command.chars().take(120).collect();
    assert!(
        text.contains(&excerpt),
        "the summary carries the first 120 characters: {text}"
    );
    assert!(
        text.contains("富文本消息（Rich Text Message）"),
        "the summary names the Rich Text Message lane: {text}"
    );
    assert!(
        !text.contains(&command),
        "the card must not carry the full target: {text}"
    );

    // The delivery record is persisted beside the surface records.
    let raw = std::fs::read_to_string(crate::state::StateLayout::beside(
        &session_file,
        "interactive_surfaces.json",
    ))
    .expect("the delivery is persisted");
    assert!(
        raw.contains("companion") && raw.contains("per_long") && raw.contains("RichText"),
        "the companion record is persisted: {raw}"
    );

    // Clicking 允许一次 approves exactly the request the companion carried; the
    // Interaction Receipt still names the target.
    let ack = click_perm(&app, "once", "per_long", "✅ 已允许一次").await;
    assert!(
        ack.contains("✅ 已允许一次：⚡ 执行 Shell 命令"),
        "the receipt names the decision: {ack}"
    );
    assert!(ack.contains("echo"), "and the target it approved: {ack}");
    assert!(
        ack.contains("5005 字符") && ack.contains("富文本消息"),
        "the receipt carries the same summary (length and lane): {ack}"
    );
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the click replies once, not a forced rejection"
    );

    // Resolution removes the companion record (the cached card JSON may remain
    // until its own lifecycle releases it, but the delivery proof is gone).
    let record: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(crate::state::StateLayout::beside(
            &session_file,
            "interactive_surfaces.json",
        ))
        .unwrap_or_default(),
    )
    .unwrap_or(serde_json::Value::Null);
    assert!(
        record["companion"]["default"].get("per_long").is_none(),
        "a resolved request leaves no companion record: {record}"
    );
}

/// A rendered-body overflow is the one companion proof whose digest covers the
/// full description (including the render chrome), while the card's button
/// carries the **target** digest. An allow must still match the delivered
/// companion: the proof is over the text the companion really carried.
#[tokio::test]
async fn a_body_overflow_summary_allow_is_proven_by_the_delivered_description() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_body".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["x".repeat(2_900)],
        metadata: Some(serde_json::json!({ "command": "y".repeat(200) })),
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    };
    assert_eq!(
        crate::bridge::request::kind::permission_overflow(&request),
        Some(crate::bridge::request::kind::PermissionOverflow::Body),
        "the target fits; the rendered body does not"
    );
    assert_ne!(
        crate::bridge::request::companion::companion_target_digest(&request),
        crate::bridge::request::companion::patterns_target_digest(&request),
        "the two proofs must differ for this test to exercise the body digest"
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request.clone()]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        posted_companions(&platform).await.len(),
        1,
        "the body overflow's full description is delivered once"
    );
    let record = app
        .permission
        .surfaces
        .companion("per_body")
        .expect("the full rendered description was delivered as a companion");
    assert!(!record.is_uncertain(), "the delivery is confirmed");
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let allow = button_with_label(&card, "✅ 允许一次");
    assert_eq!(allow["summary"], true, "the card is a summary surface");

    let result = app
        .host_action_on_message(allow, "om_live")
        .await
        .expect("the summary allow returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_body".to_string(), "once".to_string())],
        "the delivered description proves the body overflow, not just its target"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("已允许一次"),
        "the result names the decision: {text}"
    );
    assert!(
        !text.contains(crate::feishu::card::question::MISSING_PERMISSION_CLICK_LABEL),
        "a confirmed body digest is never a missing-companion refusal: {text}"
    );
}

/// A diff request skips the summed-target budget, but not the rendered-body
/// ceiling: many long paths plus the diff is a `Body` overflow, so the
/// companion carries the rendered description (diff included) and the card is a
/// summary.
#[tokio::test]
async fn an_over_budget_diff_permission_takes_the_body_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let paths: Vec<String> = (0..25)
        .map(|i| format!("/proj/src/{:0>2}_{}.rs", i, "x".repeat(124)))
        .collect();
    let diff = "--- /proj/src/00.rs\n+++ /proj/src/00.rs\n@@ -1 +1 @@\n-old line\n+new line\n";
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_diff".into(),
        session_id: Some("ses_test".into()),
        permission: Some("edit".into()),
        patterns: paths.clone(),
        metadata: Some(serde_json::json!({
            "files": [{ "file": paths[0], "patch": diff }]
        })),
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    };
    assert_eq!(
        crate::bridge::request::kind::permission_overflow(&request),
        Some(crate::bridge::request::kind::PermissionOverflow::Body),
        "many paths plus the diff cross the rendered-body ceiling"
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let posts = posted_companions(&platform).await;
    assert_eq!(posts.len(), 1, "the body overflow takes one companion");
    let md = posts[0]["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .expect("the companion carries a markdown element");
    assert!(
        md.contains("@@ -1 +1 @@") && md.contains("+new line"),
        "the companion is the rendered description, diff included: {md}"
    );
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let allow = button_with_label(&card, "✅ 允许一次");
    assert_eq!(allow["summary"], true, "the card is a summary surface");

    let ack = click_perm(&app, "once", "per_diff", "✅ 已允许一次").await;
    assert!(ack.contains("✅ 已允许一次"), "the allow lands: {ack}");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_diff".to_string(), "once".to_string())],
        "the delivered description proves the body overflow"
    );
}

/// A normal diff (one short path) fits the card: no companion, and the allow
/// needs no delivery proof.
#[tokio::test]
async fn a_normal_diff_permission_stays_on_the_card_and_needs_no_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let diff = "--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1 +1 @@\n-old line\n+new line\n";
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_diff".into(),
        session_id: Some("ses_test".into()),
        permission: Some("edit".into()),
        patterns: vec!["/proj/src/main.rs".into()],
        metadata: Some(serde_json::json!({
            "filepath": "/proj/src/main.rs",
            "diff": diff
        })),
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    };
    assert_eq!(
        crate::bridge::request::kind::permission_overflow(&request),
        None,
        "a normal diff fits the card"
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        posted_companions(&platform).await.is_empty(),
        "a normal diff needs no companion: its content is the card"
    );
    assert!(
        app.permission.surfaces.companion("per_diff").is_none(),
        "and no delivery record is written"
    );
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(
        text.contains("@@ -1 +1 @@") && text.contains("+new line"),
        "the unified diff is on the card: {text}"
    );
    let allow = button_with_label(&card, "✅ 允许一次");
    assert!(
        allow.get("summary").is_none(),
        "the card is not a summary surface: {allow}"
    );

    let ack = click_perm(&app, "once", "per_diff", "✅ 已允许一次").await;
    assert!(ack.contains("✅ 已允许一次"), "the allow lands: {ack}");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_diff".to_string(), "once".to_string())],
        "the allow needs no companion proof"
    );
}

/// A companion record whose digest does not match the pending request it is
/// meant to prove — a target that changed after the delivery — is no proof. The
/// click guard refuses the approval and the result names the missing delivery.
#[tokio::test]
async fn a_stale_companion_digest_is_refused_at_the_click() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // The turn has ended: the click has no live accumulator to ack, so the
    // result card itself is returned.
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;

    // Simulate a record left by a delivery of a DIFFERENT target.
    app.permission.surfaces.set_companion(
        "per_long",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 0,
        },
    );

    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "directory": "/work",
            "request_id": "per_long",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "reject".to_string())],
        "a stale digest never approves"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("已拒绝：没有匹配的完整内容"),
        "the toast names the missing delivery"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains("没有找到已送达的伴随消息"),
        "the result card says why: {text}"
    );
}

/// A stale companion record left for a request whose content changed is
/// replaced at surfacing time, not trusted into a summary card whose Allow
/// button could only decline. This is the sweep-meets-stale-record path; the
/// click-time test above seeds the record AFTER the sweep.
#[tokio::test]
async fn a_sweep_replaces_a_stale_companion_record_before_surfacing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    };
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request.clone()]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    // A record for a DIFFERENT content is already persisted.
    app.permission.surfaces.set_companion(
        "per_long",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_stale".into(),
            lane: crate::bridge::surfaces::CompanionLane::File,
            target_digest: 0,
        },
    );

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let record = app
        .permission
        .surfaces
        .companion("per_long")
        .expect("the stale record is replaced");
    assert_ne!(record.message_id, "om_stale", "the stale record is not kept");
    assert_eq!(
        record.target_digest,
        crate::bridge::request::companion::companion_target_digest(&request),
        "the replacement proves the current content"
    );
    assert_eq!(
        posted_companions(&platform).await.len(),
        1,
        "exactly one fresh companion is sent"
    );

    // The card points at the fresh lane, and the click approves.
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    assert!(
        card_text(&card).contains("富文本消息（Rich Text Message）"),
        "the summary names the fresh delivery: {}",
        card_text(&card)
    );
    click_perm(&app, "once", "per_long", "✅ 已允许一次").await;
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the replacement permits the approval"
    );
}

/// A complete permission sweep forgets a companion whose request is no longer
/// pending. If the sweep-level prune is deleted, the record outlives its
/// request and a later click could borrow it.
#[tokio::test]
async fn a_complete_sweep_drops_a_companion_record_for_a_resolved_request() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(Vec::new())).await;
    seed_session(&app, "ses_test", "/work").await;
    app.permission.surfaces.set_companion(
        "per_gone",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_gone".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 7,
        },
    );

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        app.permission.surfaces.companion("per_gone").is_none(),
        "a request absent from a complete sweep has resolved"
    );
}

/// A directory whose list failed says nothing about resolution, so the sweep
/// must keep its companion records: deleting one there would let a later sweep
/// re-send a companion for a request that may still be pending (#130).
#[tokio::test]
async fn a_failed_directory_keeps_a_stale_companion_record() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(Vec::new());
    let fail_list = backend.fail_list_permissions.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    // A real directory so a list failure is transient, not the structural
    // dead-path state that never retries.
    seed_session(&app, "ses_test", dir.path().to_str().unwrap()).await;
    app.permission.surfaces.set_companion(
        "per_gone",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_gone".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 7,
        },
    );

    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        app.permission.surfaces.companion("per_gone").is_some(),
        "a failed directory must not be read as resolved"
    );

    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        app.permission.surfaces.companion("per_gone").is_none(),
        "the next complete sweep forgets it"
    );
}

/// A session with no live card resolves a **chat** target. The companion lane
/// sends the full content into that chat with `send_message`, then the sweep
/// posts the standalone summary card into the same chat — never a fallback just
/// because there is no message to reply under.
#[tokio::test]
async fn an_over_budget_permission_without_a_reply_target_sends_the_companion_into_the_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    // No live card: `resolve_card_target` yields the session's chat, not a
    // message to reply under.
    seed_session(&app, "ses_test", "/work").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "a delivered companion never declines the request"
    );
    let calls = platform.calls.lock().await.clone();
    let (receive_id_type, receive_id, content) = calls
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendMessage {
                receive_id_type,
                receive_id,
                msg_type,
                content,
            } if msg_type == "post" => Some((receive_id_type.clone(), receive_id.clone(), content.clone())),
            _ => None,
        })
        .expect("the companion post is sent into the chat");
    assert_eq!(receive_id_type, "chat_id");
    assert_eq!(receive_id, "chat_1");
    let md = content["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .expect("the companion carries a markdown element");
    assert!(
        md.contains(&command),
        "the chat companion carries the full target: {md}"
    );

    let card = platform
        .sent_cards()
        .await
        .into_iter()
        .find(|card| card_text(card).contains("富文本消息（Rich Text Message）"))
        .expect("the standalone summary card is sent into the chat");
    let allow = button_with_label(&card, "✅ 允许一次");
    assert_eq!(
        allow.get("action").and_then(|v| v.as_str()),
        Some("perm"),
        "the summary card's allow control is usable: {allow}"
    );
    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_long"),
        "the summary is recorded as the standalone surface"
    );
}

/// A chat-target companion whose Rich Text body is past the 30 KB post cap
/// takes the File Message lane into the same chat, with its following caption
/// and the File Message summary card.
#[tokio::test]
async fn an_over_budget_chat_target_delivers_the_file_companion_into_the_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_huge", "ses_test", 31_000)]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    // No live card: the session's chat is the companion target.
    seed_session(&app, "ses_test", "/work").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(replies.lock().await.is_empty(), "never declined");
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::UploadFile { name, .. } if name.contains("per_huge")
        )),
        "the full target is uploaded: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessage {
                receive_id,
                msg_type,
                content,
                ..
            } if receive_id == "chat_1"
                && msg_type == "file"
                && content["file_key"] == "file_test"
        )),
        "the File Message is sent into the chat: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessage {
                receive_id,
                msg_type,
                content,
                ..
            } if receive_id == "chat_1"
                && msg_type == "text"
                && content["text"].as_str().is_some_and(|text| text.contains("per_huge"))
        )),
        "the caption follows the file into the chat: {calls:?}"
    );
    let cards = platform.sent_cards().await;
    assert!(
        cards
            .iter()
            .any(|card| card_text(card).contains("文件消息（File Message）")),
        "the summary card names the File Message lane: {cards:?}"
    );
    assert!(
        app.permission.sent_cards.lock().await.contains_key("per_huge"),
        "the summary is recorded as the standalone surface"
    );
}

/// With no card target at all — the request's session is not mapped, so there
/// is no message to reply under and no chat to send into — the fallback cannot
/// be offered and the refusal path settles the request. It is rejected on the
/// server rather than left pending invisibly (#1013's last resort).
#[tokio::test]
async fn an_over_budget_permission_without_a_card_target_is_refused() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_unmapped".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    // The directory stays listable through another mapped session; the
    // request's own session has no entry, so no card target resolves.
    seed_session(&app, "ses_other", "/work").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "reject".to_string())],
        "the last resort refuses the request instead of leaving it pending"
    );
    assert!(
        platform.sent_cards().await.is_empty() && platform.replied_cards().await.is_empty(),
        "with no card target there is nowhere to post the reason card"
    );
}

/// A Rich Text send that DEFINITELY did not land falls to the File Message
/// lane, as ADR-0083 §5's ladder dictates.
#[tokio::test]
async fn a_definitely_failed_post_falls_to_a_file_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(replies.lock().await.is_empty(), "never declined");
    assert!(
        posted_companions(&platform).await.is_empty(),
        "the definite post failure did not land a Rich Text message"
    );
    let calls = platform.calls.lock().await.clone();
    let upload = calls
        .iter()
        .find_map(|call| match call {
            PlatformCall::UploadFile { name, content, .. } => Some((name.clone(), content.clone())),
            _ => None,
        })
        .expect("the File Message lane uploads the full content");
    assert!(upload.0.contains("per_long"));
    assert_eq!(upload.1, command.as_bytes());
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { msg_type, .. } if msg_type == "file"
        )),
        "the File Message is sent"
    );
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    assert!(
        card_text(&card).contains("文件消息（File Message）"),
        "the summary names the lane that landed: {}",
        card_text(&card)
    );
}

/// An ambiguous companion send is NOT a delivery: it leaves only a no-duplicate
/// marker, and the request is surfaced as the fallback card rather than
/// declined. A later sweep must neither re-send the companion nor re-post the
/// fallback.
#[tokio::test]
async fn an_ambiguous_companion_send_surfaces_the_fallback_card_and_is_not_retried() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .ambiguous_send_message_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "the ambiguous companion never declines the request"
    );
    let record = app
        .permission
        .surfaces
        .companion("per_long")
        .expect("the no-duplicate marker is recorded");
    assert!(
        record.message_id.is_empty(),
        "the marker is explicitly not a confirmed delivery"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "the fallback is standalone, never an inline block"
    );
    assert!(
        !platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { .. } | PlatformCall::UploadFile { .. }
        )),
        "the ambiguous send does not fall to the File lane"
    );
    let fallback_cards = platform
        .replied_cards()
        .await
        .into_iter()
        .filter(|card| card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER))
        .count();
    assert_eq!(fallback_cards, 1, "the fallback card is surfaced once");
    let (_, card) = fallback_surface(&app, &platform, "per_long").await;
    let text = card_text(&card);
    assert!(
        text.contains("**完整内容**: 发送结果未知，可能已送达。"),
        "an uncertain send is named as unknown, not as a definite failure: {text}"
    );
    assert!(
        !text.contains("**完整内容**: 未能送达。"),
        "the fallback must not claim a definite failure for an ambiguous send: {text}"
    );
    assert!(
        text.contains("完整目标未能确认送达"),
        "the risk paragraph also avoids claiming a definite failure: {text}"
    );
    assert!(
        !text.contains("完整目标未能送达"),
        "the unknown outcome must not borrow the definite-failure risk copy: {text}"
    );

    // The next sweep meets the marker: no re-send, and no duplicate fallback.
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(replies.lock().await.is_empty(), "still no reply");
    assert!(
        !platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { .. } | PlatformCall::UploadFile { .. }
        )),
        "the marker prevents a duplicate companion"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "still no inline approval"
    );
    assert!(
        app.permission.surfaces.companion("per_long").is_some(),
        "the marker remains while the request is pending"
    );
}

/// An Allow click is refused when the only record is an uncertain marker: the
/// click guard treats it like a missing delivery (no completeness proof).
#[tokio::test]
async fn an_allow_click_on_an_uncertain_companion_is_refused() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .ambiguous_send_message_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // End the turn so the click returns a result card rather than an ack.
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;
    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "directory": "/work",
            "request_id": "per_long",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");

    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "reject".to_string())],
        "an uncertain marker never approves"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("已拒绝：完整内容送达结果未知"),
        "the toast names the unknown outcome"
    );
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(
        text.contains(crate::feishu::card::question::UNCERTAIN_PERMISSION_CLICK_LABEL),
        "the result label names the unknown outcome: {text}"
    );
    assert!(
        text.contains("送达结果未知"),
        "and the result body says why approval is unavailable: {text}"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "no inline approval is offered"
    );
}

/// A definite Rich Text failure falls to the File lane; if the FILE send is
/// then ambiguous, the companion outcome is unknown. No caption is sent (it
/// would point at a file that may not exist), no retry happens, and the request
/// gets the fallback card with the unknown-outcome copy.
#[tokio::test]
async fn an_ambiguous_file_after_a_definite_post_failure_is_uncertain() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    platform
        .ambiguous_send_message_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, PlatformCall::UploadFile { .. })),
        "the definite post failure falls to the File lane"
    );
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { msg_type, .. } if msg_type == "file"
        )),
        "the ambiguous file send did not land"
    );
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, PlatformCall::ReplyText { .. })),
        "no caption points at a file that may not exist"
    );
    let record = app
        .permission
        .surfaces
        .companion("per_long")
        .expect("the uncertain marker is recorded");
    assert!(
        record.message_id.is_empty(),
        "the marker is explicitly not a confirmed delivery"
    );
    assert!(
        replies.lock().await.is_empty(),
        "the uncertain file surfaces the fallback instead of declining"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "no inline approval is offered"
    );
    let fallback_cards = platform
        .replied_cards()
        .await
        .into_iter()
        .filter(|card| card_text(card).contains(crate::feishu::card::permission::FALLBACK_PERMISSION_HEADER))
        .count();
    assert_eq!(fallback_cards, 1, "the fallback card is surfaced");
}

/// A "successful" send that returns no message id is treated exactly like an
/// ambiguous send: an uncertain marker, not a delivery. The card/guard halves
/// must agree that `is_uncertain` means no proof.
#[tokio::test]
async fn an_empty_companion_message_id_is_not_a_delivery() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend
        .fail_reply_permission_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, backend).await;
    platform.given_message_reply_id("");
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let record = app
        .permission
        .surfaces
        .companion("per_long")
        .expect("the send is recorded");
    assert!(
        record.message_id.is_empty() && record.is_uncertain(),
        "an empty id is an uncertain marker, not a confirmed delivery"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "no inline approval is offered"
    );
}

/// The result card an over-budget approval returns is the same summary form:
/// it names the action, the total length and the companion lane, and never
/// renders the full target on the card.
#[tokio::test]
async fn an_over_budget_allow_result_card_names_the_target() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    // The turn has ended: the click has no live accumulator to ack, so the
    // result card itself is returned.
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;
    let result = app
        .host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": "ses_test",
            "directory": "/work",
            "request_id": "per_long",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");
    let text = card_text(result.card.as_ref().expect("the result card"));
    assert!(text.contains("✅ 已允许一次"), "decision missing: {text}");
    assert!(
        text.contains("执行 Shell 命令"),
        "the result names the action: {text}"
    );
    assert!(
        text.contains("5005 字符"),
        "and the target's total length: {text}"
    );
    assert!(
        text.contains("富文本消息（Rich Text Message）"),
        "and where the full target went: {text}"
    );
    assert!(
        !text.contains(&command),
        "the result never renders the full target: {text}"
    );
}

/// ADR-0083 §5's ladder: a target whose Rich Text `post` body would exceed the
/// 30 KB cap does NOT take that lane — the File Message carries the full bytes
/// under a name that names the request, and the card summary says File Message
/// while still naming the target excerpt.
#[tokio::test]
async fn an_over_budget_post_body_falls_to_a_file_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = "x".repeat(31_000);
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_huge".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(replies.lock().await.is_empty(), "never declined");
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { msg_type, .. } if msg_type == "post"
        )),
        "a body past the post cap takes no Rich Text lane"
    );
    let upload = calls
        .iter()
        .find_map(|call| match call {
            PlatformCall::UploadFile { name, content, .. } => Some((name.clone(), content.clone())),
            _ => None,
        })
        .expect("the File Message lane uploads the full target");
    assert!(
        upload.0.contains("per_huge") && upload.0.ends_with(".txt"),
        "the file name names the request: {}",
        upload.0
    );
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::ReplyText { text, .. } if text.contains("per_huge")
        )),
        "a caption names the request after the file lands: {calls:?}"
    );
    assert_eq!(
        upload.1,
        command.as_bytes(),
        "the uploaded bytes are the full target"
    );
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { msg_type, content, .. }
                if msg_type == "file" && content["file_key"] == "file_test"
        )),
        "the File Message carries the uploaded key: {calls:?}"
    );

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(
        text.contains("文件消息（File Message）"),
        "the summary names the File Message lane: {text}"
    );
    let excerpt: String = command.chars().take(120).collect();
    assert!(
        text.contains(&excerpt),
        "the summary still names the target excerpt: {text}"
    );
    assert!(
        !text.contains(&command),
        "the card never carries the full target: {text}"
    );
}

/// The caption is best effort: a failed caption must not undo a landed File
/// Message or the companion proof.
#[tokio::test]
async fn a_failed_companion_caption_does_not_block_the_file() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(long_permission("per_huge", "ses_test", 31_000));
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_reply_text_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(replies.lock().await.is_empty(), "never declined");
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::ReplyText { text, .. } if text.contains("per_huge")
        )),
        "the caption was attempted (and failed) rather than skipped: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { msg_type, .. } if msg_type == "file"
        )),
        "the File Message landed despite the caption failure"
    );
    let record = app
        .permission
        .surfaces
        .companion("per_huge")
        .expect("the confirmed delivery is recorded");
    assert!(!record.is_uncertain(), "the file delivery is confirmed");
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    assert!(
        card_text(&card).contains("文件消息（File Message）"),
        "the summary still names the lane: {}",
        card_text(&card)
    );
}

/// A File Message success with an empty id is a marker, not a delivery — the
/// same rule as the Rich Text lane.
#[tokio::test]
async fn an_empty_file_message_id_is_not_a_delivery() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permission(long_permission("per_long", "ses_test", 5_000));
    backend
        .fail_reply_permission_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    platform.given_message_reply_id("");
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let record = app
        .permission
        .surfaces
        .companion("per_long")
        .expect("the send is recorded");
    assert!(
        record.message_id.is_empty() && record.is_uncertain(),
        "an empty File Message id is an uncertain marker, not a delivery"
    );
}

/// A caption timeout is bounded and best effort: the File Message has already
/// landed, so the companion stays confirmed and the caption is simply dropped.
#[tokio::test]
async fn a_timed_out_companion_caption_still_lands_the_file() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(Vec::new())).await;
    let cards = app.cards_handle();
    let content = crate::backend::FileContent::from_bytes(
        "text/plain",
        "permission-per_long.txt",
        b"full content".to_vec(),
    );
    let hash = crate::bridge::handles::content_identity_hash(
        &content.mime,
        &content.name,
        content.data.as_deref().unwrap_or_default(),
    );
    let (entered, release) = platform.pause("reply_text", "om_card");
    let platform_dyn: std::sync::Arc<dyn crate::feishu::Platform> = platform.clone();
    let call = tokio::spawn({
        async move {
            crate::bridge::viewer::send_file_message_with_outcome(
                &platform_dyn,
                &cards,
                crate::bridge::viewer::MessageTarget::ReplyTo("om_card"),
                &content,
                hash,
                50,
                Some("caption"),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the caption is in flight");
    let (delivery, id) = tokio::time::timeout(std::time::Duration::from_secs(2), call)
        .await
        .expect("the caption timeout is bounded")
        .expect("the call joins");
    assert!(
        matches!(
            delivery,
            crate::feishu::card::tool_render::FileDelivery::SentAsFile
        ),
        "the file still lands: {delivery:?}"
    );
    assert_eq!(id.as_deref(), Some("msg_file"));
    release.notify_waiters();
}

/// The companion proof covers the **summed** target budget, not the longest
/// single target: two patterns that each fit still exceed the one display
/// element, so the request takes the companion lane and its card carries the
/// summed count.
#[tokio::test]
async fn an_over_summed_permission_surfaces_with_a_companion() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let pattern = "x".repeat(1_600);
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![pattern.clone(), pattern.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "the summed target is not declined"
    );
    let posts = posted_companions(&platform).await;
    assert_eq!(posts.len(), 1, "one companion carries both targets");
    let md = posts[0]["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .expect("the companion carries a markdown element");
    assert_eq!(
        md.matches(&pattern).count(),
        2,
        "the companion carries both full targets"
    );

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(
        text.contains("3200 字符"),
        "the summary names the summed length: {text}"
    );
    assert!(
        text.contains("富文本消息（Rich Text Message）"),
        "and where the full targets went: {text}"
    );
}

/// Carry-over from #1011's review (binding for #1012): the companion proof is
/// the ONE `PermissionOverflow`, not the target sum alone. A request whose
/// targets fit the 3,000 budget but whose rendered body crosses the measured
/// single-element ceiling also takes the companion lane and is surfaced with a
/// summary. A `Body` overflow must never be the one overflow still refused.
#[tokio::test]
async fn a_body_overflow_also_takes_the_companion_lane() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // 2,900 target characters fit the target budget; the 200-char metadata
    // line pushes the rendered body past 3,060.
    let command = "x".repeat(2_900);
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_body".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: Some(serde_json::json!({ "command": "y".repeat(200) })),
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "the rendered-body overflow is not declined"
    );
    let posts = posted_companions(&platform).await;
    assert_eq!(posts.len(), 1, "the body overflow gets a companion");
    let md = posts[0]["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .expect("the companion carries a markdown element");
    assert!(
        md.contains(&command),
        "the companion carries the full target: {md}"
    );
    assert!(
        md.contains(&"y".repeat(200)),
        "and the metadata the rendered-body proof charged: {md}"
    );
    assert_eq!(
        md.matches("执行 Shell 命令").count(),
        1,
        "the action is not duplicated by a second header: {md}"
    );
    assert!(
        !md.starts_with("```"),
        "a rendered-body companion is markdown, not a literal code fence: {md}"
    );

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(
        text.contains("富文本消息（Rich Text Message）"),
        "the summary names the companion lane: {text}"
    );
    assert!(text.contains("目标长度"), "and the summary form: {text}");
}

/// When both companion lanes fail, the request must not be declined. If the
/// fallback card itself cannot be sent, the request stays pending and unmarked
/// so the next sweep retries — and the retry surfaces the fallback card.
#[tokio::test]
async fn a_failed_companion_and_failed_fallback_send_keep_the_request_retryable() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command.clone()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    // Both companion lanes fail on each sweep (post + file), and the fallback
    // card's first send fails too.
    platform
        .fail_send_message_definite_count
        .store(4, std::sync::atomic::Ordering::SeqCst);
    platform.given_reply_card_outcomes(ReplyOutcome::Failed, 1);
    seed_live_card(&app, "ses_test", "om_live").await;

    // The same `seen` set across both sweeps: a failed fallback must not retire
    // the request.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "a failed companion never declines the request"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "a failed fallback send posts no card"
    );
    assert!(
        !app.permission.sent_cards.lock().await.contains_key("per_long"),
        "and records no surface"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "and offers no inline approval"
    );

    // The retry lands the fallback card; the request is still undecided.
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        replies.lock().await.is_empty(),
        "the retry still does not decide for the user"
    );
    assert!(
        platform.replied_cards().await.iter().any(|card| {
            card_text(card).contains(crate::feishu::card::permission::fallback_permission_risk_note())
        }),
        "the retry surfaces the fallback card"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "the fallback stays standalone"
    );
}

/// #892: Auto-Accept is a delegation of the decision, not a surface — it
/// renders no card, so the card's completeness proof has nothing to guard. An
/// over-budget target is approved unseen, and the approval line names its
/// length. Declining here settled the request with no path to approve it from
/// any client (it leaves the server's pending list), so a model re-emitting the
/// same long command looped on denials.
#[tokio::test]
async fn auto_accept_approves_an_unshowable_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    let mut seen = std::collections::HashSet::new();
    let (_, logs) = capture_logs(async {
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
    })
    .await;

    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "auto-accept approves even a target the card cannot show"
    );
    let mut cards = platform.sent_cards().await;
    cards.extend(platform.replied_cards().await);
    assert!(
        cards.iter().all(
            |card| !card_text(card).contains(crate::feishu::card::question::UNSHOWABLE_PERMISSION_HEADER)
        ),
        "nothing was surfaced, so there is no refusal card to explain"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "and no permission block is offered"
    );
    // Auto-Accept renders no surface at all, so it sends no companion either
    // (ADR-0101 is untouched by the companion lane, ADR-0102).
    assert!(
        !platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { .. } | PlatformCall::UploadFile { .. }
        )),
        "auto-accept sends no companion message"
    );
    // The approval happened without a card, so the log is the only record of
    // what the session delegated: it must name the request, the target's exact
    // length, and the budget it crossed (ADR-0048: auto-accepted is INFO).
    let line = assert_line_level(&logs, "approved permission per_long", "INFO");
    assert!(
        line.contains("(targets total 3005), past the card's 3000 character budget"),
        "the unseen approval names the numbers it crossed: {line}"
    );
    let expected_first_line = format!("first line: echo {}…", "x".repeat(115));
    assert!(
        line.contains(&expected_first_line),
        "the first line is bounded at 120 characters with its cut marker: {line}"
    );
}

/// #892: turning Auto-Accept on approves the requests that are ALREADY pending,
/// including an over-budget one. This path renders no card either, so the
/// completeness proof must not reappear here (it used to decline them).
#[tokio::test]
async fn autoaccept_on_approves_an_already_pending_unshowable_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    let (_, logs) = capture_logs(async {
        send_command(&app, "/autoaccept on", "msg_cmd").await;
    })
    .await;

    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "enabling auto-accept approves the pending over-budget request too"
    );
    let line = assert_line_level(&logs, "approved permission per_long", "INFO");
    assert!(
        line.contains("(targets total 3005), past the card's 3000 character budget"),
        "the toggle path leaves the same audit record: {line}"
    );
}

/// The `/autoaccept on` command persists before approving too: an unwritable
/// store must approve nothing and leave the flag (and memory) off.
#[tokio::test]
async fn autoaccept_on_with_an_unwritable_store_approves_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    app.sessions.lock().await.fail_writes_after(0);
    send_command(&app, "/autoaccept on", "msg_cmd").await;

    assert!(
        replies.lock().await.is_empty(),
        "an unwritable flag approves nothing"
    );
    assert!(
        !app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .unwrap()
            .auto_accept,
        "the failed write leaves memory off"
    );
}

/// #892: an Auto-Accept whose reply FAILS must stay retryable. `prepare` runs
/// after the sweep inserted the id into `seen`, so returning "handled" on the
/// error retired a still-pending request with no card: invisible and
/// unapprovable. `Prepared::Retry` removes the mark and the next sweep answers.
#[tokio::test]
async fn a_failed_auto_accept_of_an_unshowable_permission_is_retried() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend
        .fail_reply_permission_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    // The same `seen` set across both sweeps: a failed attempt that left its
    // mark would never be retried.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the first sweep tries the auto-approval"
    );
    assert!(
        !seen.contains("per_long"),
        "a failed approval must not retire the request from the sweep"
    );
    let mut cards = platform.sent_cards().await;
    cards.extend(platform.replied_cards().await);
    assert!(
        cards.is_empty(),
        "an auto-accept session posts no card, failed attempt included"
    );

    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        replies.lock().await.as_slice(),
        &[
            ("per_long".to_string(), "once".to_string()),
            ("per_long".to_string(), "once".to_string()),
        ],
        "the retry answers the still-pending request"
    );
}

/// #892: an Auto-Accept flag read that FAILS ("unknown", not "off") must retry,
/// never decline. A sub-task child is not in the store, so resolving its
/// ancestor costs a `session_info` hop; a transient failure there used to read
/// as "off" and reject the over-budget request for good.
#[tokio::test]
async fn an_unknown_auto_accept_flag_never_declines_an_unshowable_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_parent("ses_child", "ses_parent");
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_child".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend.fail_session_infos(1);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    // The parent carries the flag; the child inherits it up the chain.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_parent".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "an unknown flag must neither approve nor decline"
    );
    assert!(!seen.contains("per_long"), "and the request must stay retryable");

    // The hop heals: the child resolves to its auto-accept parent and the
    // approval lands.
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "once".to_string())],
        "the retry reads the inherited flag and approves"
    );
}

/// The unknown flag must also retry on a SHOWABLE target, where the old refusal
/// path did not consult the flag: `prepare` is the only reader now, and it must
/// not surface a card the session's Auto-Accept may have replaced.
#[tokio::test]
async fn an_unknown_auto_accept_flag_retries_a_showable_permission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_parent("ses_child", "ses_parent");
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_short".into(),
        session_id: Some("ses_child".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend.fail_session_infos(1);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_parent".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    let mut seen = std::collections::HashSet::new();
    let (_, first) = capture_logs(async {
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
    })
    .await;

    assert!(replies.lock().await.is_empty(), "nothing answered while unknown");
    assert!(!seen.contains("per_short"), "the request must stay retryable");
    let mut cards = platform.sent_cards().await;
    cards.extend(platform.replied_cards().await);
    assert!(
        cards.is_empty(),
        "a possibly-auto-accepted session must not get a card during the unknown"
    );
    // ADR-0048: the first failed read WARNs with its cause.
    assert_line_level(&first, "auto-accept flag read ses_child failed", "WARN");

    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_short".to_string(), "once".to_string())],
        "the healed read approves through the inherited flag"
    );
}

/// A toggle click that cannot persist the flag must claim nothing: no approval,
/// no mode receipt, and the click's claim released so the request is offered
/// again. The old code returned an empty approval list the caller could not tell
/// from "nothing pending", then reported success.
#[tokio::test]
async fn a_permission_toggle_that_cannot_persist_claims_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let perm_calls = backend.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    // The session is not in the store, so the flag has nowhere to persist.
    let value = serde_json::json!({
        "action": "perm",
        "reply": "autoaccept",
        "session_id": "ses_ghost",
        "request_id": "per_ghost",
        "directory": "/work",
        "perm_label": "✅ 已开启自动授权",
        "perm_color": "blue",
    });
    let result = app.host_action(value).await.expect("failure result card");

    assert_eq!(
        result.toast.as_deref(),
        Some("自动授权状态保存失败，请重试。"),
        "the failure is reported, not sold as success"
    );
    assert!(
        result.card.is_none(),
        "the original card must survive: a buttonless result would strand the request"
    );
    assert!(
        perm_calls.lock().await.is_empty(),
        "nothing was approved without a persisted flag"
    );
    assert!(
        !app.requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("per_ghost"),
        "the click's claim must be released so the request can be offered again"
    );
}

/// A flag WRITE failure (not just a missing entry) must also leave the store's
/// memory off: otherwise the very next sweep reads Auto-Accept as on and
/// approves the over-budget request the user was told was not enabled (#892).
#[tokio::test]
async fn a_permission_toggle_whose_flag_write_fails_approves_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let perm_calls = backend.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    // Refuse the toggle's persist write; the in-memory flag must roll back.
    app.sessions.lock().await.fail_writes_after(0);
    let value = serde_json::json!({
        "action": "perm",
        "reply": "autoaccept",
        "session_id": "ses_test",
        "request_id": "per_long",
        "directory": "/work",
        "perm_label": "✅ 已开启自动授权",
        "perm_color": "blue",
    });
    let result = app.host_action(value).await.expect("failure result card");

    assert_eq!(result.toast.as_deref(), Some("自动授权状态保存失败，请重试。"));
    assert!(
        perm_calls.lock().await.is_empty(),
        "an unwritable flag approves nothing"
    );
    assert!(
        !app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .unwrap()
            .auto_accept,
        "the failed write leaves memory off, so the next sweep cannot approve unseen"
    );
}

/// ADR-0048: the Auto-Accept reply retries every sweep, so its failure WARNs
/// once, DEBUGs identical repeats, and INFOs the recovery. A permanently
/// broken reply path must not flood the log.
#[tokio::test]
async fn a_failing_auto_accept_warns_once_then_debugs_and_reports_recovery() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!(
        "echo {}",
        "x".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
    );
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_long".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend.fail_permission_replies(2);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: true,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    let mut seen = std::collections::HashSet::new();
    let (_, first) = capture_logs(async {
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
    })
    .await;
    assert_line_level(&first, "auto-accept per_long failed", "WARN");

    let (_, second) = capture_logs(async {
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
    })
    .await;
    assert_line_level(&second, "auto-accept per_long still failing", "DEBUG");

    let (_, third) = capture_logs(async {
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
    })
    .await;
    assert_line_level(&third, "auto-accept per_long recovered", "INFO");
    assert_eq!(
        replies.lock().await.len(),
        3,
        "each sweep retried the reply until it landed"
    );
}

/// The companion's reply-target walk is bounded: an over-budget request on an
/// unmapped child session whose `session_info` hangs must not hang the lane.
/// The timeout is a failed delivery, which the caller turns into the fallback
/// card (see `a_failed_companion_surfaces_a_fallback_card_instead_of_rejecting`).
#[tokio::test]
async fn a_companion_target_walk_timeout_fails_instead_of_hanging() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // The child is not mapped, so the walk goes to the parent via
    // `session_info`; that first hop is parked forever.
    backend.with_session_parent("ses_child", "ses_parent");
    backend.hang_session_info_reads(1);
    let session_info_calls = std::sync::Arc::clone(&backend.session_info_calls);
    let backend = std::sync::Arc::new(backend);
    let platform = std::sync::Arc::new(RecordingPlatform::new());
    let app = std::sync::Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_parent", "/work").await;
    let request = long_permission("per_long", "ses_child", 5_000);

    let handles = app.flow_handles();
    let walk_failures = tokio::sync::Mutex::new(crate::bridge::failure_latch::FailureLatch::default());
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        crate::bridge::request::companion::ensure_permission_companion(
            &handles,
            &app.permission.surfaces,
            &request,
            "/work",
            100,
            &walk_failures,
        ),
    )
    .await
    .expect("the bounded walk returns instead of hanging");
    assert!(
        matches!(
            outcome,
            crate::bridge::request::companion::CompanionOutcome::Failed
        ),
        "a timed-out target walk is a failed delivery"
    );
    assert!(
        session_info_calls
            .lock()
            .await
            .iter()
            .any(|session| session == "ses_child"),
        "the walk reached the hung parent chain"
    );
    assert!(
        app.permission.surfaces.companion("per_long").is_none(),
        "no delivery record is written for a timeout"
    );
    let calls = platform.calls.lock().await;
    assert!(
        !calls.iter().any(|call| matches!(
            call,
            PlatformCall::SendMessageReply { .. }
                | PlatformCall::SendMessage { .. }
                | PlatformCall::UploadFile { .. }
        )),
        "no companion lane is attempted without a target"
    );
}

/// `post_fallback_card` releases the Session write lock for the send: while the
/// fallback card's `reply_card` is parked, another caller must still be able to
/// take that Session's lock (a flush, `/card` or install would otherwise block
/// behind a stalled Feishu call).
#[tokio::test]
async fn a_pending_fallback_send_never_holds_the_session_write_lock() {
    let _wd = test_work_dir();
    let (app, platform, _replies, allow, _dir) = shrunk_summary_fixture().await;
    let (entered, release) = platform.pause("reply", "msg_1");
    let click = tokio::spawn({
        let app = app.clone();
        async move { app.host_action_on_message(allow, "om_live").await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the replacement fallback send is in flight");

    let lock = app.cards_handle().write_lock("ses_test").await;
    let guard = tokio::time::timeout(std::time::Duration::from_millis(250), lock.lock())
        .await
        .expect("the Session write lock stays free while the send is pending");
    drop(guard);

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), click)
        .await
        .expect("the click completes once the send is released")
        .expect("the click task joins");
}

/// The sweep's common target walk is bounded too. A timeout is UNKNOWN, not
/// "no target": it must not run the last-resort decline or mark the request,
/// and the next healthy sweep must surface it.
#[tokio::test]
async fn a_common_target_walk_timeout_retries_instead_of_declining() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = long_permission("per_long", "ses_child", 5_000);
    let digest = crate::bridge::request::companion::companion_target_digest(&request);

    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    // The child is unmapped, so the walk goes through `session_info`. Let the
    // auto-accept hop (call 1) succeed and park the common target walk (call 2).
    backend.with_session_parent("ses_child", "ses_parent");
    backend.hang_session_info_on_call(2);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_parent", "/work").await;
    app.permission
        .list_timeout_ms
        .store(100, std::sync::atomic::Ordering::SeqCst);
    // A confirmed companion skips the companion walk, so the only walk after
    // `prepare` is the common target walk.
    app.permission.surfaces.set_companion(
        "per_long",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_companion".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: digest,
        },
    );

    let mut seen = std::collections::HashSet::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.permission.sweep(&app.flow_handles(), &mut seen),
    )
    .await
    .expect("the bounded target walk lets the sweep finish");

    assert!(
        replies.lock().await.is_empty(),
        "a timed-out target walk is not a decline"
    );
    assert!(
        !seen.contains("per_long"),
        "the request stays unmarked so the next sweep retries"
    );
    assert!(
        platform.sent_cards().await.is_empty(),
        "nothing is surfaced on the timeout guess"
    );

    // The next sweep is healthy: the request surfaces with its summary card.
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        seen.contains("per_long"),
        "the healthy sweep surfaces and marks the request"
    );
    let cards = platform.sent_cards().await;
    assert!(
        cards
            .iter()
            .any(|card| card_text(card).contains("富文本消息（Rich Text Message）")),
        "the summary card is posted: {cards:?}"
    );
    assert!(replies.lock().await.is_empty(), "still no decline");
}

/// A failed verification read on a plain standalone card (no fallback/summary
/// markers) must keep its controls too: that is the request's only surface.
#[tokio::test]
async fn a_failed_verification_read_keeps_a_plain_standalone_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![perm_req("per_1", "ses_test", "ls -la")]);
    let fail_list = std::sync::Arc::clone(&backend.fail_list_permissions);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    // No live card: the request is a standalone card in the session's chat.
    seed_session(&app, "ses_test", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_1")
        .expect("the standalone card is recorded")
        .message_id
        .clone();
    let card = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .expect("the standalone card was sent");
    let allow = button_with_label(&card, "✅ 允许一次");

    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(allow.clone(), &message_id)
        .await
        .expect("the failed verification returns a result");
    assert!(
        result.card.is_none(),
        "the standalone card stays the live surface"
    );
    assert_eq!(result.toast.as_deref(), Some("无法校验目标，未批准"));
    assert!(replies.lock().await.is_empty(), "nothing was decided");

    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("the retried click returns a result");
    assert!(result.card.is_some(), "the retry produces the decision result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_1".to_string(), "once".to_string())],
        "the retry approves the still-pending request"
    );
}

/// A legacy fallback confirmation (no digest) whose rebuild read fails must not
/// replace the fallback card with a buttonless result; the retry after the read
/// heals rebuilds it.
#[tokio::test]
async fn a_failed_legacy_digest_rebuild_keeps_the_fallback_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![long_permission("per_long", "ses_test", 5_000)]);
    let fail_list = std::sync::Arc::clone(&backend.fail_list_permissions);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(2, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let (message_id, _card) = fallback_surface(&app, &platform, "per_long").await;
    // A card from an older build: `confirm` with no `target_digest`.
    let legacy = serde_json::json!({
        "action": "perm",
        "reply": "confirm",
        "session_id": "ses_test",
        "request_id": "per_long",
        "directory": "/work",
        "perm_label": "确认批准",
        "perm_color": "green",
        "fallback": true,
        "always_supported": true,
        "loss": "not_delivered",
        "decision": "once"
    });

    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(legacy.clone(), &message_id)
        .await
        .expect("the failed rebuild returns a result");
    assert!(result.card.is_none(), "the fallback card stays the live surface");
    assert_eq!(result.toast.as_deref(), Some("无法校验目标，未批准"));
    assert!(replies.lock().await.is_empty(), "nothing was decided");

    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(legacy, &message_id)
        .await
        .expect("the healed rebuild returns a card");
    assert!(
        result.card.is_some(),
        "the rebuild posts an actionable fallback card"
    );
    assert!(replies.lock().await.is_empty(), "rebuilding never decides");
}

/// The neutral Permission Options travel from the request through the card
/// callback to `Backend::reply_permission`: a custom label renders verbatim
/// and a click on it replies with that option's id (not a legacy decision).
#[tokio::test]
async fn a_custom_permission_option_renders_and_replies_with_its_option_id() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_custom".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow_once".into(),
                name: "Just this once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_allow_always".into(),
                name: "Yes, and auto-accept all actions".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "opt_reject_once".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
            PermissionOption {
                option_id: "opt_reject_always".into(),
                name: "No, and never ask again".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    for label in [
        "Just this once",
        "Yes, and auto-accept all actions",
        "No",
        "No, and never ask again",
    ] {
        assert!(text.contains(label), "option `{label}` renders: {text}");
    }
    let chosen = button_with_label(&card, "Yes, and auto-accept all actions");
    assert_eq!(chosen["reply"], "opt_allow_always");
    assert_eq!(chosen["option_kind"], "allow_always");

    let result = app.host_action(chosen).await.expect("the click returns a result");
    assert_eq!(
        result.toast.as_deref(),
        Some("已允许，后续将自动放行"),
        "the toast follows the option kind, not the legacy id"
    );
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_custom".to_string(), "opt_allow_always".to_string())],
        "the selected option id reaches the backend unchanged"
    );
}

/// A custom reject option's click carries its option id and kind, and the
/// result card names the agent-supplied label.
#[tokio::test]
async fn a_custom_reject_option_replies_with_its_option_id() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_reject_custom".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_yes".into(),
                name: "Yes".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_no_forever".into(),
                name: "No, and never ask again".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_reject_custom")
        .expect("the standalone card is recorded")
        .message_id
        .clone();
    let platform_card = _platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .expect("the standalone card was sent");
    let reject = button_with_label(&platform_card, "No, and never ask again");
    let result = app
        .host_action_on_message(reject, &message_id)
        .await
        .expect("the reject click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_reject_custom".to_string(), "opt_no_forever".to_string())],
        "the selected reject option id reaches the backend unchanged"
    );
    let result_text = result
        .card
        .as_ref()
        .map(card_text)
        .expect("the standalone result card");
    assert!(
        result_text.contains("No, and never ask again"),
        "the result names the selected option: {result_text}"
    );
}

/// `/autoaccept on` answers an already-pending Ordinary request through its
/// own allow-once option id, the same route the sweep takes.
#[tokio::test]
async fn autoaccept_on_approves_a_pending_request_via_its_allow_once_option() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_pending_custom".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow_once".into(),
                name: "Just this once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_reject".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
        decision: crate::backend::types::PermissionDecision::Ordinary,
        tool: None,
    }]);
    let perm_calls = mock.reply_permission_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    seed_session(&app, "ses_test", "/tmp/aa").await;

    send_command(&app, "/autoaccept on", "msg_cmd").await;

    assert_eq!(
        perm_calls.lock().await.as_slice(),
        &[("per_pending_custom".to_string(), "opt_allow_once".to_string())],
        "the command approves through the request's allow-once option id"
    );
}

/// Agent option ids are arbitrary strings: one that spells a card control
/// verb ("autoaccept", "confirm", "cancel_confirm") must still be replied as
/// an option id, never routed to a control handler.
#[tokio::test]
async fn agent_option_ids_colliding_with_control_verbs_are_replied_as_options() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    for (option_id, kind) in [
        ("autoaccept", PermissionOptionKind::AllowOnce),
        ("confirm", PermissionOptionKind::RejectOnce),
        ("cancel_confirm", PermissionOptionKind::RejectOnce),
        ("option_page", PermissionOptionKind::AllowOnce),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = format!("per_collision_{option_id}");
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.clone(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: vec![
                PermissionOption {
                    option_id: option_id.into(),
                    name: format!("Option {option_id}"),
                    kind,
                },
                PermissionOption {
                    option_id: "other".into(),
                    name: "Other".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        seed_session(&app, "ses_test", "/work").await;
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;

        let card = platform
            .sent_cards()
            .await
            .into_iter()
            .next()
            .expect("the standalone permission card");
        let button = button_with_label(&card, &format!("Option {option_id}"));
        assert_eq!(button["option_id"], option_id, "the callback names the option");
        assert!(
            button.get("perm_control").is_none(),
            "an option button is never marked as a control: {button}"
        );
        let message_id = app
            .permission
            .sent_cards
            .lock()
            .await
            .get(&request_id)
            .expect("the standalone card is recorded")
            .message_id
            .clone();
        app.host_action_on_message(button, &message_id)
            .await
            .expect("the option click returns a result");
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.clone(), option_id.to_string())],
            "the selected option id reaches reply_permission, not a control action"
        );
        assert!(
            !app.sessions
                .lock()
                .await
                .entry_for_session("ses_test")
                .is_some_and(|entry| entry.auto_accept),
            "an option id spelling `autoaccept` never flips the Auto-Accept flag"
        );
    }
}

/// A blocked proof forces a refusal through the shared reject selector: a
/// request ordering RejectAlways before RejectOnce still sends the reject-once
/// id from the card callback, never the persistent reject.
#[tokio::test]
async fn a_blocked_proof_refusal_uses_reject_once_when_reject_always_comes_first() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_order".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "yes".into(),
                name: "Yes, once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "yes_always".into(),
                name: "Always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "never".into(),
                name: "Never".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the summary card renders");
    let mut allow = button_with_label(&card, "Yes, once");
    assert!(
        allow.get("reject_option_id").is_none(),
        "callbacks do not duplicate the reject id; the proof resolves it: {allow}"
    );
    assert_eq!(allow["option_index"], 0);
    // Drop the summary proof markers so the click takes the blocked companion
    // proof path instead of the digest-mismatch rebuild.
    if let Some(object) = allow.as_object_mut() {
        object.remove("summary");
        object.remove("target_digest");
    }
    app.permission.surfaces.set_companion(
        "per_order",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 0,
        },
    );
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;

    let result = app.host_action(allow).await.expect("the click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_order".to_string(), "no".to_string())],
        "the blocked refusal sends RejectOnce, not the earlier RejectAlways"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("已拒绝：没有匹配的完整内容"),
        "the refusal names the missing companion proof"
    );
}

/// The card's Auto-Accept toggle answers through the request's own allow-once
/// option id, not the legacy `once` spelling.
#[tokio::test]
async fn autoaccept_toggle_on_permission_card_uses_custom_allow_once_option() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_toggle_custom".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Just this once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_reject".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let toggle = button_with_label(&card, "⚡ 开启自动授权");
    assert_eq!(toggle["perm_control"], "autoaccept");
    let result = app.host_action(toggle).await.expect("toggle result");
    assert_eq!(result.toast.as_deref(), Some("已开启自动授权"));
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_toggle_custom".to_string(), "opt_allow".to_string())],
        "the toggle approves through the custom allow-once option id"
    );
    assert!(
        app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .is_some_and(|entry| entry.auto_accept),
        "the mode flipped on"
    );
}

/// An Ordinary request with no allow-once option cannot be answered through
/// `/autoaccept`: the card hides the toggle, and even a legacy toggle click
/// leaves the pending request's card and claim intact instead of orphaning it.
#[tokio::test]
async fn ordinary_request_without_allow_once_hides_toggle_and_keeps_its_card() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_no_once".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "always".into(),
                name: "Always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let text = card_text(&card);
    assert!(
        !text.contains("⚡ 开启自动授权"),
        "no Auto-Accept toggle is offered without an allow-once option: {text}"
    );
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1
    );

    // Simulate an older card's toggle callback: the mode still turns on for
    // future requests, but this request is not approved or dropped.
    let legacy_toggle = serde_json::json!({
        "action": "perm",
        "reply": "autoaccept",
        "session_id": "ses_test",
        "request_id": "per_no_once",
        "directory": "/work",
        "perm_label": "✅ 已开启自动授权",
        "perm_color": "blue",
    });
    let result = app.host_action(legacy_toggle).await.expect("toggle result");
    assert!(
        replies.lock().await.is_empty(),
        "nothing is replied for this request"
    );
    assert!(result.card.is_none(), "the clicked card stays in place");
    assert_eq!(result.toast.as_deref(), Some("已开启自动授权"));
    assert!(
        !app.requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("per_no_once"),
        "the click claim is released so the request can still be answered"
    );
    assert_eq!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .len(),
        1,
        "the pending permission block remains live"
    );
}

/// A RejectAlways option click renders the refusal receipt and toast, with
/// the selected option id reaching the backend.
#[tokio::test]
async fn a_reject_always_option_click_keeps_refusal_receipt_and_toast() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_reject_always".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls -la".into()],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Just this once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_never".into(),
                name: "No, never ask again".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    let reject = button_with_label(&card, "No, never ask again");
    let result = app.host_action(reject).await.expect("reject click result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_reject_always".to_string(), "opt_never".to_string())],
        "the RejectAlways option id reaches the backend"
    );
    assert_eq!(result.toast.as_deref(), Some("已拒绝"));
    let ack = result
        .card
        .as_ref()
        .expect("inline click carries the updated card")
        .to_string();
    assert!(
        ack.contains("🚫 已拒绝：⚡ 执行 Shell 命令 `ls -la`"),
        "the refusal receipt renders: {ack}"
    );
    assert!(
        Turn::live_permissions(&app.cards_handle(), "ses_test")
            .await
            .is_empty(),
        "the permission block resolved"
    );
}

/// A fallback request with 25 long agent option names must not copy the whole
/// option list into every callback: both the fallback and its confirmation
/// card stay within the card budget, cancel restores the custom options from
/// the pending request, and the chosen custom option id still reaches the
/// reply.
#[tokio::test]
async fn a_large_custom_option_list_fallback_and_confirmation_stay_within_budget() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let options: Vec<PermissionOption> = (0..25)
        .map(|index| PermissionOption {
            option_id: format!("opt_{index:02}"),
            name: format!("Option {index:02} {}", "x".repeat(90)),
            kind: match index {
                0 => PermissionOptionKind::AllowOnce,
                1 => PermissionOptionKind::AllowAlways,
                _ => PermissionOptionKind::RejectOnce,
            },
        })
        .collect();
    let mut request = long_permission("per_long", "ses_test", 5_000);
    request.options = options.clone();
    let (app, platform, replies, _dir) = fallback_app_for(request).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let card_json = card.to_string();
    assert!(
        card_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "fallback card is {} bytes, over the {} budget",
        card_json.len(),
        crate::feishu::card::MAX_CARD_JSON_CHARS
    );
    assert!(
        !card_json.contains("permission_options"),
        "the fallback card does not duplicate the option list in callbacks"
    );

    let once = button_with_label(&card, &clipped_option_name(&options[0].name));
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let confirmation_json = confirmation.to_string();
    assert!(
        confirmation_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "confirmation card is {} bytes, over the {} budget",
        confirmation_json.len(),
        crate::feishu::card::MAX_CARD_JSON_CHARS
    );
    assert!(
        !confirmation_json.contains("permission_options"),
        "the confirmation card does not duplicate the option list"
    );

    // Cancel rebuilds the fallback from the pending request, keeping the
    // custom option labels and ids instead of degrading to legacy controls.
    let cancel = button_with_label(&confirmation, "取消");
    let restored = app
        .host_action_on_message(cancel, &message_id)
        .await
        .expect("cancel returns to the fallback card")
        .card
        .expect("the restored fallback card");
    let restored_json = restored.to_string();
    assert!(
        restored_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "restored fallback card is {} bytes, over the {} budget",
        restored_json.len(),
        crate::feishu::card::MAX_CARD_JSON_CHARS
    );
    assert!(
        restored_json.contains(&clipped_option_name(&options[0].name)),
        "the restored fallback card keeps the custom option label: {restored_json}"
    );

    let once = button_with_label(&restored, &clipped_option_name(&options[0].name));
    let confirmation = app
        .host_action_on_message(once, &message_id)
        .await
        .expect("the restored card's first step")
        .card
        .expect("the confirmation card again");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "opt_00".to_string())],
        "the chosen custom option id reaches the backend after cancel and confirm"
    );
}

/// Cancel on a custom-option fallback confirmation must not fabricate legacy
/// once/always/reject controls when the pending-options read fails or times
/// out: the confirmation stays in place with a retry toast, and no unoffered
/// option id is rendered or replied. Once the read recovers, confirming still
/// replies the custom option id.
#[tokio::test]
async fn cancel_keeps_a_custom_confirmation_when_the_pending_options_read_fails_or_times_out() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut request = long_permission("per_long", "ses_test", 5_000);
    request.options = vec![
        PermissionOption {
            option_id: "opt_allow".into(),
            name: "Yes, custom".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: "opt_no".into(),
            name: "No, custom".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];
    backend.ask_permissions(vec![request]);
    let fail_list = Arc::clone(&backend.fail_list_permissions);
    let hang_list = Arc::clone(&backend.hang_list_permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    platform
        .fail_send_message_definite_count
        .store(2, std::sync::atomic::Ordering::SeqCst);
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    assert!(card_text(&card).contains("Yes, custom"));
    let allow = button_with_label(&card, "Yes, custom");
    let confirmation = app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("the first step returns the confirmation card")
        .card
        .expect("the confirmation card");
    let cancel = button_with_label(&confirmation, "取消");

    // A failing list read leaves the confirmation card in place and never
    // rebuilds the fallback with default once/always/reject controls.
    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(cancel.clone(), &message_id)
        .await
        .expect("the failed cancel returns a result");
    assert!(result.card.is_none(), "the confirmation card stays in place");
    assert_eq!(result.toast.as_deref(), Some("无法读取选项，请重试"));
    assert!(replies.lock().await.is_empty(), "cancel never replies");
    let confirmation_text = card_text(&confirmation);
    assert!(
        !confirmation_text.contains("✅ 允许一次")
            && !confirmation_text.contains("🔁 始终允许")
            && !confirmation_text.contains("🚫 拒绝"),
        "the confirmation never gains legacy option ids: {confirmation_text}"
    );

    // A timed-out read behaves the same way.
    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    app.permission
        .list_timeout_ms
        .store(100, std::sync::atomic::Ordering::SeqCst);
    hang_list.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(cancel, &message_id)
        .await
        .expect("the timed-out cancel returns a result");
    assert!(result.card.is_none(), "the confirmation card stays in place");
    assert_eq!(result.toast.as_deref(), Some("无法读取选项，请重试"));
    assert!(replies.lock().await.is_empty(), "cancel never replies");

    // The confirmation is still actionable: recovery lets confirm reply the
    // custom option id.
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("the confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), "opt_allow".to_string())],
        "the custom option id still reaches the backend"
    );
}

fn many_custom_permission_options() -> Vec<crate::backend::types::PermissionOption> {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    (0..200)
        .map(|index| PermissionOption {
            option_id: format!("opt_{index:03}"),
            name: format!("Option {index:03} {}", "y".repeat(89)),
            kind: match index {
                0 => PermissionOptionKind::AllowOnce,
                1 => PermissionOptionKind::AllowAlways,
                199 => PermissionOptionKind::RejectAlways,
                _ => PermissionOptionKind::RejectOnce,
            },
        })
        .collect()
}

fn clipped_option_name(name: &str) -> String {
    crate::feishu::card::clip::clip(name).cut(crate::feishu::card::budget::PERMISSION_OPTION_NAME)
}

fn button_with_callback(card: &serde_json::Value, key: &str, value: &str) -> serde_json::Value {
    crate::bridge::test_support::card_buttons(card)
        .into_iter()
        .find(|button| button["value"][key] == value)
        .unwrap_or_else(|| panic!("button with {key}={value} missing from card: {card}"))["value"]
        .clone()
}

fn assert_permission_card_budget(card: &serde_json::Value) {
    let json_len = card.to_string().len();
    assert!(
        json_len <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "card is {json_len} bytes, over the {} budget",
        crate::feishu::card::MAX_CARD_JSON_CHARS
    );
    let components = crate::feishu::card::session::card_components(card);
    assert!(
        components <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "card has {components} components, over the {} ceiling",
        crate::feishu::card::MAX_CARD_COMPONENTS
    );
}

/// A 200-option ordinary card pages every option, keeps Auto-Accept, never
/// exceeds the card ceilings, and replies the exact id of the last option once
/// the user pages to it.
#[tokio::test]
async fn a_200_option_ordinary_card_pages_to_the_last_option_and_replies_its_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let options = many_custom_permission_options();
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_many".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: options.clone(),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_many")
        .expect("the standalone card is recorded")
        .message_id
        .clone();
    let mut card = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .expect("the standalone permission card");
    assert_permission_card_budget(&card);
    assert_eq!(
        button_with_label(&card, "⚡ 开启自动授权")["perm_control"],
        "autoaccept"
    );
    let total_pages = crate::feishu::card::permission::permission_option_page_count(options.len());
    for page in 0..total_pages - 1 {
        assert_permission_card_budget(&card);
        let next = button_with_label(&card, "下一页 ▶");
        assert_eq!(next["perm_control"], "option_page");
        assert_eq!(next["option_page"], (page + 1) as u64);
        let result = app
            .host_action_on_message(next, &message_id)
            .await
            .expect("the page click returns a card");
        assert_eq!(
            result.toast.as_deref(),
            Some(format!("已切到第 {} 页选项", page + 2).as_str())
        );
        card = result.card.expect("the page click returns the next page card");
        assert!(replies.lock().await.is_empty(), "a page control never replies");
    }
    assert_permission_card_budget(&card);
    assert!(
        card.to_string().contains("选项 193–200 / 200"),
        "the last page indicator names the range: {card}"
    );
    let last = button_with_label(&card, &clipped_option_name(&options[199].name));
    assert_eq!(last["option_id"], "opt_199");
    app.host_action_on_message(last, &message_id)
        .await
        .expect("the last option click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_many".to_string(), "opt_199".to_string())],
        "the last option replies with its exact id"
    );
}

/// A 200-option inline permission block pages in place on the streaming card
/// without crossing the card ceilings, and its last option replies its id.
#[tokio::test]
async fn a_200_option_inline_permission_pages_within_budget_and_replies_its_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let options = many_custom_permission_options();
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_many_inline".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: options.clone(),
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let mut card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the streaming card renders");
    assert_permission_card_budget(&card);
    assert!(card_text(&card).contains("⚡ 开启自动授权"));
    let total_pages = crate::feishu::card::permission::permission_option_page_count(options.len());
    for page in 0..total_pages - 1 {
        assert_permission_card_budget(&card);
        let next = button_with_label(&card, "下一页 ▶");
        let result = app
            .host_action(next)
            .await
            .expect("the page click returns a card");
        assert_eq!(
            result.toast.as_deref(),
            Some(format!("已切到第 {} 页选项", page + 2).as_str())
        );
        card = result
            .card
            .expect("the inline page click returns the updated card");
        assert!(replies.lock().await.is_empty(), "a page control never replies");
    }
    assert_permission_card_budget(&card);
    assert!(
        card_text(&card).contains(&clipped_option_name(&options[199].name)),
        "the last page renders the last option: {card}"
    );
    let last = button_with_label(&card, &clipped_option_name(&options[199].name));
    let result = app
        .host_action(last)
        .await
        .expect("the last option returns an ack");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_many_inline".to_string(), "opt_199".to_string())],
        "the inline last option replies with its exact id"
    );
    assert!(result.card.is_some(), "the inline click ack updates the card");
}

/// A 200-option fallback card pages within both card ceilings, and its last
/// option is reachable and replies its exact id.
#[tokio::test]
async fn a_200_option_fallback_card_pages_within_budget_and_replies_last_option() {
    let _wd = test_work_dir();
    let options = many_custom_permission_options();
    let mut request = long_permission("per_many_fallback", "ses_test", 5_000);
    request.options = options.clone();
    let (app, platform, replies, _dir) = fallback_app_for(request).await;
    let (message_id, mut card) = fallback_surface(&app, &platform, "per_many_fallback").await;
    assert_permission_card_budget(&card);
    assert!(
        !card.to_string().contains("permission_options"),
        "the fallback card does not duplicate the option list"
    );
    let total_pages = crate::feishu::card::permission::permission_option_page_count(options.len());
    for page in 0..total_pages - 1 {
        assert_permission_card_budget(&card);
        let next = button_with_label(&card, "下一页 ▶");
        let result = app
            .host_action_on_message(next, &message_id)
            .await
            .expect("the fallback page click returns a card");
        assert_eq!(
            result.toast.as_deref(),
            Some(format!("已切到第 {} 页选项", page + 2).as_str())
        );
        card = result
            .card
            .expect("the fallback page click returns the next page");
        assert!(replies.lock().await.is_empty(), "a page control never replies");
    }
    assert_permission_card_budget(&card);
    let last = button_with_label(&card, &clipped_option_name(&options[199].name));
    assert_eq!(last["option_id"], "opt_199");
    app.host_action_on_message(last, &message_id)
        .await
        .expect("the last fallback option returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_many_fallback".to_string(), "opt_199".to_string())],
        "the fallback last option replies with its exact id"
    );
}

/// Paging a fallback card after the pending target changed must keep the
/// callback's original digest bound to the stored summary, so confirming the
/// first-step allow triggers changed-target recovery instead of approving the
/// unseen new target.
#[tokio::test]
async fn fallback_page_after_target_change_preserves_the_stale_digest() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let mut request = long_permission("per_long", "ses_test", 5_000);
    let mut options: Vec<PermissionOption> = (0..12)
        .map(|index| PermissionOption {
            option_id: format!("opt_no_{index:02}"),
            name: format!("Reject {index:02}"),
            kind: PermissionOptionKind::RejectOnce,
        })
        .collect();
    options.push(PermissionOption {
        option_id: "opt_allow_last".into(),
        name: "Allow on last page".into(),
        kind: PermissionOptionKind::AllowOnce,
    });
    request.options = options;
    let (app, platform, replies, pending, _dir) = fallback_app_with_pending(request).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    let digest = button_with_label(&card, "Reject 00")["target_digest"].clone();

    // The server target changes before the user pages.
    {
        let mut pending = pending.lock().await;
        pending[0].patterns = vec!["echo changed".into()];
        pending[0].metadata = None;
    }
    let next = button_with_label(&card, "下一页 ▶");
    let paged = app
        .host_action_on_message(next, &message_id)
        .await
        .expect("the fallback page click returns a card")
        .card
        .expect("page 2 fallback card");
    let allow = button_with_label(&paged, "Allow on last page");
    assert_eq!(
        allow["target_digest"], digest,
        "paging preserves the dispatched callback digest with the stored summary"
    );

    let confirmation = app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("first step returns confirmation")
        .card
        .expect("confirmation card");
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    let result = app
        .host_action_on_message(confirm, &message_id)
        .await
        .expect("confirmation returns result");
    assert!(
        replies.lock().await.is_empty(),
        "the changed target is never approved from the stale summary"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("目标已变化，请查看新的确认卡片"),
        "the stale digest triggers changed-target recovery"
    );
    let rebuilt = result.card.expect("the rebuilt fallback card");
    assert!(
        card_text(&rebuilt).contains("目标已变化"),
        "the rebuilt fallback names the changed target: {rebuilt}"
    );
}

/// A page click whose pending read fails or whose request vanished leaves the
/// card in place with a retry toast and never replies or claims the request;
/// once the read recovers, paging works again.
#[tokio::test]
async fn page_click_keeps_the_card_when_pending_read_fails_or_request_vanishes() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_page_read".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: (0..13)
            .map(|index| PermissionOption {
                option_id: format!("opt_{index:02}"),
                name: format!("Option {index:02}"),
                kind: PermissionOptionKind::RejectOnce,
            })
            .collect(),
        decision: Default::default(),
        tool: None,
    };
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request.clone()]);
    let fail_list = Arc::clone(&backend.fail_list_permissions);
    let pending = Arc::clone(&backend.permissions);
    let replies = Arc::clone(&backend.reply_permission_calls);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_page_read")
        .expect("standalone card recorded")
        .message_id
        .clone();
    let card = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .expect("standalone permission card");
    let next = button_with_label(&card, "下一页 ▶");

    fail_list.store(true, std::sync::atomic::Ordering::SeqCst);
    let result = app
        .host_action_on_message(next.clone(), &message_id)
        .await
        .expect("failed page read returns a result");
    assert!(result.card.is_none(), "the card stays in place on a failed read");
    assert_eq!(result.toast.as_deref(), Some("无法读取选项，请重试"));
    assert!(replies.lock().await.is_empty(), "a page click never replies");

    fail_list.store(false, std::sync::atomic::Ordering::SeqCst);
    pending.lock().await.clear();
    let result = app
        .host_action_on_message(next.clone(), &message_id)
        .await
        .expect("vanished request returns a result");
    assert!(
        result.card.is_none(),
        "a vanished request leaves the card in place"
    );
    assert_eq!(result.toast.as_deref(), Some("无法读取选项，请重试"));
    assert!(
        replies.lock().await.is_empty(),
        "nothing replies for a vanished page"
    );

    pending.lock().await.push(request);
    let result = app
        .host_action_on_message(next, &message_id)
        .await
        .expect("recovered read returns the next page");
    let page_two = result.card.expect("page 2 card");
    assert!(
        card_text(&page_two).contains("Option 12"),
        "the pager still reaches the last page after recovery: {page_two}"
    );
}

/// An old standalone ordinary card clicked for paging while the session also
/// has a live streaming card must rebuild the page for the standalone card,
/// not fail as if the request were an inline block that vanished.
#[tokio::test]
async fn standalone_page_click_falls_through_when_a_live_card_has_no_block() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let request = crate::backend::types::PermissionRequest {
        request_id: "per_standalone_live".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: (0..13)
            .map(|index| PermissionOption {
                option_id: format!("opt_{index:02}"),
                name: format!("Option {index:02}"),
                kind: PermissionOptionKind::RejectOnce,
            })
            .collect(),
        decision: Default::default(),
        tool: None,
    };
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let message_id = app
        .permission
        .sent_cards
        .lock()
        .await
        .get("per_standalone_live")
        .expect("standalone card recorded")
        .message_id
        .clone();
    let card = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .expect("standalone permission card");
    // A new streaming card appears while the standalone card stays clickable.
    seed_live_card(&app, "ses_test", "om_live").await;

    let next = button_with_label(&card, "下一页 ▶");
    let result = app
        .host_action_on_message(next, &message_id)
        .await
        .expect("the standalone page click returns a result");
    let page_two = result.card.expect("the standalone card rebuilds page 2");
    assert!(
        card_text(&page_two).contains("Option 12"),
        "the standalone page click rebuilds its page: {page_two}"
    );
    assert_eq!(result.toast.as_deref(), Some("已切到第 2 页选项"));
}

/// A request offering only allow options must never receive a synthesized
/// `"reject"` option id on the overflow/companion-uncertain refusal path: it
/// settles through the neutral cancel seam instead.
#[tokio::test]
async fn an_allow_only_overflow_refuses_through_the_cancel_seam() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_allow_overflow".into(),
        session_id: Some("ses_unmapped".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_always".into(),
                name: "Allow always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let cancels = std::sync::Arc::clone(&backend.cancel_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_other", "/work").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        replies.lock().await.is_empty(),
        "no unoffered reject option id is ever replied"
    );
    assert_eq!(
        cancels.lock().await.as_slice(),
        &["per_allow_overflow".to_string()],
        "the refusal settles through the neutral cancel seam"
    );
}

/// A blocked-proof refusal on an allow-only card also uses the cancel seam
/// instead of inventing `"reject"`, and settles the pending request.
#[tokio::test]
async fn an_allow_only_blocked_proof_refuses_through_the_cancel_seam() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let command = format!("echo {}", "x".repeat(5_000));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_allow_blocked".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec![command],
        metadata: None,
        always: Vec::new(),
        options: vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_always".into(),
                name: "Allow always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
        ],
        decision: Default::default(),
        tool: None,
    }]);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let cancels = std::sync::Arc::clone(&backend.cancel_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;

    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("the summary card renders");
    let mut allow = button_with_label(&card, "Allow once");
    assert!(
        allow.get("reject_option_id").is_none(),
        "an allow-only card carries no reject option id: {allow}"
    );
    if let Some(object) = allow.as_object_mut() {
        object.remove("summary");
        object.remove("target_digest");
    }
    app.permission.surfaces.set_companion(
        "per_allow_blocked",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 0,
        },
    );
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;
    let result = app
        .host_action(allow)
        .await
        .expect("the blocked click returns a result");
    assert!(
        replies.lock().await.is_empty(),
        "the blocked refusal sends no unoffered option id"
    );
    assert_eq!(
        cancels.lock().await.as_slice(),
        &["per_allow_blocked".to_string()],
        "the blocked refusal settles through the cancel seam"
    );
    assert_eq!(
        result.toast.as_deref(),
        Some("已拒绝：没有匹配的完整内容"),
        "the result still names the missing companion proof"
    );
}

/// A 13,000-character option name is clipped on ordinary and inline cards
/// (including a long CJK name), stays within the card budget, and the exact
/// option id still replies.
#[tokio::test]
async fn a_very_long_option_name_is_clipped_on_ordinary_and_inline_cards() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    for (inline, name) in [(false, "a".repeat(13_000)), (true, "长".repeat(13_000))] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_long_inline"
        } else {
            "per_long_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: vec![PermissionOption {
                option_id: "opt_long_allow".into(),
                name: name.clone(),
                kind: PermissionOptionKind::AllowOnce,
            }],
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let (card, message_id) = if inline {
            (
                Turn::rendered_card(&app.cards_handle(), "ses_test")
                    .await
                    .expect("the inline card renders"),
                None,
            )
        } else {
            (
                platform
                    .sent_cards()
                    .await
                    .into_iter()
                    .next()
                    .expect("the standalone card"),
                Some(
                    app.permission
                        .sent_cards
                        .lock()
                        .await
                        .get(request_id)
                        .expect("standalone card recorded")
                        .message_id
                        .clone(),
                ),
            )
        };
        assert_permission_card_budget(&card);
        let json = card.to_string();
        assert!(!json.contains(&name), "the raw long name never reaches the card");
        assert!(json.contains('…'), "the clipped label carries the marker");
        let button = button_with_callback(&card, "option_id", "opt_long_allow");
        assert!(button["perm_label"].as_str().unwrap().contains('…'));
        if inline {
            app.host_action(button)
                .await
                .expect("the inline option click returns an ack");
        } else {
            app.host_action_on_message(button, message_id.as_deref().unwrap())
                .await
                .expect("the standalone option click returns a result");
        }
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), "opt_long_allow".to_string())],
            "the exact option id still replies"
        );
    }
}

/// A very long option name is clipped on the fallback card and its
/// confirmation card, and confirming still replies the exact option id.
#[tokio::test]
async fn a_very_long_option_name_is_clipped_on_fallback_and_confirmation_cards() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    for name in ["a".repeat(13_000), "长".repeat(13_000)] {
        let mut request = long_permission("per_long", "ses_test", 5_000);
        request.options = vec![PermissionOption {
            option_id: "opt_long_allow".into(),
            name: name.clone(),
            kind: PermissionOptionKind::AllowOnce,
        }];
        let (app, platform, replies, _dir) = fallback_app_for(request).await;
        let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
        assert_permission_card_budget(&card);
        let json = card.to_string();
        assert!(!json.contains(&name), "fallback card never carries the raw name");
        assert!(json.contains('…'), "fallback label carries the marker");
        let first = button_with_callback(&card, "decision", "opt_long_allow");
        assert!(first["option_name"].as_str().unwrap().contains('…'));
        let confirmation = app
            .host_action_on_message(first, &message_id)
            .await
            .expect("the first step returns confirmation")
            .card
            .expect("the confirmation card");
        assert_permission_card_budget(&confirmation);
        let confirm_json = confirmation.to_string();
        assert!(
            !confirm_json.contains(&name),
            "confirmation card never carries the raw name"
        );
        assert!(
            confirm_json.contains('…'),
            "confirmation label carries the marker"
        );
        let confirm = button_with_label(&confirmation, "✅ 确认批准");
        assert_eq!(confirm["reply"], "opt_long_allow");
        app.host_action_on_message(confirm, &message_id)
            .await
            .expect("the confirmation returns a result");
        assert_eq!(
            replies.lock().await.as_slice(),
            &[("per_long".to_string(), "opt_long_allow".to_string())],
            "the exact option id still replies after confirmation"
        );
    }
}

/// A short allow-once option next to an 11,000-character reject-once id keeps
/// the ordinary and inline cards within budget (the raw id never enters the
/// JSON) and clicking reject still replies with the exact long id.
#[tokio::test]
async fn a_long_reject_option_id_stays_within_ordinary_and_inline_cards() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let long_reject = format!("reject_{}", "r".repeat(11_000));
    for inline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_long_reject_inline"
        } else {
            "per_long_reject_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: vec![
                PermissionOption {
                    option_id: "opt_allow".into(),
                    name: "Allow once".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                PermissionOption {
                    option_id: long_reject.clone(),
                    name: "Reject huge".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let (card, message_id) = if inline {
            (
                Turn::rendered_card(&app.cards_handle(), "ses_test")
                    .await
                    .expect("inline card renders"),
                None,
            )
        } else {
            (
                platform
                    .sent_cards()
                    .await
                    .into_iter()
                    .next()
                    .expect("standalone card"),
                Some(
                    app.permission
                        .sent_cards
                        .lock()
                        .await
                        .get(request_id)
                        .expect("standalone card recorded")
                        .message_id
                        .clone(),
                ),
            )
        };
        assert_permission_card_budget(&card);
        assert!(
            !card.to_string().contains(&long_reject),
            "the 11,000-char reject id must not enter the card JSON"
        );
        let reject = button_with_label(&card, "Reject huge");
        assert_eq!(reject["option_index"], 1);
        assert!(reject.get("option_id").is_none());
        if inline {
            app.host_action(reject).await.expect("inline reject click");
        } else {
            app.host_action_on_message(reject, message_id.as_deref().unwrap())
                .await
                .expect("standalone reject click");
        }
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), long_reject.clone())],
            "the exact long reject id reaches the backend"
        );
    }
}

/// The same long reject id stays out of the fallback and confirmation cards;
/// confirming the short allow option and choosing the long reject option both
/// reply their exact ids.
#[tokio::test]
async fn a_long_reject_option_id_stays_within_fallback_and_confirmation_cards() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let long_reject = format!("reject_{}", "r".repeat(11_000));
    for choose_reject in [true, false] {
        let mut request = long_permission("per_long", "ses_test", 5_000);
        request.options = vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: long_reject.clone(),
                name: "Reject huge".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        let (app, platform, replies, _dir) = fallback_app_for(request).await;
        let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
        assert_permission_card_budget(&card);
        assert!(
            !card.to_string().contains(&long_reject),
            "the fallback card never embeds the long reject id"
        );
        if choose_reject {
            let reject = button_with_label(&card, "Reject huge");
            assert_eq!(reject["option_index"], 1);
            app.host_action_on_message(reject, &message_id)
                .await
                .expect("fallback reject click");
            assert_eq!(
                replies.lock().await.as_slice(),
                &[("per_long".to_string(), long_reject.clone())],
                "the exact long reject id replies from the fallback card"
            );
        } else {
            let allow = button_with_label(&card, "Allow once");
            let confirmation = app
                .host_action_on_message(allow, &message_id)
                .await
                .expect("first step returns confirmation")
                .card
                .expect("confirmation card");
            assert_permission_card_budget(&confirmation);
            assert!(
                !confirmation.to_string().contains(&long_reject),
                "the confirmation card never embeds the long reject id"
            );
            let confirm = button_with_label(&confirmation, "✅ 确认批准");
            assert_eq!(confirm["reply"], "opt_allow");
            app.host_action_on_message(confirm, &message_id)
                .await
                .expect("confirmation returns a result");
            assert_eq!(
                replies.lock().await.as_slice(),
                &[("per_long".to_string(), "opt_allow".to_string())],
                "the short allow option id still replies"
            );
        }
    }
}

/// A full page of 11,000-character option ids stays within the ordinary and
/// inline card budgets, pages normally, and replies the exact id of the last
/// option.
#[tokio::test]
async fn a_full_page_of_long_option_ids_pages_within_budget_and_replies_exact_id() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let long_options: Vec<PermissionOption> = (0..13)
        .map(|index| PermissionOption {
            option_id: format!("opt_{index:02}_{}", "q".repeat(11_000)),
            name: format!("Choice {index:02}"),
            kind: PermissionOptionKind::RejectOnce,
        })
        .collect();
    for inline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_long_page_inline"
        } else {
            "per_long_page_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: long_options.clone(),
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let mut card = if inline {
            Turn::rendered_card(&app.cards_handle(), "ses_test")
                .await
                .expect("inline card renders")
        } else {
            platform
                .sent_cards()
                .await
                .into_iter()
                .next()
                .expect("standalone card")
        };
        let message_id = if inline {
            None
        } else {
            Some(
                app.permission
                    .sent_cards
                    .lock()
                    .await
                    .get(request_id)
                    .expect("standalone card recorded")
                    .message_id
                    .clone(),
            )
        };
        assert_permission_card_budget(&card);
        assert!(!card.to_string().contains(&long_options[0].option_id));
        let next = button_with_label(&card, "下一页 ▶");
        let result = if inline {
            app.host_action(next).await.expect("inline page click")
        } else {
            app.host_action_on_message(next, message_id.as_deref().unwrap())
                .await
                .expect("standalone page click")
        };
        card = result.card.expect("the next page card");
        assert_permission_card_budget(&card);
        assert!(!card.to_string().contains(&long_options[12].option_id));
        let last = button_with_label(&card, "Choice 12");
        assert_eq!(last["option_index"], 12);
        if inline {
            app.host_action(last).await.expect("inline last option click");
        } else {
            app.host_action_on_message(last, message_id.as_deref().unwrap())
                .await
                .expect("standalone last option click");
        }
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), long_options[12].option_id.clone())],
            "the exact long option id replies from the paged card"
        );
    }
}

/// A long allow-once option id also stays within ordinary/inline cards and
/// the fallback confirmation, and its exact id replies after confirmation.
#[tokio::test]
async fn a_long_allow_option_id_stays_within_cards_and_confirms_exact_id() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let long_allow = format!("allow_{}", "a".repeat(11_000));
    for inline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_long_allow_inline"
        } else {
            "per_long_allow_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: vec![
                PermissionOption {
                    option_id: long_allow.clone(),
                    name: "Allow huge".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                PermissionOption {
                    option_id: "opt_no".into(),
                    name: "No".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let (card, message_id) = if inline {
            (
                Turn::rendered_card(&app.cards_handle(), "ses_test")
                    .await
                    .expect("inline card renders"),
                None,
            )
        } else {
            (
                platform
                    .sent_cards()
                    .await
                    .into_iter()
                    .next()
                    .expect("standalone card"),
                Some(
                    app.permission
                        .sent_cards
                        .lock()
                        .await
                        .get(request_id)
                        .expect("standalone card recorded")
                        .message_id
                        .clone(),
                ),
            )
        };
        assert_permission_card_budget(&card);
        assert!(!card.to_string().contains(&long_allow));
        let allow = button_with_label(&card, "Allow huge");
        assert_eq!(allow["option_index"], 0);
        if inline {
            app.host_action(allow).await.expect("inline allow click");
        } else {
            app.host_action_on_message(allow, message_id.as_deref().unwrap())
                .await
                .expect("standalone allow click");
        }
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), long_allow.clone())],
            "the exact long allow id replies"
        );
    }

    // Fallback confirmation with a long allow id.
    let mut request = long_permission("per_long", "ses_test", 5_000);
    request.options = vec![
        PermissionOption {
            option_id: long_allow.clone(),
            name: "Allow huge".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: "opt_no".into(),
            name: "No".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];
    let (app, platform, replies, _dir) = fallback_app_for(request).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_long").await;
    assert_permission_card_budget(&card);
    assert!(!card.to_string().contains(&long_allow));
    let allow = button_with_label(&card, "Allow huge");
    let confirmation = app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("first step returns confirmation")
        .card
        .expect("confirmation card");
    assert_permission_card_budget(&confirmation);
    assert!(!confirmation.to_string().contains(&long_allow));
    let confirm = button_with_label(&confirmation, "✅ 确认批准");
    assert_eq!(confirm["option_index"], 0);
    app.host_action_on_message(confirm, &message_id)
        .await
        .expect("confirmation returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_long".to_string(), long_allow)],
        "the exact long allow id replies after confirmation"
    );
}

/// A backend may reuse a completed request id while an old card is still
/// clickable. The old card's option fingerprint must not match the new
/// request's different long-ID options: clicking either the long-index reject
/// or the short-inline allow must not reply any option id, must not claim the
/// request, and must show the stale-card result. Restoring the matching
/// option list lets the same card reply its exact long and short ids.
#[tokio::test]
async fn reused_request_id_stale_ordinary_and_inline_long_option_cards_do_not_reply() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let old_reject = format!("old_reject_{}", "o".repeat(11_000));
    let new_first = format!("new_first_{}", "n".repeat(11_000));
    let new_second = format!("new_second_{}", "s".repeat(11_000));
    let old_options = vec![
        PermissionOption {
            option_id: "old_short_allow".into(),
            name: "Old allow".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: old_reject.clone(),
            name: "Old reject".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];
    let new_options = vec![
        PermissionOption {
            option_id: new_first.clone(),
            name: "New first".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
        PermissionOption {
            option_id: new_second.clone(),
            name: "New second".into(),
            kind: PermissionOptionKind::AllowAlways,
        },
    ];
    for inline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_reuse_inline"
        } else {
            "per_reuse_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: old_options.clone(),
            decision: Default::default(),
            tool: None,
        }]);
        let pending = std::sync::Arc::clone(&backend.permissions);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let (card, message_id) = if inline {
            (
                Turn::rendered_card(&app.cards_handle(), "ses_test")
                    .await
                    .expect("inline card renders"),
                None,
            )
        } else {
            (
                platform
                    .sent_cards()
                    .await
                    .into_iter()
                    .next()
                    .expect("standalone card"),
                Some(
                    app.permission
                        .sent_cards
                        .lock()
                        .await
                        .get(request_id)
                        .expect("standalone card recorded")
                        .message_id
                        .clone(),
                ),
            )
        };
        let reject = button_with_label(&card, "Old reject");
        let allow = button_with_label(&card, "Old allow");
        assert_eq!(reject["option_index"], 1);
        assert!(
            reject.get("options_digest").is_some(),
            "new cards bind their callback to the rendered option list: {reject}"
        );
        assert!(allow.get("options_digest").is_some());

        // The old request completed and the backend reused its id for a new
        // request with different long-ID options at the same indices.
        pending.lock().await[0].options = new_options.clone();

        let result = if inline {
            app.host_action(reject.clone())
                .await
                .expect("inline stale reject click")
        } else {
            app.host_action_on_message(reject.clone(), message_id.as_deref().unwrap())
                .await
                .expect("standalone stale reject click")
        };
        assert_eq!(
            result.toast.as_deref(),
            Some("权限卡片已过期，请重试"),
            "the stale card says why and asks for a retry"
        );
        if inline {
            assert!(
                result.card.is_none(),
                "an inline stale click leaves the card in place"
            );
        } else {
            let text = card_text(result.card.as_ref().expect("stale result card"));
            assert!(text.contains("过期") && text.contains("未发送"), "{text}");
        }
        assert!(
            replies.lock().await.is_empty(),
            "no option id is sent for a stale card"
        );
        assert!(
            !app.requests_handle()
                .answered_requests
                .lock()
                .await
                .contains(request_id),
            "a stale click does not claim the pending request"
        );

        // The short inline option id is checked too, not just index resolution.
        let result = if inline {
            app.host_action(allow.clone())
                .await
                .expect("inline stale allow click")
        } else {
            app.host_action_on_message(allow.clone(), message_id.as_deref().unwrap())
                .await
                .expect("standalone stale allow click")
        };
        assert_eq!(
            result.toast.as_deref(),
            Some("权限卡片已过期，请重试"),
            "the short inline id is refused on a mismatched option list"
        );
        assert!(replies.lock().await.is_empty());
        assert!(
            !app.requests_handle()
                .answered_requests
                .lock()
                .await
                .contains(request_id)
        );

        // Restoring the matching list makes the same old card actionable and
        // replies its exact long reject id.
        pending.lock().await[0].options = old_options.clone();
        if inline {
            app.host_action(reject)
                .await
                .expect("matching inline reject click");
        } else {
            app.host_action_on_message(reject, message_id.as_deref().unwrap())
                .await
                .expect("matching standalone reject click");
        }
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), old_reject.clone())],
            "a matching fingerprint still replies the exact long option id"
        );
    }
}

/// The fallback card, its first-step allow, and its confirmation card all
/// verify the option fingerprint. Reusing the request id for a new list with
/// different long-ID options leaves all old controls stale: no reply, no
/// claim, no confirmation, and no fallback rebuild.
#[tokio::test]
async fn reused_request_id_stale_fallback_and_confirmation_cards_do_not_reply() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let old_long_allow = format!("old_allow_{}", "a".repeat(11_000));
    let old_long_reject = format!("old_reject_{}", "r".repeat(11_000));
    let new_first = format!("new_first_{}", "n".repeat(11_000));
    let new_second = format!("new_second_{}", "s".repeat(11_000));
    let new_third = format!("new_third_{}", "t".repeat(11_000));
    let new_fourth = format!("new_fourth_{}", "u".repeat(11_000));
    let old_options = vec![
        PermissionOption {
            option_id: "old_short_allow".into(),
            name: "Old short allow".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: old_long_allow.clone(),
            name: "Old long allow".into(),
            kind: PermissionOptionKind::AllowAlways,
        },
        PermissionOption {
            option_id: "old_short_reject".into(),
            name: "Old short reject".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
        PermissionOption {
            option_id: old_long_reject.clone(),
            name: "Old long reject".into(),
            kind: PermissionOptionKind::RejectAlways,
        },
    ];
    let new_options = vec![
        PermissionOption {
            option_id: new_first,
            name: "New first".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
        PermissionOption {
            option_id: new_second,
            name: "New second".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: new_third,
            name: "New third".into(),
            kind: PermissionOptionKind::AllowAlways,
        },
        PermissionOption {
            option_id: new_fourth,
            name: "New fourth".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];
    let mut request = long_permission("per_reuse_fallback", "ses_test", 5_000);
    request.options = old_options.clone();
    let (app, platform, replies, pending, _dir) = fallback_app_with_pending(request).await;
    let (message_id, card) = fallback_surface(&app, &platform, "per_reuse_fallback").await;

    let short_allow = button_with_label(&card, "Old short allow");
    let long_allow = button_with_label(&card, "Old long allow");
    let short_reject = button_with_label(&card, "Old short reject");
    let long_reject = button_with_label(&card, "Old long reject");
    assert_eq!(long_reject["option_index"], 3);
    assert!(long_reject.get("options_digest").is_some());

    // Build both confirmation surfaces while the old request is still pending.
    let short_confirmation = app
        .host_action_on_message(short_allow.clone(), &message_id)
        .await
        .expect("short first step returns confirmation")
        .card
        .expect("short confirmation card");
    let long_confirmation = app
        .host_action_on_message(long_allow.clone(), &message_id)
        .await
        .expect("long first step returns confirmation")
        .card
        .expect("long confirmation card");
    let short_confirm = button_with_label(&short_confirmation, "✅ 确认批准");
    let long_confirm = button_with_label(&long_confirmation, "✅ 确认批准");
    let cancel = button_with_label(&short_confirmation, "取消");
    assert_eq!(short_confirm["reply"], "old_short_allow");
    assert_eq!(long_confirm["reply"], "");
    assert_eq!(long_confirm["option_index"], 1);
    assert!(short_confirm.get("options_digest").is_some());
    assert!(long_confirm.get("options_digest").is_some());
    assert!(cancel.get("options_digest").is_some());

    // Same request id, different long-ID options at every index.
    pending.lock().await[0].options = new_options.clone();

    for (name, button) in [
        ("long-index fallback reject", long_reject.clone()),
        ("short-inline fallback reject", short_reject.clone()),
        ("first-step long allow", long_allow.clone()),
        ("short-inline confirmation", short_confirm.clone()),
        ("long-index confirmation", long_confirm.clone()),
        ("confirmation cancel", cancel.clone()),
    ] {
        let result = app
            .host_action_on_message(button, &message_id)
            .await
            .expect("stale fallback/confirmation click returns a result");
        assert_eq!(
            result.toast.as_deref(),
            Some("权限卡片已过期，请重试"),
            "{name} must be reported stale"
        );
        let text = card_text(result.card.as_ref().expect("stale result card"));
        assert!(text.contains("过期") && text.contains("未发送"), "{name}: {text}");
        assert!(
            !text.contains(crate::feishu::card::permission::FALLBACK_PERMISSION_CONFIRM_HEADER),
            "{name} must not build a new confirmation card: {text}"
        );
        assert!(replies.lock().await.is_empty(), "{name} must not reply");
        assert!(
            !app.requests_handle()
                .answered_requests
                .lock()
                .await
                .contains("per_reuse_fallback"),
            "{name} must not claim the request"
        );
    }

    // Matching fingerprint still replies the exact long reject id.
    pending.lock().await[0].options = old_options;
    app.host_action_on_message(long_reject, &message_id)
        .await
        .expect("matching fallback reject click returns a result");
    assert_eq!(
        replies.lock().await.as_slice(),
        &[("per_reuse_fallback".to_string(), old_long_reject)],
        "a matching fingerprint resolves and replies the exact long id"
    );
}

/// A stale pager callback must not change pages or rebuild against a reused
/// request id's option list; restoring the matching list pages normally.
#[tokio::test]
async fn reused_request_id_stale_paging_cards_do_not_page_or_reply() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let old_options: Vec<PermissionOption> = (0..13)
        .map(|index| PermissionOption {
            option_id: format!("old_{index:02}_{}", "o".repeat(11_000)),
            name: format!("Old choice {index:02}"),
            kind: PermissionOptionKind::RejectOnce,
        })
        .collect();
    let new_options: Vec<PermissionOption> = (0..13)
        .map(|index| PermissionOption {
            option_id: format!("new_{index:02}_{}", "n".repeat(11_000)),
            name: format!("New choice {index:02}"),
            kind: if index == 0 {
                PermissionOptionKind::AllowOnce
            } else {
                PermissionOptionKind::RejectAlways
            },
        })
        .collect();
    for inline in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if inline {
            "per_reuse_page_inline"
        } else {
            "per_reuse_page_ordinary"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: old_options.clone(),
            decision: Default::default(),
            tool: None,
        }]);
        let pending = std::sync::Arc::clone(&backend.permissions);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        if inline {
            seed_live_card(&app, "ses_test", "om_live").await;
        } else {
            seed_session(&app, "ses_test", "/work").await;
        }
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let (card, message_id) = if inline {
            (
                Turn::rendered_card(&app.cards_handle(), "ses_test")
                    .await
                    .expect("inline card renders"),
                None,
            )
        } else {
            (
                platform
                    .sent_cards()
                    .await
                    .into_iter()
                    .next()
                    .expect("standalone card"),
                Some(
                    app.permission
                        .sent_cards
                        .lock()
                        .await
                        .get(request_id)
                        .expect("standalone card recorded")
                        .message_id
                        .clone(),
                ),
            )
        };
        let next = button_with_label(&card, "下一页 ▶");
        assert!(next.get("options_digest").is_some());

        pending.lock().await[0].options = new_options.clone();
        let result = if inline {
            app.host_action(next.clone())
                .await
                .expect("stale inline page click")
        } else {
            app.host_action_on_message(next.clone(), message_id.as_deref().unwrap())
                .await
                .expect("stale standalone page click")
        };
        assert_eq!(result.toast.as_deref(), Some("权限卡片已过期，请重试"));
        if inline {
            assert!(result.card.is_none());
            let live = Turn::rendered_card(&app.cards_handle(), "ses_test")
                .await
                .expect("live card still renders");
            assert!(
                card_text(&live).contains("Old choice 00") && !card_text(&live).contains("New choice"),
                "the stale click must not repaint the live card: {}",
                card_text(&live)
            );
        } else {
            let text = card_text(result.card.as_ref().expect("stale result card"));
            assert!(text.contains("过期") && text.contains("未发送"), "{text}");
            assert!(!text.contains("New choice"), "{text}");
        }
        assert!(replies.lock().await.is_empty());
        assert!(
            !app.requests_handle()
                .answered_requests
                .lock()
                .await
                .contains(request_id)
        );

        pending.lock().await[0].options = old_options.clone();
        let result = if inline {
            app.host_action(next).await.expect("matching inline page click")
        } else {
            app.host_action_on_message(next, message_id.as_deref().unwrap())
                .await
                .expect("matching standalone page click")
        };
        let paged = result.card.expect("matching page click returns page 2");
        assert!(
            card_text(&paged).contains("Old choice 12") && !card_text(&paged).contains("New choice"),
            "the matching fingerprint pages the old list: {}",
            card_text(&paged)
        );
        assert!(replies.lock().await.is_empty(), "a page click never replies");
    }
}

/// Auto-Accept and a blocked companion proof must both reject a stale option
/// fingerprint before approving anything or forcing a refusal.
#[tokio::test]
async fn reused_request_id_stale_autoaccept_and_blocked_proof_do_not_act() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let old_allow = format!("old_allow_{}", "a".repeat(11_000));
    let old_reject = format!("old_reject_{}", "r".repeat(11_000));
    let new_allow = format!("new_allow_{}", "n".repeat(11_000));
    let new_reject = format!("new_reject_{}", "x".repeat(11_000));
    let old_options = vec![
        PermissionOption {
            option_id: old_allow,
            name: "Old allow".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: old_reject,
            name: "Old reject".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];
    let new_options = vec![
        PermissionOption {
            option_id: new_allow,
            name: "New allow".into(),
            kind: PermissionOptionKind::AllowOnce,
        },
        PermissionOption {
            option_id: new_reject,
            name: "New reject".into(),
            kind: PermissionOptionKind::RejectOnce,
        },
    ];

    // Auto-Accept: without the fingerprint check this would turn the mode on
    // and approve the reused request through its new allow-once id.
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "per_reuse_autoaccept".into(),
        session_id: Some("ses_test".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: Vec::new(),
        options: old_options.clone(),
        decision: Default::default(),
        tool: None,
    }]);
    let pending = std::sync::Arc::clone(&backend.permissions);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("inline card renders");
    let toggle = button_with_label(&card, "⚡ 开启自动授权");
    assert!(toggle.get("options_digest").is_some());
    pending.lock().await[0].options = new_options.clone();
    let result = app.host_action(toggle).await.expect("stale autoaccept click");
    assert_eq!(result.toast.as_deref(), Some("权限卡片已过期，请重试"));
    assert!(
        replies.lock().await.is_empty(),
        "no new allow-once id is approved"
    );
    assert!(
        !app.sessions
            .lock()
            .await
            .entry_for_session("ses_test")
            .is_some_and(|entry| entry.auto_accept),
        "a stale toggle must not flip Auto-Accept"
    );
    assert!(
        !app.requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("per_reuse_autoaccept")
    );

    // Blocked companion proof: without the fingerprint check the click would
    // take the forced-refusal path and send a reject id.
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut request = long_permission("per_reuse_blocked", "ses_test", 5_000);
    request.options = old_options;
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_permissions(vec![request]);
    let pending = std::sync::Arc::clone(&backend.permissions);
    let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
    let cancels = std::sync::Arc::clone(&backend.cancel_permission_calls);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_live_card(&app, "ses_test", "om_live").await;
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    let card = Turn::rendered_card(&app.cards_handle(), "ses_test")
        .await
        .expect("summary card renders");
    let mut allow = button_with_label(&card, "Old allow");
    assert!(allow.get("options_digest").is_some());
    if let Some(object) = allow.as_object_mut() {
        object.remove("summary");
        object.remove("target_digest");
    }
    app.permission.surfaces.set_companion(
        "per_reuse_blocked",
        crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: crate::bridge::surfaces::CompanionLane::RichText,
            target_digest: 0,
        },
    );
    Turn::set_card_state(
        &app.cards_handle(),
        "ses_test",
        crate::feishu::card::CardState::Idle,
    )
    .await;
    pending.lock().await[0].options = new_options;
    let result = app.host_action(allow).await.expect("stale blocked-proof click");
    assert_eq!(result.toast.as_deref(), Some("权限卡片已过期，请重试"));
    assert!(replies.lock().await.is_empty(), "no stale reply is sent");
    assert!(cancels.lock().await.is_empty(), "no stale cancel is sent");
    assert!(
        !app.requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("per_reuse_blocked")
    );
}

/// Legacy cards without the option fingerprint keep their old callback
/// behavior: short inline ids reply directly, and long ids resolve by index
/// after the authoritative pending read.
#[tokio::test]
async fn legacy_cards_without_options_fingerprint_keep_working() {
    use crate::backend::types::{PermissionOption, PermissionOptionKind};
    let _wd = test_work_dir();
    let long_reject = format!("legacy_reject_{}", "r".repeat(11_000));
    for (label, is_long_reject) in [("Old allow", false), ("Old reject", true)] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let request_id = if is_long_reject {
            "per_legacy_long"
        } else {
            "per_legacy_short"
        };
        let mut backend = MockBackend::new(realistic_parts());
        backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
            request_id: request_id.into(),
            session_id: Some("ses_test".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls".into()],
            metadata: None,
            always: Vec::new(),
            options: vec![
                PermissionOption {
                    option_id: "legacy_short_allow".into(),
                    name: "Old allow".into(),
                    kind: PermissionOptionKind::AllowOnce,
                },
                PermissionOption {
                    option_id: long_reject.clone(),
                    name: "Old reject".into(),
                    kind: PermissionOptionKind::RejectOnce,
                },
            ],
            decision: Default::default(),
            tool: None,
        }]);
        let replies = std::sync::Arc::clone(&backend.reply_permission_calls);
        let (app, platform) = build_app(cfg, backend).await;
        seed_session(&app, "ses_test", "/work").await;
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        let card = platform
            .sent_cards()
            .await
            .into_iter()
            .next()
            .expect("standalone card");
        let message_id = app
            .permission
            .sent_cards
            .lock()
            .await
            .get(request_id)
            .expect("standalone card recorded")
            .message_id
            .clone();
        let mut button = button_with_label(&card, label);
        // Simulate a card from before the option fingerprint was introduced.
        button
            .as_object_mut()
            .expect("button callback is an object")
            .remove("options_digest");
        app.host_action_on_message(button, &message_id)
            .await
            .expect("legacy card click returns a result");
        let expected = if is_long_reject {
            long_reject.clone()
        } else {
            "legacy_short_allow".to_string()
        };
        assert_eq!(
            replies.lock().await.as_slice(),
            &[(request_id.to_string(), expected)],
            "a legacy card without a fingerprint still replies its exact id"
        );
    }
}
