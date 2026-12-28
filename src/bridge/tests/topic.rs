use crate::bridge::test_support::*;

/// `/topic <dir> [name]` opens the topic around a **Pending Session**
/// (ADR-0041): NO server session is created, the cover card leads with the
/// pending state (「下一条消息创建」 instead of a session line), and the pending
/// carries the directory, the creation title and the topic's root/anchor.
#[tokio::test]
async fn topic_command_opens_a_pending_topic() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let created = backend.created_session_dirs.clone();
    let title_calls = backend.update_title_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(
        &app,
        &format!("/topic {} api-refactor", proj_dir.clone()),
        "msg_topic",
    )
    .await;

    assert!(
        created.lock().await.is_empty(),
        "a pending topic creates no server session"
    );
    assert!(
        title_calls.lock().await.is_empty(),
        "no title exists to PATCH before materialisation"
    );

    // The topic is created via a cover card sent to the chat's top level,
    // then reply_in_thread on THAT card seeds the topic: the cover becomes the
    // thread root, so the chat-list topic entry shows the brief permanently
    // (ADR-0023). On the mock the cover send returns "msg_sent".
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, PlatformCall::SendCard { receive_id, .. } if receive_id == "chat_1")),
        "expected a cover card sent to the chat, got {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, PlatformCall::ReplyInThread { message_id, .. } if message_id == "msg_sent")),
        "expected reply_in_thread on the cover card, got {calls:?}"
    );
    // The pending cover advertises the creation timing (ADR-0041) and never
    // the 会话 noun, which stays reserved for a real Session.
    let cover = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .map(|c| c.to_string())
        .expect("cover card JSON");
    assert!(
        cover.contains("💬 `api-refactor`") && cover.contains("下一条消息创建"),
        "pending cover should lead with the title and the creation verb, got: {cover}"
    );
    assert!(
        !cover.contains("会话 `"),
        "a pending cover must not render a session line: {cover}"
    );
    let seed = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::ReplyInThread { text, .. } => Some(text.clone()),
            _ => None,
        })
        .expect("reply_in_thread seed text");
    assert_eq!(seed, "请在本话题内回复，即可和这个会话对话。");

    // The pending carries the directory, the creation title and the topic's
    // root/anchor — the topic key has NO active session.
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let store = app.sessions.lock().await;
    assert!(
        store.get_active(&topic_key).is_none(),
        "a pending topic has no active session"
    );
    let pending = store.pending_for(&topic_key).cloned().expect("pending recorded");
    assert_eq!(
        pending.directory,
        crate::paths::canonical_or_plain(proj.path()).to_string_lossy()
    );
    assert_eq!(pending.title.as_deref(), Some("api-refactor"));
    assert_eq!(pending.topic_anchor.as_deref(), Some("msg_topic_reply"));
    assert_eq!(pending.topic_root.as_deref(), Some("msg_sent"));
    drop(store);

    // The cover title is recorded under the pending's own key (no session id
    // exists yet) and flagged pending, so the first sync re-renders the full
    // brief after materialisation.
    let covers = app.core.cover_titles.lock().await.clone();
    assert_eq!(covers.len(), 1, "one pending cover record: {covers:?}");
    let recorded = covers.values().next().unwrap();
    assert_eq!(recorded.title, "api-refactor");
    assert!(recorded.pending, "the record must be flagged pending");

    // The lobby conversation still maps to nothing new (no session was
    // created for the lobby itself).
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&lobby_key).is_none());
}

/// ADR-0041: the topic's first non-command message materialises the pending —
/// the session is created in the pending's directory, PATCHed with its title
/// and mapped to the topic with `topic_root`/`topic_anchor` intact; the cover
/// card is patched from the pending state to the full brief even though the
/// displayed title matches the pending's.
#[tokio::test]
async fn first_message_in_pending_topic_materialises_and_completes_the_cover() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let created = backend.created_session_dirs.clone();
    let title_calls = backend.update_title_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = crate::paths::canonical_or_plain(proj.path())
        .to_string_lossy()
        .to_string();

    send_command(
        &app,
        &format!("/topic {} api-refactor", proj_dir.clone()),
        "msg_topic",
    )
    .await;

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_in_topic".into(),
        chat_id: "chat_1".into(),
        chat_type: "p2p".into(),
        thread_id: Some("omt_created_topic".into()),
        parent_id: None,
        view: None,
        text: "帮我看看这个目录".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    assert_eq!(
        *created.lock().await,
        vec![Some(proj_dir.clone())],
        "the first message creates the session in the pending's directory"
    );
    assert_eq!(
        *title_calls.lock().await,
        vec![("ses_topic".to_string(), "api-refactor".to_string())],
        "the pending title is PATCHed at materialisation"
    );
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let store = app.sessions.lock().await;
    assert!(store.pending_for(&topic_key).is_none(), "the pending is resolved");
    let entry = store.get_active(&topic_key).cloned().expect("session mapped");
    drop(store);
    assert_eq!(entry.session_id, "ses_topic");
    assert_eq!(entry.directory, proj_dir);
    assert_eq!(
        entry.topic_anchor.as_deref(),
        Some("msg_topic_reply"),
        "the topic anchor survives materialisation"
    );
    assert_eq!(
        entry.topic_root.as_deref(),
        Some("msg_sent"),
        "the topic root survives materialisation"
    );

    // The cover was patched in place from the pending text to the full brief:
    // the server title and the session id line.
    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_sent" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !patched.is_empty(),
        "the cover must be patched after materialisation, got {calls:?}"
    );
    let last = patched.last().unwrap();
    assert!(
        last.contains("api-refactor") && last.contains("会话 `") && last.contains("topic"),
        "the completed cover shows the title and the session id: {last}"
    );
    assert!(
        !last.contains("下一条消息创建"),
        "the pending verb is gone once a real session exists: {last}"
    );
    assert_eq!(
        app.core
            .cover_titles
            .lock()
            .await
            .get("ses_topic")
            .cloned()
            .map(|c| (c.title, c.pending)),
        Some(("api-refactor".to_string(), false)),
        "the cover record moved onto the session and settled"
    );
}

/// ADR-0041: `/name` on a pending topic re-renders the cover card immediately
/// (no server session exists to sync from yet) and records the creation title
/// the pending will apply at materialisation.
#[tokio::test]
async fn name_on_a_pending_topic_patches_the_cover() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let title_calls = backend.update_title_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(&app, &format!("/topic {}", proj_dir), "msg_topic").await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());

    send_command_in(
        &app,
        "/name api-refactor",
        topic_key.clone(),
        "msg_name",
        crate::config::ConversationKind::Topic,
    )
    .await;

    assert!(
        title_calls.lock().await.is_empty(),
        "nothing is PATCHed before the session exists"
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .pending_for(&topic_key)
            .and_then(|p| p.title.clone()),
        Some("api-refactor".to_string())
    );
    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_sent" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !patched.is_empty(),
        "the pending cover must be patched right away, got {calls:?}"
    );
    assert!(
        patched.last().unwrap().contains("api-refactor")
            && patched.last().unwrap().contains("下一条消息创建"),
        "the pending cover shows the new title: {:?}",
        patched.last()
    );
    assert_eq!(
        app.core
            .cover_titles
            .lock()
            .await
            .values()
            .next()
            .map(|c| c.title.clone()),
        Some("api-refactor".to_string()),
        "the pending cover record follows the rename"
    );
}

/// ADR-0041: `/switch <id>` inside a pending topic re-points the topic to the
/// session (the topic gate treats a pending as unbound), drops the pending and
/// completes the cover with the adopted session's brief.
#[tokio::test]
async fn switch_inside_pending_topic_repoints_and_clears_the_pending() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    backend.given_sessions(vec![list_session("ses_old", "旧会话", "/work/proj", 100)]);
    backend.with_session_title("ses_old", "旧会话");
    let created = backend.created_session_dirs.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(&app, &format!("/topic {}", proj_dir), "msg_topic").await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert!(app.sessions.lock().await.pending_for(&topic_key).is_some());

    send_command_in(
        &app,
        "/switch ses_old",
        topic_key.clone(),
        "msg_switch",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let store = app.sessions.lock().await;
    assert!(
        store.pending_for(&topic_key).is_none(),
        "the switch drops the pending"
    );
    let entry = store
        .get_active(&topic_key)
        .expect("the topic now owns the session");
    assert_eq!(entry.session_id, "ses_old");
    assert_eq!(
        entry.topic_root.as_deref(),
        Some("msg_sent"),
        "the topic root survives the in-place re-point"
    );
    drop(store);
    assert!(
        created.lock().await.is_empty(),
        "re-pointing creates no new session"
    );

    // The cover left the pending state: the adopted session's brief replaces
    // 「下一条消息创建」.
    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_sent" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !patched.is_empty(),
        "the cover must be completed on the re-point, got {calls:?}"
    );
    assert!(
        patched.last().unwrap().contains("旧会话") && patched.last().unwrap().contains("会话 `"),
        "the cover shows the adopted session: {:?}",
        patched.last()
    );
    assert!(
        !patched.last().unwrap().contains("下一条消息创建"),
        "the pending verb is gone: {:?}",
        patched.last()
    );
}

/// ADR-0041: replacing a pending topic's intent (`/dir` inside it) keeps the
/// topic's root/anchor, so the materialised session still routes fallback
/// cards into the topic and still suppresses its own creation messages.
#[tokio::test]
async fn dir_inside_pending_topic_keeps_the_topic_anchors() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let (app, _platform) = build_app(cfg, backend).await;
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let first_dir = crate::paths::canonical_or_plain(first.path())
        .to_string_lossy()
        .to_string();
    let second_dir = crate::paths::canonical_or_plain(second.path())
        .to_string_lossy()
        .to_string();

    send_command(&app, &format!("/topic {}", first_dir), "msg_topic").await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());

    // Correct the pending's directory in place; the topic binding survives.
    send_command_in(
        &app,
        &format!("/dir {}", second_dir.clone()),
        topic_key.clone(),
        "msg_dir",
        crate::config::ConversationKind::Topic,
    )
    .await;
    {
        let store = app.sessions.lock().await;
        let pending = store.pending_for(&topic_key).expect("pending replaced");
        assert_eq!(pending.directory, second_dir);
        assert_eq!(pending.topic_anchor.as_deref(), Some("msg_topic_reply"));
        assert_eq!(pending.topic_root.as_deref(), Some("msg_sent"));
    }

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_in_topic".into(),
        chat_id: "chat_1".into(),
        chat_type: "p2p".into(),
        thread_id: Some("omt_created_topic".into()),
        parent_id: None,
        view: None,
        text: "hi".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("the corrected pending materialises");
    assert_eq!(entry.directory, second_dir);
    assert_eq!(entry.topic_anchor.as_deref(), Some("msg_topic_reply"));
    assert_eq!(entry.topic_root.as_deref(), Some("msg_sent"));
}

/// ADR-0041: `parent_is_topic_creation` is pending-aware — before the session
/// exists, a reply to the topic's cover (root) or seed (anchor) must not be
/// injected as Quoted Context.
#[tokio::test]
async fn pending_topic_plain_reply_skips_own_root_and_seed_injection() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let prompt_calls = backend.prompt_calls.clone();
    let platform = RecordingPlatform::new();
    for (id, text) in [
        ("msg_sent", "💬 `proj`\n下一条消息创建"),
        ("msg_topic_reply", "请在本话题内回复，即可和这个会话对话。"),
    ] {
        platform.quoted_messages.lock().unwrap().insert(
            id.into(),
            crate::feishu::client::FeishuMessage {
                msg_type: "text".into(),
                content: format!(r#"{{"text":"{text}"}}"#),
                mentions: vec![],
                items: vec![],
            },
        );
    }
    let app = Arc::new(App::new(cfg, Arc::new(backend), Arc::new(platform)).unwrap());
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(&app, &format!("/topic {}", proj_dir), "msg_topic").await;

    for (i, pid) in ["msg_sent", "msg_topic_reply"].into_iter().enumerate() {
        prompt_calls.lock().await.clear();
        app.handle_message(crate::bridge::IncomingMessage {
            message_id: format!("msg_{pid}"),
            chat_id: "chat_1".into(),
            chat_type: "p2p".into(),
            thread_id: Some("omt_created_topic".into()),
            parent_id: Some(pid.into()),
            view: None,
            text: "普通回复".into(),
            images: vec![],
            files: vec![],
            omitted: vec![],
            requester_open_id: Some(TEST_HOST.into()),
        })
        .await;
        assert_eq!(
            *prompt_calls.lock().await,
            vec![if i == 0 {
                with_platform_context("普通回复")
            } else {
                "普通回复".to_string()
            }],
            "parent {pid} is the pending topic's own creation message — must not be injected"
        );
    }
}

/// ADR-0023: when the cover card cannot be sent, the thread anchors on the
/// user's command message instead — the old behavior — and no cover title
/// is recorded (so the post-turn hook never tries to patch the user's
/// message, which Feishu would reject). The pending still carries the topic's
/// root/anchor so materialisation keeps the guards working (ADR-0041).
#[tokio::test]
async fn topic_cover_send_failure_falls_back_to_command_root() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let platform = Arc::new(RecordingPlatform::new());
    platform.fail_send_card(ALWAYS);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(&app, &format!("/topic {}", proj_dir.clone()), "msg_topic").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(
            |c| matches!(c, PlatformCall::ReplyInThread { message_id, .. } if message_id == "msg_topic")
        ),
        "expected reply_in_thread on the command message after cover failure, got {calls:?}"
    );

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let store = app.sessions.lock().await;
    assert!(store.get_active(&topic_key).is_none());
    let pending = store.pending_for(&topic_key).cloned().expect("pending recorded");
    assert_eq!(
        pending.topic_root.as_deref(),
        Some("msg_topic"),
        "the fallback root is the user's command message"
    );
    assert_eq!(pending.topic_anchor.as_deref(), Some("msg_topic_reply"));
    drop(store);
    assert!(
        app.core.cover_titles.lock().await.is_empty(),
        "no cover title may survive without a cover card"
    );
}

/// ADR-0023: after a completed turn, when the server holds a different
/// title for the session (auto-generated after the first exchange), cola
/// patches the cover card in place — the thread root — so the chat-list
/// topic entry shows the real title.
#[tokio::test]
async fn topic_cover_card_updated_with_auto_title_after_turn() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_title("ses_t1", "修复登录 bug");
    let (app, platform) = build_app(cfg, backend).await;

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_t1".into(),
            directory: fixture_dir("work/t"),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: Some("om_seed".into()),
            topic_root: Some("om_cover".into()),
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;
    seed_cover_title(&app, "ses_t1", "旧标题").await;

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_1".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: None,
        view: None,
        text: "继续".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_cover" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !patched.is_empty(),
        "the cover card must be patched in place, got {calls:?}"
    );
    assert!(
        patched.last().unwrap().contains("修复登录 bug"),
        "cover card must show the server title: {:?}",
        patched.last()
    );
    assert_eq!(
        app.core.cover_titles.lock().await.get("ses_t1").cloned(),
        Some(crate::bridge::core::CoverTitle {
            title: "修复登录 bug".to_string(),
            model: None,
            pending: false,
        })
    );
}

/// Bare `/topic` (no args) creates the topic session in the conversation's
/// CURRENT PROJECT — the active session's directory — instead of demanding
/// an explicit `<dir>`, exactly like `/new` (ADR-0012 project model).
#[tokio::test]
async fn topic_command_bare_inherits_current_project_directory() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    let thread_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    // Root the conversation in the project with `/dir`; its Pending Session's
    // directory is the current project bare `/topic` must inherit (ADR-0041).
    send_command_in(
        &app,
        &format!("/dir {}", proj_dir.clone()),
        thread_key.clone(),
        "msg_dir",
        crate::config::ConversationKind::P2p,
    )
    .await;

    // Bare `/topic` — no directory given.
    send_command_in(
        &app,
        "/topic",
        thread_key.clone(),
        "msg_topic",
        crate::config::ConversationKind::P2p,
    )
    .await;

    // The topic is created on the cover card sent to the chat, like the
    // explicit form (ADR-0023); the mock cover send returns "msg_sent".
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|c| matches!(c, PlatformCall::ReplyInThread { message_id, .. } if message_id == "msg_sent")),
        "expected a reply_in_thread on the cover card, got {calls:?}"
    );

    // The topic's Pending Session lives in the inherited project directory.
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let store = app.sessions.lock().await;
    let pending = store
        .pending_for(&topic_key)
        .cloned()
        .expect("bare /topic should record a pending for the created topic");
    assert_eq!(
        pending.directory,
        crate::paths::canonical_or_plain(proj.path()).to_string_lossy(),
        "bare /topic must inherit the active session's directory"
    );
    assert_eq!(pending.topic_anchor.as_deref(), Some("msg_topic_reply"));
}

/// A message sent INSIDE the created topic routes to the topic's session,
/// not to a fresh lobby session.
#[tokio::test]
async fn topic_command_created_topic_routes_messages_to_its_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    // Create the topic first.
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();
    send_command(&app, &format!("/topic {}", proj_dir), "msg_topic").await;

    // Now a message arrives inside that topic (thread_id = the mapped one).
    app.handle_message(incoming(
        "msg_in_topic".into(),
        "chat_1".into(),
        "p2p".into(),
        Some("omt_created_topic".into()),
        "帮我看看这个目录".into(),
        None,
    ))
    .await;

    // It must reuse the topic session (ses_topic), not create a new one.
    let calls = prompt_calls.lock().await.clone();
    assert_eq!(calls, vec![with_platform_context("帮我看看这个目录")]);
    let store = app.sessions.lock().await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert_eq!(
        store.get_active(&topic_key).map(|e| e.session_id.as_str()),
        Some("ses_topic")
    );
    // The lobby got NO session of its own.
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(store.get_active(&lobby_key).is_none());
}

/// The topic command gate (ADR-0007, ADR-0023) is one rule table
/// (`Command::topic_rejection`, called from `handle_command`): `/topic` and
/// its adopt forms are rejected in ANY topic; `/dir`, the selecting `/switch`
/// forms, `/sub attach` and `/new` only once the topic is bound. `/switch
/// forget` is not a selection and is never gated (#997). This table drives
/// every class through the real dispatcher — a banned command gets exactly one
/// rejection reply and nothing else, an allowed command is never intercepted.
#[tokio::test]
async fn topic_command_gate_rejects_banned_commands_and_lets_others_through() {
    use crate::bridge::command::{
        TOPIC_ADOPT_NEST_REJECTION, TOPIC_NEST_REJECTION, TOPIC_SELECTION_REJECTION,
    };

    struct Case {
        text: String,
        has_session: bool,
        rejection: Option<&'static str>,
    }

    let work = tempfile::tempdir().unwrap();
    let dir = work.path().to_string_lossy().to_string();
    let cases = [
        // `/topic` family: banned in ANY topic, bound or not.
        Case {
            text: format!("/topic {dir}"),
            has_session: false,
            rejection: Some(TOPIC_NEST_REJECTION),
        },
        Case {
            text: "/topic --adopt kw".to_string(),
            has_session: false,
            rejection: Some(TOPIC_ADOPT_NEST_REJECTION),
        },
        Case {
            text: "/topic --adopt".to_string(),
            has_session: true,
            rejection: Some(TOPIC_ADOPT_NEST_REJECTION),
        },
        // Selection commands: banned only once the topic is bound. The gate
        // covers the SELECTING `/switch` forms only; the bound `forget` cases
        // sit with the allowed ones below (#997).
        Case {
            text: format!("/dir {dir}"),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/dir".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/switch kw".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/switch".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/switch forget".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/switch ses_x".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        // `--force` parses as `Attach`, not `Match` — the arm that takeover
        // rides. Pinned separately so deleting it cannot pass unnoticed.
        Case {
            text: "/switch ses_x --force".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/sub attach ses_x".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        Case {
            text: "/new".to_string(),
            has_session: true,
            rejection: Some(TOPIC_SELECTION_REJECTION),
        },
        // Selection commands in an UNBOUND topic pass...
        Case {
            text: format!("/dir {dir}"),
            has_session: false,
            rejection: None,
        },
        Case {
            text: "/dir".to_string(),
            has_session: false,
            rejection: None,
        },
        Case {
            text: "/switch kw".to_string(),
            has_session: false,
            rejection: None,
        },
        Case {
            text: "/switch forget".to_string(),
            has_session: false,
            rejection: None,
        },
        Case {
            text: "/switch ses_x".to_string(),
            has_session: false,
            rejection: None,
        },
        Case {
            // An unbound topic passes the gate; with no Active Session the
            // handler reports that plainly (never a prompt, never a mapping).
            text: "/sub attach ses_x".to_string(),
            has_session: false,
            rejection: None,
        },
        // The read-only child view is never gated, bound or not.
        Case {
            text: "/sub list".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/new".to_string(),
            has_session: false,
            rejection: None,
        },
        Case {
            text: "/new n".to_string(),
            has_session: false,
            rejection: None,
        },
        // ...and control commands even in a bound topic.
        Case {
            text: "/name n".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/stop".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/compact".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/agent --reset".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/think --reset".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/autoaccept".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/help".to_string(),
            has_session: true,
            rejection: None,
        },
        Case {
            text: "/version".to_string(),
            has_session: true,
            rejection: None,
        },
        // `/cat` is a read surface, never gated: a viewer card lands inside the
        // topic the command was sent in (spec #669 story 41).
        Case {
            text: format!("/cat {dir}/ghost"),
            has_session: true,
            rejection: None,
        },
    ];

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_gate".into());
    for (i, case) in cases.iter().enumerate() {
        let _wd = test_work_dir();
        let state_dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&state_dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        if case.has_session {
            seed_entry(
                &app,
                crate::config::SessionEntry {
                    requester_open_id: None,
                    is_group: false,
                    client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                    thread_key: topic_key.clone(),
                    session_id: "ses_owned".into(),
                    directory: fixture_dir("work/topic"),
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
        }

        send_command_in(
            &app,
            &case.text,
            topic_key.clone(),
            "msg_gate",
            crate::config::ConversationKind::Topic,
        )
        .await;

        let calls = platform.calls.lock().await.clone();
        let replies = platform.texts().await;
        let label = format!("case {i} ({}, has_session={})", case.text, case.has_session);
        if let Some(reason) = case.rejection {
            assert_eq!(
                calls.len(),
                1,
                "{label}: a banned command must reply once and do nothing else, got {calls:?}"
            );
            assert_eq!(replies, vec![reason.to_string()], "{label}: rejection text");
            assert_eq!(
                app.sessions.lock().await.all_entries().len(),
                usize::from(case.has_session),
                "{label}: a banned command must not create a session mapping"
            );
        } else {
            for reason in [
                TOPIC_SELECTION_REJECTION,
                TOPIC_NEST_REJECTION,
                TOPIC_ADOPT_NEST_REJECTION,
            ] {
                assert!(
                    !replies.iter().any(|t| t == reason),
                    "{label}: an allowed command must not be intercepted, got {replies:?}"
                );
            }
        }
    }
}

/// #997: `/switch forget` is the one thing a bound topic must be able to do for
/// itself. It drops the mapping rather than choosing a session, so the topic
/// gate must not swallow it (it used to, because the whole `Command::Switch(_)`
/// was classed as selection). Afterwards the topic is unbound again, which is
/// what ADR-0007 lets the selection forms work on.
#[tokio::test]
async fn forget_in_a_bound_topic_unmaps_without_the_gate() {
    use crate::bridge::command::TOPIC_SELECTION_REJECTION;

    let _wd = test_work_dir();
    let state_dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&state_dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_bound_forget".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_owned".into(),
            directory: fixture_dir("work/topic"),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: Some("om_anchor".into()),
            topic_root: Some("om_root".into()),
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    send_command_in(
        &app,
        "/switch forget",
        topic_key.clone(),
        "msg_forget",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let replies = platform.texts().await;
    assert!(
        !replies.iter().any(|t| t == TOPIC_SELECTION_REJECTION),
        "a bound topic's forget must not be gated, got {replies:?}"
    );
    assert_eq!(replies.len(), 1, "one confirmation and nothing else: {replies:?}");
    assert!(
        replies[0].contains("已解除") && replies[0].contains("服务器会话仍保留"),
        "the confirmation reports the unmapping and that the server session stays: {replies:?}"
    );
    {
        let store = app.sessions.lock().await;
        // The mapping is gone, not merely inactive — and with it the Pending
        // Session that `remove_thread` clears in the same write.
        assert!(store.get_active(&topic_key).is_none(), "the mapping must be gone");
        assert!(store.pending_for(&topic_key).is_none());
        assert_eq!(store.all_entries().len(), 0);
    }

    // The topic is unbound now, so ADR-0007's selection forms bind it again.
    send_command_in(
        &app,
        "/new 续上",
        topic_key.clone(),
        "msg_new_again",
        crate::config::ConversationKind::Topic,
    )
    .await;
    let replies = platform.texts().await;
    assert!(
        !replies.iter().any(|t| t == TOPIC_SELECTION_REJECTION),
        "the now-unbound topic must accept /new again, got {replies:?}"
    );
    assert!(
        app.sessions.lock().await.pending_for(&topic_key).is_some(),
        "the re-bind must declare a Pending Session"
    );
}

/// A bound topic owns exactly one session (ADR-0007). `/cat <directory>` is a
/// read surface and is never gated (spec #669 story 41) — but the browse card
/// it renders carries 选择/切换到这里, the pick the `/dir` card owns and that
/// `Command::topic_rejection` refuses at command entry. The click must refuse
/// the same way: no pending declared, no session superseded (Codex gate round
/// 7, which caught `/cat /projB` + 切换到这里 rebinding a bound topic).
#[tokio::test]
async fn cat_directory_pick_is_rejected_in_a_bound_topic() {
    let _wd = test_work_dir();
    let proj = tempfile::tempdir().unwrap();
    std::fs::create_dir(proj.path().join("child")).unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&state_dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_bound".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_owned".into(),
            directory: fixture_dir("work/topic"),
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

    send_command_in(
        &app,
        &format!("/cat {}", proj.path().to_string_lossy()),
        topic_key.clone(),
        "msg_cat_dir",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the directory answers a browse card");
    let pick = card_buttons(&card)
        .into_iter()
        .find(|button| button["text"]["content"] == "切换到这里")
        .unwrap_or_else(|| panic!("the browse card offers the pick: {}", card_text(&card)))["value"]
        .clone();
    let result = app.host_action(pick).await.expect("the pick is handled");

    assert!(result.card.is_none(), "a refused pick rebuilds nothing");
    assert_eq!(
        result.toast.as_deref(),
        Some(crate::bridge::command::TOPIC_SELECTION_REJECTION),
        "the pick refuses exactly like /dir does in a bound topic"
    );
    let sessions = app.sessions.lock().await;
    assert!(
        sessions.pending_for(&topic_key).is_none(),
        "no pending may supersede a bound topic's session"
    );
    assert_eq!(
        sessions
            .get_active(&topic_key)
            .expect("the topic keeps its session")
            .session_id,
        "ses_owned"
    );
}

/// `Command::topic_rejection` matches `/topic` on the VARIANT, so the fields
/// never change the verdict. This shape (`directory: None, name: Some`) is
/// unreachable through `parse_command` — no message text produces it — so it
/// stays a direct dispatcher call, individually justified: the message entry
/// point cannot express it.
#[tokio::test]
async fn topic_gate_rejects_the_unparseable_topic_shape() {
    use crate::bridge::command::{Command, TOPIC_NEST_REJECTION};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_gate".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_owned".into(),
            directory: fixture_dir("work/topic"),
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

    crate::bridge::command::handle_command(
        &app.command_handles(),
        Command::Topic {
            directory: None,
            name: Some("n".into()),
        },
        topic_key,
        "msg_gate",
        crate::config::ConversationKind::Topic,
        None,
        false,
    )
    .await
    .unwrap();

    assert_eq!(
        platform.texts().await,
        vec![TOPIC_NEST_REJECTION.to_string()],
        "the variant match rejects regardless of the Topic fields"
    );
}

// ===== /topic --adopt (ADR-0016) =====

/// `/topic --adopt <kw>` resolves an existing session and opens a NEW topic
/// around it, mapping the adopted session to the new topic's ThreadKey.
#[tokio::test]
async fn topic_adopt_opens_topic_around_existing_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "重写登录模块",
        "/work/auth",
        100,
    )]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/topic --adopt 重写登录", "msg_topic_adopt").await;

    // The topic is created via a cover card sent to the chat, then the ONE-line
    // adoption confirmation (ADR-0100) replied in-thread on that card: the
    // cover stays the chat-list root, the line is the topic's first in-topic
    // message and its anchor. The mock cover returns "msg_sent".
    let calls = platform.calls.lock().await.clone();
    let seed = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::ReplyInThread { message_id, text, .. } if message_id == "msg_sent" => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("expected the confirmation line replied in-thread on the cover card, got {calls:?}");
    assert!(
        seed.contains("已接管「重写登录模块」") && seed.contains(crate::feishu::card::session::IDLE_CHIP),
        "the seed line names the takeover and the status: {seed}"
    );
    assert_eq!(seed.lines().count(), 1, "the confirmation is ONE line: {seed}");

    // The new topic's thread_id maps to the ADOPTED session (not a new one),
    // with the confirmation line (the topic's first in-topic message) as the
    // fallback-card anchor.
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("topic thread_id should map to the adopted session");
    assert_eq!(entry.session_id, "ses_foreign123abc");
    assert_eq!(entry.directory, "/work/auth");
    assert_eq!(entry.topic_anchor.as_deref(), Some("msg_topic_reply"));
    // The lobby is untouched (no session created for it).
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&lobby_key).is_none());
}

/// The adoption line is posted into the new topic before the mapping write.
/// A refused save must therefore be reported IN that topic — never a silent
/// error behind a success line — and the error still reaches the caller. The
/// store keeps no mapping and claims no anchor, so a retry starts clean.
#[tokio::test]
async fn topic_adopt_whose_save_fails_reports_it_in_the_new_topic() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let (app, platform) = build_app(cfg, backend).await;
    let info = list_session("ses_foreign123abc", "重写登录模块", "/work/auth", 100);

    // The confirmation line and cover are posted; the activation is the next
    // store write and it is refused.
    app.sessions.lock().await.fail_writes_after(0);
    let result = crate::bridge::topic::open_topic(
        &app.topic_handles(),
        "chat_1",
        "msg_topic_cmd",
        crate::bridge::topic::TopicOpening::Adopt { info },
    )
    .await;

    assert!(
        result.is_err(),
        "a refused activation must return the error to the caller"
    );
    {
        let store = app.sessions.lock().await;
        assert!(
            store.entry_for_session("ses_foreign123abc").is_none(),
            "the refused save maps nothing"
        );
        let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
        assert!(
            store.get_active(&topic_key).is_none(),
            "no anchor is claimed for a topic that was never mapped"
        );
    }

    // The line is followed by a visible failure notice in the same topic.
    let calls = platform.calls.lock().await.clone();
    let line_at = calls
        .iter()
        .position(|call| {
            matches!(
                call,
                PlatformCall::ReplyInThread { message_id, text, .. }
                    if message_id == "msg_sent" && text.contains("已接管")
            )
        })
        .expect("the adoption line is posted first");
    let notice = calls
        .iter()
        .skip(line_at + 1)
        .find_map(|call| match call {
            PlatformCall::ReplyInThread { message_id, text, .. }
                if message_id == "msg_topic_reply" && text.contains("接管未保存") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("a failure notice must follow the adoption line in the topic: {calls:?}"));
    assert!(
        notice.contains("原映射保持不变"),
        "the notice names the consequence the atomic store guarantees: {notice}"
    );
}

/// Re-mapping a session into a topic keeps its per-session overrides: the
/// topic adopt rebuilds the entry, but auto-accept/model/variant belong to
/// the session, not to the lobby mapping being left behind.
#[tokio::test]
async fn topic_adopt_keeps_per_session_overrides() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    let (app, _platform) = build_app(cfg, backend).await;
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_overridden_entry(&app, lobby_key.clone(), "ses_own1", "/work/cola").await;

    send_command_in(
        &app,
        "/topic --adopt 本项目",
        lobby_key,
        "msg_topic_adopt",
        crate::config::ConversationKind::P2p,
    )
    .await;

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("topic thread_id should map to the adopted session");
    assert_eq!(entry.session_id, "ses_own1");
    assert!(entry.auto_accept, "auto-accept survives the topic adopt");
    assert_eq!(entry.model.as_deref(), Some("provider/model-a"));
    assert_eq!(entry.variant.as_deref(), Some("high"));
    assert_eq!(
        entry.topic_anchor.as_deref(),
        Some("msg_topic_reply"),
        "the flow-owned anchor is set by the new mapping"
    );
}

/// Issue #1392: a `/topic --adopt` miss on a truncated list says the target
/// may lie outside the read range; an untruncated miss keeps the existing
/// not-found reply.
#[tokio::test]
async fn truncated_list_topic_adopt_miss_allows_the_target_beyond_the_read_range() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_truncated_sessions(vec![list_session("ses_other", "别的会话", "/work/x", 100)]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/topic --adopt missing", "msg_topic_adopt").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("No session matching \"missing\""), "{text}");
    assert!(
        text.contains("may be outside the truncated list"),
        "the miss names the truncated read range: {text}"
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .all(|call| !matches!(call, PlatformCall::ReplyInThread { .. })),
        "no topic opens for a miss"
    );

    let dir2 = tempfile::tempdir().unwrap();
    let cfg2 = test_config(&dir2.path().join("sessions.json"));
    let mut backend2 = MockBackend::new(realistic_parts());
    backend2.given_sessions(vec![list_session("ses_other", "别的会话", "/work/x", 100)]);
    let (app2, platform2) = build_app(cfg2, backend2).await;
    send_command(&app2, "/topic --adopt missing", "msg_topic_adopt").await;
    let full_text = platform2.texts().await.join("\n");
    assert_eq!(
        full_text, "No session matching \"missing\"",
        "an untruncated miss keeps the existing reply"
    );
}

/// `/topic --adopt` rejects a child (sub-task) session.
#[tokio::test]
async fn topic_adopt_rejects_child_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![crate::backend::types::SessionListInfo {
        parent_id: Some("ses_parent".into()),
        ..list_session("ses_child09", "Child session - x", "/work/auth", 100)
    }]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/topic --adopt ses_child09", "msg_topic_adopt").await;

    let calls = platform.calls.lock().await.clone();
    let text = platform.texts().await.join("\n");
    assert!(text.contains("子任务"), "rejection mentions sub-task: {text}");
    assert!(
        calls
            .iter()
            .all(|c| !matches!(c, PlatformCall::ReplyInThread { .. })),
        "no topic created for a child session: {calls:?}"
    );
    assert!(app.sessions.lock().await.all_entries().is_empty());
}

/// `/topic --adopt` of a session mapped to another thread rejects with an
/// actionable note pointing at the text `--force`, unless `--force` is given.
#[tokio::test]
async fn topic_adopt_rejects_owned_session_without_force() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            session_id: "ses_owned".into(),
            directory: "/work/auth".into(),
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

    send_command(&app, "/topic --adopt ses_owned", "msg_topic_adopt").await;

    let calls = platform.calls.lock().await.clone();
    let text = platform.texts().await.join("\n");
    assert!(text.contains("隔壁群"), "rejection names the owning chat: {text}");
    assert!(
        text.contains("--force"),
        "rejection points at /topic --adopt ... --force: {text}"
    );
    assert!(
        calls
            .iter()
            .all(|c| !matches!(c, PlatformCall::ReplyInThread { .. })),
        "no topic created for an owned session: {calls:?}"
    );
}

/// `/topic --adopt ... --force` steals a session mapped to another thread:
/// the other thread becomes sessionless, the new topic owns it.
#[tokio::test]
async fn topic_adopt_force_steals_mapping() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            session_id: "ses_owned".into(),
            directory: "/work/auth".into(),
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

    send_command(&app, "/topic --adopt ses_owned --force", "msg_topic_adopt").await;

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&topic_key)
            .map(|e| e.session_id.as_str()),
        Some("ses_owned"),
        "new topic owns the stolen session"
    );
    let other_key = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    assert!(
        app.sessions.lock().await.get_active(&other_key).is_none(),
        "the old owner thread becomes sessionless"
    );
}

/// `/topic --adopt` (no arg) pops the session-picker card (the `/switch`
/// card), whose rows carry the "建话题接管" button.
#[tokio::test]
async fn topic_adopt_no_arg_sends_switch_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/topic --adopt", "msg_card").await;

    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("a session card is sent");
    let card_str = card.to_string();
    assert!(
        card_str.contains("建话题接管"),
        "card rows offer 建话题接管: {card_str}"
    );
    assert!(
        card_str.contains("ses_alpha01"),
        "card lists the session: {card_str}"
    );
    // The "建话题接管" row button carries the structured op payload.
    let values = platform.button_values().await;
    assert!(
        values
            .iter()
            .any(|v| v["op"] == "topic_adopt" && v["session_id"] == "ses_alpha01"),
        "the picker rows need a topic_adopt button: {values:?}"
    );
}

/// The switch card's "建话题接管" op opens a topic anchored on the card's own
/// message (`open_message_id`) and maps the session to the new topic key.
#[tokio::test]
async fn switch_card_topic_adopt_action_creates_topic() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_alpha01",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic_adopt should return a result");
    assert!(result.card.is_some(), "topic_adopt refreshes the card");
    assert!(
        result.toast.clone().unwrap_or_default().contains("话题"),
        "topic_adopt toasts: {:?}",
        result.toast
    );

    // The new topic (thread_id from the mock reply_in_thread) owns the session.
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("topic_adopt maps the session to the new topic");
    assert_eq!(entry.session_id, "ses_alpha01");
    assert_eq!(entry.directory, "/work/auth");
    assert_eq!(entry.topic_anchor.as_deref(), Some("msg_topic_reply"));
    // The lobby thread itself got no session.
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&lobby_key).is_none());
}

/// The switch card's "建话题接管" op on a session mapped to another thread
/// patches the card to the force-confirm card (强制建话题接管) instead of
/// dead-ending in a "go type /topic --adopt <ID> --force" Toast.
#[tokio::test]
async fn switch_card_topic_adopt_occupied_offers_force_confirm() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            session_id: "ses_owned".into(),
            directory: "/work/auth".into(),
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

    let value = serde_json::json!({
        "action": "switch",
        "op": "topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic_adopt should return a result");
    let card = result
        .card
        .clone()
        .expect("occupied topic_adopt returns the confirm card");
    let card_str = card.to_string();
    assert!(card_str.contains("强制建话题接管"), "force button: {card_str}");
    assert!(
        card_str.contains("force_topic_adopt"),
        "force op payload: {card_str}"
    );
    assert!(card_str.contains("隔壁群"), "owner named: {card_str}");
    assert!(
        result.toast.clone().unwrap_or_default().contains("占用"),
        "occupied session toasts: {:?}",
        result.toast
    );
    // The lobby thread got no session and no new topic was created for it.
    let lobby_key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&lobby_key).is_none());
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert!(
        app.sessions.lock().await.get_active(&topic_key).is_none(),
        "no new topic mapping for an owned session"
    );
}

/// Clicking 强制建话题接管 steals the mapping and opens the topic around the
/// stolen session (the card equivalent of `/topic --adopt <id> --force`).
#[tokio::test]
async fn switch_card_force_topic_adopt_steals_owned_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: other.clone(),
            session_id: "ses_owned".into(),
            directory: "/work/auth".into(),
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

    let value = serde_json::json!({
        "action": "switch",
        "op": "force_topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("force_topic_adopt should return a result");
    assert!(result.card.is_some(), "force_topic_adopt refreshes the card");
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&topic_key)
            .expect("the stolen session maps to the new topic")
            .session_id,
        "ses_owned"
    );
    assert!(
        app.sessions.lock().await.get_active(&other).is_none(),
        "the old owner becomes sessionless"
    );
}

/// A failed topic creation during a forced topic-adopt must NOT strand the
/// session: the steal is the mapping write itself, so when the platform
/// returns no thread_id the old owner keeps the session.
#[tokio::test]
async fn switch_card_force_topic_adopt_failure_keeps_old_owner() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let mut platform = RecordingPlatform::new();
    // No topic support: `reply_in_thread` returns no thread_id, so the topic
    // creation fails before any mapping write.
    platform.reply_in_thread_thread_id = None;
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: other.clone(),
            session_id: "ses_owned".into(),
            directory: "/work/auth".into(),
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

    let value = serde_json::json!({
        "action": "switch",
        "op": "force_topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("force_topic_adopt should return a result");
    assert!(
        result.toast.clone().unwrap_or_default().contains("创建话题失败"),
        "failure surfaces a toast: {:?}",
        result.toast
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&other)
            .expect("the old owner keeps the session when the topic cannot open")
            .session_id,
        "ses_owned"
    );
}

/// The switch card's "建话题接管" op fails gracefully when the card action
/// carries no `open_message_id` (the anchor needed to create the topic).
#[tokio::test]
async fn switch_card_topic_adopt_missing_open_message_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_alpha01",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic_adopt should return a result");
    assert_eq!(result.card, None, "no card refresh on failure");
    assert!(
        result
            .toast
            .clone()
            .unwrap_or_default()
            .contains("缺少卡片消息引用"),
        "missing open_message_id surfaces a hint: {:?}",
        result.toast
    );
    assert!(app.sessions.lock().await.all_entries().is_empty());
}

/// The switch card's "建话题接管" op is rejected inside a topic thread too
/// (ADR-0025 retrofit): the session card may legally open in a never-bound
/// topic, but its topic op must not nest — same rule as the text forms.
#[tokio::test]
async fn switch_card_topic_adopt_rejects_inside_topic() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "omt_t_1",
        "session_id": "ses_alpha01",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic_adopt should return a result");
    assert_eq!(result.card, None, "no card refresh on rejection");
    assert!(
        result.toast.clone().unwrap_or_default().contains("回主对话操作"),
        "nested topic_adopt is rejected with a Toast: {:?}",
        result.toast
    );
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert!(
        app.sessions.lock().await.get_active(&topic_key).is_none(),
        "no new topic mapping inside a topic"
    );
}

/// `/topic` with a nonexistent directory replies a clear error and creates
/// neither a topic nor a session (spec: validate before creating).
#[tokio::test]
async fn topic_command_rejects_nonexistent_directory() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    send_command(&app, "/topic /nonexistent/dir/xyz", "msg_topic").await;

    let calls = platform.calls.lock().await.clone();
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("目录不存在") && text.contains("/nonexistent/dir/xyz"),
        "/topic with a bad dir must reply a clear error: {text}"
    );
    // No topic was created and nothing was mapped.
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::ReplyInThread { .. })),
        "a topic must not be created for a bad directory: {calls:?}"
    );
    assert!(
        app.sessions.lock().await.all_entries().is_empty(),
        "no session mapping should be created: {:?}",
        app.sessions.lock().await.all_entries()
    );
}

#[tokio::test]
async fn fresh_topic_attach_adopts_with_in_topic_anchor() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "外部会话",
        "/work/ext",
        100,
    )]);
    let (app, platform) = build_app(cfg, backend).await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_fresh".into());

    send_command_in(
        &app,
        "/switch ses_foreign123abc",
        topic_key.clone(),
        "msg_topic_cmd",
        crate::config::ConversationKind::Topic,
    )
    .await;

    // ADR-0100: the in-topic adoption confirmation is ONE text line, sent
    // inside the topic, and its message id is the topic anchor so later
    // permission/question cards stay in-thread.
    let calls = platform.calls.lock().await.clone();
    let seed = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::ReplyInThread { message_id, text, .. } if message_id == "msg_topic_cmd" => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("confirmation line replied in-thread on the command: {calls:?}");
    assert!(
        seed.contains("已接管「外部会话」"),
        "the line names the takeover: {seed}"
    );
    assert_eq!(seed.lines().count(), 1, "one line: {seed}");

    // Adopted as the topic's single session, anchored to the confirmation line
    // (the mock's created topic-reply message id).
    let entry = app.sessions.lock().await.get_active(&topic_key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_foreign123abc");
    assert_eq!(entry.topic_anchor.as_deref(), Some("msg_topic_reply"));
}

/// ADR-0100: a failed in-topic confirmation is propagated, not swallowed. The
/// adoption stops before the mapping write, so a topic is never left mapped to
/// a session with no line and a `None` anchor (which would strand its later
/// permission/question cards at the chat top level).
#[tokio::test]
async fn a_failed_in_topic_confirmation_adopts_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "外部会话",
        "/work/ext",
        100,
    )]);
    let platform = RecordingPlatform::new();
    platform.fail_reply_in_thread(ALWAYS);
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_fresh".into());

    send_command_in(
        &app,
        "/switch ses_foreign123abc",
        topic_key.clone(),
        "msg_topic_cmd",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let store = app.sessions.lock().await;
    assert!(
        store.get_active(&topic_key).is_none(),
        "a failed confirmation must not persist the topic mapping"
    );
    assert!(
        store.thread_for_session("ses_foreign123abc").is_none(),
        "the session stays unmapped"
    );
    drop(store);
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .all(|c| !matches!(c, PlatformCall::ReplyText { .. } | PlatformCall::ReplyCard { .. })),
        "no line is posted when the in-topic one failed: {calls:?}"
    );
}

/// A forced `/topic --adopt` is all-or-nothing: a transient in-topic
/// confirmation failure leaves the previous owner's mapping (and waiting card)
/// intact — nothing is stolen before the topic exists — and a retry succeeds,
/// collecting the old owner's card then.
#[tokio::test]
async fn a_failed_forced_topic_adoption_keeps_the_old_owner() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "外部会话",
        "/work/ext",
        100,
    )]);
    let platform = RecordingPlatform::new();
    platform.fail_reply_in_thread(1);
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());

    let old_key = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_mapped_waiting(&app, &old_key, "ses_foreign123abc").await;
    let new_topic = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());

    send_command(&app, "/topic --adopt ses_foreign123abc --force", "msg_topic_cmd").await;

    {
        let store = app.sessions.lock().await;
        assert_eq!(
            store
                .get_active(&old_key)
                .expect("the old owner keeps the mapping")
                .session_id,
            "ses_foreign123abc"
        );
        assert!(
            store.get_active(&new_topic).is_none(),
            "the failed force adoption writes no new entry"
        );
    }
    assert!(
        patches_to(&platform, "om_waiting").await.is_empty(),
        "the old owner's waiting card is not collected: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&app.cards_handle(), "ses_foreign123abc").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the old owner's card keeps waiting"
    );

    // The transient failure is gone: the retry adopts into the topic it opens.
    send_command(
        &app,
        "/topic --adopt ses_foreign123abc --force",
        "msg_topic_cmd_2",
    )
    .await;
    let store = app.sessions.lock().await;
    assert_eq!(
        store.get_active(&new_topic).expect("the retry adopts").session_id,
        "ses_foreign123abc"
    );
    assert!(
        store.get_active(&old_key).is_none(),
        "the retry steals the mapping"
    );
    assert_eq!(
        store.get_active(&new_topic).unwrap().topic_anchor.as_deref(),
        Some("msg_topic_reply"),
        "the retry's line is the topic anchor"
    );
    drop(store);

    // The successful steal collects the old owner's waiting card (ADR-0059).
    let patches = patches_to(&platform, "om_waiting").await;
    assert_eq!(
        patches.len(),
        1,
        "the successful steal collects the old owner's wait: {patches:?}"
    );
    assert!(
        card_header(&patches[0]).contains("已切换会话"),
        "the collect names the switch: {}",
        patches[0]
    );
}

/// Seed a mapped session with a waiting card, the state a `--force` steal
/// displaces.
async fn seed_mapped_waiting(app: &Arc<App>, key: &crate::config::ThreadKey, session_id: &str) {
    seed_entry(
        app,
        crate::config::SessionEntry::new(key.clone(), session_id, "/work/ext"),
    )
    .await;
    let cards = app.cards_handle();
    crate::bridge::turn::Turn::seed_card(&cards, session_id, Some("om_waiting")).await;
    crate::bridge::turn::Turn::set_card_state(&cards, session_id, crate::feishu::card::CardState::Waiting)
        .await;
}

/// The failure notice an adoption posts after its confirmation line, if any.
async fn adoption_failure_notice(platform: &RecordingPlatform) -> Option<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyText { text, .. } if text.contains("接管失败") => Some(text.clone()),
            _ => None,
        })
}

/// A forced adoption whose atomic activation cannot be persisted changes
/// nothing: the old owner keeps its mapping and pending, its waiting card is
/// neither stamped nor repainted, the target keeps its pending, the topic maps
/// nothing, and the chat is told the takeover failed.
#[tokio::test]
async fn a_forced_adoption_whose_activation_cannot_persist_keeps_the_old_owner_and_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "外部会话",
        "/work/ext",
        100,
    )]);
    let (app, platform) = build_app(cfg, backend).await;

    let old_key = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_mapped_waiting(&app, &old_key, "ses_foreign123abc").await;
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_fresh".into());
    let mut pending = crate::bridge::session::PendingEntry::new(topic_key.clone(), "/work/ext");
    pending.topic_root = Some("om_root".into());
    seed_pending(&app, pending).await;
    let writes_before = app.sessions.lock().await.writes();

    // The activation is ONE atomic write (it is also the steal), and it fails.
    app.sessions.lock().await.fail_writes_after(0);
    send_command_in(
        &app,
        "/switch ses_foreign123abc --force",
        topic_key.clone(),
        "msg_steal",
        crate::config::ConversationKind::Topic,
    )
    .await;

    {
        let store = app.sessions.lock().await;
        assert_eq!(
            store
                .entry_for_session("ses_foreign123abc")
                .map(|entry| entry.thread_key.clone()),
            Some(old_key.clone()),
            "a refused activation leaves the old owner's mapping in place"
        );
        assert!(
            store.list_thread(&topic_key).is_empty(),
            "the failed adoption maps nothing to the new topic"
        );
        let pending = store
            .pending_for(&topic_key)
            .expect("the refused activation does not consume the target pending");
        assert_eq!(
            pending.topic_root.as_deref(),
            Some("om_root"),
            "the pending keeps its cover root for the retry"
        );
        assert_eq!(
            store.writes(),
            writes_before,
            "the refused activation persisted nothing"
        );
    }
    assert!(
        patches_to(&platform, "om_waiting").await.is_empty(),
        "the old owner's waiting card is not collected or repainted: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&app.cards_handle(), "ses_foreign123abc").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the refused adoption leaves the waiting card waiting"
    );
    let notice = adoption_failure_notice(&platform)
        .await
        .expect("the chat is told the takeover failed");
    assert!(
        notice.contains("原映射保持不变"),
        "the notice promises the unchanged mapping the store guarantees: {notice}"
    );
}

/// A non-force adoption over an active session whose Waiting card must survive
/// a refused activation: the mapping stays with the displaced session and its
/// card keeps waiting (no `SwitchedAway` stamp, no repaint).
#[tokio::test]
async fn an_adoption_whose_activation_cannot_persist_keeps_the_displaced_card_waiting() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_free123abc",
        "自由会话",
        "/work/free",
        100,
    )]);
    let (app, platform) = build_app(cfg, backend).await;

    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_mapped_waiting(&app, &key, "ses_active01").await;
    let writes_before = app.sessions.lock().await.writes();

    // No steal: the activation is the next store write and it fails.
    app.sessions.lock().await.fail_writes_after(0);
    send_command(&app, "/switch ses_free123abc", "msg_adopt").await;

    {
        let store = app.sessions.lock().await;
        assert!(
            store.entry_for_session("ses_free123abc").is_none(),
            "the refused activation maps nothing"
        );
        assert_eq!(
            store.get_active(&key).map(|entry| entry.session_id.as_str()),
            Some("ses_active01"),
            "the displaced session stays active"
        );
        assert_eq!(
            store.writes(),
            writes_before,
            "the refused activation persisted nothing"
        );
    }
    assert!(
        patches_to(&platform, "om_waiting").await.is_empty(),
        "the displaced waiting card is not collected or repainted: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&app.cards_handle(), "ses_active01").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the displaced card keeps waiting"
    );
    let notice = adoption_failure_notice(&platform)
        .await
        .expect("the chat is told the adoption failed");
    assert!(
        notice.contains("原映射保持不变"),
        "nothing changed, and the notice says so: {notice}"
    );
}

/// ADR-0023: a plain message in a cola-created topic carries `parent_id`
/// pointing at the topic's own creation messages — the thread root (the
/// user's `/topic` command) or the seed card (`topic_anchor`). Neither must
/// be injected as Quoted Context: both are boilerplate, and injecting them
/// pollutes every prompt in the topic.
#[tokio::test]
async fn topic_plain_reply_skips_own_root_and_seed_injection() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let platform = RecordingPlatform::new();
    for (id, text) in [
        ("om_root_cmd", "📌 已创建会话 `api-refactor`"),
        ("om_seed", "📌 已创建会话 `api-refactor`\n请在本话题内回复"),
    ] {
        platform.quoted_messages.lock().unwrap().insert(
            id.into(),
            crate::feishu::client::FeishuMessage {
                msg_type: "text".into(),
                content: format!(r#"{{"text":"{text}"}}"#),
                mentions: vec![],
                items: vec![],
            },
        );
    }
    let app = Arc::new(App::new(cfg, Arc::new(backend), Arc::new(platform)).unwrap());
    // The cola-created topic already owns a session; its creation messages
    // are the thread root (the `/topic` command) and the seed card.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into()),
            session_id: "ses_topic".into(),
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

    for (i, pid) in ["om_root_cmd", "om_seed"].into_iter().enumerate() {
        prompt_calls.lock().await.clear();
        app.handle_message(crate::bridge::IncomingMessage {
            message_id: format!("msg_{pid}"),
            chat_id: "chat_1".into(),
            chat_type: "group".into(),
            thread_id: Some("omt_t_1".into()),
            parent_id: Some(pid.into()),
            view: None,
            text: "普通回复".into(),
            images: vec![],
            files: vec![],
            omitted: vec![],
            requester_open_id: Some(TEST_HOST.into()),
        })
        .await;
        assert_eq!(
            *prompt_calls.lock().await,
            vec![if i == 0 {
                with_platform_context("普通回复")
            } else {
                "普通回复".to_string()
            }],
            "parent {pid} is the topic's own creation message — must not be injected"
        );
    }
}

/// ADR-0023 amendment (#997): a bound topic may `/switch forget` itself now,
/// and `unmap_thread` removes the entry that carried `topic_root`/`topic_anchor`.
/// The guard loses its evidence, so the topic falls back to the
/// "manually-created topic" behaviour this ADR already describes: the thread
/// root injects like any other quoted parent. Pinned so the degradation stays a
/// decision rather than an accident.
#[tokio::test]
async fn forget_drops_the_topic_anchors_so_the_root_injects_again() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    // The id the mock's `create_session` returns: the plain reply after the
    // unbind must materialise this session, never reuse the forgotten one.
    let fresh_session = backend.session_id.clone();
    let platform = RecordingPlatform::new();
    platform.quoted_messages.lock().unwrap().insert(
        "om_root_cmd".into(),
        crate::feishu::client::FeishuMessage {
            msg_type: "text".into(),
            content: r#"{"text":"📌 已创建会话 `api-refactor`"}"#.into(),
            mentions: vec![],
            items: vec![],
        },
    );
    let app = Arc::new(App::new(cfg, Arc::new(backend), Arc::new(platform)).unwrap());
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: topic_key.clone(),
            session_id: "ses_topic".into(),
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
    send_command_in(
        &app,
        "/switch forget",
        topic_key.clone(),
        "msg_forget",
        crate::config::ConversationKind::Topic,
    )
    .await;

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_after_forget".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: Some("om_root_cmd".into()),
        view: None,
        text: "普通回复".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    assert_eq!(
        *prompt_calls.lock().await,
        vec![with_platform_context(
            "[引用消息]:\n📌 已创建会话 `api-refactor`\n\n普通回复"
        )],
        "after an unbind the anchors are gone, so the root injects (ADR-0023 amendment)"
    );
    let active = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .map(|e| e.session_id.clone());
    assert_eq!(
        active.as_deref(),
        Some(fresh_session.as_str()),
        "the reply must land on a freshly created session, not the forgotten one"
    );
}

/// ADR-0023: a genuine quote of a real message inside a topic still injects
/// — only the topic's own creation messages are excluded.
#[tokio::test]
async fn topic_explicit_quote_of_real_message_still_injects() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let platform = RecordingPlatform::new();
    platform.quoted_messages.lock().unwrap().insert(
        "om_real_quote".into(),
        crate::feishu::client::FeishuMessage {
            msg_type: "text".into(),
            content: r#"{"text":"真正的上下文"}"#.into(),
            mentions: vec![],
            items: vec![],
        },
    );
    let app = Arc::new(App::new(cfg, Arc::new(backend), Arc::new(platform)).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into()),
            session_id: "ses_topic".into(),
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

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_q".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: Some("om_real_quote".into()),
        view: None,
        text: "继续".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    assert_eq!(
        *prompt_calls.lock().await,
        vec![with_platform_context("[引用消息]:\n真正的上下文\n\n继续")]
    );
}

/// ADR-0023: a manually-created topic has neither `topic_root` nor
/// `topic_anchor`, so the guard is silent and the user's own subject
/// message (the topic's root) still injects — it is context, not
/// boilerplate.
#[tokio::test]
async fn manual_topic_plain_reply_injects_user_root() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let platform = RecordingPlatform::new();
    platform.quoted_messages.lock().unwrap().insert(
        "om_user_root".into(),
        crate::feishu::client::FeishuMessage {
            msg_type: "text".into(),
            content: r#"{"text":"用户的主题消息"}"#.into(),
            mentions: vec![],
            items: vec![],
        },
    );
    let app = Arc::new(App::new(cfg, Arc::new(backend), Arc::new(platform)).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into()),
            session_id: "ses_topic".into(),
            directory: fixture_dir("work/topic"),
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

    app.handle_message(crate::bridge::IncomingMessage {
        message_id: "msg_manual".into(),
        chat_id: "chat_1".into(),
        chat_type: "group".into(),
        thread_id: Some("omt_t_1".into()),
        parent_id: Some("om_user_root".into()),
        view: None,
        text: "继续".into(),
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(TEST_HOST.into()),
    })
    .await;

    assert_eq!(
        *prompt_calls.lock().await,
        vec![with_platform_context("[引用消息]:\n用户的主题消息\n\n继续")]
    );
}

/// ADR-0041: the switch card's row-adopt op inside a pending topic re-points
/// the topic in place — the card path of `/switch <id>` — carrying the topic
/// root onto the adopted entry and completing the cover.
#[tokio::test]
async fn switch_card_adopt_inside_pending_topic_repoints_in_place() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_topic");
    backend.given_sessions(vec![list_session("ses_old", "旧会话", "/work/proj", 100)]);
    backend.with_session_title("ses_old", "旧会话");
    let (app, platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = proj.path().to_string_lossy().to_string();

    send_command(&app, &format!("/topic {}", proj_dir), "msg_topic").await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "omt_created_topic",
        "session_id": "ses_old",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("card adopt should return a result");
    assert!(result.card.is_some(), "the snapshot patches the card");

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let store = app.sessions.lock().await;
    assert!(
        store.pending_for(&topic_key).is_none(),
        "the card adopt drops the pending"
    );
    let entry = store
        .get_active(&topic_key)
        .expect("the topic now owns the session");
    assert_eq!(entry.session_id, "ses_old");
    assert_eq!(
        entry.topic_root.as_deref(),
        Some("msg_sent"),
        "the topic root survives the card re-point"
    );
    drop(store);

    let calls = platform.calls.lock().await.clone();
    let patched = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_sent" => {
                Some(card.to_string())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        !patched.is_empty(),
        "the cover must be completed on the card re-point, got {calls:?}"
    );
    assert!(
        patched.last().unwrap().contains("旧会话"),
        "the cover shows the adopted session: {:?}",
        patched.last()
    );
}

/// #450: a Pending topic opened in a linked worktree marks the cover with the
/// same 🌲 the Turn Footer uses (#433), so the chat-list entry says "worktree"
/// before the user opens it.
#[tokio::test]
async fn a_topic_cover_marks_a_linked_worktree() {
    let _wd = test_work_dir();
    let sessions = tempfile::tempdir().unwrap();
    let repo = git_repo();
    git_in(
        repo.path(),
        &["worktree", "add", "-b", "wt/cover", ".worktrees/cover"],
    );
    let checkout = crate::paths::canonical_or_plain(&repo.path().join(".worktrees/cover"));
    let cfg = test_config(&sessions.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let (app, platform) = build_app(cfg, backend).await;

    send_command(
        &app,
        &format!("/topic {}", checkout.to_string_lossy()),
        "msg_topic_worktree",
    )
    .await;

    let cover = platform
        .sent_cards()
        .await
        .into_iter()
        .next()
        .map(|card| card.to_string())
        .expect("a cover card is sent to the chat");
    assert!(
        cover.contains("🌲"),
        "the cover marks the linked checkout: {cover}"
    );
    assert!(
        cover.contains("`cover` 🌲"),
        "the marker follows the checkout name, as on the Turn Footer: {cover}"
    );
}

// ---------------------------------------------------------------------------
// #1122 — the switch card's 建话题接管 / 强制建话题接管 clicks behind the
// CardAction seam: their payload keys and exact results, including the
// force-confirm hop, pinned before the body leaves `handler.rs`.
// ---------------------------------------------------------------------------

/// A `/switch` row's 建话题接管 carries the row payload plus the card's own
/// message reference, and the force hop carries the same keys with
/// `force_topic_adopt`; both answer the refreshed list and the exact toast.
#[tokio::test]
async fn the_switch_topic_adopt_clicks_pin_their_payload_keys_and_exact_results() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_free", "空闲会话", "/work/free", 200),
        list_session("ses_owned", "被占用", "/work/owned", 300),
    ]);
    let mut platform = RecordingPlatform::new();
    platform.chat_names.insert("oc_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_other".into(), "oc_other".into()),
            "ses_owned",
            "/work/owned",
        ),
    )
    .await;

    send_command(&app, "/switch", "msg_switch").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch card replies");
    let mut topic_payload = click_value(&card, "topic_adopt", Some("ses_free"));
    assert_eq!(
        value_keys(&topic_payload),
        [
            "action",
            "chat_id",
            "keyword",
            "op",
            "page",
            "scope",
            "session_id",
            "thread_id"
        ],
        "the 建话题接管 row carries exactly these keys: {topic_payload}"
    );
    assert_eq!(topic_payload["action"], "switch");
    assert_eq!(topic_payload["op"], "topic_adopt");
    topic_payload["open_message_id"] = serde_json::json!("om_switch_card");

    let adopted = app.host_action(topic_payload).await.expect("topic_adopt answers");
    assert!(
        card_text(&adopted.card.expect("topic_adopt refreshes the list")).contains("会话管理"),
        "the list is refreshed"
    );
    assert_eq!(adopted.toast.as_deref(), Some("已建话题接管"));
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&topic_key)
            .map(|entry| entry.session_id.clone()),
        Some("ses_free".to_string()),
        "the session is mapped to the new topic"
    );

    // The occupied row hops to the force-confirm card; pin its two payloads.
    let mut occupied = click_value(&card, "topic_adopt", Some("ses_owned"));
    occupied["open_message_id"] = serde_json::json!("om_switch_card");
    let force_card = app
        .host_action(occupied)
        .await
        .expect("the occupied topic_adopt answers")
        .card
        .expect("the force-confirm card");
    let force = click_value(&force_card, "force_topic_adopt", Some("ses_owned"));
    assert_eq!(
        value_keys(&force),
        [
            "action",
            "chat_id",
            "keyword",
            "op",
            "page",
            "scope",
            "session_id",
            "thread_id"
        ],
        "强制建话题接管 carries exactly these keys: {force}"
    );
    assert_eq!(force["op"], "force_topic_adopt");
    assert_eq!(
        value_keys(&click_value(&force_card, "back", None)),
        ["action", "chat_id", "keyword", "op", "page", "scope", "thread_id"]
    );

    let mut force = force;
    force["open_message_id"] = serde_json::json!("om_switch_card");
    let forced = app.host_action(force).await.expect("force_topic_adopt answers");
    assert!(forced.card.is_some(), "force_topic_adopt refreshes the list");
    assert_eq!(forced.toast.as_deref(), Some("已建话题接管"));
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&topic_key)
            .map(|entry| entry.session_id.clone()),
        Some("ses_owned".to_string()),
        "the steal maps the occupied session to the new topic"
    );
}

/// #1436: exact-id `/topic --adopt` resolves through the single-session read
/// even when the full list is truncated and omits the target.
#[tokio::test]
async fn topic_adopt_exact_id_resolves_outside_truncated_list_via_single_read() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_truncated_sessions(vec![list_session("ses_other", "其他会话", "/work/other", 100)]);
    backend.given_session_info(list_session("ses_old", "旧会话", "/work/old", 50));
    backend.requiring_session_info_directory("ses_old", "/work/old");
    let info_calls = backend.session_info_calls.clone();
    let list_calls = backend.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let old_owner = crate::config::ThreadKey::new("chat_old".into(), "chat_old".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(old_owner.clone(), "ses_old", "/work/old"),
    )
    .await;

    send_command(&app, "/topic --adopt ses_old --force", "msg_topic_adopt").await;

    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("the exact-id adoption opens the topic around the session");
    assert_eq!(entry.session_id, "ses_old");
    assert_eq!(entry.directory, "/work/old");
    assert!(
        app.sessions.lock().await.get_active(&old_owner).is_none(),
        "the forced topic adoption steals the old mapping"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the exact-id topic adoption does not depend on the session list"
    );
    assert!(
        info_calls.lock().await.iter().any(|id| id == "ses_old"),
        "the single-session read resolved the id"
    );
}
