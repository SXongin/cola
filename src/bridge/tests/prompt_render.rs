use crate::bridge::test_support::*;

use crate::backend::{
    MessageId, MessageRole, MessageTime, Part, SessionTranscript, ToolCall, ToolIdentity, ToolOutput,
    ToolStatus, TranscriptMessage,
};

/// #378: the kill-shaped orphan — a run the server was killed in: no
/// completion stamp, a `running` tool part whose newest activity long predates
/// the Turn anchor (verified on 2.0.18: a restart settles neither), and the
/// failure the server had recorded before it died.
fn orphaned_in_flight_message(
    created: i64,
    tool_started: i64,
    output: &str,
    error: Option<&str>,
) -> TranscriptMessage {
    TranscriptMessage {
        id: MessageId::new("msg_zombie"),
        role: MessageRole::Assistant,
        time: Some(MessageTime {
            created,
            completed: None,
        }),
        model: None,
        tokens: None,
        error: error.map(crate::backend::MessageError::from),
        parts: vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "bash".into(),
                call_id: "call_zombie".into(),
            },
            status: ToolStatus::Running,
            started_at: Some(tool_started),
            input: Some(serde_json::json!({ "command": "sleep 120" })),
            metadata: None,
            output: ToolOutput {
                raw: Some(serde_json::json!(output)),
                blocks: Vec::new(),
                error: None,
            },
            ..ToolCall::default()
        })],
    }
}

#[tokio::test]
async fn handle_prompt_renders_reasoning_tools_and_text() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "分析一下目录".into(),
        None,
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    // First call must be the Loading reply card.
    assert!(matches!(calls.first(), Some(PlatformCall::ReplyCard { .. })));
    // At least one card update (flush) must follow.
    let updates = platform.updated_cards().await;
    assert!(!updates.is_empty(), "expected card updates, got: {:?}", calls);

    let final_card = updates.last().unwrap().clone();
    let text = final_card.to_string();
    assert!(text.contains("✅"), "final header should be Done: {}", text);
    assert!(text.contains("推理过程"), "reasoning panel missing: {}", text);
    assert!(text.contains("bash"), "tool panel missing: {}", text);
    assert!(
        text.contains("当前目录有 src/ 和 Cargo.toml。"),
        "text missing: {}",
        text
    );
    assert!(text.contains("ls -la"), "tool input missing: {}", text);
}

/// ADR-0019: the Turn Footer's work context is captured at turn start AND
/// refreshed at turn end — the final card shows the branch the AI landed on
/// (here one it created and committed to), not the one it started from.
#[tokio::test]
async fn turn_footer_shows_the_branch_the_ai_landed_on() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    cfg.bridge.work_dir = Some(repo_path.clone());

    let mut mock = MockBackend::new(realistic_parts());
    mock.on_prompt(move || {
        // The AI's work: branch off and commit — the tree ends clean.
        git_in(&repo_path, &["switch", "-c", "feat/ai-work"]);
        std::fs::write(repo_path.join("b.txt"), "done").unwrap();
        git_in(&repo_path, &["add", "b.txt"]);
        git_in(&repo_path, &["commit", "-m", "ai work"]);
    });
    let (app, platform) = build_app(cfg, mock).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "干个活".into(),
        None,
    ))
    .await;

    let text = final_card(&platform).await.to_string();
    assert!(
        text.contains("· feat/ai-work"),
        "final footer must show the end branch: {text}"
    );
    assert!(
        !text.contains("· main"),
        "the start branch must be gone from the final card: {text}"
    );
    assert!(
        !text.contains("⚠"),
        "a committed tree must not show the dirty marker: {text}"
    );
}

/// ADR-0019: a turn that ends with uncommitted changes lights the ⚠ on the
/// final card even though the tree was clean when the turn started.
#[tokio::test]
async fn turn_footer_shows_dirty_left_by_the_ai() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    cfg.bridge.work_dir = Some(repo_path.clone());

    let mut mock = MockBackend::new(realistic_parts());
    mock.on_prompt(move || {
        std::fs::write(repo_path.join("uncommitted.txt"), "left behind").unwrap();
    });
    let (app, platform) = build_app(cfg, mock).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "改点东西".into(),
        None,
    ))
    .await;

    let text = final_card(&platform).await.to_string();
    assert!(
        text.contains("· main ⚠"),
        "final footer must show the AI's uncommitted changes: {text}"
    );
}

/// #1219: a long Turn samples HEAD on a cadence. When the AI switches branch
/// mid-turn, BOTH footer halves are re-read into one snapshot and the live card
/// is patched before the turn's final flush — never the new branch beside the
/// old branch's ⚠.
#[tokio::test]
async fn a_mid_turn_branch_switch_refreshes_both_footer_halves() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    // The turn starts on a dirty `main`: the start capture shows `main ⚠`.
    std::fs::write(repo_path.join("wip.txt"), "work in progress").unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    let cards = app.cards_handle();
    let sid = "ses_mid_turn_branch";
    Turn::seed_card(&cards, sid, Some("om_mid_turn")).await;
    Turn::seed_work_context(&cards, sid, &repo_path.to_string_lossy()).await;
    assert_eq!(
        Turn::card_work_context(&cards, sid)
            .await
            .map(|(_, branch, _, dirty, _)| (branch, dirty)),
        Some((Some("main".to_string()), true)),
        "the start snapshot pairs main with its dirty tree"
    );

    // An unchanged HEAD is the cheap path: it takes no full read.
    assert!(!Turn::probe_work_context(&cards, sid).await);

    // The AI's mid-turn work: branch off and commit everything.
    git_in(&repo_path, &["switch", "-c", "feat/ai-work"]);
    git_in(&repo_path, &["add", "wip.txt"]);
    git_in(&repo_path, &["commit", "-m", "mid-turn work"]);

    assert!(
        Turn::probe_work_context(&cards, sid).await,
        "the probe sees the new HEAD and takes a full read"
    );
    assert_eq!(
        Turn::card_work_context(&cards, sid)
            .await
            .map(|(_, branch, _, dirty, _)| (branch, dirty)),
        Some((Some("feat/ai-work".to_string()), false)),
        "both halves came from the SAME read: the new branch and its clean tree"
    );
    let text = platform
        .updated_cards()
        .await
        .last()
        .map(|card| card.to_string())
        .unwrap_or_default();
    assert!(
        text.contains("· feat/ai-work"),
        "the live card carries the new branch: {text}"
    );
    assert!(
        !text.contains("⚠"),
        "the clean tree drops the start capture's ⚠: {text}"
    );
    assert!(!text.contains("· main"), "the old branch is gone: {text}");
}

/// #1219: a changed HEAD whose full read fails keeps the last snapshot — the
/// new branch must never appear beside the old branch's tree.
#[tokio::test]
async fn a_failed_mid_turn_read_keeps_the_last_footer_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    std::fs::write(repo_path.join("wip.txt"), "wip").unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    let cards = app.cards_handle();
    let sid = "ses_mid_turn_failed_read";
    Turn::seed_card(&cards, sid, Some("om_failed_read")).await;
    Turn::seed_work_context(&cards, sid, &repo_path.to_string_lossy()).await;

    // HEAD moves, then the index breaks: the probe sees the change but the
    // full read's status half fails.
    git_in(&repo_path, &["branch", "feat/ai-work"]);
    git_in(&repo_path, &["switch", "-f", "feat/ai-work"]);
    break_git_index(&repo_path);

    assert!(
        !Turn::probe_work_context(&cards, sid).await,
        "a failed full read refreshes nothing"
    );
    assert_eq!(
        Turn::card_work_context(&cards, sid)
            .await
            .map(|(_, branch, _, dirty, _)| (branch, dirty)),
        Some((Some("main".to_string()), true)),
        "the start snapshot stays whole: no new branch beside the old ⚠"
    );
}

/// #1219 acceptance 6: the integrated polling path runs no full read when HEAD
/// is unchanged. A FIFO index stalls any `status` for the 5 s read bound, so a
/// sub-2 s return proves the path never opened the index — the counterpart of
/// [`a_stalled_full_read_does_not_wedge_the_probe`], which changes HEAD first.
#[cfg(unix)]
#[tokio::test]
async fn an_unchanged_head_probe_never_reads_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    let cards = app.cards_handle();
    let sid = "ses_probe_unchanged";
    Turn::seed_card(&cards, sid, Some("om_probe_unchanged")).await;
    Turn::seed_work_context(&cards, sid, &repo_path.to_string_lossy()).await;
    stall_git_index(&repo_path);

    let started = tokio::time::Instant::now();
    assert!(
        !Turn::probe_work_context(&cards, sid).await,
        "an unchanged HEAD is the cheap path"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "a status call would stall on the FIFO for the 5 s read bound: {:?}",
        started.elapsed()
    );
}

/// #1219: a full read that stalls (the FIFO index blocks `status` forever) is
/// bounded, so the probe returns to its cadence instead of wedging on one
/// checkout, and the last snapshot stays.
#[cfg(unix)]
#[tokio::test]
async fn a_stalled_full_read_does_not_wedge_the_probe() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    std::fs::write(repo_path.join("wip.txt"), "wip").unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    let cards = app.cards_handle();
    let sid = "ses_probe_stalled_read";
    Turn::seed_card(&cards, sid, Some("om_stalled_read")).await;
    Turn::seed_work_context(&cards, sid, &repo_path.to_string_lossy()).await;

    git_in(&repo_path, &["branch", "feat/ai-work"]);
    git_in(&repo_path, &["switch", "-f", "feat/ai-work"]);
    stall_git_index(&repo_path);

    let started = tokio::time::Instant::now();
    assert!(
        !Turn::probe_work_context(&cards, sid).await,
        "a timed-out read refreshes nothing"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "the probe must bound its read, not wedge: {:?}",
        started.elapsed()
    );
    assert_eq!(
        Turn::card_work_context(&cards, sid)
            .await
            .map(|(_, branch, _, dirty, _)| (branch, dirty)),
        Some((Some("main".to_string()), true)),
        "the stalled read keeps the last snapshot"
    );
}

/// ADR-0019: a PARTIAL turn-end read — the branch still resolves but the
/// `status` command fails (e.g. index lock contention) — must keep the
/// start capture. A failed status read is not a clean tree; clearing the
/// start ⚠ would silently lie about the working tree.
#[tokio::test]
async fn turn_footer_keeps_start_capture_when_the_end_status_read_fails() {
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let repo_path = repo.path().to_path_buf();
    // The tree starts dirty (untracked file): the start card shows `main ⚠`.
    std::fs::write(repo_path.join("pre-existing.txt"), "wip").unwrap();
    let mut cfg = test_config(&dir.path().join("sessions.json"));
    cfg.bridge.work_dir = Some(repo_path.clone());

    let mut mock = MockBackend::new(realistic_parts());
    mock.on_prompt(move || {
        // Break the index mid-turn: `rev-parse` reads HEAD and still
        // resolves `main`, while `git status --porcelain` fails.
        break_git_index(&repo_path);
    });
    let (app, platform) = build_app(cfg, mock).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "干点活".into(),
        None,
    ))
    .await;

    let text = final_card(&platform).await.to_string();
    assert!(
        text.contains("· main ⚠"),
        "a failed end read must keep the start capture: {text}"
    );
}

#[tokio::test]
async fn prompt_error_renders_error_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.fail_prompt("Streaming response failed: [503] The request queue is full.");
    let (app, platform) = build_app(cfg, backend).await;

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
    let updates: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !updates.is_empty(),
        "expected an error card update, got: {:?}",
        calls
    );
    let card = updates.last().unwrap().to_string();
    assert!(card.contains("❌"), "error card header missing: {}", card);
    assert!(card.contains("503"), "error text missing: {}", card);
}

/// A failure the server recorded on the assistant message (V1's `info.error`,
/// V2's message `error`) ends the submitted turn as an Error card: the
/// async-native Turn reads the turn's failure from the transcript it observes,
/// not from a blocking prompt response (ADR-0056).
#[tokio::test]
async fn transcript_recorded_failure_renders_error_card() {
    use crate::backend::{MessageRole, SessionTranscript};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // The turn the server settled: the admitted user message plus an assistant
    // message carrying the provider failure.
    let mut failed = typed_message(
        "msg_assist",
        MessageRole::Assistant,
        Some(2_000),
        vec![text_part("部分回答")],
    );
    failed.error = Some("provider 503".into());
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            typed_message(
                "msg_cola_failed",
                MessageRole::User,
                Some(1_000),
                vec![text_part("hi")],
            ),
            failed,
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);

    let context = crate::bridge::turn::PromptContext {
        session_id: "ses_test".into(),
        thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        text: "hi".into(),
        message_id: "msg_1".into(),
        subtitle: "p2p".into(),
        is_recovery: false,
        expected_anchor: None,
        requester_open_id: None,
        is_group: false,
        cola_message_id: Some("msg_cola_failed".into()),
        files: Vec::new(),
        skills: Vec::new(),
        skill_display: crate::feishu::card::skill::SkillDisplay::default(),
        advisory_live: false,
    };
    crate::bridge::turn::Turn::run(&app.turn_handles(), context)
        .await
        .unwrap();

    let final_card = platform.updated_cards().await.last().cloned().unwrap();
    let text = final_card.to_string();
    assert!(text.contains("❌"), "error card header missing: {text}");
    assert!(
        text.contains("provider 503"),
        "the transcript's failure must reach the card: {text}"
    );
    assert!(
        text.contains("部分回答"),
        "content produced before the failure still renders: {text}"
    );
}

/// The error-card retry's shape: a failed step followed by a clean one in the
/// SAME turn (the server re-runs a failed retry as a new step under the same
/// user anchor) must finish Done — the newest assistant message is
/// authoritative, so a recovered earlier step is not a failure.
#[tokio::test]
async fn transcript_recovered_step_finishes_done() {
    use crate::backend::{MessageRole, SessionTranscript};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut failed = typed_message(
        "msg_failed",
        MessageRole::Assistant,
        Some(2_000),
        vec![text_part("失败的一步")],
    );
    failed.error = Some("provider 503".into());
    let recovered = typed_message(
        "msg_recovered",
        MessageRole::Assistant,
        Some(3_000),
        realistic_parts(),
    );
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            typed_message(
                "msg_cola_recovered",
                MessageRole::User,
                Some(1_000),
                vec![text_part("hi")],
            ),
            failed,
            recovered,
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);

    let context = crate::bridge::turn::PromptContext {
        session_id: "ses_test".into(),
        thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        text: "hi".into(),
        message_id: "msg_1".into(),
        subtitle: "p2p".into(),
        is_recovery: false,
        expected_anchor: None,
        requester_open_id: None,
        is_group: false,
        cola_message_id: Some("msg_cola_recovered".into()),
        files: Vec::new(),
        skills: Vec::new(),
        skill_display: crate::feishu::card::skill::SkillDisplay::default(),
        advisory_live: false,
    };
    crate::bridge::turn::Turn::run(&app.turn_handles(), context)
        .await
        .unwrap();

    let final_card = platform.updated_cards().await.last().cloned().unwrap();
    let text = final_card.to_string();
    assert!(
        text.contains("✅"),
        "a recovered trailing step must finish Done: {text}"
    );
    assert!(
        !text.contains("provider 503"),
        "the recovered failure must not surface: {text}"
    );
}

#[tokio::test]
async fn group_completion_sends_notice_to_requester() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

    app.handle_message(incoming(
        "msg_1".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "hi".into(),
        Some(TEST_HOST.into()),
    ))
    .await;

    // The notice's send is spawned (#650): await it before asserting.
    super::drain::wait_for_notice(&platform).await;
    let calls = platform.calls.lock().await.clone();
    let notices: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::CompletionNotice {
                reply_to,
                open_id,
                text,
                ..
            } => Some((reply_to.clone(), open_id.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        vec![(
            "msg_1".to_string(),
            TEST_HOST.to_string(),
            "✅ 已完成。".to_string()
        )]
    );
}

#[tokio::test]
async fn group_completion_at_mentions_requester_when_name_resolvable() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut rp = RecordingPlatform::new();
    rp.user_names.insert(TEST_HOST.to_string(), "李明".to_string());
    let platform = Arc::new(rp);
    let app = Arc::new(
        App::new(
            cfg,
            Arc::new(MockBackend::new(realistic_parts())),
            platform.clone(),
        )
        .unwrap(),
    );

    app.handle_message(incoming(
        "msg_1".into(),
        "oc_group_1".into(),
        "group".into(),
        None,
        "hi".into(),
        Some(TEST_HOST.into()),
    ))
    .await;

    // The notice's send is spawned (#650): await it before asserting.
    super::drain::wait_for_notice(&platform).await;
    let calls = platform.calls.lock().await.clone();
    let notices: Vec<_> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::CompletionNotice {
                reply_to,
                open_id,
                name,
                text,
            } => Some((reply_to.clone(), open_id.clone(), name.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        vec![(
            "msg_1".to_string(),
            TEST_HOST.to_string(),
            Some("李明".to_string()),
            "✅ 已完成。".to_string()
        )]
    );
}

#[tokio::test]
async fn p2p_prompt_sends_no_completion_notice() {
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
        Some(TEST_HOST.into()),
    ))
    .await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::CompletionNotice { .. })),
        "p2p must not send a completion notice: {:?}",
        calls
    );
}

#[tokio::test]
async fn subtitle_falls_back_to_id_tail_without_server_title() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_01ba0ed03ffeRvYNWua6mg8d9c".into(),
            directory: "/tmp/x".into(),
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

    // No server title → the id-tail alone identifies the session (no cola
    // side name to fall back on; the current prompt is never echoed).
    assert_eq!(
        crate::bridge::turn::Turn::session_subtitle(&app.sessions_handle(), &app.client, &key, "另一个问题")
            .await,
        "01ba0ed"
    );
    assert_eq!(
        crate::bridge::turn::Turn::session_subtitle(&app.sessions_handle(), &app.client, &key, "你好").await,
        "01ba0ed"
    );
}

/// The session-title fetch must degrade, not hang the turn, when the
/// server swallows the request — a freshly spawned Owned Server's startup
/// window is exactly this: the first request is read but never dispatched
/// (the Lazy Start silent-hang incident).
#[tokio::test]
async fn subtitle_degrades_when_session_info_hangs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mock = MockBackend::new(realistic_parts());
    mock.hang_session_info_reads(usize::MAX);
    let (app, _) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_01ba0ed03ffeRvYNWua6mg8d9c".into(),
            directory: "/tmp/x".into(),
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
    // The fetch hangs forever; the subtitle must still return (id-tail
    // only) within the bound instead of hanging the prompt flow.
    let subtitle = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        crate::bridge::turn::Turn::session_subtitle(&app.sessions_handle(), &app.client, &key, "问题"),
    )
    .await
    .expect("session_subtitle must not hang when session_info never returns");
    assert_eq!(subtitle, "01ba0ed");
}

/// The Lazy Start readiness probe must never walk the session list: a store
/// too large to list within the per-attempt bound must still pass on the
/// first lightweight probe, without invoking `list_sessions` at all.
#[tokio::test]
async fn readiness_wait_uses_the_lightweight_probe_not_the_session_list() {
    let mock = MockBackend::new(realistic_parts());
    mock.hang_session_lists(usize::MAX);
    let list_calls = mock.list_sessions_calls.clone();
    let probe_calls = mock.readiness_probe_calls.clone();
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_secs(10)),
    )
    .await
    .expect("readiness must not wait on list_sessions");
    assert!(
        result.is_ok(),
        "a responding lightweight probe is readiness: {result:?}"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "readiness must not invoke list_sessions"
    );
    assert_eq!(
        probe_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first probe response returns Ok without retrying"
    );
}

/// The Lazy Start readiness probe must keep retrying through wedged
/// attempts (the spawned server's startup window) and only return once
/// the server actually answers the lightweight probe.
#[tokio::test(start_paused = true)]
async fn readiness_wait_recovers_after_wedged_attempts() {
    let mock = MockBackend::new(realistic_parts());
    mock.hang_readiness_probes(2);
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let result = crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_secs(10)).await;
    assert!(
        result.is_ok(),
        "readiness wait must recover after the startup window: {result:?}"
    );
}

/// A server that never serves a request must fail the readiness wait, so
/// the lazy start reports the failure instead of hanging the turn
/// silently.
#[tokio::test(start_paused = true)]
async fn readiness_wait_fails_when_server_never_serves() {
    let mock = MockBackend::new(realistic_parts());
    mock.hang_readiness_probes(usize::MAX);
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let result = crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_secs(2)).await;
    assert!(
        result.is_err(),
        "readiness wait must fail when the server never serves"
    );
}

/// A slow-but-live cold start: one lightweight probe that takes longer than
/// the old 1.5 s bound but answers inside the attempt bound must be accepted,
/// not cancelled forever as "never served a request" (#1394).
#[tokio::test(start_paused = true)]
async fn readiness_wait_accepts_a_slow_but_answering_probe() {
    let mock = MockBackend::new(realistic_parts());
    mock.delay_readiness_probes(std::time::Duration::from_secs(2));
    let probes = mock.readiness_probe_calls.clone();
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let result = crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_secs(10)).await;
    assert!(
        result.is_ok(),
        "a probe that answers after 2 s is readiness: {result:?}"
    );
    assert!(
        probes.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the slow probe must be allowed to finish"
    );
}

/// Timeout evidence must let a slow start be distinguished from a wedged one:
/// it names the attempt count and the last transport failure (#1394).
#[tokio::test]
async fn readiness_wait_timeout_evidence_names_attempts_and_last_failure() {
    let mock = MockBackend::new(realistic_parts());
    mock.fail_readiness_probes();
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let error = crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_millis(700))
        .await
        .expect_err("a failing probe never becomes ready");
    assert!(
        error.contains("accepted connections but never served a request within 700ms"),
        "the neutral evidence keeps its prefix: {error}"
    );
    let (_, last_failure) = error
        .split_once("probes; last failure: ")
        .expect("the evidence names the attempt count and last failure");
    let last_failure = last_failure.to_ascii_lowercase();
    assert!(
        last_failure.contains("connect")
            || last_failure.contains("refused")
            || last_failure.contains("timed out"),
        "the transport cause itself is in the evidence, not just the prefix: {error}"
    );
}

/// The per-attempt bound is what turns a wedged probe into a diagnosable
/// failure; the evidence must name it instead of looking like an empty wait
/// (#1394).
#[tokio::test(start_paused = true)]
async fn readiness_wait_timeout_reports_an_unanswered_probe_bound() {
    let mock = MockBackend::new(realistic_parts());
    mock.hang_readiness_probes(usize::MAX);
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let error = crate::backend::wait_for_server_ready(&*backend, std::time::Duration::from_secs(6))
        .await
        .expect_err("a wedged probe never becomes ready");
    assert!(
        error.contains("last failure: no response within 5000ms"),
        "the evidence names the per-attempt timeout: {error}"
    );
}

/// A server default title (`New session - ...`) is treated as absent — the
/// id-tail is shown until the server generates a real title.
#[tokio::test]
async fn subtitle_ignores_server_default_title() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_title("ses_00ea4e77cffez1fo4wrNuJyHF0", "New session - 2026-08-28");
    let (app, _) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_00ea4e77cffez1fo4wrNuJyHF0".into(),
            directory: "/tmp/y".into(),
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
    assert_eq!(
        crate::bridge::turn::Turn::session_subtitle(&app.sessions_handle(), &app.client, &key, "另一个问题")
            .await,
        "00ea4e7"
    );
}

/// The card subtitle prefers the OpenCode server's own session title (what
/// OpenChamber shows), not cola's `/new`-generated names.
#[tokio::test]
async fn subtitle_prefers_server_title() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_title("ses_test", "OpenChamber 显示的标题");
    let (app, _) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_test".into(),
            directory: "/tmp/x".into(),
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
    assert_eq!(
        crate::bridge::turn::Turn::session_subtitle(&app.sessions_handle(), &app.client, &key, "问题").await,
        "OpenChamber 显示的标题 · test"
    );
}

#[tokio::test]
async fn long_answer_splits_across_cards_no_plain_text() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_prompt("hi", long_answer_parts());
    let (app, platform) = build_app(cfg, backend).await;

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
    // Every message cola sent must be a CARD (ReplyCard / UpdateMessage) —
    // no separate plain-text message for long answers.
    assert!(
        calls.iter().all(|c| {
            matches!(
                c,
                PlatformCall::ReplyCard { .. } | PlatformCall::UpdateMessage { .. }
            )
        }),
        "long answer must stay on cards, got: {:?}",
        calls
    );
    // The FULL text must be present across the cards (not truncated).
    let all_cards: String = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card.to_string()),
            PlatformCall::UpdateMessage { card, .. } => Some(card.to_string()),
            _ => None,
        })
        .collect();
    assert!(
        all_cards.contains("很长的回答。"),
        "full answer must appear on a card: {}",
        all_cards
    );
    let expected = "很长的回答。".repeat(1200);
    assert!(
        all_cards.chars().filter(|c| *c != '"').count() >= expected.chars().count(),
        "all text must be delivered (preview-only would lose the tail)"
    );
}

#[tokio::test]
async fn short_answer_stays_in_card_no_extra_message() {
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
    assert!(
        calls.iter().all(|c| matches!(
            c,
            PlatformCall::ReplyCard { .. } | PlatformCall::UpdateMessage { .. }
        )),
        "answer must stay on cards: {:?}",
        calls
    );
}

/// ADR-0044: the shared render poll refreshes the footer's context segment as
/// soon as a step's usage lands — the LIVE card carries it, not only the final
/// one — and the `GET /provider` window lookup is memoized per
/// (provider, model) for the turn, so later polls cost no extra request.
#[tokio::test]
async fn render_poll_shows_live_context_and_memoizes_the_window() {
    use crate::backend::{
        MessageId, MessageRole, MessageTime, ModelIdentity, SessionTranscript, TokenUsage, TranscriptMessage,
    };
    use crate::bridge::turn::Turn;

    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mock = MockBackend::new(realistic_parts());
    let window_calls = mock.context_window_calls.clone();
    let (app, platform) = build_app(cfg, mock).await;

    let sid = "ses_live";
    {
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_live")).await;
        // An armed anchor: every assistant message counts as this turn's.
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::set_model(&cards, sid, "p", "m").await;
    }
    // A typed assistant step: the answering model and its usage, plus text.
    let transcript = |total: i64| {
        SessionTranscript::new(vec![TranscriptMessage {
            id: MessageId::new("a1"),
            role: MessageRole::Assistant,
            time: Some(MessageTime {
                created: 1_000,
                completed: Some(1_000),
            }),
            model: Some(ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                variant: None,
            }),
            tokens: Some(TokenUsage {
                total,
                ..Default::default()
            }),
            error: None,
            parts: vec![text_part("回答")],
        }])
    };

    let _ = Turn::render_and_flush(
        &app.cards_handle(),
        &app.sessions_handle(),
        &app.client,
        &app.requests_handle(),
        sid,
        &transcript(42_000),
    )
    .await;
    let updates = platform.updated_cards().await;
    let text = updates.last().expect("a live flush").to_string();
    assert!(
        text.contains("📊 上下文 42k/100k (42%)"),
        "the live card must carry the context segment: {text}"
    );
    assert_eq!(
        window_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first usage triggers exactly one window lookup"
    );

    // A later step's usage refreshes the segment; the memo serves the window.
    // The text is the SAME (deduped) and the header second has not moved, so
    // only the context signature can trigger this flush.
    let _ = Turn::render_and_flush(
        &app.cards_handle(),
        &app.sessions_handle(),
        &app.client,
        &app.requests_handle(),
        sid,
        &transcript(55_000),
    )
    .await;
    let updates = platform.updated_cards().await;
    assert!(
        updates
            .last()
            .unwrap()
            .to_string()
            .contains("📊 上下文 55k/100k (55%)"),
        "the refreshed usage must render on the live card"
    );
    assert_eq!(
        window_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the per-turn memo must not re-fetch the window"
    );
}

/// A cost change alone is footer state the header signature cannot see, so
/// the render poll must flush a new PATCH when only the cost moved.
#[tokio::test]
async fn render_poll_flushes_on_a_cost_change_with_the_same_context() {
    use crate::backend::{
        MessageId, MessageRole, MessageTime, ModelIdentity, SessionTranscript, TokenCost, TokenUsage,
        TranscriptMessage,
    };
    use crate::bridge::turn::Turn;

    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mock = MockBackend::new(realistic_parts());
    let (app, platform) = build_app(cfg, mock).await;

    let sid = "ses_cost_live";
    {
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_cost")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::set_model(&cards, sid, "p", "m").await;
    }
    let transcript = |cost: f64| {
        SessionTranscript::new(vec![TranscriptMessage {
            id: MessageId::new("a1"),
            role: MessageRole::Assistant,
            time: Some(MessageTime {
                created: 1_000,
                completed: Some(1_000),
            }),
            model: Some(ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                variant: None,
            }),
            tokens: Some(TokenUsage {
                total: 42_000,
                cost: Some(TokenCost {
                    amount: cost,
                    currency: "USD".into(),
                }),
                ..Default::default()
            }),
            error: None,
            parts: vec![text_part("回答")],
        }])
    };

    let _ = Turn::render_and_flush(
        &app.cards_handle(),
        &app.sessions_handle(),
        &app.client,
        &app.requests_handle(),
        sid,
        &transcript(0.1),
    )
    .await;
    let updates = platform.updated_cards().await;
    assert!(
        updates.last().unwrap().to_string().contains("💰 0.1 USD"),
        "the first cost renders"
    );
    let before = updates.len();

    let _ = Turn::render_and_flush(
        &app.cards_handle(),
        &app.sessions_handle(),
        &app.client,
        &app.requests_handle(),
        sid,
        &transcript(0.2),
    )
    .await;
    let updates = platform.updated_cards().await;
    assert!(
        updates.len() > before,
        "a cost change with the same context and text must still flush a PATCH"
    );
    assert!(
        updates.last().unwrap().to_string().contains("💰 0.2 USD"),
        "the refreshed cost renders on the live card"
    );
}

/// #310: a still-running assistant message created BEFORE the new Turn's anchor
/// must render on the live card while the run is in flight — not leave the card
/// blank until finalization. The previous Turn released its guard while the
/// session stayed busy (#284), so the new message started a fresh Turn whose
/// anchor postdates the in-flight step.
#[tokio::test]
async fn an_in_flight_step_before_the_anchor_renders_live() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use crate::backend::{
        MessageId, MessageRole, MessageTime, Part, ReasoningPart, SessionTranscript, ToolStatus,
        TranscriptMessage,
    };

    use super::drain::{ctx, spawn_turn, user, wait_for_card_text};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // Park the prompt: the turn is still running while the test asserts.
    let gate = backend.hold_prompts();
    // The step the previous run left streaming: created BEFORE the new turn's
    // anchor, no completion stamp, a `task` still running.
    let in_flight = |completed: Option<i64>, status: ToolStatus, output: &str| TranscriptMessage {
        id: MessageId::new("msg_prev"),
        role: MessageRole::Assistant,
        time: Some(MessageTime {
            created: 500,
            completed,
        }),
        model: None,
        tokens: None,
        error: None,
        parts: vec![
            Part::Reasoning(ReasoningPart {
                text: "还在研究".into(),
                started_at: None,
            }),
            tool_part(
                "task",
                "call_task",
                status,
                serde_json::json!({ "description": "research" }),
                output,
            ),
        ],
    };
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            user("msg_cola_anchor", 1_000, "我的问题你回答了吗"),
            in_flight(None, ToolStatus::Running, ""),
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    let turn = spawn_turn(&app, ctx("ses_test", "我的问题你回答了吗"));

    // The in-flight step renders on the live card while the prompt is still
    // held — no finalization has run yet.
    wait_for_card_text(&platform, "⏳ task").await;
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the prompt must still be in flight when the panel renders"
    );

    // The step completes (completion stamp AFTER the anchor): its settled panel
    // lands on the live card too, still before finalization.
    {
        let mut scripts = backend.transcript_scripts.lock().await;
        let transcript = &mut scripts.get_mut("ses_test").unwrap()[0];
        transcript.messages[1] = in_flight(Some(2_500), ToolStatus::Completed, "research done");
    }
    wait_for_card_text(&platform, "research done").await;
    assert!(
        app.inflight.lock().await.contains("ses_test"),
        "the settled panel must render before finalization"
    );

    // Release the prompt: the turn finalizes with the content still on the card.
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the turn must finish")
        .unwrap()
        .unwrap();
    let final_card = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&final_card).contains("research done"),
        "the final card keeps the content: {final_card}"
    );
    assert!(card_header(&final_card).contains("完成"), "final card Done");
}

/// #378: an orphaned in-flight message must not replay its tool panel into a
/// later Turn's card — the new card renders its own content only.
#[tokio::test]
async fn an_orphaned_in_flight_message_does_not_render_on_a_later_turn() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::drain::{ctx, spawn_turn, user, wait_for_card_text};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // Park the prompt: the turn is still running while the test asserts.
    let gate = backend.hold_prompts();
    // The new Turn's own in-flight reply, created after the anchor.
    let live = TranscriptMessage {
        id: MessageId::new("msg_live"),
        role: MessageRole::Assistant,
        time: Some(MessageTime {
            created: 2_000_500,
            completed: None,
        }),
        model: None,
        tokens: None,
        error: None,
        parts: vec![text_part("新回合的内容")],
    };
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            user("msg_cola_anchor", 2_000_000, "新消息"),
            // ~25 minutes of silence before the anchor: the killed run.
            orphaned_in_flight_message(500_000, 510_000, "zombie panel output", Some("被杀死的运行")),
            live,
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    let turn = spawn_turn(&app, ctx("ses_test", "新消息"));

    // The new Turn's own content renders live …
    wait_for_card_text(&platform, "新回合的内容").await;
    // … and further poll ticks never replay the orphan.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for card in platform.updated_cards().await {
        let text = card_text(&card);
        assert!(
            !text.contains("sleep 120"),
            "the orphan's panel must not render: {text}"
        );
        assert!(
            !text.contains("zombie panel output"),
            "the orphan's output must not render: {text}"
        );
    }

    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the turn must finish")
        .unwrap()
        .unwrap();
    let final_card = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&final_card);
    assert!(
        !text.contains("sleep 120"),
        "the final card must not replay the orphan: {text}"
    );
    assert!(
        text.contains("新回合的内容"),
        "the new Turn's content must survive: {text}"
    );
    assert!(
        card_header(&final_card).contains("完成"),
        "the clean Turn finalizes Done: {text}"
    );
}

/// #378: a later Turn whose only assistant message in the window would be the
/// orphan finalizes clean — the dead run's recorded failure must not become
/// this Turn's error.
#[tokio::test]
async fn a_later_turn_does_not_inherit_an_orphans_failure() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::drain::{ctx, spawn_turn, user};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            user("msg_cola_anchor", 2_000_000, "新消息"),
            orphaned_in_flight_message(500_000, 510_000, "zombie panel output", Some("被杀死的运行")),
        ])],
    );
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_test", "/work").await;
    app.turn_render_poll_ms.store(5, Ordering::Relaxed);
    let turn = spawn_turn(&app, ctx("ses_test", "新消息"));
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the turn must finish")
        .unwrap()
        .unwrap();

    let final_card = platform.updated_cards().await.last().cloned().unwrap();
    let text = card_text(&final_card);
    assert!(!text.contains("sleep 120"), "the orphan must not render: {text}");
    assert!(
        !text.contains("执行失败"),
        "the dead run's failure must not leak into this Turn: {text}"
    );
    assert!(
        card_header(&final_card).contains("完成"),
        "the later Turn must finalize Done: {text}"
    );
}

/// A Loading reply Feishu refuses as card content (`230099`) must not kill the
/// prompt (live 2026-10-26: after a `/restart` the next prompt failed here and
/// the bot went silent). A typed content rejection created no message, so the
/// minimal card is a safe second create — and the turn reaches its Done card.
#[tokio::test]
async fn a_rejected_loading_card_degrades_and_the_turn_still_runs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    platform.given_reply_card_outcomes(ReplyOutcome::RejectedRecorded, 1);
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    let replies: Vec<serde_json::Value> = platform
        .calls
        .lock()
        .await
        .clone()
        .into_iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies.len(),
        2,
        "the refused create degrades exactly once: {replies:?}"
    );
    assert!(
        replies[0].get("header").is_some(),
        "the primary is the header-only Loading card: {}",
        replies[0]
    );
    assert!(
        replies[1].get("header").is_none(),
        "the fallback drops the refused header shape: {}",
        replies[1]
    );
    assert_eq!(
        replies[1]["schema"], "2.0",
        "the fallback stays schema 2.0 so the streaming PATCHes keep landing: {}",
        replies[1]
    );

    wait_for_card_update(&platform, "the Done card", CardUpdates::Latest, |card| {
        card_header(card) == "✅ 完成"
    })
    .await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&card).contains("当前目录有 src/ 和 Cargo.toml。"),
        "the answer renders on the degraded card: {card}"
    );
}

/// If even the minimal card is refused, the message must not be answered with
/// silence: a plain text notice says the prompt was not processed.
#[tokio::test]
async fn a_loading_card_that_cannot_be_created_at_all_says_so_in_text() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    platform.given_reply_card_outcomes(ReplyOutcome::RejectedRecorded, 2);
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());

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
    let replies = calls
        .iter()
        .filter(|c| matches!(c, PlatformCall::ReplyCard { .. }))
        .count();
    assert_eq!(replies, 2, "primary plus one degraded attempt: {calls:?}");
    let notices: Vec<String> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        notices.contains(&crate::bridge::turn::LOADING_CARD_FAILED_NOTICE.to_string()),
        "the user must be told the message was not processed: {calls:?}"
    );
    assert!(
        platform.updated_cards().await.is_empty(),
        "no turn ran, so no card was updated"
    );
}
