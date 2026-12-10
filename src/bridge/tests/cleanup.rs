//! `/dir clean` (#864, ADR-0130): the preview pass, the store-only candidate
//! set, the one-write removal, the waiting-card collect / mirror release, the
//! dead Pending's cover patch, and the worktree / unknown-error guards.

use crate::bridge::test_support::*;
use crate::config::{ConversationKind, SessionEntry, ThreadKey};
use crate::feishu::card::CardState;

fn key() -> ThreadKey {
    ThreadKey::new("chat_1".into(), "chat_1".into())
}

/// A live directory and a removed one, plus one mapped session in each.
struct Fixture {
    _root: tempfile::TempDir,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    release_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    live: String,
    gone: String,
    /// A directory only the server's session list carries: gone, but with no
    /// cola reference, so the cleanup must never touch it.
    server_only: String,
}

async fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let live = root.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let server_only = root.path().join("server-only");
    std::fs::create_dir_all(&server_only).unwrap();
    std::fs::remove_dir_all(&server_only).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_server",
        "服务端独有",
        &server_only.to_string_lossy(),
        100,
    )]);
    let release_calls = backend.release_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    Fixture {
        _root: root,
        app,
        platform,
        release_calls,
        live: live.to_string_lossy().to_string(),
        gone: gone.to_string_lossy().to_string(),
        server_only: server_only.to_string_lossy().to_string(),
    }
}

async fn run(app: &Arc<App>, text: &str, message_id: &str) {
    send_command_in(app, text, key(), message_id, ConversationKind::P2p).await;
}

/// The preview names exactly the store's dead references, counts them, and
/// leaves `sessions.json` byte-for-byte unchanged. A directory that only the
/// server's session list carries is not a candidate.
#[tokio::test]
async fn preview_lists_store_only_gone_references_without_writing() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_live", &fixture.live).await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(
            ThreadKey::new("chat_2".into(), "chat_2".into()),
            fixture.gone.clone(),
        ),
    )
    .await;

    let path = fixture._root.path().join("sessions.json");
    let before = std::fs::read(&path).unwrap();
    run(&fixture.app, "/dir clean", "msg_preview").await;

    let text = fixture.platform.texts().await.last().cloned().unwrap();
    assert!(text.contains("发现 1 个失效目录"), "{text}");
    assert!(text.contains("共 1 条映射、1 个 Pending"), "{text}");
    assert!(text.contains(&fixture.gone), "the dead path is named: {text}");
    assert!(!text.contains(&fixture.live), "a live path is not listed: {text}");
    assert!(
        !text.contains(&fixture.server_only),
        "a server-only directory is not a candidate: {text}"
    );
    assert!(
        text.contains("/dir clean --yes"),
        "the apply form is named: {text}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the preview writes nothing"
    );
}

/// `--yes` removes the dead mapping and the dead Pending in one pass and keeps
/// every live record.
#[tokio::test]
async fn apply_removes_dead_records_only() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_live", &fixture.live).await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let dead_pending_key = ThreadKey::new("chat_2".into(), "chat_2".into());
    let live_pending_key = ThreadKey::new("chat_3".into(), "chat_3".into());
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(dead_pending_key.clone(), fixture.gone.clone()),
    )
    .await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(live_pending_key.clone(), fixture.live.clone()),
    )
    .await;

    run(&fixture.app, "/dir clean --yes", "msg_apply").await;

    let text = fixture.platform.texts().await.last().cloned().unwrap();
    assert!(
        text.contains("已清理 1 条映射、1 个 Pending（1 个失效目录）"),
        "{text}"
    );
    {
        let store = fixture.app.sessions.lock().await;
        assert!(
            store.entry_for_session("ses_dead").is_none(),
            "the dead mapping is gone"
        );
        assert!(
            store.entry_for_session("ses_live").is_some(),
            "the live mapping stays"
        );
        assert!(
            store.pending_for(&dead_pending_key).is_none(),
            "the dead pending is gone"
        );
        assert!(
            store.pending_for(&live_pending_key).is_some(),
            "the live pending stays"
        );
    }
    let saved = std::fs::read_to_string(fixture._root.path().join("sessions.json")).unwrap();
    assert!(
        !saved.contains("ses_dead"),
        "the dead mapping left the file: {saved}"
    );
    assert!(
        saved.contains("ses_live"),
        "the live mapping stayed in the file: {saved}"
    );
}

/// A store with nothing dead says so and does not touch the file.
#[tokio::test]
async fn apply_on_a_live_store_writes_nothing() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_live", &fixture.live).await;
    let path = fixture._root.path().join("sessions.json");
    let before = std::fs::read(&path).unwrap();

    run(&fixture.app, "/dir clean --yes", "msg_none").await;

    assert_eq!(
        fixture.platform.texts().await.last().cloned().unwrap(),
        "没有需要清理的项。"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// `--yes` re-stats: a directory that came back between the preview and the
/// apply is not removed.
#[tokio::test]
async fn apply_skips_a_directory_that_came_back() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_gone", &fixture.gone).await;

    run(&fixture.app, "/dir clean", "msg_preview").await;
    assert!(
        fixture
            .platform
            .texts()
            .await
            .last()
            .unwrap()
            .contains(&fixture.gone),
        "the preview saw it gone"
    );
    std::fs::create_dir_all(&fixture.gone).unwrap();
    run(&fixture.app, "/dir clean --yes", "msg_apply").await;

    assert_eq!(
        fixture.platform.texts().await.last().cloned().unwrap(),
        "没有需要清理的项。"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_gone")
            .is_some(),
        "the mapping survives a restored directory"
    );
}

/// A removed mapping's waiting card is collected and its mirror released.
#[tokio::test]
async fn apply_collects_the_waiting_card_and_releases_the_mirror() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    Turn::seed_card(&fixture.app.cards_handle(), "ses_dead", Some("om_waiting")).await;
    Turn::set_card_state(&fixture.app.cards_handle(), "ses_dead", CardState::Waiting).await;

    run(&fixture.app, "/dir clean --yes", "msg_collect").await;

    let patches = patches_to(&fixture.platform, "om_waiting").await;
    assert_eq!(
        patches.len(),
        1,
        "the waiting card is collected once: {patches:?}"
    );
    assert!(
        card_text(&patches[0]).contains("已切换会话"),
        "the collect names the switch: {}",
        patches[0]
    );
    assert!(
        fixture
            .release_calls
            .lock()
            .await
            .contains(&"ses_dead".to_string()),
        "the client-held stream is released"
    );
}

/// A removed Pending whose topic cover is known gets that cover PATCHed to the
/// gone copy.
#[tokio::test]
async fn apply_patches_a_dead_pendings_topic_cover() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    pending.cover_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;

    run(&fixture.app, "/dir clean --yes", "msg_cover").await;

    let patches = patches_to(&fixture.platform, "om_cover").await;
    assert_eq!(patches.len(), 1, "one cover PATCH: {patches:?}");
    let text = card_text(&patches[0]);
    assert!(
        text.contains("目录已不存在") && text.contains("/dir"),
        "the cover names the gone directory and the route out: {text}"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "the dead pending is removed"
    );
}

/// A worktree Pending is rooted at its SOURCE directory; a live source keeps it,
/// and the not-yet-created checkout target is never part of the candidate set.
#[tokio::test]
async fn apply_keeps_a_worktree_pending_whose_source_is_live() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.live.clone());
    pending.worktree = Some(crate::bridge::session::WorktreeIntent {
        base: "origin/main".into(),
        base_sha: "0123456789abcdef".into(),
        slug: "feat-x".into(),
        branch: "feat/x".into(),
        target: fixture
            ._root
            .path()
            .join("not-created")
            .to_string_lossy()
            .to_string(),
        path: None,
    });
    seed_pending(&fixture.app, pending).await;

    run(&fixture.app, "/dir clean --yes", "msg_worktree").await;

    assert_eq!(
        fixture.platform.texts().await.last().cloned().unwrap(),
        "没有需要清理的项。"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_some(),
        "the worktree pending survives its live source"
    );
}

/// A path that exists but is no longer a directory is a Gone Directory.
#[tokio::test]
async fn apply_treats_a_file_in_the_path_as_gone() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let file = fixture._root.path().join("was-a-dir");
    std::fs::write(&file, b"not a directory").unwrap();
    seed_session(&fixture.app, "ses_file", &file.to_string_lossy()).await;

    run(&fixture.app, "/dir clean --yes", "msg_file").await;

    assert!(
        fixture
            .platform
            .texts()
            .await
            .last()
            .unwrap()
            .contains("已清理 1 条映射"),
        "the file path is gone"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_file")
            .is_none()
    );
}

/// A symlink loop is an unknown stat error, never a Gone Directory: the
/// mapping survives.
#[cfg(unix)]
#[tokio::test]
async fn an_unknown_stat_error_never_removes_a_mapping() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let loop_path = fixture._root.path().join("loop");
    std::os::unix::fs::symlink(&loop_path, &loop_path).unwrap();
    seed_session(&fixture.app, "ses_loop", &loop_path.to_string_lossy()).await;

    run(&fixture.app, "/dir clean --yes", "msg_loop").await;

    assert_eq!(
        fixture.platform.texts().await.last().cloned().unwrap(),
        "没有需要清理的项。"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_loop")
            .is_some(),
        "an unknown error reads as live"
    );
}

/// A refused write reports the failure, leaves every mapping in place, and does
/// not collect a surviving mapping's waiting card (the write comes first).
#[tokio::test]
async fn a_refused_write_reports_and_removes_nothing() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    Turn::seed_card(&fixture.app.cards_handle(), "ses_dead", Some("om_waiting")).await;
    Turn::set_card_state(&fixture.app.cards_handle(), "ses_dead", CardState::Waiting).await;
    fixture.app.sessions.lock().await.fail_writes_after(0);
    let path = fixture._root.path().join("sessions.json");
    let before = std::fs::read(&path).unwrap();

    run(&fixture.app, "/dir clean --yes", "msg_fail").await;

    assert!(
        fixture
            .platform
            .texts()
            .await
            .last()
            .unwrap()
            .contains("清理失败"),
        "the failure is reported"
    );
    assert!(
        patches_to(&fixture.platform, "om_waiting").await.is_empty(),
        "a refused write never collects a surviving mapping's waiting card"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_some(),
        "the refused write leaves the mapping"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// `/dir clean` is refused in a bound topic, like the rest of the `/dir` family.
#[tokio::test]
async fn dir_clean_is_refused_in_a_bound_topic() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let topic = ThreadKey::new("chat_1".into(), "thread_1".into());
    seed_entry(
        &fixture.app,
        SessionEntry::new(topic.clone(), "ses_topic", fixture.live.clone()),
    )
    .await;

    send_command_in(
        &fixture.app,
        "/dir clean",
        topic,
        "msg_topic",
        ConversationKind::Topic,
    )
    .await;

    assert!(
        fixture
            .platform
            .texts()
            .await
            .last()
            .unwrap()
            .contains("话题已绑定会话"),
        "the bound topic refuses the global cleanup"
    );
}

/// The topic-open write persists the cover id, so a pending written before a
/// restart still has a cover to patch.
#[tokio::test]
async fn opening_a_topic_persists_the_cover_id() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    crate::bridge::topic::open_topic(
        &fixture.app.core.topic_handles(),
        "chat_1",
        "msg_topic_cmd",
        crate::bridge::topic::TopicOpening::Fresh {
            directory: fixture.live.clone(),
            name: None,
            worktree: None,
        },
    )
    .await
    .expect("the topic opens");
    let topic = ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let pending = fixture
        .app
        .sessions
        .lock()
        .await
        .pending_for(&topic)
        .cloned()
        .expect("a pending is declared");
    assert_eq!(
        pending.cover_root.as_deref(),
        Some("msg_sent"),
        "the sent cover id is persisted on the pending"
    );
}

/// Every pending-replacement path carries the persisted cover id.
#[tokio::test]
async fn a_replacement_pending_keeps_the_cover_root() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let other = fixture._root.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mut original = crate::bridge::session::PendingEntry::new(key(), fixture.live.clone());
    original.topic_root = Some("om_root".into());
    original.cover_root = Some("om_cover".into());
    seed_pending(&fixture.app, original).await;

    run(
        &fixture.app,
        &format!("/dir {}", other.to_string_lossy()),
        "msg_replace",
    )
    .await;

    let pending = fixture
        .app
        .sessions
        .lock()
        .await
        .pending_for(&key())
        .cloned()
        .expect("the replacement is declared");
    assert_eq!(pending.cover_root.as_deref(), Some("om_cover"));
}

/// The stat pass refuses when every worker slot is held — the bound that stops
/// a stalled mount from parking one blocking thread per command.
#[tokio::test]
async fn a_stat_pass_with_no_free_worker_slot_refuses() {
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let held = slots.clone().acquire_owned().await.unwrap();
    assert!(
        crate::bridge::cleanup::gone_directories_with(
            vec!["/nonexistent".to_string()],
            std::time::Duration::from_secs(1),
            slots.clone(),
        )
        .await
        .is_none()
    );
    drop(held);
}

/// A pass that exceeds its budget refuses, so `/dir clean` answers a timeout
/// and never reaches the store write.
#[tokio::test]
async fn a_stat_pass_that_exceeds_its_budget_refuses() {
    let dirs: Vec<String> = (0..10_000)
        .map(|index| format!("/nonexistent/gone-{index}"))
        .collect();
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    assert!(
        crate::bridge::cleanup::gone_directories_with(dirs, std::time::Duration::from_nanos(1), slots,)
            .await
            .is_none()
    );
}
