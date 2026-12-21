//! `/sync` Codex thread discovery and `/sync follow` notifications (#1441).

use std::sync::Arc;

use crate::backend::types::SessionListInfo;
use crate::bridge::test_support::*;
use crate::config::{ClientKind, ThreadKey};

const COLA: &str = "111111aa-1111-4111-8111-111111111111";
const DESKTOP: &str = "222222bb-2222-4222-8222-222222222222";
const CLI: &str = "333333cc-3333-4333-8333-333333333333";
const OTHER_COLA: &str = "444444dd-4444-4444-8444-444444444444";

fn codex_backend() -> MockBackend {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_client_kind(ClientKind::Codex);
    backend
}

fn codex_thread(id: &str, title: &str, directory: &str, updated: i64, originator: &str) -> SessionListInfo {
    let mut row = list_session(id, title, directory, updated);
    row.originator = Some(originator.to_string());
    row
}

fn history_card_message(card: &serde_json::Value, created_ms: i64) -> crate::feishu::client::ChatMessage {
    crate::feishu::client::ChatMessage {
        message_id: "om_follow_history".into(),
        msg_type: "interactive".into(),
        create_time: created_ms.to_string(),
        chat_id: "chat_1".into(),
        sender: Some(crate::feishu::client::ChatMessageSender {
            id: Some("cli_bot".into()),
            sender_type: Some("app".into()),
        }),
        body: Some(serde_json::json!({"content": card.to_string()})),
    }
}

fn lobby_key() -> ThreadKey {
    ThreadKey::new("chat_1".into(), "chat_1".into())
}

fn sync_cards(cards: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    cards
        .into_iter()
        .filter(|card| card_header(card).contains("发现新的 Codex 会话"))
        .collect()
}

async fn seed_active(app: &Arc<App>, session_id: &str, directory: &str) {
    seed_session(app, session_id, directory).await;
}

/// `/sync` lists the mapped project's recent Codex threads with title,
/// directory, short id, originator and last activity; clicking 接管 maps the
/// thread and the next Feishu prompt targets it.
#[tokio::test]
async fn sync_card_shows_codex_originator_and_id_and_adopts_next_prompt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-card-work");
    let other = fixture_dir("sync-card-other");
    let mut backend = codex_backend();
    backend.given_sessions(vec![
        codex_thread(COLA, "旧会话", &work, now - 300_000, "cola"),
        codex_thread(DESKTOP, "桌面新任务", &work, now - 120_000, "Codex Desktop"),
        codex_thread(CLI, "终端任务", &other, now - 60_000, "codex-tui"),
    ]);
    let queries = backend.session_list_queries.clone();
    let prompts = backend.prompt_sessions.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;

    send_command(&app, "/sync", "m_sync").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("/sync replies with the discovery card");
    let text = card_text(&card);
    assert!(text.contains("桌面新任务"), "title shown: {text}");
    assert!(text.contains(&work), "directory shown: {text}");
    assert!(text.contains("222222b"), "short thread id shown: {text}");
    assert!(text.contains("Desktop"), "originator shown: {text}");
    assert!(text.contains("2m"), "last activity shown: {text}");
    assert!(
        !text.contains("终端任务"),
        "directory scope hides other directories: {text}"
    );
    let queries = queries.lock().await.clone();
    assert!(
        queries.iter().any(|query| {
            query.parent == crate::backend::types::ParentFilter::RootsOnly
                && query.directory.as_deref() == Some(work.as_str())
                && query.limit == Some(crate::feishu::card::list_notice::RECENT_SESSION_WINDOW)
        }),
        "the card uses the bounded recent query: {queries:?}"
    );

    let value = click_value(&card, "adopt", Some(DESKTOP));
    app.host_action_on_message(value, "om_sync_card")
        .await
        .expect("adopt answers the click");
    let key = lobby_key();
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&key)
            .expect("thread mapped")
            .session_id,
        DESKTOP
    );

    app.handle_message(incoming(
        "m_after_sync".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "继续这个任务".into(),
        None,
    ))
    .await;
    wait_for(
        "the next Feishu prompt targets the adopted Codex thread",
        || async {
            prompts
                .lock()
                .await
                .iter()
                .any(|session| session == DESKTOP)
                .then_some(())
        },
    )
    .await;
}

/// Existing `/switch` cards carry the same Codex originator/id/activity fields
/// while keeping the bounded recent query (#1437).
#[tokio::test]
async fn switch_card_carries_codex_originator_and_short_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-switch-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![
        codex_thread(COLA, "旧会话", &work, now - 300_000, "cola"),
        codex_thread(DESKTOP, "桌面新任务", &work, now - 120_000, "Codex Desktop"),
    ]);
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;

    send_command(&app, "/switch", "m_switch").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("/switch replies with its card");
    let text = card_text(&card);
    assert!(text.contains("桌面新任务"), "title shown: {text}");
    assert!(text.contains("222222b"), "short id shown: {text}");
    assert!(text.contains("Desktop"), "originator shown: {text}");
    assert!(text.contains("2m"), "last activity shown: {text}");
    assert!(text.contains("Cola"), "cola-created originator shown: {text}");
    let queries = queries.lock().await.clone();
    assert!(
        queries.iter().all(|query| {
            query.limit == Some(crate::feishu::card::list_notice::RECENT_SESSION_WINDOW)
                && query.directory.as_deref() == Some(work.as_str())
        }),
        "the switch card still reads the bounded recent window: {queries:?}"
    );
}

/// `/sync follow` baselines the project directory, notifies once for a new
/// Desktop/CLI thread across repeated polls and a restart, and leaves the
/// Active Session unchanged until the adopt button is clicked.
#[tokio::test]
async fn sync_follow_notifies_once_across_polls_restart_and_adopts_only_on_click() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-follow-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    backend.given_session_info(codex_thread(
        DESKTOP,
        "桌面新任务",
        &work,
        now - 30_000,
        "Codex Desktop",
    ));
    let snapshots = backend.session_list_sequence.clone();
    let prompts = backend.prompt_sessions.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    let key = lobby_key();

    send_command(&app, "/sync follow", "m_follow").await;
    let replies = platform.texts().await;
    assert!(
        replies
            .iter()
            .any(|text| text.contains("已开启") && text.contains(&work)),
        "enabling follow names the directory: {replies:?}"
    );

    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    let cards = sync_cards(platform.sent_cards().await);
    assert_eq!(cards.len(), 1, "one notification for the new thread");
    let notice = &cards[0];
    let text = card_text(notice);
    assert!(text.contains("桌面新任务"), "title in notification: {text}");
    assert!(text.contains("Desktop"), "originator in notification: {text}");
    assert!(text.contains("222222b"), "short id in notification: {text}");
    assert!(
        card_buttons(notice)
            .iter()
            .any(|button| button["value"]["op"] == "adopt" && button["value"]["session_id"] == DESKTOP),
        "the notification carries one adopt action: {notice}"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        COLA,
        "a notification never replaces the Active Session without a click"
    );

    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "a repeated poll does not notify again"
    );

    // Restart against the same state directory: the persisted seen set keeps
    // the already-notified thread silent.
    let cfg2 = test_config(&session_file);
    let mut backend2 = codex_backend();
    backend2.given_sessions(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let (restarted, restarted_platform) = build_app(cfg2, backend2).await;
    restarted.sync.poll_once(&restarted.flow_handles()).await;
    assert!(
        sync_cards(restarted_platform.sent_cards().await).is_empty(),
        "restart does not repeat the notification"
    );
    assert_eq!(
        restarted
            .sessions
            .lock()
            .await
            .get_active(&key)
            .unwrap()
            .session_id,
        COLA,
        "the restarted process keeps the Active Session too"
    );

    let value = click_value(notice, "adopt", Some(DESKTOP));
    app.host_action_on_message(value, "om_follow_notice")
        .await
        .expect("the adopt click answers");
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        DESKTOP,
        "clicking adopt maps the new thread"
    );
    app.handle_message(incoming(
        "m_follow_prompt".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "接着做".into(),
        None,
    ))
    .await;
    wait_for("the next Feishu prompt targets the followed thread", || async {
        prompts
            .lock()
            .await
            .iter()
            .any(|session| session == DESKTOP)
            .then_some(())
    })
    .await;
}

/// `/sync off` stops notifications; repeated rows/pages and Cola-created
/// threads never produce a notification.
#[tokio::test]
async fn sync_off_stops_notifications_and_duplicate_pages_do_not_notify_twice() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-off-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;

    send_command(&app, "/sync follow", "m_follow").await;
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(OTHER_COLA, "新建的 Cola 会话", &work, now - 20_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    let cards = sync_cards(platform.sent_cards().await);
    assert_eq!(
        cards.len(),
        1,
        "duplicate rows and Cola threads notify only the Desktop thread once"
    );
    assert!(
        !card_text(&cards[0]).contains("新建的 Cola 会话"),
        "a Cola-created thread is not an external notification"
    );

    send_command(&app, "/sync off", "m_off").await;
    let replies = platform.texts().await;
    assert!(
        replies
            .iter()
            .any(|text| text.contains("已关闭 Codex 新会话跟随")),
        "/sync off confirms: {replies:?}"
    );
    assert!(app.sync.status(&lobby_key()).is_none(), "following is disabled");

    snapshots.lock().await.push_back(vec![
        codex_thread(CLI, "终端任务", &work, now - 10_000, "codex-tui"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "no notification arrives after /sync off"
    );
}

/// The background poll loop runs on its injected cadence and delivers the same
/// single notification a direct pass does.
#[tokio::test]
async fn sync_follow_background_loop_polls_and_notifies_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-loop-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync
        .poll_interval_ms
        .store(10, std::sync::atomic::Ordering::Relaxed);
    let sync = Arc::clone(&app.sync);
    let handles = app.flow_handles();
    let task = tokio::spawn(async move {
        let _ = sync.poll_loop(&handles).await;
    });
    wait_for("the background follow loop notifies", || async {
        (!platform.sent_cards().await.is_empty()).then_some(())
    })
    .await;
    task.abort();
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the background loop notifies once"
    );
}

/// A new notification is claimed in the pending set before the send; the
/// confirmation moves it to seen, so a crash anywhere around the send has a
/// durable retry point.
#[tokio::test]
async fn sync_follow_persists_pending_before_send_and_confirms_after() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let sync_file = dir.path().join("codex_sync_follows.json");
    let cfg = test_config(&session_file);
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-claim-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);

    let (entered, release) = platform.pause("send", "chat_1");
    let sync = Arc::clone(&app.sync);
    let handles = app.flow_handles();
    let task = tokio::spawn(async move {
        sync.poll_once(&handles).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("the send pauses after the pending claim is persisted");
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sync_file).unwrap()).unwrap();
    let entry = &sidecar["follows"][0];
    assert!(
        entry["pending"].as_object().unwrap().contains_key(DESKTOP),
        "the id is durable while the send is in flight: {sidecar}"
    );
    assert!(
        !entry["seen"].as_array().unwrap().iter().any(|id| id == DESKTOP),
        "the pending id is not confirmed before send returns: {sidecar}"
    );
    release.notify_one();
    task.await.unwrap();

    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sync_file).unwrap()).unwrap();
    let entry = &sidecar["follows"][0];
    assert!(
        entry["pending"].as_object().unwrap().is_empty(),
        "the confirmed id leaves pending: {sidecar}"
    );
    assert!(
        entry["seen"].as_array().unwrap().iter().any(|id| id == DESKTOP),
        "the confirmed id is recorded as seen: {sidecar}"
    );
    assert_eq!(sync_cards(platform.sent_cards().await).len(), 1);
}

/// A restart after Feishu accepted the card but before local confirmation
/// retries the same deterministic UUID; Feishu's dedupe answers the prior
/// message id, so no second card is posted and the pending claim clears.
#[tokio::test]
async fn sync_follow_restart_after_send_retries_same_uuid_without_duplicate() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-recover-work");
    let key = lobby_key();
    let uuid = crate::bridge::sync::follow_notification_uuid(&key, DESKTOP);
    let mut pending = serde_json::Map::new();
    pending.insert(DESKTOP.into(), serde_json::json!(now));
    let sidecar = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION,
        "follows": [{
            "thread_key": {"chat_id": "chat_1", "thread_id": "chat_1"},
            "directory": work,
            "seen": [COLA],
            "pending": pending,
        }],
    });
    std::fs::write(
        dir.path().join("codex_sync_follows.json"),
        serde_json::to_string(&sidecar).unwrap(),
    )
    .unwrap();
    let mut backend = codex_backend();
    backend.given_sessions(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let platform = Arc::new(RecordingPlatform::new());
    platform.given_sent_uuid(&uuid, "om_already_sent");
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());

    app.sync.poll_once(&app.flow_handles()).await;

    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "the deduped retry does not post a second card"
    );
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("codex_sync_follows.json")).unwrap())
            .unwrap();
    let entry = &sidecar["follows"][0];
    assert!(
        entry["pending"].as_object().unwrap().is_empty(),
        "the retry confirms the pending claim: {sidecar}"
    );
    assert!(
        entry["seen"].as_array().unwrap().iter().any(|id| id == DESKTOP),
        "the confirmed id moves to seen: {sidecar}"
    );
}

/// A pending claim whose one-hour UUID dedupe window has expired scans the
/// conversation history for its embedded marker; a found card is confirmed
/// without posting a second one.
#[tokio::test]
async fn sync_follow_restart_after_uuid_window_reconciles_history_without_duplicate() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-history-work");
    let key = lobby_key();
    let desktop = codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop");
    let uuid = crate::bridge::sync::follow_notification_uuid(&key, DESKTOP);
    let card = crate::feishu::card::thread_row::build_sync_notification_card(&key, &desktop, now, &uuid);
    let mut pending = serde_json::Map::new();
    pending.insert(DESKTOP.into(), serde_json::json!(now - 2 * 60 * 60 * 1000));
    let sidecar = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION,
        "follows": [{
            "thread_key": {"chat_id": "chat_1", "thread_id": "chat_1"},
            "directory": work,
            "seen": [COLA],
            "pending": pending,
        }],
    });
    let sync_file = dir.path().join("codex_sync_follows.json");
    std::fs::write(&sync_file, serde_json::to_string(&sidecar).unwrap()).unwrap();

    let mut backend = codex_backend();
    backend.given_sessions(vec![
        desktop,
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let platform = Arc::new(RecordingPlatform::new());
    platform.given_message_history("chat", "chat_1", vec![history_card_message(&card, now)]);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());

    app.sync.poll_once(&app.flow_handles()).await;

    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "the history marker confirms the earlier card without posting another"
    );
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sync_file).unwrap()).unwrap();
    let entry = &sidecar["follows"][0];
    assert!(entry["pending"].as_object().unwrap().is_empty());
    assert!(entry["seen"].as_array().unwrap().iter().any(|id| id == DESKTOP));
}

/// With no matching card in history, a pending claim older than the UUID
/// window sends its one notification and confirms it.
#[tokio::test]
async fn sync_follow_restart_after_uuid_window_sends_when_history_is_missing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-history-missing-work");
    let mut pending = serde_json::Map::new();
    pending.insert(DESKTOP.into(), serde_json::json!(now - 2 * 60 * 60 * 1000));
    let sidecar = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION,
        "follows": [{
            "thread_key": {"chat_id": "chat_1", "thread_id": "chat_1"},
            "directory": work,
            "seen": [COLA],
            "pending": pending,
        }],
    });
    let sync_file = dir.path().join("codex_sync_follows.json");
    std::fs::write(&sync_file, serde_json::to_string(&sidecar).unwrap()).unwrap();

    let mut backend = codex_backend();
    backend.given_sessions(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());

    app.sync.poll_once(&app.flow_handles()).await;

    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the missing notification is sent once"
    );
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sync_file).unwrap()).unwrap();
    let entry = &sidecar["follows"][0];
    assert!(entry["pending"].as_object().unwrap().is_empty());
    assert!(entry["seen"].as_array().unwrap().iter().any(|id| id == DESKTOP));
}

/// A failed send keeps the claim pending, and the next poll retries it.
#[tokio::test]
async fn sync_follow_failed_send_stays_pending_and_retries() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-retry-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    platform.fail_send_card(1);

    app.sync.poll_once(&app.flow_handles()).await;
    assert!(sync_cards(platform.sent_cards().await).is_empty());
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("codex_sync_follows.json")).unwrap())
            .unwrap();
    assert!(
        sidecar["follows"][0]["pending"]
            .as_object()
            .unwrap()
            .contains_key(DESKTOP),
        "a failed send stays pending for retry: {sidecar}"
    );
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the next poll retries the pending id once"
    );
}

/// An unsupported newer sidecar version refuses startup and is never
/// rewritten by this build (ADR-0091 decision 5).
#[tokio::test]
async fn sync_refuses_unsupported_sidecar_version_without_rewriting() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let sync_file = dir.path().join("codex_sync_follows.json");
    let newer = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION + 1,
        "follows": [],
    });
    let raw = serde_json::to_string(&newer).unwrap();
    std::fs::write(&sync_file, &raw).unwrap();
    let backend = codex_backend();
    let platform = Arc::new(RecordingPlatform::new());

    let err = match App::new(test_config(&session_file), Arc::new(backend), platform) {
        Ok(_) => panic!("an unsupported sync sidecar version must refuse startup"),
        Err(error) => error,
    };
    assert!(
        err.to_string().contains("unsupported format version"),
        "the failure names the unsupported version: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&sync_file).unwrap(),
        raw,
        "the newer sidecar stays untouched"
    );
}

/// A failed write of the enable baseline reports that following was not
/// enabled instead of claiming success while memory has no follow entry.
#[tokio::test]
async fn sync_follow_enable_persist_failure_reports_not_enabled() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let work = fixture_dir("sync-enable-fail-work");
    let now = jiff::Timestamp::now().as_millisecond();
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    // A non-empty directory at the sidecar path makes the atomic rename fail.
    let blocked = dir.path().join("codex_sync_follows.json");
    std::fs::create_dir_all(blocked.join("blocker")).unwrap();
    let (app, platform) = build_app(test_config(&session_file), backend).await;
    seed_active(&app, COLA, &work).await;

    send_command(&app, "/sync follow", "m_follow").await;
    let texts = platform.texts().await;
    assert!(
        texts.iter().any(|text| text.contains("未能开启")),
        "the reply says following was not enabled: {texts:?}"
    );
    assert!(
        app.sync.status(&lobby_key()).is_none(),
        "no in-memory follow exists when the baseline cannot persist"
    );
}

/// `/sync off` waits for an in-flight send to settle before replying, so no
/// notification can arrive after the disabling confirmation.
#[tokio::test]
async fn sync_off_waits_for_in_flight_send_and_prevents_later_notifications() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-off-race-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    let (entered, release) = platform.pause("send", "chat_1");
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let sync = Arc::clone(&app.sync);
    let handles = app.flow_handles();
    let poll = tokio::spawn(async move {
        sync.poll_once(&handles).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("the poll reached the paused send");
    let off_app = Arc::clone(&app);
    let off = tokio::spawn(async move {
        send_command(&off_app, "/sync off", "m_off").await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let texts = platform.texts().await;
    assert!(
        !texts.iter().any(|text| text.contains("已关闭")),
        "the off reply waits for the in-flight send: {texts:?}"
    );

    release.notify_one();
    poll.await.unwrap();
    off.await.unwrap();
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the in-flight card landed before the disable completed"
    );
    let calls = platform.calls.lock().await.clone();
    let send_position = calls
        .iter()
        .position(|call| {
            matches!(call, PlatformCall::SendCard { card, .. }
                if card_header(card).contains("发现新的 Codex 会话"))
        })
        .expect("the notification send is recorded");
    let off_position = calls
        .iter()
        .position(|call| {
            matches!(call, PlatformCall::ReplyText { text, .. }
                if text.contains("已关闭 Codex 新会话跟随"))
        })
        .expect("the off reply is recorded");
    assert!(
        send_position < off_position,
        "the off reply does not precede the in-flight send"
    );

    snapshots.lock().await.push_back(vec![
        codex_thread(CLI, "终端任务", &work, now - 10_000, "codex-tui"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "no notification arrives after /sync off"
    );
}

/// A hung `thread/list` is bounded, so the follow poller returns and a later
/// poll after the server answers still delivers the notification.
#[tokio::test]
async fn sync_follow_hung_list_times_out_and_next_poll_notifies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-hung-list-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let hang = backend.hang_list_sessions.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    app.sync
        .call_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    hang.store(1, std::sync::atomic::Ordering::SeqCst);
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.sync.poll_once(&app.flow_handles()),
    )
    .await
    .expect("a hung thread/list times out instead of stalling the poller");
    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "nothing is notified while the list read is unreadable"
    );

    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the next poll after the hung read notifies once"
    );
}

/// A hung pending-recovery `session_info` read is bounded too, so the poller
/// returns and a later poll still delivers the pending notification.
#[tokio::test]
async fn sync_follow_hung_pending_recovery_times_out_and_next_poll_notifies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-hung-recovery-work");
    let desktop = codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop");
    let mut pending = serde_json::Map::new();
    pending.insert(DESKTOP.into(), serde_json::json!(now));
    let sidecar = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION,
        "follows": [{
            "thread_key": {"chat_id": "chat_1", "thread_id": "chat_1"},
            "directory": work,
            "seen": [COLA],
            "pending": pending,
        }],
    });
    std::fs::write(
        dir.path().join("codex_sync_follows.json"),
        serde_json::to_string(&sidecar).unwrap(),
    )
    .unwrap();
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    backend.given_session_info(desktop);
    backend.hang_session_info_reads(1);
    let (app, platform) = build_app(cfg, backend).await;
    app.sync
        .call_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.sync.poll_once(&app.flow_handles()),
    )
    .await
    .expect("a hung session_info times out instead of stalling the poller");
    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "nothing is notified while the recovery read is unreadable"
    );

    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the next poll recovers the pending id and notifies once"
    );
}

/// A hung Feishu history lookup is bounded too: the poller defers without
/// sending, and the next poll after Feishu answers sends the one card.
#[tokio::test]
async fn sync_follow_hung_history_lookup_times_out_without_sending() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-hung-history-work");
    let mut pending = serde_json::Map::new();
    pending.insert(DESKTOP.into(), serde_json::json!(now - 2 * 60 * 60 * 1000));
    let sidecar = serde_json::json!({
        "version": crate::state::STATE_FORMAT_VERSION,
        "follows": [{
            "thread_key": {"chat_id": "chat_1", "thread_id": "chat_1"},
            "directory": work,
            "seen": [COLA],
            "pending": pending,
        }],
    });
    let sync_file = dir.path().join("codex_sync_follows.json");
    std::fs::write(&sync_file, serde_json::to_string(&sidecar).unwrap()).unwrap();
    let mut backend = codex_backend();
    backend.given_sessions(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    app.sync
        .call_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    platform
        .hang_topic_messages
        .store(1, std::sync::atomic::Ordering::SeqCst);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.sync.poll_once(&app.flow_handles()),
    )
    .await
    .expect("a hung Feishu history lookup times out instead of stalling the poller");
    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "an unreadable history defers without sending"
    );
    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sync_file).unwrap()).unwrap();
    assert!(
        sidecar["follows"][0]["pending"]
            .as_object()
            .unwrap()
            .contains_key(DESKTOP),
        "the pending claim remains after the timeout: {sidecar}"
    );

    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the next poll sends the notification once"
    );
}

/// A hung Feishu send is bounded and leaves the pending claim for the next
/// poll, which sends once.
#[tokio::test]
async fn sync_follow_hung_send_times_out_and_next_poll_notifies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-hung-send-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    let snapshots = backend.session_list_sequence.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    send_command(&app, "/sync follow", "m_follow").await;
    app.sync
        .call_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    let (entered, release) = platform.pause("send", "chat_1");
    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        app.sync.poll_once(&app.flow_handles()),
    )
    .await
    .expect("a hung Feishu send times out instead of stalling the poller");
    tokio::time::timeout(std::time::Duration::from_millis(200), entered.notified())
        .await
        .expect("the send reached the hang gate");
    release.notify_one();
    assert!(
        sync_cards(platform.sent_cards().await).is_empty(),
        "the timed-out send recorded no card"
    );

    snapshots.lock().await.push_back(vec![
        codex_thread(DESKTOP, "桌面新任务", &work, now - 30_000, "Codex Desktop"),
        codex_thread(COLA, "旧会话", &work, now - 600_000, "cola"),
    ]);
    app.sync.poll_once(&app.flow_handles()).await;
    assert_eq!(
        sync_cards(platform.sent_cards().await).len(),
        1,
        "the next poll sends the notification once"
    );
}

/// A hung baseline list during `/sync follow` replies with a timeout and does
/// not enable an empty follow.
#[tokio::test]
async fn sync_follow_hung_baseline_reports_timeout_without_enabling() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let work = fixture_dir("sync-hung-baseline-work");
    let mut backend = codex_backend();
    backend.given_sessions(vec![codex_thread(COLA, "旧会话", &work, now - 600_000, "cola")]);
    backend.hang_session_lists(1);
    let (app, platform) = build_app(cfg, backend).await;
    seed_active(&app, COLA, &work).await;
    app.sync
        .call_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);

    send_command(&app, "/sync follow", "m_follow").await;

    let texts = platform.texts().await;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("超时") && text.contains(&work)),
        "the baseline timeout names the directory: {texts:?}"
    );
    assert!(
        app.sync.status(&lobby_key()).is_none(),
        "a timed-out baseline does not enable following"
    );
}

/// `/sync` is a Codex-client surface and reports itself unavailable on another
/// Agent Client without touching the session list.
#[tokio::test]
async fn sync_is_unavailable_on_a_non_codex_client() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let calls = backend.list_sessions_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/sync", "m_sync").await;
    let texts = platform.texts().await;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("/sync") && text.contains("不可用")),
        "the refusal names the command and its unavailable state: {texts:?}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no session-list read runs for an unsupported client"
    );
}
