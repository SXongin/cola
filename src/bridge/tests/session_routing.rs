use crate::bridge::test_support::*;

#[tokio::test]
async fn group_root_message_creates_lobby_session_and_shows_guidance() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    // A top-level group message (no thread_id) is the group "lobby".
    app.handle_message(incoming(
        "msg_1".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    // Guidance text is replied once.
    let calls = platform.calls.lock().await.clone();
    let guidance: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        guidance.iter().any(|t| t.contains("已创建群会话")),
        "expected lobby guidance, got: {:?}",
        guidance
    );

    // Session lives under the lobby key (chat_id == thread_id).
    let lobby_key = crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&lobby_key)
        .cloned()
        .expect("lobby session created");
    assert_eq!(entry.session_id, "ses_test");
}

#[tokio::test]
async fn group_root_guidance_shown_once_per_lobby() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    // The first prompt creates the session at the default directory; pin it to
    // a real fixture path instead of the process-wide cwd.
    cfg.bridge.work_dir = Some(fixture_work_dir());
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;
    app.handle_message(incoming(
        "msg_2".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "again".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    let guidance: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        guidance.len(),
        1,
        "guidance must be one-time, got: {:?}",
        guidance
    );
}

#[tokio::test]
async fn p2p_top_level_message_gets_no_guidance() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "oc_p2p_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    let guidance: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        guidance.is_empty(),
        "p2p must not show lobby guidance, got: {:?}",
        guidance
    );
}

#[tokio::test]
async fn topic_message_isolates_session_from_lobby() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    // Seed distinct sessions for the lobby key and the topic key.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_lobby".into(),
            directory: fixture_dir("lobby"),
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
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "omt_topic_1".into()),
            session_id: "ses_topic".into(),
            directory: fixture_dir("topic"),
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

    // Lobby message routes to the lobby session; topic message routes to
    // the topic session — never creating or switching across.
    app.handle_message(incoming(
        "msg_1".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;
    app.handle_message(incoming(
        "msg_2".into(),
        "oc_group_1".into(),
        "group".into(),
        Some("omt_topic_1".into()),
        "refactor".into(),
        None,
    ))
    .await;

    let store = app.sessions.lock().await;
    let lobby = store
        .get_active(&crate::config::ThreadKey::new(
            "oc_group_1".into(),
            "oc_group_1".into(),
        ))
        .cloned()
        .unwrap();
    let topic = store
        .get_active(&crate::config::ThreadKey::new(
            "oc_group_1".into(),
            "omt_topic_1".into(),
        ))
        .cloned()
        .unwrap();
    assert_eq!(lobby.session_id, "ses_lobby");
    assert_eq!(topic.session_id, "ses_topic");
    assert_ne!(lobby.thread_key, topic.thread_key);
    drop(store);

    // No guidance: the lobby session already existed.
    let calls = platform.calls.lock().await.clone();
    let guidance: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        guidance.is_empty(),
        "no guidance when lobby exists, got: {:?}",
        guidance
    );
}

#[tokio::test]
async fn p2p_topic_isolated_from_p2p_top_level() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    // Seed a p2p top-level session and a p2p topic session.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_p2p_1".into(), "oc_p2p_1".into()),
            session_id: "ses_top".into(),
            directory: fixture_dir("top"),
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
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_p2p_1".into(), "omt_p2p_1".into()),
            session_id: "ses_p2p_topic".into(),
            directory: fixture_dir("ptopic"),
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

    app.handle_message(incoming(
        "msg_1".into(),
        "oc_p2p_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;
    app.handle_message(incoming(
        "msg_2".into(),
        "oc_p2p_1".into(),
        "p2p".into(),
        Some("omt_p2p_1".into()),
        "topic hi".into(),
        None,
    ))
    .await;

    let store = app.sessions.lock().await;
    let top = store
        .get_active(&crate::config::ThreadKey::new(
            "oc_p2p_1".into(),
            "oc_p2p_1".into(),
        ))
        .cloned()
        .unwrap();
    let topic = store
        .get_active(&crate::config::ThreadKey::new(
            "oc_p2p_1".into(),
            "omt_p2p_1".into(),
        ))
        .cloned()
        .unwrap();
    assert_eq!(top.session_id, "ses_top");
    assert_eq!(topic.session_id, "ses_p2p_topic");
    assert_ne!(top.thread_key, topic.thread_key);
}

#[tokio::test]
async fn stale_session_mapping_is_recreated_on_404() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_new");
    backend.stale_session_mapping();
    let (app, platform) = build_app(cfg, backend).await;

    // Seed stale mappings: thread -> ses_old (active), then ses_old2. When
    // ses_old 404s, cola must create a FRESH session, not fall through to
    // the next stale mapping.
    let thread = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: thread.clone(),
            session_id: "ses_old2".into(),
            directory: fixture_dir("old2"),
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
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: thread.clone(),
            session_id: "ses_old".into(),
            directory: fixture_dir("old"),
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

    // The recreated id names the same logical Session: an announcement the
    // dead id already made must move with its record (ADR-0069).
    app.cards_handle().chains.advance("ses_old", "msg_wake_1", 1_000);

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    // The prompt on the stale session 404s; cola must recreate the session
    // and retry, landing on a Done card instead of an error.
    let calls = platform.calls.lock().await.clone();
    let updates: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    assert!(!updates.is_empty(), "expected a card update, got: {:?}", calls);
    let card = updates.last().unwrap().to_string();
    assert!(card.contains("✅"), "expected a Done card, got: {}", card);

    // The store must now map the thread to the recreated session.
    let sid = app
        .sessions
        .lock()
        .await
        .get_active(&thread)
        .map(|e| e.session_id.clone());
    assert_eq!(sid.as_deref(), Some("ses_new"));

    // The busy guard must not linger on the dead id or stay held on the fresh
    // one: recreate moved it and finish released it.
    let inflight = app.inflight.lock().await;
    assert!(!inflight.contains("ses_old"), "dead id guard must be released");
    assert!(!inflight.contains("ses_new"), "fresh id guard must be released");
    drop(inflight);

    // The recreate also re-keyed the Chain Record's announcement: the fresh id
    // carries the mark the dead id made, and the dead id carries nothing.
    let chains = app.cards_handle().chains.clone();
    assert_eq!(
        chains.announced("ses_new").map(|mark| mark.created_ms),
        Some(1_000),
        "the recreate re-keys the announcement with the record"
    );
    assert_eq!(chains.announced("ses_old"), None);
}

/// A failed attempt after a 404 recreate must still offer a working Continue.
/// The button is built from the accumulator's `session_id`, so recreate must
/// rekey it to the fresh session — otherwise the click looks the dead id up in
/// the cards map and silently does nothing.
#[tokio::test]
async fn stale_session_recreate_continue_button_names_the_fresh_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_new");
    backend.stale_session_mapping();
    // The recreated session's prompt also fails, producing the Error card
    // whose retry button this test inspects.
    backend.fail_prompt("provider 503");
    let (app, platform) = build_app(cfg, backend).await;

    let thread = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: thread,
            session_id: "ses_old".into(),
            directory: fixture_dir("old"),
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

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    // Continue needs an anchor to carry; this 404 scenario never stored the
    // prompt's message, so seed the anchor the production finalization would
    // have captured, then re-render the card.
    let cards = app.cards_handle();
    Turn::set_turn_anchor(
        &cards,
        "ses_new",
        &crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("msg_cola_recreated"),
            created_ms: 1_000,
        },
    )
    .await;
    Turn::flush_card(&cards, "ses_new").await;
    let continued = platform
        .button_values()
        .await
        .into_iter()
        .find(|v| v.get("action").and_then(|a| a.as_str()) == Some("continue"))
        .expect("the Error card must offer Continue");
    assert_eq!(
        continued.get("session_id").and_then(|s| s.as_str()),
        Some("ses_new"),
        "Continue must name the recreated session"
    );
}

/// ADR-0023: when a cola-created topic's session 404s and is recreated, the
/// topic's creation messages (`topic_anchor`/`topic_root`) survive the
/// recreate — they are Feishu message ids, not session state — so the
/// quote-injection guard keeps working for later replies in the topic.
#[tokio::test]
async fn stale_topic_recreate_preserves_creation_messages() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_new");
    backend.stale_session_mapping();
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_old".into(),
            directory: fixture_dir("work/topic"),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: Some("om_seed".into()),
            topic_root: Some("om_root_cmd".into()),
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;
    // The cover-title sync state belongs to the topic, not the session —
    // it must move to the recreated session so the hook keeps patching.
    seed_cover_title(&app, "ses_old", "旧标题").await;

    // The first message 404s on the stale session; cola recreates and retries.
    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_1".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: Some("om_root_cmd".into()),
        view: None,
        text: "第一条".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    // The recreated entry keeps the topic's creation messages (ADR-0023).
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("recreated session mapped to the topic");
    assert_eq!(entry.session_id, "ses_new");
    assert_eq!(entry.topic_anchor.as_deref(), Some("om_seed"));
    assert_eq!(entry.topic_root.as_deref(), Some("om_root_cmd"));
    // The cover-title sync state moved to the recreated session id.
    let covers = app.core.cover_titles.lock().await.clone();
    assert!(!covers.contains_key("ses_old"), "stale cover title must move");
    assert_eq!(covers.get("ses_new").map(|c| c.title.as_str()), Some("旧标题"));

    // A later plain reply pointing at the root must still skip injection.
    prompt_calls.lock().await.clear();
    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_2".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: Some("om_root_cmd".into()),
        view: None,
        text: "第二条".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;
    assert_eq!(
        *prompt_calls.lock().await,
        vec!["第二条".to_string()],
        "the recreated entry must still exclude the topic root from Quoted Context"
    );
}

/// When a turn is already in flight, a new message must NOT start a
/// competing run_prompt (which would overwrite the running accumulator and
/// race on the same card). It goes through the supplement path: the message is
/// submitted to the Backend without starting a Turn (OpenCode merges it into
/// the current turn) — no Loading card, no second accumulator, and no deleted
/// text acknowledgement (ADR-0043).
///
/// This seeds the turn's STARTUP WINDOW — the busy guard is held while the
/// loading card's reply is still in flight, so the session has a live
/// accumulator but no card id yet. The split must be requested and left
/// pending (not silently dropped); the first flush after the id lands serves
/// it (covered end to end in `tests::supplement`).
#[tokio::test]
async fn message_during_inflight_goes_to_supplement_path() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let sup_calls = backend.prompt_calls.clone();
    let sup_ids = backend.prompt_message_ids.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_test".into(),
            directory: fixture_dir("aa"),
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
    app.inflight.lock().await.insert("ses_test".to_string());
    Turn::seed_card(&app.cards_handle(), "ses_test", None).await;

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下，改用方案 B".into(),
        None,
    ))
    .await;

    // The prompt submit was called with the supplement text.
    let calls = sup_calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| c.contains("补充一下，改用方案 B")),
        "supplement text must be submitted on the supplement path: {:?}",
        calls
    );
    // The supplement is a cola-authored message: fresh `msg_cola_` id
    // (ADR-0026).
    let ids = sup_ids.lock().await.clone();
    assert!(
        ids.iter()
            .all(|id| id.as_deref().is_some_and(|i| i.starts_with("msg_cola_"))),
        "every supplement must self-identify as cola-authored: {:?}",
        ids
    );

    // NO Loading card / run_prompt was started for the supplement message, and
    // no text acknowledgement is sent either (ADR-0043). The card id has not
    // landed yet, so nothing can be sent — but the split request survives.
    let sent = platform.calls.lock().await.clone();
    assert!(
        sent.is_empty(),
        "supplement must neither start a card nor reply text: {:?}",
        sent
    );
    assert!(
        Turn::has_pending_split(&app.cards_handle(), "ses_test").await,
        "the supplement split must survive the startup window"
    );
    // The in-flight marker is preserved (still running).
    assert!(app.inflight.lock().await.contains("ses_test"));
}

/// ADR-0109: when the 404 recreate itself fails, the Turn settles its card as
/// an Error BEFORE releasing the guard — a guard released over a live-looking
/// card would let a Supplement split a chain with no writer left.
#[tokio::test]
async fn a_failed_recreate_settles_the_card_before_releasing_the_guard() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_new");
    backend.stale_session_mapping();
    backend.fail_create_sessions(1);
    let (app, platform) = build_app(cfg, backend).await;

    let thread = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: thread,
            session_id: "ses_old".into(),
            directory: fixture_dir("old"),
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

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    let last = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("the failed recreate must still finalize its card");
    assert!(
        last.to_string().contains("❌"),
        "the card settles as a failure: {last}"
    );
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_old").await,
        Some(crate::feishu::card::CardState::Error),
        "the dead session's card is terminal before the guard is given back"
    );
    assert!(
        !app.inflight.lock().await.contains("ses_old"),
        "the guard is released"
    );
}
