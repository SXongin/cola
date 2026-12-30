use crate::backend::{Backend, FinishReason, MessageRole, Part, SessionTranscript, StepFinish};
use crate::bridge::test_support::*;

/// Repeated session-list reads through the `/switch` card within the 30 s
/// TTL must not re-hit the server; an external rename is only visible after
/// invalidation/expiry.
#[tokio::test]
async fn switch_card_is_cached_within_ttl_and_invalidated_on_rename() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "标题 A", "/work/a", 100)]);
    let calls_counter = backend.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_alpha01".into(),
            directory: "/work/a".into(),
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

    // Two `/switch` cards in a row → one server fetch.
    send_command_in(
        &app,
        "/switch",
        key.clone(),
        "m1",
        crate::config::ConversationKind::P2p,
    )
    .await;
    send_command_in(
        &app,
        "/switch",
        key.clone(),
        "m2",
        crate::config::ConversationKind::P2p,
    )
    .await;
    assert_eq!(calls_counter.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A rename invalidates the cache → the next card refetches.
    send_command_in(
        &app,
        "/name 新名字",
        key.clone(),
        "m3",
        crate::config::ConversationKind::P2p,
    )
    .await;
    send_command_in(&app, "/switch", key, "m4", crate::config::ConversationKind::P2p).await;
    assert_eq!(calls_counter.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// The retired text list gets no dedicated reply: `/switch list` is an
/// ordinary keyword query, so it takes the normal no-match path — the switch
/// card, pre-filtered by the keyword — never a list-shaped text response.
#[tokio::test]
async fn switch_list_is_an_ordinary_keyword_with_no_dedicated_reply() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch list", "msg_list").await;

    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("no match opens the switch card");
    let text = card_text(&card);
    assert!(text.contains("会话管理"), "the switch card is the reply: {text}");
    assert!(
        text.contains("无匹配会话"),
        "the card carries the ordinary empty result: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"list\""),
        "the card is pre-filtered by the keyword: {card}"
    );
    let replies = platform.texts().await;
    assert!(replies.is_empty(), "no dedicated text reply: {replies:?}");
}

/// Issue #1392: on a truncated list a `/switch <keyword>` miss and the
/// `/switch <query> --force` attach miss say the list was truncated and the
/// target may lie outside it, never that it does not exist. Untruncated lists
/// keep the existing replies.
#[tokio::test]
async fn truncated_list_misses_do_not_claim_the_session_is_absent() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_truncated_sessions(vec![list_session("ses_a", "A", "/work/a", 100)]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch missing", "m_switch").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the truncated miss opens the switch card");
    let text = card_text(&card);
    assert!(
        text.contains(crate::feishu::card::list_notice::TRUNCATED_LIST_NOTICE),
        "the card carries the truncation notice: {text}"
    );
    assert!(
        text.contains("may be outside the truncated list"),
        "the miss says the target may lie outside the read range: {text}"
    );

    send_command(&app, "/switch missing --force", "m_attach").await;
    let texts = platform.texts().await;
    let attach = texts.last().expect("the attach miss replies with text");
    assert!(attach.contains("No session matching \"missing\""), "{attach}");
    assert!(
        attach.contains("may be outside the truncated list"),
        "the attach miss names the truncated list: {attach}"
    );

    let dir2 = tempfile::tempdir().unwrap();
    let cfg2 = test_config(&dir2.path().join("sessions.json"));
    let mut backend2 = MockBackend::new(realistic_parts());
    backend2.given_sessions(vec![list_session("ses_a", "A", "/work/a", 100)]);
    let (app2, platform2) = build_app(cfg2, backend2).await;
    send_command(&app2, "/switch missing", "m_switch").await;
    let full_card = platform2
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the untruncated miss opens the switch card");
    let full_text = card_text(&full_card);
    assert!(
        full_text.contains("无匹配会话")
            && !full_text.contains("may be outside the truncated list")
            && !full_text.contains(crate::feishu::card::list_notice::TRUNCATED_LIST_NOTICE),
        "an untruncated miss keeps the ordinary empty result: {full_text}"
    );
    send_command(&app2, "/switch missing --force", "m_attach").await;
    let full_texts = platform2.texts().await;
    assert_eq!(
        full_texts.last().map(String::as_str),
        Some("No session matching \"missing\""),
        "an untruncated attach miss keeps the existing reply"
    );
}

#[tokio::test]
async fn attach_adopts_foreign_session_by_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "OpenChamber 里的任务",
        "/work/foreign",
        100,
    )]);
    let (app, _platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch ses_foreign123abc", "msg_attach").await;

    // The thread now maps to the foreign session with its directory.
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let entry = app.sessions.lock().await.get_active(&key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_foreign123abc");
    assert_eq!(entry.directory, "/work/foreign");
}

#[tokio::test]
async fn attach_rejects_session_owned_by_another_thread_without_force() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "OpenChamber 里的任务",
        "/work/foreign",
        100,
    )]);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    // Another thread already owns the session.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            session_id: "ses_foreign123abc".into(),
            directory: "/work/foreign".into(),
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

    send_command(&app, "/switch ses_foreign123abc", "msg_attach").await;

    // Rejected: the current thread still has no session.
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&key).is_none());
    let text = platform.texts().await.join("\n");
    assert!(text.contains("隔壁群"), "rejection names the owning chat: {text}");
    assert!(text.contains("--force"), "rejection points at --force: {text}");
}

#[tokio::test]
async fn attach_force_steals_mapping_from_other_thread() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "OpenChamber 里的任务",
        "/work/foreign",
        100,
    )]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            session_id: "ses_foreign123abc".into(),
            directory: "/work/foreign".into(),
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

    send_command(&app, "/switch ses_foreign123abc --force", "msg_attach").await;

    // Stolen: current thread owns it, other thread is sessionless.
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_foreign123abc"
    );
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    assert!(app.sessions.lock().await.get_active(&other).is_none());
}

#[tokio::test]
async fn forget_unmaps_thread_keeping_server_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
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

    send_command(&app, "/switch forget", "msg_forget").await;

    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&key).is_none());
}

#[tokio::test]
async fn switch_adopts_unique_foreign_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_alpha01",
        "唯一外部标题",
        "/work/ext",
        100,
    )]);
    let (app, _platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch 唯一外部标题", "msg_switch").await;

    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let entry = app.sessions.lock().await.get_active(&key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_alpha01");
    assert_eq!(entry.directory, "/work/ext");
}

/// ADR-0100: a lobby text adopt confirms in EXACTLY ONE text line carrying the
/// status summary — it posts NO card, so a Session keeps its one Session Card
/// for `/card`. The line is a single line even when the chip would render a
/// follow hint on a card.
#[tokio::test]
async fn switch_lobby_adopt_confirms_in_one_text_line() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_alpha01",
        "唯一外部标题",
        "/work/ext",
        100,
    )]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch 唯一外部标题", "msg_switch").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "an adoption posts no card: {calls:?}"
    );
    let texts: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts.len(), 1, "exactly one text confirmation: {calls:?}");
    let line = &texts[0];
    assert!(
        line.contains("已接管「唯一外部标题」"),
        "the line names the takeover and title: {line}"
    );
    assert!(
        line.contains(crate::feishu::card::session::IDLE_CHIP),
        "the line carries the status summary: {line}"
    );
    assert_eq!(line.lines().count(), 1, "the confirmation is ONE line: {line}");
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let entry = app.sessions.lock().await.get_active(&key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_alpha01");
    assert_eq!(entry.topic_anchor, None, "lobby adopts carry no topic anchor");
}

/// ADR-0100: a re-`/switch` to an already-mapped Session with nothing to
/// report still answers ONE text line carrying the status summary — the
/// suppression predicate and its card are gone, but the takeover never goes
/// silent.
#[tokio::test]
async fn switch_reeswitch_with_nothing_to_report_answers_one_line() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    // Idle, no pending, newest user message cola-authored — the read has no
    // content to report beyond its status.
    backend.cola_message("ses_own1", "上次的问题");
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "a re-switch posts no card: {calls:?}"
    );
    let texts = platform.texts().await;
    assert_eq!(texts.len(), 1, "exactly one line: {texts:?}");
    assert!(
        texts[0].contains("已切换「本项目会话」")
            && texts[0].contains(crate::feishu::card::session::IDLE_CHIP),
        "the line names the switch and its status: {texts:?}"
    );
    assert_eq!(texts[0].lines().count(), 1, "one line only: {:?}", texts[0]);
}

/// ADR-0100: a re-switch whose newest user message is EXTERNAL still confirms
/// in ONE text line and posts NO card — the external message is no longer
/// surfaced by the takeover (a Session Card read is how you see it).
#[tokio::test]
async fn switch_reeswitch_does_not_post_a_card_for_external_newness() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    backend.external_message_for("ses_own1", "OpenChamber 里的问题");
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "no snapshot card on a re-switch: {calls:?}"
    );
    let texts = platform.texts().await;
    assert_eq!(texts.len(), 1, "one line: {texts:?}");
    assert!(
        texts[0].contains("已切换「本项目会话」"),
        "re-switch verb: {texts:?}"
    );
    assert_eq!(texts[0].lines().count(), 1, "one line only: {:?}", texts[0]);
}

/// ADR-0100: the one-line confirmation carries the 运行中 status (and only the
/// chip — the card's follow hint does not fit a single line). No card.
#[tokio::test]
async fn switch_reeswitch_line_carries_the_busy_status() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_own1", Some(crate::backend::types::SessionStatus::Busy));
    // Cola-authored newest alone is NOT enough to hide the run state.
    backend.cola_message("ses_own1", "上次的问题");
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "no card: {calls:?}"
    );
    let texts = platform.texts().await;
    let line = texts.first().expect("the re-switch answers a line");
    assert!(
        line.contains(crate::feishu::card::session::BUSY_CHIP),
        "busy status: {line}"
    );
    assert!(
        !line.contains(crate::feishu::card::session::FOLLOW_HINT),
        "the card-only follow hint stays off the one-line form: {line}"
    );
}

/// ADR-0100: the one-line confirmation carries the 需要重试 status.
#[tokio::test]
async fn switch_reeswitch_line_carries_the_retry_status() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_own1", Some(crate::backend::types::SessionStatus::Retry));
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let texts = platform.texts().await;
    let line = texts.first().expect("the re-switch answers a line");
    assert!(
        line.contains(crate::feishu::card::session::RETRY_CHIP),
        "retry status: {line}"
    );
    assert_eq!(line.lines().count(), 1, "one line only: {line}");
}

/// ADR-0100: a Session in a Waiting turn (server-idle with a live Background
/// Task, ADR-0059) confirms with 等待后台任务 on the one line — the card's
/// follow hint is a second line and stays off this form.
#[tokio::test]
async fn switch_reeswitch_line_carries_the_background_wait() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_transcript(
        "ses_own1",
        vec![
            SessionTranscript::new(vec![
                typed_message(
                    "msg_u1",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("跑一下 CI")],
                ),
                typed_message(
                    "msg_a1",
                    MessageRole::Assistant,
                    Some(2_000),
                    vec![Part::StepFinish(StepFinish {
                        reason: FinishReason::Stop,
                    })],
                ),
            ])
            .with_executions(vec![execution(2_500)])
            .with_background_tasks(vec![background_shell(2_100)]),
        ],
    );
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let texts = platform.texts().await;
    let line = texts.first().expect("the re-switch answers a line");
    assert!(
        line.contains(crate::feishu::card::session::WAITING_BACKGROUND_CHIP),
        "the wait is named: {line}"
    );
    assert!(
        !line.contains(crate::feishu::card::session::FOLLOW_HINT),
        "the card-only follow hint stays off the one-line form: {line}"
    );
    assert_eq!(line.lines().count(), 1, "one line only: {line}");
}
/// ADR-0100: an adopt-time pending request makes the line say 等待你的确认
/// (the Host's action outranks the run state) — and the adoption posts no
/// card; the request keeps its own card through the ordinary sweep.
#[tokio::test]
async fn switch_reeswitch_line_carries_the_pending_status() {
    let _wd = test_work_dir();
    let mut backend = MockBackend::new(realistic_parts());
    backend.cola_message("ses_own1", "上次的问题");
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "req_own".into(),
        session_id: Some("ses_own1".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, platform, _dir) = build_reeswitch_app(backend).await;

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| matches!(c, PlatformCall::ReplyCard { .. })),
        "no card on a pending re-switch: {calls:?}"
    );
    let texts = platform.texts().await;
    let line = texts.first().expect("the re-switch answers a line");
    assert!(
        line.contains(crate::feishu::card::session::WAITING_CHIP),
        "waiting status: {line}"
    );
    assert_eq!(line.lines().count(), 1, "one line only: {line}");
}

/// ADR-0100: a pending already hosted by a standalone card still makes the
/// one-line confirmation say 等待你的确认 — accurate, with no elsewhere pointer
/// (「见原卡片」 is a card-only nuance and the claim registry is retiring), and
/// the adoption posts no card, so the block is never duplicated.
#[tokio::test]
async fn switch_reeswitch_line_reports_a_pending_already_on_its_own_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // Busy proves the pending outranks the server run state.
    backend.with_session_status("ses_own1", Some(crate::backend::types::SessionStatus::Busy));
    backend.cola_message("ses_own1", "上次的问题");
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "req_own".into(),
        session_id: Some("ses_own1".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_own1".into(),
            directory: "/work/cola".into(),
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

    // The request is already on its standalone card (same-directory polling)
    // when the re-switch happens.
    let mut seen = std::collections::HashSet::new();
    app.permission.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        app.permission.sent_cards.lock().await.contains_key("req_own"),
        "precondition: the permission has a standalone card"
    );
    let cards_before = platform.replied_cards().await.len();

    send_command(&app, "/switch 本项目", "msg_switch").await;

    let texts = platform.texts().await;
    let line = texts.first().expect("the re-switch answers a line");
    assert!(
        line.contains(crate::feishu::card::session::WAITING_CHIP),
        "the Host's pending outranks the run state: {line}"
    );
    assert!(
        !line.contains(crate::feishu::card::session::BUSY_CHIP),
        "the server run state is not shown: {line}"
    );
    assert!(
        !line.contains(crate::feishu::card::session::FOLLOW_HINT),
        "no card-only hint on the line: {line}"
    );
    assert_eq!(
        platform.replied_cards().await.len(),
        cards_before,
        "the adoption posts no card and does not duplicate the surfaced block"
    );
}

#[tokio::test]
async fn switch_ambiguous_global_match_lists_candidates() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_alpha01", "任务 A", "/work/a", 100),
        list_session("ses_beta02", "任务 B", "/work/b", 200),
    ]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch 任务", "msg_switch").await;

    // Ambiguous → no adoption, candidates listed.
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&key).is_none());
    let text = platform.texts().await.join("\n");
    assert!(text.contains("/switch"), "points at /switch: {text}");
}

#[tokio::test]
async fn switch_prefers_threads_own_sessions() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_own1", "本项目会话", "/work/cola", 500),
        list_session("ses_foreign", "本项目会话", "/other/place", 100),
    ]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_own1".into(),
            directory: "/work/cola".into(),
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
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_other_own".into(),
            directory: "/work/other".into(),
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

    send_command(&app, "/switch 本项目", "msg_switch").await;

    // The thread's own session wins (mapping unchanged, just active).
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_own1"
    );
}

/// `/switch` (no args) sends the interactive session card: a search form,
/// one row per session with a switch/adopt button, and a "＋new" footer.
#[tokio::test]
async fn switch_no_arg_sends_session_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_alpha01", "重写登录", "/work/auth", 100),
        list_session("ses_beta02", "修 bug", "/work/cola", 300),
    ]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch", "msg_switch_card").await;

    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("a switch card should be sent");
    let text = card.to_string();
    assert!(text.contains("会话管理"), "header: {text}");
    assert!(text.contains("重写登录"), "session row: {text}");
    assert!(text.contains("修 bug"), "session row: {text}");
    assert!(text.contains("接管"), "adopt button: {text}");
    assert!(text.contains("＋ 新建会话"), "new button: {text}");
    assert!(text.contains("switch_search"), "search form: {text}");
    // The row buttons carry the structured payload (C4 query helper): each
    // listed session has an adopt button.
    let values = platform.button_values().await;
    for id in ["ses_alpha01", "ses_beta02"] {
        assert!(
            values.iter().any(|v| v["session_id"] == id && v["op"] == "adopt"),
            "session {id} needs an adopt button: {values:?}"
        );
    }
}

/// `/switch` (no args) defaults to the current directory (ADR-0022): with
/// an active session in /work/cola, the card shows only that directory's
/// sessions, a header naming the directory, and a 全部 toggle to widen.
#[tokio::test]
async fn switch_card_defaults_to_current_directory_scope() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_alpha01", "重写登录", "/work/auth", 100),
        list_session("ses_beta02", "修 bug", "/work/cola", 300),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_beta02".into(),
            directory: "/work/cola".into(),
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

    send_command(&app, "/switch", "msg_switch_card").await;

    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .next()
        .expect("a switch card should be sent");
    let text = card_text(&card);
    assert!(text.contains("cola 的会话"), "header names the directory: {text}");
    assert!(text.contains("修 bug"), "own-directory session shown: {text}");
    assert!(
        !text.contains("重写登录"),
        "other-directory session hidden: {text}"
    );
    assert!(text.contains("全部"), "scope-widen toggle present: {text}");
    assert!(
        card_buttons(&card).iter().any(|b| b["value"]["scope"] == "dir"),
        "search carries dir scope: {text}"
    );
}

/// The 全部 toggle widens the switch card from the current directory to the
/// whole store, and the card then offers 本目录 to scope back down.
#[tokio::test]
async fn switch_card_scope_toggle_shows_whole_store() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_alpha01", "重写登录", "/work/auth", 100),
        list_session("ses_beta02", "修 bug", "/work/cola", 300),
    ]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_beta02".into(),
            directory: "/work/cola".into(),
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
        "op": "scope",
        "scope": "all",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let result = app
        .host_action(value)
        .await
        .expect("scope toggle should return a card");
    let card = result.card.expect("toggle rebuilds the card");
    let text = card.to_string();
    assert!(text.contains("最近会话"), "all-scope header: {text}");
    assert!(text.contains("修 bug"), "own-directory session: {text}");
    assert!(
        text.contains("重写登录"),
        "other-directory session now visible: {text}"
    );
    assert!(text.contains("本目录"), "scope-back toggle present: {text}");
}

/// Without an active session the switch card has no directory to scope to,
/// so it falls back to the whole store and omits the toggle.
#[tokio::test]
async fn switch_card_falls_back_to_global_without_active_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_alpha01", "重写登录", "/work/auth", 100),
        list_session("ses_beta02", "修 bug", "/work/cola", 300),
    ]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch", "msg_switch_card").await;

    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .next()
        .expect("a switch card should be sent");
    let text = card.to_string();
    assert!(text.contains("最近会话"), "global fallback header: {text}");
    assert!(text.contains("重写登录"), "all sessions shown: {text}");
    assert!(text.contains("修 bug"), "all sessions shown: {text}");
    assert!(
        !text.contains("本目录"),
        "no scope-back toggle without a directory: {text}"
    );
}

/// A `/switch` card "adopt" action maps the session into the thread and
/// patches the clicked list card IN PLACE to the compact 已切换 state
/// (ADR-0100/ADR-0052, the toast carries the same verb): no second message is
/// sent, the list is gone, the compact body replaces the old snapshot body, and
/// the card keeps the 返回列表 button for the list state it came from.
#[tokio::test]
async fn switch_card_adopt_action_maps_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_alpha01",
    });
    let result = app
        .host_action(value)
        .await
        .expect("switch adopt should return a result");
    let card = result.card.clone().expect("adopt returns the patched card");
    let card_str = card.to_string();
    assert!(
        card_str.contains("已切换 重写登录"),
        "the patched card is the compact 已切换 state: {card_str}"
    );
    assert!(
        card_str.contains("已切换到该会话"),
        "the compact body names the state: {card_str}"
    );
    assert!(
        !card_str.contains("最近对话") && !card_str.contains("权限请求"),
        "the retired full snapshot body is gone: {card_str}"
    );
    assert!(
        card_str.contains("返回列表"),
        "the list state stays reachable from the patch: {card_str}"
    );
    assert!(
        !card_str.contains("会话管理"),
        "the list is gone from the patched card: {card_str}"
    );
    assert!(
        !card_str.contains("switch_search"),
        "the search form is gone from the patched card: {card_str}"
    );
    assert!(
        result.toast.clone().unwrap_or_default().contains("已切换"),
        "adopt toasts the unified 已切换 verb: {:?}",
        result.toast
    );
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_alpha01"
    );
}

/// A `/switch` card "adopt" on a session owned by ANOTHER chat no longer
/// dead-ends in a "go type a command" toast: it patches the card to a
/// force-confirm card whose 强制接管 button carries the full id (the card's
/// displayed hash alone was never a valid command argument).
#[tokio::test]
async fn switch_card_adopt_occupied_offers_force_confirm() {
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
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
        "open_message_id": "om_switch_card",
    });
    let result = app.host_action(value).await.expect("adopt result");
    let card = result
        .card
        .clone()
        .expect("occupied adopt returns the confirm card");
    let card_str = card.to_string();
    assert!(card_str.contains("强制接管"), "force button: {card_str}");
    assert!(card_str.contains("隔壁群"), "owner named: {card_str}");
    assert!(card_str.contains("force_adopt"), "force op payload: {card_str}");
    assert!(
        card_str.contains("ses_owned"),
        "full id in the payload: {card_str}"
    );
    assert!(
        result.toast.clone().unwrap_or_default().contains("占用"),
        "toast: {:?}",
        result.toast
    );
    // Not adopted yet: the lobby thread still has no session.
    let lobby = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(app.sessions.lock().await.get_active(&lobby).is_none());
}

/// Clicking 强制接管 on the confirm card steals the mapping from the other
/// chat and adopts into this one (the card equivalent of
/// `/switch <id> --force`).
#[tokio::test]
async fn switch_card_force_adopt_steals_owned_session() {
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
        "op": "force_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
    });
    let result = app.host_action(value).await.expect("force_adopt result");
    let card = result
        .card
        .clone()
        .expect("force_adopt patches the card in place");
    assert!(
        card_text(&card).contains("已切换 被占用的会话"),
        "compact 已切换 state: {card}"
    );
    let lobby = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&lobby).unwrap().session_id,
        "ses_owned"
    );
    assert!(
        app.sessions.lock().await.get_active(&other).is_none(),
        "the old owner becomes sessionless"
    );
}

/// A forced card adoption collects the old owner's waiting card once its
/// atomic steal persisted (ADR-0059, spec #405): the card in the other chat
/// must not keep sitting on 「⏳ 等待后台任务」 with no continuation.
#[tokio::test]
async fn switch_card_force_adopt_collects_the_old_owners_waiting_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_owned", "被占用的会话", "/work/auth", 100)]);
    let (app, platform) = build_app(cfg, backend).await;
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(other.clone(), "ses_owned", "/work/auth"),
    )
    .await;
    let cards = app.cards_handle();
    crate::bridge::turn::Turn::seed_card(&cards, "ses_owned", Some("om_waiting")).await;
    crate::bridge::turn::Turn::set_card_state(&cards, "ses_owned", crate::feishu::card::CardState::Waiting)
        .await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "force_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_owned",
    });
    let result = app.host_action(value).await.expect("force_adopt result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已切换 被占用的会话")),
        "the successful steal patches the compact 已切换 card: {:?}",
        result.card
    );
    let lobby = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&lobby).unwrap().session_id,
        "ses_owned"
    );
    assert!(
        app.sessions.lock().await.get_active(&other).is_none(),
        "the old owner becomes sessionless"
    );

    let patches = patches_to(&platform, "om_waiting").await;
    assert_eq!(
        patches.len(),
        1,
        "the old owner's waiting card is collected after the steal: {patches:?}"
    );
    assert!(
        card_header(&patches[0]).contains("已切换会话"),
        "the collect names the switch: {}",
        patches[0]
    );
}

/// A card adoption whose atomic activation cannot be persisted must not patch
/// the clicked list card to 已切换: the Session stays with its old owner (or
/// unmapped) and the toast says the takeover failed.
#[tokio::test]
async fn switch_card_adopt_failure_does_not_patch_the_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_free", "自由会话", "/work/free", 100)]);
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_active", "/work/active"),
    )
    .await;
    let cards = app.cards_handle();
    crate::bridge::turn::Turn::seed_card(&cards, "ses_active", Some("om_waiting")).await;
    crate::bridge::turn::Turn::set_card_state(&cards, "ses_active", crate::feishu::card::CardState::Waiting)
        .await;

    app.sessions.lock().await.fail_writes_after(0);
    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_free",
        "open_message_id": "om_switch_card",
    });
    let result = app.host_action(value).await.expect("adopt result");
    assert!(
        result.card.is_none(),
        "a failed save must not patch the list to 已切换: {:?}",
        result.card
    );
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("接管失败")),
        "the user is told the takeover failed: {:?}",
        result.toast
    );
    assert!(
        app.sessions
            .lock()
            .await
            .get_active(&key)
            .is_some_and(|entry| entry.session_id == "ses_active"),
        "the displaced session stays mapped"
    );
    assert!(
        app.sessions.lock().await.entry_for_session("ses_free").is_none(),
        "the target session is not mapped"
    );
    assert!(
        patches_to(&platform, "om_waiting").await.is_empty(),
        "the displaced waiting card is not collected either: {:?}",
        platform.calls.lock().await
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&app.cards_handle(), "ses_active").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the displaced card keeps waiting"
    );
}

/// The confirm card's 返回列表 button rebuilds the session list card.
#[tokio::test]
async fn switch_card_back_rebuilds_list() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "back",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "scope": "all",
    });
    let result = app.host_action(value).await.expect("back result");
    let card = result.card.expect("back rebuilds the list card");
    let card_str = card.to_string();
    assert!(card_str.contains("会话管理"), "list header: {card_str}");
    assert!(card_str.contains("重写登录"), "session row: {card_str}");
}

/// ADR-0100: a 切换 on a row of a session already mapped to this thread
/// patches the card in place to the compact 已切换 state — no full snapshot
/// and no new message — and the toast carries the 切换 verb. A re-switch with
/// nothing to report behaves the same (the ticket's "still answers one line"
/// applies to the text form; the card form is always this compact state).
#[tokio::test]
async fn switch_card_switch_on_mapped_session_patches_to_compact_state() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    backend.cola_message("ses_own1", "上次的问题");
    let (app, platform) = build_app(cfg, backend).await;
    // The session is mapped to this thread but NOT active (a stacked
    // session) — the row shows 切换.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_own1".into(),
            directory: "/work/cola".into(),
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
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_active".into(),
            directory: "/work/active".into(),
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
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_own1",
    });
    let result = app
        .host_action(value)
        .await
        .expect("switch on a mapped row should return a result");
    let cards_before = platform.replied_cards().await.len();
    let card = result.card.expect("mapped re-switch patches the card");
    let card_str = card.to_string();
    assert!(
        card_str.contains("已切换 本项目会话"),
        "compact switched state header: {card_str}"
    );
    assert!(
        !card_str.contains("最近对话"),
        "the compact state carries no tail: {card_str}"
    );
    assert!(
        result.toast.clone().unwrap_or_default().contains("已切换"),
        "re-switch toasts the verb: {:?}",
        result.toast
    );
    assert_eq!(
        platform.replied_cards().await.len(),
        cards_before,
        "the card op sends no message; the ack patches the list card in place"
    );
    // The mapped session is now the thread's ACTIVE one.
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_own1"
    );
}

/// ADR-0100: a mapped re-switch whose Session DOES have content to report
/// (busy, plus a pending permission) still patches the clicked list card in
/// place to the compact 已切换 state — no snapshot card, no new message, and
/// 返回列表 keeps the clicked list's filter. The status summary and the
/// pending live on the text surfaces; the list patch cannot carry them.
#[tokio::test]
async fn switch_card_mapped_adopt_with_content_still_patches_compact() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    backend.with_session_status("ses_own1", Some(crate::backend::types::SessionStatus::Busy));
    backend.ask_permissions(vec![crate::backend::types::PermissionRequest {
        request_id: "req_own".into(),
        session_id: Some("ses_own1".into()),
        permission: Some("bash".into()),
        patterns: vec!["ls".into()],
        metadata: None,
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }]);
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_own1", "/work/cola"),
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_active", "/work/active"),
    )
    .await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_own1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
    });
    let cards_before = platform.replied_cards().await.len();
    let result = app
        .host_action(value)
        .await
        .expect("mapped re-switch returns a result");
    let card = result.card.expect("the re-switch patches the clicked card");
    let card_str = card.to_string();
    assert!(
        card_str.contains("已切换 本项目会话"),
        "the compact state header keeps the 切换 verb: {card_str}"
    );
    assert!(
        !card_str.contains("最近对话")
            && !card_str.contains("权限请求")
            && !card_str.contains(crate::feishu::card::session::BUSY_CHIP)
            && !card_str.contains(crate::feishu::card::session::WAITING_CHIP),
        "no snapshot body on the patched list card: {card_str}"
    );
    assert_eq!(
        platform.replied_cards().await.len(),
        cards_before,
        "the card op sends no message"
    );
    let back = card_buttons(&card)
        .into_iter()
        .find(|b| b["value"]["op"] == "back")
        .expect("the patched card keeps 返回列表");
    assert_eq!(back["value"]["keyword"], "proj");
    assert_eq!(back["value"]["scope"], "all");
    assert_eq!(back["value"]["page"], 2);
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_own1"
    );
}

/// ADR-0100: a 切换 on a fully-visible mapped session (idle, no pending,
/// newest user message cola-authored) — the case the old suppression predicate
/// swallowed — still patches to the same compact 已切换 state, never to a full
/// snapshot and never to silence.
#[tokio::test]
async fn switch_card_switch_suppressed_patches_to_compact_state() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    backend.cola_message("ses_own1", "上次的问题");
    let (app, _platform) = build_app(cfg, backend).await;
    // ses_own1 is mapped to this thread but NOT active (a stacked
    // session) — the row shows 切换, and this is a re-activation, not the
    // already-active ✅ row.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_own1".into(),
            directory: "/work/cola".into(),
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
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_active".into(),
            directory: "/work/active".into(),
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
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_own1",
    });
    let result = app
        .host_action(value)
        .await
        .expect("suppressed switch should return a result");
    let card = result.card.expect("suppressed 切换 still patches the card");
    let card_str = card.to_string();
    assert!(
        card_str.contains("已切换 本项目会话"),
        "compact state header: {card_str}"
    );
    assert!(
        !card_str.contains("最近对话"),
        "no full snapshot tail on a suppressed 切换: {card_str}"
    );
    assert!(
        !card_str.contains("已接管"),
        "suppressed re-switch is 已切换, never 已接管: {card_str}"
    );
}

/// ADR-0028 + ADR-0100: when the switch card lives inside a topic (a
/// never-bound topic adopting its single session), the patched card is the
/// compact in-topic confirmation — its own message id (`open_message_id`) is
/// persisted as the fallback-card anchor, so later permission/question cards
/// keep routing inside the topic.
#[tokio::test]
async fn switch_card_adopt_in_topic_persists_anchor() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, _platform) = build_app(cfg, backend).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "omt_fresh",
        "session_id": "ses_alpha01",
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic adopt should return a result");
    let card = result.card.expect("adopt patches the card in place");
    assert!(
        card_text(&card).contains("已切换"),
        "compact 已切换 state in the topic: {card}"
    );
    let topic_key = crate::config::ThreadKey::new("chat_1".into(), "omt_fresh".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&topic_key)
        .cloned()
        .expect("the topic maps to the adopted session");
    assert_eq!(entry.session_id, "ses_alpha01");
    assert_eq!(
        entry.topic_anchor.as_deref(),
        Some("om_switch_card"),
        "the patched card is the in-topic fallback anchor"
    );
}

/// A `/switch` card "new" action declares a Pending Session in the current
/// project (equivalent to `/new`, ADR-0041) — it creates NO server session.
#[tokio::test]
async fn switch_card_new_action_declares_pending_in_current_project() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions.json");
    let cfg = test_config(&sessions);
    let backend = MockBackend::new(realistic_parts());
    let created = backend.created_session_dirs.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    // Root an existing session in /work/proj so "current project" is set.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_old".into(),
            directory: "/work/proj".into(),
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
        "op": "new",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let result = app
        .host_action(value)
        .await
        .expect("switch new should return a result");
    assert!(result.card.is_some(), "new returns a refreshed card");
    assert_eq!(
        result.toast.as_deref(),
        Some("下一条消息创建会话"),
        "the toast states the creation timing"
    );
    assert!(
        created.lock().await.is_empty(),
        "the card's 新建 must not create a server session"
    );
    let pending = app
        .sessions
        .lock()
        .await
        .pending_for(&key)
        .cloned()
        .expect("a pending is declared");
    assert_eq!(pending.directory, "/work/proj", "inherits the current project");
    // ADR-0089: the deferred write settles before the callback answers.
    let text = std::fs::read_to_string(&sessions).unwrap();
    assert!(
        text.contains("/work/proj"),
        "the pending reached the file: {text}"
    );
}

/// The `/switch` card's 新建 with no session and no pending falls back to
/// `bridge.work_dir` — the same resolution `/new` uses (ADR-0041), so the card
/// and the command cannot disagree about the project.
#[tokio::test]
async fn switch_card_new_falls_back_to_work_dir_without_active_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    let work = dir.path().join("work");
    cfg.bridge.work_dir = Some(work.clone());
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    let result = app
        .host_action(serde_json::json!({
            "action": "switch",
            "op": "new",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }))
        .await
        .expect("switch new should return a result");
    assert_eq!(result.toast.as_deref(), Some("下一条消息创建会话"));
    let pending = app
        .sessions
        .lock()
        .await
        .pending_for(&key)
        .cloned()
        .expect("a pending is declared");
    assert_eq!(pending.directory, work.to_string_lossy().to_string());
    assert_eq!(
        saved_pending_dirs(&dir.path().join("sessions.json")),
        vec![work.to_string_lossy().to_string()],
        "the fallback pending reached the file too"
    );
}

/// Re-adopting an already-mapped session through the switch card must not
/// reset its per-session overrides (ADR-0041 settings belong to the session):
/// auto-accept survived `/new` + a card re-switch in production, then a
/// permission surfaced as a card instead of being auto-accepted.
#[tokio::test]
async fn switch_card_readopt_keeps_per_session_overrides() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    backend.external_message_for("ses_own1", "OpenChamber 里的问题");
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    // The target is mapped but NOT active (a stacked session); its cola-side
    // overrides are set.
    seed_overridden_entry(&app, key.clone(), "ses_own1", "/work/cola").await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_active", "/work/active"),
    )
    .await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_own1",
    });
    app.host_action(value)
        .await
        .expect("switch on a mapped row should return a result");

    let entry = app
        .sessions
        .lock()
        .await
        .entry_for_session("ses_own1")
        .cloned()
        .expect("the re-adopted entry exists");
    assert!(entry.auto_accept, "auto-accept survives the re-adoption");
    assert_eq!(entry.model.as_deref(), Some("provider/model-a"));
    assert_eq!(entry.variant.as_deref(), Some("high"));
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_own1",
        "the mapping still moves to the adopted session"
    );
}

/// The text `/attach` path (`adopt_session`) re-adopts through the same
/// rebuild: per-session overrides must survive there too.
#[tokio::test]
async fn attach_readopt_keeps_per_session_overrides() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_overridden_entry(&app, key.clone(), "ses_own1", "/work/cola").await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_active", "/work/active"),
    )
    .await;

    send_command_in(
        &app,
        "/switch ses_own1",
        key.clone(),
        "msg_attach",
        crate::config::ConversationKind::P2p,
    )
    .await;

    let entry = app
        .sessions
        .lock()
        .await
        .entry_for_session("ses_own1")
        .cloned()
        .expect("the re-adopted entry exists");
    assert!(entry.auto_accept, "auto-accept survives the re-adoption");
    assert_eq!(entry.model.as_deref(), Some("provider/model-a"));
    assert_eq!(entry.variant.as_deref(), Some("high"));
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_own1"
    );
}

/// ADR-0052: the text `/switch` entry opens on page 1 — the six most recent
/// sessions — with a pager between the rows and the ＋新建 footer, 上一页
/// disabled at the boundary, and every row button carrying keyword/scope/page.
#[tokio::test]
async fn switch_command_starts_on_the_first_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend_with_sessions(8)).await;

    send_command(&app, "/switch", "msg_switch").await;

    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch command replies with a card");
    let text = card_text(&card);
    assert!(
        text.contains("项目8 ·") && text.contains("项目3 ·"),
        "page 1 holds the most recent six: {text}"
    );
    assert!(
        !text.contains("项目2 ·") && !text.contains("项目1 ·"),
        "page 2's rows are not on the first page: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 1/2 页 · 共 8 个"),
        "text /switch reports page 1: {text}"
    );
    assert_eq!(
        pager_button(&card, "上一页")["disabled"],
        true,
        "page 1 disables 上一页"
    );
    assert_eq!(
        pager_button(&card, "下一页")["disabled"],
        false,
        "page 1 keeps 下一页 live"
    );
    // The pager renders below the rows and above the ＋新建 footer.
    let texts = card_texts(&card);
    let pager_pos = texts.iter().position(|t| t.contains("页 · 共")).unwrap();
    let new_pos = texts.iter().position(|t| t == "＋ 新建会话").unwrap();
    assert!(pager_pos < new_pos, "pager sits above the footer: {texts:?}");
    let values = platform.button_values().await;
    assert!(
        values.iter().any(|v| v["op"] == "adopt"
            && v["session_id"] == "ses_p8"
            && v["keyword"] == ""
            && v["scope"] == "all"
            && v["page"] == 1),
        "row buttons carry keyword/scope/page: {values:?}"
    );
}

/// ADR-0052: submitting a search always rebuilds at page 1 — a stale page
/// riding the payload is discarded — while the keyword is kept.
#[tokio::test]
async fn switch_card_search_resets_to_the_first_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let search = serde_json::json!({
        "action": "switch",
        "op": "search",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "proj",
        "scope": "all",
        // A stale page from an older, longer result.
        "page": 2,
    });
    let card = app
        .host_action(search)
        .await
        .expect("switch search should return a result")
        .card
        .expect("search refreshes the card");
    let text = card_text(&card);
    assert!(
        text.contains("项目8 ·") && text.contains("项目3 ·"),
        "page 1 holds the most recent six: {text}"
    );
    assert!(
        !text.contains("项目2 ·") && !text.contains("项目1 ·"),
        "page 2's rows are not on the rebuilt page 1: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 1/2 页 · 共 8 个"),
        "the search landed on page 1: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "keyword echoed into the search box: {card}"
    );
}

/// ADR-0052: the scope toggle also rebuilds at page 1, keeping the keyword.
#[tokio::test]
async fn switch_card_scope_toggle_resets_to_the_first_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;
    // A current directory so the 本目录 toggle renders in the all-scope card
    // (a directory with no listed session, so the list stays at eight rows).
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            "ses_other",
            "/work/other",
        ),
    )
    .await;

    let toggle = serde_json::json!({
        "action": "switch",
        "op": "scope",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
    });
    let card = app
        .host_action(toggle)
        .await
        .expect("scope toggle should return a result")
        .card
        .expect("the toggle rebuilds the card");
    let text = card_text(&card);
    assert!(
        text.contains("匹配 `proj` 的会话"),
        "the keyword header renders: {text}"
    );
    assert!(text.contains("本目录"), "the directory toggle renders: {text}");
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 1/2 页 · 共 8 个"),
        "the toggle landed on page 1: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the keyword survives the toggle: {card}"
    );
}

/// ADR-0052: 下一页 rebuilds the next window and keeps the keyword in the
/// search box.
#[tokio::test]
async fn switch_card_page_flip_shows_the_next_window_and_keeps_the_keyword() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let flip = serde_json::json!({
        "action": "switch",
        "op": "page",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
    });
    let card = app
        .host_action(flip)
        .await
        .expect("switch page should return a result")
        .card
        .expect("a page flip refreshes the card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "page 2 shows the seventh and eighth sessions: {text}"
    );
    assert!(
        !text.contains("项目8 ·") && !text.contains("项目3 ·"),
        "page 1's rows are off page 2: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the indicator reports the flipped page: {text}"
    );
    assert_eq!(
        pager_button(&card, "下一页")["disabled"],
        true,
        "the last page disables 下一页"
    );
    assert_eq!(
        pager_button(&card, "上一页")["disabled"],
        false,
        "the last page keeps 上一页 live"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the search box echoes the current keyword: {card}"
    );
}

/// ADR-0052: an out-of-range page (data shrank under the user) is clamped to
/// the LAST page, not sprung back to the first.
#[tokio::test]
async fn switch_card_out_of_range_page_clamps_to_the_last_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let flip = serde_json::json!({
        "action": "switch",
        "op": "page",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "",
        "scope": "all",
        "page": 99,
    });
    let card = app
        .host_action(flip)
        .await
        .expect("switch page should return a result")
        .card
        .expect("a page flip refreshes the card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "clamped to the last page's window: {text}"
    );
    assert!(!text.contains("项目8"), "not back on page 1: {text}");
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the clamped page is reported: {text}"
    );
}

/// ADR-0052: the ＋新建 footer does not reset the filter — the refreshed list
/// stays on the same keyword/scope/page.
#[tokio::test]
async fn switch_card_new_preserves_the_filter() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "new",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
    });
    let result = app
        .host_action(value)
        .await
        .expect("switch new should return a result");
    assert_eq!(
        result.toast.as_deref(),
        Some("下一条消息创建会话"),
        "new still declares the pending"
    );
    let card = result.card.expect("new returns a refreshed card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "the same page two window is rebuilt: {text}"
    );
    assert!(
        !text.contains("项目8 ·"),
        "the refresh does not fall back to page 1: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page is preserved: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the keyword is echoed into the search box: {card}"
    );
}

/// ADR-0052: 返回列表 (the force-confirm card's back button) rebuilds the list
/// at the same keyword/scope/page.
#[tokio::test]
async fn switch_card_back_preserves_the_filter() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "back",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
    });
    let card = app
        .host_action(value)
        .await
        .expect("back should return a result")
        .card
        .expect("back rebuilds the list card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "the same page two window is rebuilt: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page is preserved: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the keyword is echoed into the search box: {card}"
    );
}

/// ADR-0052: the force-confirm card carries the filter on both its buttons,
/// and 返回列表 lands back on the same window.
#[tokio::test]
async fn switch_card_force_confirm_round_trip_preserves_the_filter() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = backend_with_sessions(8);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    // ses_p1 sits on page 2 and is owned by another chat.
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            "ses_p1",
            "/work/proj1",
        ),
    )
    .await;

    let adopt = serde_json::json!({
        "action": "switch",
        "op": "adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_p1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
        "open_message_id": "om_switch_card",
    });
    let confirm = app
        .host_action(adopt)
        .await
        .expect("occupied adopt returns the confirm card")
        .card
        .expect("occupied adopt returns the confirm card");
    assert!(
        card_text(&confirm).contains("强制接管"),
        "force button: {confirm}"
    );
    for btn in card_buttons(&confirm) {
        assert_eq!(btn["value"]["keyword"], "proj", "button keeps the keyword: {btn}");
        assert_eq!(btn["value"]["scope"], "all", "button keeps the scope: {btn}");
        assert_eq!(btn["value"]["page"], 2, "button keeps the page: {btn}");
    }

    let back = click_button_card(&app, &confirm, "back").await;
    let text = card_text(&back);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "返回列表 rebuilds the same page two window: {text}"
    );
    assert_eq!(
        switch_pager_label(&back).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page survives the confirm round trip: {text}"
    );
    assert!(
        back.to_string().contains("\"default_value\":\"proj\""),
        "the keyword survives the confirm round trip: {back}"
    );
}

/// ADR-0052: 建话题接管 from a filtered, paged card rebuilds the same window
/// and keyword (it does not reset to page 1).
#[tokio::test]
async fn switch_card_topic_adopt_preserves_the_filter() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, backend_with_sessions(8)).await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_p1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
        "open_message_id": "om_switch_card",
    });
    let result = app
        .host_action(value)
        .await
        .expect("topic_adopt should return a result");
    assert!(
        result.toast.clone().unwrap_or_default().contains("已建话题接管"),
        "建话题接管 still opens the topic: {:?}",
        result.toast
    );
    let card = result.card.expect("topic_adopt refreshes the card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "the same page two window is rebuilt: {text}"
    );
    assert!(
        !text.contains("项目8 ·"),
        "the refresh does not fall back to page 1: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page is preserved: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the keyword is echoed into the search box: {card}"
    );
}

/// ADR-0052: 强制建话题接管 (the force-confirm card's danger button) also
/// lands back on the same filter and page.
#[tokio::test]
async fn switch_card_force_topic_adopt_preserves_the_filter() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = backend_with_sessions(8);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into()),
            "ses_p1",
            "/work/proj1",
        ),
    )
    .await;

    let value = serde_json::json!({
        "action": "switch",
        "op": "force_topic_adopt",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "session_id": "ses_p1",
        "keyword": "proj",
        "scope": "all",
        "page": 2,
        "open_message_id": "om_switch_card",
    });
    let card = app
        .host_action(value)
        .await
        .expect("force_topic_adopt should return a result")
        .card
        .expect("force_topic_adopt refreshes the card");
    let text = card_text(&card);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "the same page two window is rebuilt: {text}"
    );
    assert_eq!(
        switch_pager_label(&card).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page is preserved: {text}"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"proj\""),
        "the keyword is echoed into the search box: {card}"
    );
}

/// ADR-0052 + ADR-0100: adopting from a filtered, paged `/switch` list patches
/// the card in place to the compact 已切换 state, which carries a 「返回列表」
/// button holding that list's keyword/scope/page; clicking it rebuilds the same
/// filtered window on the same page.
#[tokio::test]
async fn switch_card_adopt_round_trips_back_to_the_filtered_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend_with_sessions(8)).await;

    send_command(&app, "/switch", "msg_switch").await;
    let page1 = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch command replies with a card");

    // Type `proj` into the search box: the rebuilt card is filtered at page 1.
    let mut search = card_buttons(&page1)
        .into_iter()
        .find(|b| b["value"]["op"] == "search")
        .expect("the switch card has a search submit button")["value"]
        .clone();
    search["keyword"] = serde_json::json!("proj");
    let filtered = app
        .host_action(search)
        .await
        .expect("the search returns a result")
        .card
        .expect("the search rebuilds the card");

    // Flip to page 2; ses_p1's row lives there.
    let flip = pager_button(&filtered, "下一页")["value"].clone();
    let page2 = app
        .host_action(flip)
        .await
        .expect("the page flip returns a result")
        .card
        .expect("the page flip rebuilds the card");
    assert!(
        card_text(&page2).contains("项目1 ·"),
        "ses_p1's row is on page 2: {}",
        card_text(&page2)
    );

    // Click 接管 on ses_p1's row: the list card becomes the snapshot.
    let adopt = card_buttons(&page2)
        .into_iter()
        .find(|b| b["value"]["op"] == "adopt" && b["value"]["session_id"] == "ses_p1")
        .expect("page 2 lists ses_p1's adopt button")["value"]
        .clone();
    let switched = app
        .host_action(adopt)
        .await
        .expect("adopt returns a result")
        .card
        .expect("adopt patches the card in place");
    let text = card_text(&switched);
    assert!(text.contains("已切换 项目1"), "compact 已切换 state: {text}");
    assert!(!text.contains("会话管理"), "the list is gone: {text}");

    // The compact state carries the list's exact return target.
    let back = card_buttons(&switched)
        .into_iter()
        .find(|b| b["value"]["op"] == "back")
        .expect("the list adoption carries a 返回列表 button");
    assert_eq!(back["text"]["content"], "返回列表");
    assert_eq!(back["value"]["keyword"], "proj");
    assert_eq!(back["value"]["scope"], "all");
    assert_eq!(back["value"]["page"], 2);

    let list = click_button_card(&app, &switched, "back").await;
    let text = card_text(&list);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "返回列表 rebuilds the same page two window: {text}"
    );
    assert!(
        !text.contains("项目8 ·"),
        "the return does not fall back to page 1: {text}"
    );
    assert_eq!(
        switch_pager_label(&list).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page survives the adopt round trip: {text}"
    );
    assert!(
        list.to_string().contains("\"default_value\":\"proj\""),
        "the keyword survives the adopt round trip: {list}"
    );
}

/// ADR-0052 + ADR-0100: a re-switch with nothing to report (idle, no pending,
/// newest user message cola-authored) still patches to the compact 已切换
/// state, and its 「返回列表」 button returns to the same filtered page.
#[tokio::test]
async fn switch_card_suppressed_round_trips_back_to_the_filtered_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = backend_with_sessions(8);
    backend.cola_message("ses_p1", "上次的问题");
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    // ses_p1 is mapped to this thread but NOT active: its row shows 切换, and
    // the re-activation is eligible for suppression (idle, no pending,
    // newest user message cola-authored).
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_p1", "/work/proj1"),
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_active", "/work/active"),
    )
    .await;

    send_command(&app, "/switch", "msg_switch").await;
    let page1 = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch command replies with a card");
    // The seeded active session roots the card in /work/active, where no
    // listed session lives: widen to the whole store before searching.
    let toggle = card_buttons(&page1)
        .into_iter()
        .find(|b| b["value"]["op"] == "scope" && b["value"]["scope"] == "all")
        .expect("the directory-scoped card offers 全部")["value"]
        .clone();
    let widened = app
        .host_action(toggle)
        .await
        .expect("the scope toggle returns a result")
        .card
        .expect("the scope toggle rebuilds the card");
    let mut search = card_buttons(&widened)
        .into_iter()
        .find(|b| b["value"]["op"] == "search")
        .expect("the switch card has a search submit button")["value"]
        .clone();
    search["keyword"] = serde_json::json!("proj");
    let filtered = app
        .host_action(search)
        .await
        .expect("the search returns a result")
        .card
        .expect("the search rebuilds the card");
    let flip = pager_button(&filtered, "下一页")["value"].clone();
    let page2 = app
        .host_action(flip)
        .await
        .expect("the page flip returns a result")
        .card
        .expect("the page flip rebuilds the card");

    let adopt = card_buttons(&page2)
        .into_iter()
        .find(|b| b["value"]["op"] == "adopt" && b["value"]["session_id"] == "ses_p1")
        .expect("page 2 lists ses_p1's adopt button")["value"]
        .clone();
    let snapshot = app
        .host_action(adopt)
        .await
        .expect("the re-switch returns a result")
        .card
        .expect("the re-switch patches the card in place");
    let text = card_text(&snapshot);
    assert!(
        text.contains("已切换 项目1"),
        "compact suppressed state header: {text}"
    );
    assert!(
        !text.contains("最近对话"),
        "the suppressed card carries no tail: {text}"
    );

    let back = card_buttons(&snapshot)
        .into_iter()
        .find(|b| b["value"]["op"] == "back")
        .expect("the suppressed state card carries a 返回列表 button");
    assert_eq!(back["value"]["keyword"], "proj");
    assert_eq!(back["value"]["scope"], "all");
    assert_eq!(back["value"]["page"], 2);

    let list = click_button_card(&app, &snapshot, "back").await;
    let text = card_text(&list);
    assert!(
        text.contains("项目2 ·") && text.contains("项目1 ·"),
        "返回列表 rebuilds the same page two window: {text}"
    );
    assert_eq!(
        switch_pager_label(&list).as_deref(),
        Some("第 2/2 页 · 共 8 个"),
        "the page survives the suppressed round trip: {text}"
    );
    assert!(
        list.to_string().contains("\"default_value\":\"proj\""),
        "the keyword survives the suppressed round trip: {list}"
    );
}

/// ADR-0052 + ADR-0100: the text `/switch <kw>` adoption is a text line, not a
/// card patch — so it carries no 「返回列表」 button (there is no list card to
/// return to) and posts no card at all.
#[tokio::test]
async fn text_switch_adoption_posts_a_line_and_no_back_to_list_button() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_alpha01", "重写登录", "/work/auth", 100)]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch 重写登录", "msg_switch").await;

    assert!(
        platform.replied_cards().await.is_empty(),
        "the text adoption posts no card"
    );
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("已接管「重写登录」"),
        "one-line confirmation: {text}"
    );
    assert!(
        !text.contains("返回列表"),
        "a text adoption has no list to return to: {text}"
    );
}

/// `n` sessions 项目N rooted in `/work/projN`, most recently active last (so
/// `switch_card_data` sorts them descending: projN first).
fn backend_with_sessions(n: i64) -> MockBackend {
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(
        (1..=n)
            .map(|i| {
                list_session(
                    &format!("ses_p{i}"),
                    &format!("项目{i}"),
                    &format!("/work/proj{i}"),
                    i * 100,
                )
            })
            .collect(),
    );
    backend
}

/// The pager's indicator text (`第 x/y 页 · 共 N 个`) on a card.
fn switch_pager_label(card: &serde_json::Value) -> Option<String> {
    card_texts(card)
        .into_iter()
        .find(|t| t.starts_with("第 ") && t.contains(" 页 · 共 "))
}

/// The pager button labelled `label` (上一页 / 下一页).
fn pager_button<'a>(card: &'a serde_json::Value, label: &str) -> &'a serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|b| b["value"]["op"] == "page" && b["text"]["content"] == label)
        .unwrap_or_else(|| panic!("pager button `{label}` not found"))
}

/// Click the button whose `value.op` is `op` on `card` as the Host and return
/// the refreshed card it produced.
async fn click_button_card(app: &Arc<App>, card: &serde_json::Value, op: &str) -> serde_json::Value {
    let value = card_buttons(card)
        .into_iter()
        .find(|b| b["value"]["op"] == op)
        .unwrap_or_else(|| panic!("button `{op}` not found"))["value"]
        .clone();
    app.host_action(value)
        .await
        .unwrap_or_else(|| panic!("button `{op}` returned no result"))
        .card
        .unwrap_or_else(|| panic!("button `{op}` returned no card"))
}

/// A real Codex client over the scripted app-server — the production adapter,
/// so the release assertions read the adapter's own wire traffic instead of a
/// mock's call log.
async fn codex_client(url: &str) -> crate::codex::CodexClient {
    let endpoint = crate::codex::Endpoint::parse(url).expect("endpoint");
    crate::codex::CodexClient::connect(
        &crate::codex::CodexOptions::new(endpoint),
        &crate::codex::PinnedProbe,
    )
    .await
    .expect("attach to the scripted app-server")
}

/// One mapped Codex thread for `/switch forget` / switch tests.
fn codex_entry(thread_id: &str) -> crate::config::SessionEntry {
    crate::config::SessionEntry {
        requester_open_id: None,
        is_group: false,
        client_id: crate::config::DEFAULT_CLIENT_ID.into(),
        thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        session_id: thread_id.into(),
        directory: "/work/cola".into(),
        agent: None,
        model: None,
        auto_accept: false,
        topic_anchor: None,
        topic_root: None,
        variant: None,
        origin: crate::config::ThreadOrigin::Unknown,
    }
}

/// `/switch forget` on a Codex session releases the adapter's subscription:
/// `thread/unsubscribe` goes out once, a second connection's subscription to
/// the same thread keeps streaming, and the released session re-adopts later.
#[tokio::test]
async fn switch_forget_releases_only_this_chats_codex_subscription() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "a real thread",
    ));
    let client = codex_client(&url).await;
    let peer = codex_client(&url).await;
    client
        .transcript("thread-1")
        .await
        .expect("cola's connection adopts");
    peer.transcript("thread-1").await.expect("the peer adopts");
    server.wait_for_subscribers("thread-1", 2).await;

    let app = Arc::new(App::new(cfg, Arc::new(client.clone()), Arc::new(RecordingPlatform::new())).unwrap());
    seed_entry(&app, codex_entry("thread-1")).await;

    send_command(&app, "/switch forget", "msg_forget").await;

    assert_eq!(server.unsubscribe_calls(), 1, "one acknowledged unsubscribe");
    server.wait_for_subscribers("thread-1", 1).await;
    // The other subscriber still streams: the server did not unload the thread.
    assert_eq!(
        server.push_item("thread-1", "item-peer", "the peer still streams"),
        1
    );
    assert!(
        client
            .projections
            .transcript("thread-1")
            .messages
            .iter()
            .all(|message| !message.text().contains("the peer still streams")),
        "the released connection no longer folds this thread's items"
    );
    // Re-adopting the released session works (a fresh `thread/resume` and a
    // live stream), which is the promise `/switch forget` makes to the user.
    client
        .transcript("thread-1")
        .await
        .expect("the released session re-adopts");
    assert_eq!(
        server.resume_calls(),
        3,
        "each connection adopted once; the release re-adopts once"
    );
    server.wait_for_subscribers("thread-1", 2).await;
}

/// Switching to another session releases the previous one's subscription: the
/// displaced session stays mapped and switchable, but its stream is freed.
#[tokio::test]
async fn switching_to_another_session_releases_the_previous_codex_subscription() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "first session",
    ));
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-2",
        "session-root-2",
        "/work/cola",
        "second session",
    ));
    let client = codex_client(&url).await;
    client
        .transcript("thread-1")
        .await
        .expect("the mapped session is mirrored");
    server.wait_for_subscribers("thread-1", 1).await;

    let app = Arc::new(App::new(cfg, Arc::new(client), Arc::new(RecordingPlatform::new())).unwrap());
    seed_entry(&app, codex_entry("thread-1")).await;

    send_command(&app, "/switch second session", "msg_switch").await;

    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "thread-2",
        "the switch landed on the new session"
    );
    assert_eq!(server.unsubscribe_calls(), 1, "the displaced session is released");
    server.wait_for_subscribers("thread-1", 0).await;
    // The new session was adopted by the switch (its snapshot read), so the
    // release did not disturb another thread's stream.
    server.wait_for_subscribers("thread-2", 1).await;
}

/// A release the client cannot complete is logged, never surfaced: the local
/// unmap and its user-facing confirmation still happen.
#[tokio::test]
async fn a_failed_release_does_not_fail_switch_forget() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let release_calls = backend.release_calls.clone();
    backend
        .fail_release_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(&app, codex_entry("ses_release_fails")).await;

    send_command(&app, "/switch forget", "msg_forget").await;

    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(
        app.sessions.lock().await.get_active(&key).is_none(),
        "the unmap still happened"
    );
    assert_eq!(
        release_calls.lock().await.clone(),
        vec!["ses_release_fails".to_string()],
        "the release was attempted"
    );
    let text = platform.texts().await.join("\n");
    assert!(text.contains("已解除"), "the confirmation still lands: {text}");
}

/// Spec #922: a provider pick on a live Codex thread is a toast and **no
/// outbound request at all** — not even a `thread/resume` — and names `/new`
/// (actionable) and `/fork` (a later capability).
#[tokio::test]
async fn a_live_provider_pick_is_refused_with_no_request() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "a shared thread",
    ));
    server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
    let client = codex_client(&url).await;
    client.transcript("thread-1").await.expect("adopt the thread");
    server.wait_for_subscribers("thread-1", 1).await;
    assert_eq!(server.resume_calls(), 1, "only the adoption resumed");

    let app = Arc::new(App::new(cfg, Arc::new(client), Arc::new(RecordingPlatform::new())).unwrap());
    seed_entry(&app, codex_entry("thread-1")).await;

    let pick = serde_json::json!({
        "action": "model",
        "level": "model",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "value": "deepseek/deepseek-v4-pro",
    });
    server.clear_calls();
    let step = app.host_action(pick).await.expect("provider pick");
    assert!(step.card.is_none(), "a refusal is a toast, not a card");
    let toast = step.toast.expect("the named refusal");
    assert!(
        toast.contains("配置事实") && toast.contains("model_provider") && toast.contains("重启"),
        "the refusal says provider is a config fact: {toast}"
    );
    assert!(
        !toast.contains("/new") && !toast.contains("/fork"),
        "a config fact is not a `/new` remedy: {toast}"
    );
    assert_eq!(server.resume_calls(), 1, "the click sent no resume");
    assert_eq!(
        server.call_log(),
        Vec::<String>::new(),
        "the refusal sent no outbound request at all"
    );
}

/// Spec #930 acceptance 3/4: when the channel is **undeterminable** (a cold
/// projection), a pick is not blocked: it is recorded model-only, sends no
/// request, and the server's own model error is the fallback.
#[tokio::test]
async fn an_unknown_channel_pick_is_recorded_model_only_with_no_request() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "a shared thread",
    ));
    server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
    // Nothing adopts the thread, so the adapter's projection holds no provider
    // fact for it; deciding the pick must not probe.
    let client = codex_client(&url).await;
    let pending_client = client.clone();

    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, Arc::new(client), platform.clone()).unwrap());
    seed_entry(&app, codex_entry("thread-1")).await;

    server.clear_calls();
    send_command_in(
        &app,
        "/model deepseek/deepseek-v4-pro",
        crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "msg_model",
        crate::config::ConversationKind::P2p,
    )
    .await;

    let reply = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        reply.contains("Model: deepseek/deepseek-v4-pro"),
        "an unknown channel records the model-only pick: {reply}"
    );
    assert_eq!(
        pending_client.pending_model("thread-1").await.as_deref(),
        Some("deepseek/deepseek-v4-pro"),
        "the pick is the next turn's pending model"
    );
    assert_eq!(
        server.call_log(),
        Vec::<String>::new(),
        "deciding an unknown-channel pick sends no request"
    );
}

/// Spec #922: Codex's `codex` bucket is **neutral** (`codex/<model>` names no
/// thread-level channel), so a pick using it is a model-only pick even when the
/// thread runs a real provider. It must not be compared to the thread's
/// provider and refused — and it needs no request either.
#[tokio::test]
async fn a_neutral_bucket_pick_is_model_only() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "a shared thread",
    ));
    server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
    // The default options leave the provider gate shut.
    let client = codex_client(&url).await;
    client.transcript("thread-1").await.expect("adopt the thread");
    server.wait_for_subscribers("thread-1", 1).await;
    let pending_client = client.clone();

    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, Arc::new(client), platform.clone()).unwrap());
    let mut entry = codex_entry("thread-1");
    entry.model = Some("openai/gpt-5.1-codex".into());
    seed_entry(&app, entry).await;

    server.clear_calls();
    send_command_in(
        &app,
        "/model codex/gpt-5.1",
        crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "msg_model",
        crate::config::ConversationKind::P2p,
    )
    .await;

    let reply = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        reply.contains("Model: codex/gpt-5.1"),
        "the neutral bucket is recorded as a model-only pick: {reply}"
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()))
            .cloned()
            .unwrap()
            .model
            .as_deref(),
        Some("openai/gpt-5.1-codex"),
        "a live pick does not rewrite the thread's current model"
    );
    assert_eq!(
        pending_client.pending_model("thread-1").await.as_deref(),
        Some("openai/gpt-5.1"),
        "the neutral pick is the next turn's pending, shown on the thread's provider"
    );
    assert_eq!(
        server.call_log(),
        Vec::<String>::new(),
        "the neutral pick needs no request"
    );
}

/// Issue #910/#908 (blocking): `codex` is **reserved** for the neutral catalog
/// namespace, whatever the config declares. A `[model_providers.codex]` cannot
/// change that: a catalog pick stays a per-turn model send (the bare id with the
/// thread's provider untouched), and the card lists the configured id only as a
/// reserved, non-selectable row.
#[tokio::test]
async fn a_catalog_pick_stays_neutral_even_with_a_configured_codex_provider() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (server, url) = crate::codex::test_server::FakeServer::tcp("codex-tui/0.166.0 (test)").await;
    server.seed_thread(crate::codex::test_server::ScriptedThread::adopted(
        "thread-1",
        "session-root",
        "/work/cola",
        "a shared thread",
    ));
    server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
    server.set_config_read(serde_json::json!({
        "config": {},
        "layers": [{
            "name": { "type": "user" },
            "version": "v1",
            "config": {
                "model_providers": {
                    "codex": { "name": "Real Codex", "base_url": "http://127.0.0.1:9/v1" }
                }
            }
        }]
    }));
    let client = codex_client(&url).await;
    client.transcript("thread-1").await.expect("adopt the thread");
    server.wait_for_subscribers("thread-1", 1).await;
    let pending_client = client.clone();
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, Arc::new(client), platform.clone()).unwrap());
    let mut entry = codex_entry("thread-1");
    entry.model = Some("openai/gpt-5.1-codex".into());
    seed_entry(&app, entry).await;

    server.clear_calls();
    send_command_in(
        &app,
        "/model codex/gpt-5.1",
        crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "msg_model",
        crate::config::ConversationKind::P2p,
    )
    .await;

    let reply = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        reply.contains("Model: codex/gpt-5.1"),
        "the catalog ref stays neutral: {reply}"
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()))
            .cloned()
            .unwrap()
            .model
            .as_deref(),
        Some("openai/gpt-5.1-codex"),
        "the live thread's current pair is untouched"
    );
    assert_eq!(
        pending_client.pending_model("thread-1").await.as_deref(),
        Some("openai/gpt-5.1"),
        "the neutral bucket is the next turn's pending"
    );
    assert_eq!(
        server.call_log(),
        Vec::<String>::new(),
        "and it sends no request / touches no thread provider"
    );
}

// ---------------------------------------------------------------------------
// #1122 — the `/switch` picker behind the CardAction seam. Every control's
// wire payload (`value` key set) and every op's exact `CardActionResult` are
// pinned here, so moving the body out of `handler.rs` cannot change either.
// The `dir`/`sub` halves live in `dir.rs`/`child.rs`; topic creation's mapping
// stays pinned by `switch_card_topic_adopt_action_creates_topic` (#1122).
// ---------------------------------------------------------------------------

/// The payload a `/switch` control with no per-row state carries.
fn switch_click_value(op: &str) -> serde_json::Value {
    serde_json::json!({
        "action": "switch",
        "op": op,
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    })
}

/// Dispatch a `/switch` click the Host made and require an answer.
async fn switch_click(app: &Arc<App>, value: serde_json::Value) -> crate::bridge::handler::CardActionResult {
    app.host_action(value).await.expect("the switch op answers")
}

/// Every `/switch` control's payload key set, exactly as the card renders it:
/// the row's adopt/topic_adopt pair, the scope toggle, the pager, the search
/// submit, the footer's new, and the force-confirm/compact cards' back — plus
/// the force-confirm card's force_adopt.
#[tokio::test]
async fn switch_card_controls_pin_each_click_payload_key_set() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(
        (1..=7)
            .map(|i| list_session(&format!("ses_p{i}"), &format!("项目{i}"), "/work/proj", i * 100))
            .collect(),
    );
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_p1", "/work/proj"),
    )
    .await;
    // One row is owned by another chat, so its 接管 answers the force card.
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_other".into(), "oc_other".into()),
            "ses_p7",
            "/work/proj",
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

    // The row buttons carry the routing pair plus the active filter and page.
    let row = [
        "action",
        "chat_id",
        "keyword",
        "op",
        "page",
        "scope",
        "session_id",
        "thread_id",
    ];
    assert_eq!(value_keys(&click_value(&card, "adopt", Some("ses_p2"))), row);
    assert_eq!(
        value_keys(&click_value(&card, "topic_adopt", Some("ses_p2"))),
        row
    );
    // The scope toggle carries the TARGET scope; the active session scopes the
    // card to its directory, so the rendered toggle is 全部.
    let scope = click_value(&card, "scope", None);
    assert_eq!(
        value_keys(&scope),
        ["action", "chat_id", "keyword", "op", "scope", "thread_id"]
    );
    assert_eq!(scope["scope"], "all");
    // The pager, the footer's 新建 and the list's 返回列表 share one shape.
    let filter_page = ["action", "chat_id", "keyword", "op", "page", "scope", "thread_id"];
    assert_eq!(value_keys(&click_value(&card, "page", None)), filter_page);
    assert_eq!(value_keys(&click_value(&card, "new", None)), filter_page);
    // The search submit carries the scope it re-searches in, and no page.
    assert_eq!(
        value_keys(&click_value(&card, "search", None)),
        ["action", "chat_id", "op", "scope", "thread_id"]
    );

    // 接管 on the row another chat owns answers the force-confirm card, whose
    // own two controls are pinned rather than assumed.
    let force_card = app
        .host_action(click_value(&card, "adopt", Some("ses_p7")))
        .await
        .expect("the occupied adopt answers")
        .card
        .expect("the force-confirm card");
    assert_eq!(
        value_keys(&click_value(&force_card, "force_adopt", Some("ses_p7"))),
        row
    );
    assert_eq!(value_keys(&click_value(&force_card, "back", None)), filter_page);

    // The compact 已切换 card keeps the same 返回列表 shape.
    let compact = app
        .host_action(click_value(&card, "adopt", Some("ses_p2")))
        .await
        .expect("a free adopt answers")
        .card
        .expect("the compact 已切换 card");
    assert_eq!(value_keys(&click_value(&compact, "back", None)), filter_page);
}

/// Every `/switch` op's exact result: the rebuild ops answer a `/switch` card
/// and no toast, the adoption ops answer the compact 已切换 card with the same
/// verb in the toast, and the topic ops answer the refreshed list with
/// 已建话题接管. The occupied adoption's force-confirm refusal is pinned too.
#[tokio::test]
async fn switch_card_every_op_pins_its_exact_result() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_home", "家", "/work/home", 100),
        list_session("ses_free", "空闲会话", "/work/free", 200),
        list_session("ses_owned", "被占用", "/work/owned", 300),
        list_session("ses_topic_free", "话题空闲", "/work/tfree", 400),
        list_session("ses_topic_owned", "话题被占用", "/work/towned", 500),
    ]);
    let mut platform = RecordingPlatform::new();
    platform.chat_names.insert("oc_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform).unwrap());
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_home", "/work/home"),
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_other".into(), "oc_other".into()),
            "ses_owned",
            "/work/owned",
        ),
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(
            crate::config::ThreadKey::new("oc_other".into(), "oc_other".into()),
            "ses_topic_owned",
            "/work/towned",
        ),
    )
    .await;

    // page: a rebuilt list, no toast.
    let page = switch_click(&app, switch_click_value("page")).await;
    assert!(
        card_text(&page.card.expect("page rebuilds the list")).contains("会话管理"),
        "page returns the /switch card"
    );
    assert!(page.toast.is_none(), "page is silent: {:?}", page.toast);

    // scope: the target scope's list, no toast.
    let scope = switch_click(
        &app,
        serde_json::json!({
            "action": "switch",
            "op": "scope",
            "scope": "all",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }),
    )
    .await;
    assert!(
        card_text(&scope.card.expect("scope rebuilds the list")).contains("最近会话"),
        "scope returns the widened list"
    );
    assert!(scope.toast.is_none(), "scope is silent: {:?}", scope.toast);

    // back: the list, no toast.
    let back = switch_click(&app, switch_click_value("back")).await;
    assert!(card_text(&back.card.expect("back rebuilds the list")).contains("会话管理"));
    assert!(back.toast.is_none(), "back is silent: {:?}", back.toast);

    // search: the narrowed list at page 1, no toast, keyword echoed.
    let mut search_value = switch_click_value("search");
    search_value["keyword"] = serde_json::json!("free");
    let search = switch_click(&app, search_value).await;
    let search_card = search.card.expect("search rebuilds the list");
    assert!(card_text(&search_card).contains("空闲会话"));
    assert!(
        search_card.to_string().contains("\"default_value\":\"free\""),
        "the typed keyword is echoed"
    );
    assert!(search.toast.is_none(), "search is silent: {:?}", search.toast);

    // new: the pending declaration's toast and a refreshed list.
    let new = switch_click(&app, switch_click_value("new")).await;
    assert!(new.card.is_some(), "new refreshes the list");
    assert_eq!(new.toast.as_deref(), Some("下一条消息创建会话"));
    assert_eq!(
        app.sessions
            .lock()
            .await
            .pending_for(&key)
            .map(|pending| pending.directory.clone()),
        Some("/work/home".to_string()),
        "new declares the pending in the current project"
    );

    // topic_adopt: the topic is created and the list refreshed.
    let mut topic_free = switch_click_value("topic_adopt");
    topic_free["session_id"] = serde_json::json!("ses_topic_free");
    topic_free["open_message_id"] = serde_json::json!("om_switch");
    let topic_free = switch_click(&app, topic_free).await;
    assert!(card_text(&topic_free.card.expect("topic_adopt refreshes the list")).contains("会话管理"));
    assert_eq!(topic_free.toast.as_deref(), Some("已建话题接管"));

    // force_topic_adopt: the occupied session is wrapped too.
    let mut topic_owned = switch_click_value("force_topic_adopt");
    topic_owned["session_id"] = serde_json::json!("ses_topic_owned");
    topic_owned["open_message_id"] = serde_json::json!("om_switch");
    let topic_owned = switch_click(&app, topic_owned).await;
    assert!(topic_owned.card.is_some(), "force_topic_adopt refreshes the list");
    assert_eq!(topic_owned.toast.as_deref(), Some("已建话题接管"));

    // adopt: the compact 已切换 card and the same verb in the toast.
    let mut adopt = switch_click_value("adopt");
    adopt["session_id"] = serde_json::json!("ses_free");
    let adopt = switch_click(&app, adopt).await;
    assert!(
        card_text(&adopt.card.expect("adopt patches the card")).contains("已切换到该会话"),
        "adopt answers the compact state"
    );
    assert_eq!(adopt.toast.as_deref(), Some("已切换「空闲会话」"));

    // adopt on a session another chat owns: the force-confirm card, with the
    // owner named in the toast — never an adoption.
    let mut occupied = switch_click_value("adopt");
    occupied["session_id"] = serde_json::json!("ses_owned");
    let occupied = switch_click(&app, occupied).await;
    assert!(
        card_text(
            &occupied
                .card
                .expect("the occupied adopt answers the confirm card")
        )
        .contains("强制接管")
    );
    assert_eq!(
        occupied.toast.as_deref(),
        Some("该会话被 隔壁群 占用，请确认是否强制接管")
    );

    // force_adopt: the steal lands and patches to the compact state.
    let mut force = switch_click_value("force_adopt");
    force["session_id"] = serde_json::json!("ses_owned");
    let force = switch_click(&app, force).await;
    assert!(card_text(&force.card.expect("force_adopt patches the card")).contains("已切换到该会话"));
    assert_eq!(force.toast.as_deref(), Some("已切换「被占用」"));
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_owned",
        "force_adopt steals the mapping"
    );
}

/// The switch card's adoption refusals, exact: an unmapped child is refused by
/// both 接管 and 强制接管 with the `/sub attach` pointer, its 建话题 form is
/// refused too, 建话题 without the card's message reference says so, and a
/// session the server no longer lists answers nothing.
#[tokio::test]
async fn switch_card_adoption_refusals_pin_their_exact_toasts() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut child = list_session("ses_c1", "重写渲染", "/work/root", 300);
    child.parent_id = Some("ses_root".into());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child,
        list_session("ses_free", "空闲会话", "/work/free", 200),
    ]);
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_root", "/work/root"),
    )
    .await;

    let child_refusal = "⚠️ 会话「重写渲染」是子任务会话，不能用 `/switch` 接管；请用 \
                         `/sub attach ses_c1` 接管它（该命令只接管当前会话的直接子会话）。";
    for op in ["adopt", "force_adopt"] {
        let mut value = switch_click_value(op);
        value["session_id"] = serde_json::json!("ses_c1");
        let refusal = switch_click(&app, value).await;
        assert!(refusal.card.is_none(), "{op} on a child patches no card");
        assert_eq!(refusal.toast.as_deref(), Some(child_refusal), "{op} refusal");
    }

    // 建话题接管 of a child is refused before any topic work.
    let mut topic_child = switch_click_value("topic_adopt");
    topic_child["session_id"] = serde_json::json!("ses_c1");
    topic_child["open_message_id"] = serde_json::json!("om_switch");
    let topic_child = switch_click(&app, topic_child).await;
    assert!(topic_child.card.is_none());
    assert_eq!(topic_child.toast.as_deref(), Some("子任务会话不支持接管"));

    // A topic needs the card's own message reference.
    let mut topic_no_anchor = switch_click_value("topic_adopt");
    topic_no_anchor["session_id"] = serde_json::json!("ses_free");
    let topic_no_anchor = switch_click(&app, topic_no_anchor).await;
    assert!(topic_no_anchor.card.is_none());
    assert_eq!(
        topic_no_anchor.toast.as_deref(),
        Some("无法创建话题（缺少卡片消息引用）")
    );

    // A stale id names no session: the click goes unanswered.
    let mut stale = switch_click_value("adopt");
    stale["session_id"] = serde_json::json!("ses_gone");
    assert!(
        app.host_action(stale).await.is_none(),
        "an adoption of an unlisted session answers nothing"
    );
}

/// #1436: `/switch` (no keyword) directory scope captures a roots-only,
/// directory-scoped, limit-200 query and finds an old session in that
/// directory even when newer roots elsewhere would fill the global window.
#[tokio::test]
async fn switch_directory_scope_queries_bounded_roots_and_finds_old_session() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions: Vec<_> = (0..205)
        .map(|i| {
            list_session(
                &format!("ses_new_{i}"),
                &format!("新会话{i}"),
                "/work/other",
                10_000 + i,
            )
        })
        .collect();
    sessions.push(list_session("ses_old", "旧目录会话", "/work/old", 1));
    backend.given_sessions(sessions);
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_active", "/work/old"),
    )
    .await;

    send_command(&app, "/switch", "m1").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch card replies");
    assert!(
        card_text(&card).contains("旧目录会话"),
        "the old session in the current directory is listed: {}",
        card_text(&card)
    );
    let captured = queries.lock().await.clone();
    assert_eq!(
        captured,
        vec![crate::backend::types::SessionListQuery {
            parent: crate::backend::types::ParentFilter::RootsOnly,
            directory: Some("/work/old".into()),
            limit: Some(200),
        }],
        "the directory-scoped switch card uses the bounded structural query"
    );
}

/// #1437: an unfiltered `/switch` card reads only the bounded recent-200 root
/// window; hitting that expected boundary shows neutral wording on earlier
/// pages and the older-sessions reminder only on the last page, never the
/// warning notice.
#[tokio::test]
async fn switch_recent_window_is_neutral_and_reminds_only_on_last_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(
        (0..205)
            .map(|i| {
                list_session(
                    &format!("ses_recent_{i}"),
                    &format!("新会话{i}"),
                    "/work/recent",
                    10_000 + i,
                )
            })
            .collect(),
    );
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/switch", "m_recent").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch card replies");
    let text = card_text(&card);
    assert!(
        text.contains(crate::feishu::card::list_notice::SWITCH_RECENT_WINDOW_NOTICE),
        "a capped recent window gets neutral wording: {text}"
    );
    assert!(
        !text.contains(crate::feishu::card::list_notice::TRUNCATED_LIST_NOTICE),
        "the expected window boundary is not the warning notice: {text}"
    );
    assert!(
        !text.contains(crate::feishu::card::list_notice::SWITCH_RECENT_WINDOW_LAST_PAGE_HINT),
        "the older-sessions reminder waits for the last page: {text}"
    );
    assert_eq!(
        *queries.lock().await,
        vec![crate::backend::types::SessionListQuery {
            parent: crate::backend::types::ParentFilter::RootsOnly,
            directory: None,
            limit: Some(200),
        }],
        "the unfiltered /switch card reads only the bounded recent-roots query"
    );

    let flip = serde_json::json!({
        "action": "switch",
        "op": "page",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "keyword": "",
        "scope": "all",
        "page": 34,
    });
    let last = app
        .host_action(flip)
        .await
        .expect("switch page should return a result")
        .card
        .expect("a page flip refreshes the card");
    let last_text = card_text(&last);
    assert!(
        last_text.contains(crate::feishu::card::list_notice::SWITCH_RECENT_WINDOW_NOTICE)
            && last_text.contains(crate::feishu::card::list_notice::SWITCH_RECENT_WINDOW_LAST_PAGE_HINT),
        "the last page keeps the neutral wording and shows the reminder: {last_text}"
    );
    assert!(
        !last_text.contains(crate::feishu::card::list_notice::TRUNCATED_LIST_NOTICE),
        "the last page still carries no warning: {last_text}"
    );
    assert_eq!(
        queries.lock().await.len(),
        1,
        "the page flip reuses the bounded query and never calls the full list"
    );
}

/// #1436: `/switch <keyword>` reads the full list (not the 200-row window)
/// and keeps the thread's own mapped hit first.
#[tokio::test]
async fn switch_keyword_reads_full_list_and_prefers_thread_hits() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_mine", "mine mapped", "/work/a", 100),
        list_session("ses_other", "mine foreign", "/work/a", 200),
    ]);
    let queries = backend.session_list_queries.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_mine", "/work/a"),
    )
    .await;

    send_command(&app, "/switch mine", "m1").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_mine",
        "the thread's own mapped session wins"
    );
    assert_eq!(
        *queries.lock().await,
        vec![crate::backend::types::SessionListQuery::default()],
        "the explicit keyword reads the full list"
    );
}

/// #1436: an exact-id `/attach` (`--force` form) and `/switch <id>` resolve
/// through the single-session read even when the full list is truncated and
/// does not carry the target.
#[tokio::test]
async fn exact_id_attach_resolves_outside_a_truncated_full_list_via_single_read() {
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
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    // The mapped owner's directory supplies the V1 single-read scope hint;
    // `--force` steals the mapping into this chat without walking the list.
    send_command(&app, "/switch ses_old --force", "m1").await;
    let entry = app.sessions.lock().await.get_active(&key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_old");
    assert_eq!(entry.directory, "/work/old");
    assert!(
        app.sessions.lock().await.get_active(&old_owner).is_none(),
        "the forced adoption steals the mapping"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the exact-id attach path never walks the session list"
    );
    assert!(
        info_calls.lock().await.iter().any(|id| id == "ses_old"),
        "the single-session read resolved the id: {:?}",
        *info_calls.lock().await
    );
}

/// #1436: a stalled exact-session read is bounded and falls back to the full
/// list instead of hanging `/attach`.
#[tokio::test]
async fn exact_id_attach_times_out_to_the_full_list_fallback() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_slow", "慢会话", "/work/slow", 100)]);
    backend.hang_session_info_reads(1);
    let (app, _platform) = build_app(cfg, backend).await;
    app.external
        .request_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    send_command(&app, "/switch ses_slow --force", "m1").await;
    let entry = app.sessions.lock().await.get_active(&key).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_slow");
    assert_eq!(entry.directory, "/work/slow");
}

/// #1436: `/name` rename clears every cached structural query, not only the
/// default one.
#[tokio::test]
async fn rename_invalidates_every_session_list_query() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_a", "旧名", "/work/a", 100)]);
    let calls = backend.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_a", "/work/a"),
    )
    .await;
    let query_a = crate::backend::types::SessionListQuery {
        directory: Some("/work/a".into()),
        ..Default::default()
    };
    let query_b = crate::backend::types::SessionListQuery {
        directory: Some("/work/b".into()),
        ..Default::default()
    };

    app.core.cached_session_list(query_a.clone()).await.unwrap();
    app.core.cached_session_list(query_b.clone()).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    send_command(&app, "/name 新名字", "m1").await;
    app.core.cached_session_list(query_a).await.unwrap();
    app.core.cached_session_list(query_b).await.unwrap();
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        4,
        "rename clears every cached structural query"
    );
}

/// #1436: a /switch card click resolves its displayed row from the warmed
/// query cache without waiting on a stalled single-session read.
#[tokio::test]
async fn switch_card_adopt_uses_the_warmed_query_cache_without_a_stalled_read() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_home", "家", "/work/home", 100),
        list_session("ses_target", "目标", "/work/home", 200),
    ]);
    let info_calls = backend.session_info_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_home", "/work/home"),
    )
    .await;
    send_command(&app, "/switch", "m_card").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the /switch card replies");
    let mut adopt = card_buttons(&card)
        .into_iter()
        .find(|b| b["value"]["op"] == "adopt" && b["value"]["session_id"] == "ses_target")
        .expect("the target row has an adopt button")["value"]
        .clone();
    adopt["operator_open_id"] = serde_json::json!(crate::bridge::test_support::TEST_HOST);

    let result = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        app.handle_card_action(adopt),
    )
    .await
    .expect("the card click answers from the warmed cache")
    .expect("the adopt returns a result");
    assert!(result.card.is_some(), "the adoption patches the card");
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_target"
    );
    assert!(
        info_calls.lock().await.is_empty(),
        "the displayed row resolves from the warmed query cache with no network read"
    );
}
