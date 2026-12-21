//! Child sessions (spec #344): the read-only `/sub` view of the Active
//! Session's direct children (scoped, keyword-filtered, paginated, with one
//! live status read per rendered row), the `/sub attach` takeover, and the
//! child policy that keeps the general session surfaces roots-only.

use crate::backend::types::{ParentFilter, SessionListQuery, SessionStatus};
use crate::bridge::test_support::*;
use crate::feishu::card::session::{CHILD_IDLE, CHILD_RUNNING};

fn key() -> crate::config::ThreadKey {
    crate::config::ThreadKey::new("chat_1".into(), "chat_1".into())
}

/// A child session of `parent` with the given title, directory, agent and last
/// activity (`time.updated`).
fn child_of(
    id: &str,
    title: &str,
    directory: &str,
    updated: i64,
    parent: &str,
    agent: &str,
) -> crate::backend::types::SessionListInfo {
    let mut s = list_session(id, title, directory, updated);
    s.parent_id = Some(parent.to_string());
    s.agent = Some(agent.to_string());
    s
}

/// The first card the command replied with.
async fn first_card(platform: &RecordingPlatform) -> serde_json::Value {
    platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("the command replies with a card")
}

/// `/sub` lists ONLY the Active Session's direct children: siblings under other
/// roots and nested descendants never appear, and the live state comes from one
/// status read per rendered row.
#[tokio::test]
async fn sub_lists_only_the_active_sessions_direct_children() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
        child_of("ses_c2", "跑测试", "/work/root", 200, "ses_root", "review"),
        child_of(
            "ses_other_c",
            "别人的子",
            "/work/other",
            250,
            "ses_other",
            "build",
        ),
        child_of("ses_nested", "孙会话", "/work/root", 150, "ses_c1", "build"),
        list_session("ses_other", "别的根", "/work/other", 400),
    ]);
    backend.with_session_status("ses_c1", Some(SessionStatus::Busy));
    backend.with_session_status("ses_c2", Some(SessionStatus::Retry));
    // Would be the wrong read: this child belongs to another root.
    backend.with_session_status("ses_other_c", Some(SessionStatus::Idle));
    backend.with_session_status("ses_nested", Some(SessionStatus::Busy));
    let reads = backend.session_status_reads.clone();
    let prompts = backend.prompt_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(
        prompts.lock().await.is_empty(),
        "/sub is a local command, never a prompt to the backend"
    );
    assert!(text.contains("重写渲染"), "first child listed: {text}");
    assert!(text.contains("跑测试"), "second child listed: {text}");
    assert!(
        !text.contains("别人的子") && !text.contains("别的根"),
        "children of other sessions never appear: {text}"
    );
    assert!(
        !text.contains("孙会话"),
        "nested descendants are out of scope: {text}"
    );
    assert!(text.contains(CHILD_RUNNING), "Busy reads 运行中: {text}");
    assert_eq!(
        text.matches(CHILD_RUNNING).count(),
        2,
        "Busy and Retry both read 运行中, one per rendered row: {text}"
    );
    assert!(!text.contains(CHILD_IDLE), "no row is reported idle: {text}");
    // Newest activity first (c1 at 300, c2 at 200), one read each — the other
    // sessions' rows are never read.
    assert_eq!(
        *reads.lock().await,
        vec!["ses_c1".to_string(), "ses_c2".to_string()],
        "one status read per rendered row, in render order"
    );
    // Observation only: the card's buttons are the search submit (and possibly
    // the pager) — no row action, no takeover.
    for btn in card_buttons(&card) {
        assert!(
            matches!(btn["value"]["op"].as_str(), Some("search" | "page")),
            "read-only card, no row buttons: {btn}"
        );
        assert!(btn.get("value").and_then(|v| v.get("session_id")).is_none());
    }
}

/// `/sub list <keyword>` narrows the child list (title/directory/id,
/// token-AND) and echoes the keyword into the search box — only the matching
/// row is read and rendered.
#[tokio::test]
async fn sub_list_filters_by_keyword_and_echoes_it() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
        child_of("ses_c2", "跑测试", "/work/root", 200, "ses_root", "review"),
    ]);
    let reads = backend.session_status_reads.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub list 渲染", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("重写渲染"), "matching row: {text}");
    assert!(!text.contains("跑测试"), "non-matching row filtered out: {text}");
    assert!(
        card.to_string().contains("\"default_value\":\"渲染\""),
        "the keyword is echoed into the search box: {card}"
    );
    assert_eq!(
        *reads.lock().await,
        vec!["ses_c1".to_string()],
        "only the rendered row is read"
    );
}

/// ADR-0052: the child card pages six rows at a time, every page flip carries
/// the active keyword and TARGET page, and each build reads exactly the rows it
/// renders — never the whole child list.
#[tokio::test]
async fn sub_pages_and_reads_one_status_per_rendered_row() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions = vec![list_session("ses_root", "根会话", "/work/root", 100_000)];
    for i in 1..=13 {
        sessions.push(child_of(
            &format!("ses_c{i}"),
            &format!("子{i}"),
            "/work/root",
            10_000 - i,
            "ses_root",
            "build",
        ));
    }
    backend.given_sessions(sessions);
    let reads = backend.session_status_reads.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    for i in 1..=6 {
        assert!(text.contains(&format!("子{i}")), "page 1 shows 子{i}: {text}");
    }
    assert!(!text.contains("子7"), "page 2's rows are off page 1: {text}");
    assert!(
        text.contains("第 1/3 页 · 共 13 个"),
        "the pager reports the position: {text}"
    );
    assert_eq!(
        reads.lock().await.len(),
        6,
        "page 1 reads only its six rendered rows"
    );

    // Flip to page 2 with the filter riding the payload.
    let result = app
        .host_action(serde_json::json!({
            "action": "sub",
            "op": "page",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "keyword": "",
            "page": 2,
        }))
        .await
        .expect("page flip returns a result");
    let card = result.card.expect("page flip rebuilds the card");
    let text = card_text(&card);
    for i in 7..=12 {
        assert!(text.contains(&format!("子{i}")), "page 2 shows 子{i}: {text}");
    }
    assert!(
        text.contains("第 2/3 页 · 共 13 个"),
        "the pager follows the flip: {text}"
    );
    let reads = reads.lock().await;
    assert_eq!(reads.len(), 12, "page 2 read six more rows, not the whole list");
    assert_eq!(
        reads[6..].to_vec(),
        (7..=12).map(|i| format!("ses_c{i}")).collect::<Vec<_>>(),
        "page 2 reads exactly its own rows, in render order"
    );
}

/// A search submit rebuilds at page 1 (a stale page is discarded), keeps the
/// typed keyword, and drops the session-list cache so a fresh child shows up.
#[tokio::test]
async fn sub_search_resets_to_the_first_page_and_keeps_the_keyword() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions = vec![list_session("ses_root", "根会话", "/work/root", 100_000)];
    for i in 1..=13 {
        sessions.push(child_of(
            &format!("ses_c{i}"),
            &format!("子{i}"),
            "/work/root",
            10_000 - i,
            "ses_root",
            "build",
        ));
    }
    backend.given_sessions(sessions);
    let list_calls = backend.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    // Open once (a cached fetch), then search: the submit forces a refetch.
    send_command(&app, "/sub", "m1").await;
    assert_eq!(list_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let result = app
        .host_action(serde_json::json!({
            "action": "sub",
            "op": "search",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "keyword": "子",
            // A stale page from an older, longer result.
            "page": 3,
        }))
        .await
        .expect("search returns a result");
    let card = result.card.expect("search rebuilds the card");
    let text = card_text(&card);
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a search is an explicit refresh"
    );
    assert!(
        card.to_string().contains("\"default_value\":\"子\""),
        "the keyword rides the rebuild: {card}"
    );
    assert!(
        text.contains("匹配 `子` 的子会话"),
        "the header names the filter: {text}"
    );
    // All 13 match "子"; the stale page 3 is discarded and the search opens on
    // page 1.
    assert!(
        text.contains("第 1/3 页 · 共 13 个"),
        "the search landed on page 1: {text}"
    );
    assert!(
        text.contains("子1") && !text.contains("子7"),
        "page 1's window is rendered: {text}"
    );
}

/// A fresh chat has no Active Session: the card still opens, as the plain empty
/// state, and no status is read.
#[tokio::test]
async fn sub_without_an_active_session_opens_empty() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "别人的子", "/work/root", 300, "ses_root", "build"),
    ]);
    let reads = backend.session_status_reads.clone();
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("没有子会话"), "plain empty state: {text}");
    assert!(
        !text.contains("别人的子"),
        "nothing is listed without an Active Session: {text}"
    );
    assert!(
        reads.lock().await.is_empty(),
        "no Active Session means no status read"
    );
}

/// A Pending Session supersedes the mapping (ADR-0041): the conversation has
/// no Active Session, so `/sub` opens the same plain empty state.
#[tokio::test]
async fn sub_with_a_pending_session_opens_empty() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "子一", "/work/root", 300, "ses_root", "build"),
    ]);
    let reads = backend.session_status_reads.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    seed_pending(
        &app,
        crate::bridge::session::PendingEntry::new(key(), "/work/pending"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("没有子会话"), "plain empty state: {text}");
    assert!(
        !text.contains("子一"),
        "the superseded session's children hide: {text}"
    );
    assert!(reads.lock().await.is_empty(), "no status read while pending");
}

/// An empty search is distinguishable from an empty child list: the card says
/// "无匹配子会话" instead of "没有子会话".
#[tokio::test]
async fn sub_empty_search_is_distinct_from_an_empty_list() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub list 不存在", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("无匹配子会话"), "empty search line: {text}");
    assert!(
        !text.contains("没有子会话"),
        "an empty search is not an empty list: {text}"
    );
}

/// A failed status read drops the row's state label, never the row (and never
/// guesses 空闲) — the same card renders either way.
#[tokio::test]
async fn sub_status_read_failure_keeps_the_rows_without_a_state() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    backend.status_read_fails("status endpoint down");
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("重写渲染"), "the row still renders: {text}");
    assert!(
        !text.contains(CHILD_RUNNING) && !text.contains(CHILD_IDLE),
        "a failed read is never guessed: {text}"
    );
    assert!(
        !text.contains("没有子会话"),
        "a status failure is not an empty list: {text}"
    );
}

/// `/sub attach` also resolves a child-only run by its run id: the `/sub` card
/// shows a Codex collaboration child that has no session-list entry, so the
/// same id must be attachable. The run becomes the Active Session.
#[tokio::test]
async fn sub_attach_resolves_a_child_only_run_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_root", "根会话", "/work/root", 100)]);
    let transcript = crate::backend::SessionTranscript::new(vec![typed_message(
        "msg_spawn",
        crate::backend::MessageRole::Assistant,
        Some(1_000),
        vec![crate::backend::Part::Tool(crate::backend::ToolCall {
            identity: crate::backend::ToolIdentity {
                name: "codex/collab_agent".into(),
                call_id: "call_spawn".into(),
            },
            status: crate::backend::ToolStatus::Running,
            started_at: Some(1_000),
            input: Some(serde_json::json!({"description": "review the diff"})),
            detail: crate::backend::ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "thread_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..crate::backend::ToolCall::default()
        })],
    )]);
    backend
        .given_transcript_after_build("ses_root", vec![transcript])
        .await;
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach thread_child", "m1").await;

    let texts = platform.texts().await;
    assert_eq!(texts.len(), 1, "one confirmation line: {texts:?}");
    assert!(
        texts[0].contains("已接管「review the diff」"),
        "the run-only child is adopted by its run id: {texts:?}"
    );
    let entry = app.sessions.lock().await.get_active(&key()).cloned().unwrap();
    assert_eq!(entry.session_id, "thread_child");
}

/// `/sub attach` targets a **child id**, never a call-keyed run's creating call.
/// An id-less activity's run is not a session until a launch fills its child,
/// and even then only the child id resolves.
#[tokio::test]
async fn sub_attach_never_adopts_a_childless_run_call_id() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session("ses_root", "根会话", "/work/root", 100)]);
    let report = |id: &str, at: i64| {
        crate::backend::Part::Tool(crate::backend::ToolCall {
            identity: crate::backend::ToolIdentity {
                name: "codex/sub_agent_activity".into(),
                call_id: id.into(),
            },
            status: crate::backend::ToolStatus::Running,
            started_at: Some(at),
            input: Some(serde_json::json!({"kind": "started", "description": "review the diff"})),
            detail: crate::backend::ToolDetail::Delegation {
                runs: Vec::new(),
                effect: crate::backend::DelegationEffect::Report,
            },
            ..crate::backend::ToolCall::default()
        })
    };
    let launch = crate::backend::Part::Tool(crate::backend::ToolCall {
        identity: crate::backend::ToolIdentity {
            name: "codex/collab_agent".into(),
            call_id: "call_spawn".into(),
        },
        status: crate::backend::ToolStatus::Running,
        started_at: Some(2_000),
        input: Some(serde_json::json!({"description": "review the diff"})),
        detail: crate::backend::ToolDetail::Delegation {
            runs: vec![crate::backend::AgentRunRef {
                run_id: "thread_child".into(),
                status: None,
            }],
            effect: crate::backend::DelegationEffect::Launch,
        },
        ..crate::backend::ToolCall::default()
    });
    let transcript = crate::backend::SessionTranscript::new(vec![
        typed_message(
            "msg_activity",
            crate::backend::MessageRole::Assistant,
            Some(1_000),
            vec![report("call_activity", 1_000)],
        ),
        typed_message(
            "msg_spawn",
            crate::backend::MessageRole::Assistant,
            Some(2_000),
            vec![launch],
        ),
    ]);
    backend
        .given_transcript_after_build("ses_root", vec![transcript])
        .await;
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach call_activity", "m1").await;
    let texts = platform.texts().await;
    assert!(
        texts.iter().any(|text| text.contains("没有匹配的子会话")),
        "the call id is no session: {texts:?}"
    );
    let entry = app.sessions.lock().await.get_active(&key()).cloned().unwrap();
    assert_eq!(
        entry.session_id, "ses_root",
        "a refused attach leaves the Active Session alone"
    );

    // The adopted run's real child id is the attach target.
    send_command(&app, "/sub attach thread_child", "m2").await;
    let entry = app.sessions.lock().await.get_active(&key()).cloned().unwrap();
    assert_eq!(entry.session_id, "thread_child");
}

/// `/sub attach <id>` adopts a direct child: the chat receives exactly ONE
/// confirmation text line carrying the child's status (ADR-0100 — no card), the
/// child becomes the Active Session, and the parent stays mapped — `/switch`
/// switches back to it. No prompt is ever sent into the child (spec #344,
/// ADR-0054).
#[tokio::test]
async fn sub_attach_adopts_a_direct_child_and_keeps_the_parent_mapped() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
        list_session("ses_other", "别的根", "/work/other", 400),
    ]);
    let prompts = backend.prompt_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach ses_c1", "m1").await;

    // Exactly one confirmation line, carrying the child's status — no card.
    let cards = platform.replied_cards().await;
    assert!(cards.is_empty(), "no card on a child adoption: {cards:?}");
    let texts = platform.texts().await;
    assert_eq!(texts.len(), 1, "one confirmation line: {texts:?}");
    assert!(
        texts[0].contains("已接管「重写渲染」") && texts[0].contains(crate::feishu::card::session::IDLE_CHIP),
        "the line names the takeover and the live state: {texts:?}"
    );
    assert!(
        prompts.lock().await.is_empty(),
        "taking over a child never injects a message into it"
    );

    // The child is the Active Session with its own directory.
    let entry = app.sessions.lock().await.get_active(&key()).cloned().unwrap();
    assert_eq!(entry.session_id, "ses_c1");
    assert_eq!(entry.directory, "/work/root");

    // The parent stays mapped alongside the child...
    let mapped: Vec<String> = app
        .sessions
        .lock()
        .await
        .list_thread(&key())
        .into_iter()
        .map(|e| e.session_id.clone())
        .collect();
    assert!(
        mapped.contains(&"ses_c1".to_string()) && mapped.contains(&"ses_root".to_string()),
        "both parent and child stay mapped: {mapped:?}"
    );

    // ...and `/switch` still switches back to it.
    send_command(&app, "/switch ses_root", "m2").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the parent is still a normal switch target"
    );
}

/// The query takes the `/switch` id forms within the child scope: a unique
/// id-prefix (including the bare card hash) and a unique title substring both
/// resolve.
#[tokio::test]
async fn sub_attach_resolves_id_prefix_and_title_like_switch() {
    for query in ["child0001", "ses_child0001abcd", "重写渲染"] {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.given_sessions(vec![
            list_session("ses_root", "根会话", "/work/root", 100),
            child_of(
                "ses_child0001abcd",
                "重写渲染",
                "/work/root",
                300,
                "ses_root",
                "build",
            ),
        ]);
        let (app, _platform) = build_app(cfg, backend).await;
        seed_entry(
            &app,
            crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
        )
        .await;

        send_command(&app, &format!("/sub attach {query}"), "m1").await;

        assert_eq!(
            app.sessions.lock().await.get_active(&key()).unwrap().session_id,
            "ses_child0001abcd",
            "query {query} adopts the child"
        );
    }
}

/// An ambiguous query lists the candidate children and adopts nothing.
#[tokio::test]
async fn sub_attach_ambiguous_query_lists_candidates() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "任务 A", "/work/root", 300, "ses_root", "build"),
        child_of("ses_c2", "任务 B", "/work/root", 200, "ses_root", "review"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach 任务", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("找到多个子会话"), "ambiguity is reported: {text}");
    assert!(
        text.contains("任务 A") && text.contains("任务 B"),
        "both candidates are listed: {text}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "an ambiguous query adopts nothing"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the Active Session is unchanged"
    );
}

/// An unknown query reports a plain no-match; nothing is adopted.
#[tokio::test]
async fn sub_attach_unknown_query_reports_no_match() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach 不存在的子会话", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("没有匹配的子会话"), "plain no-match: {text}");
    assert!(
        !text.contains("may be outside the truncated list"),
        "an untruncated miss keeps the existing reply: {text}"
    );
    assert!(platform.replied_cards().await.is_empty(), "nothing adopted");
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root"
    );
}

/// Issue #1392: a `/sub attach` miss on a truncated list says the target may
/// lie outside the read range instead of claiming the child does not exist.
#[tokio::test]
async fn truncated_list_sub_attach_miss_allows_the_target_beyond_the_read_range() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_truncated_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach 不存在的子会话", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("没有匹配的子会话"), "{text}");
    assert!(
        text.contains("may be outside the truncated list") && text.contains("截断"),
        "the miss names the truncated read range: {text}"
    );
    assert!(platform.replied_cards().await.is_empty(), "nothing adopted");
}

/// No Active Session (a fresh chat, or a Pending Session — ADR-0041) reports
/// plainly; there is nothing to attach a child to.
#[tokio::test]
async fn sub_attach_without_an_active_session_reports_plainly() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/sub attach ses_c1", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("没有活动会话"), "plain no-session report: {text}");
    assert!(
        platform.replied_cards().await.is_empty(),
        "nothing is adopted without an Active Session"
    );
}

/// A query that names a session outside the child scope is refused: neither a
/// sibling root nor a nested descendant (a grandchild) is adoptable here.
#[tokio::test]
async fn sub_attach_refuses_a_session_that_is_not_a_direct_child() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
        child_of("ses_nested", "孙会话", "/work/root", 150, "ses_c1", "build"),
        list_session("ses_other", "别的根", "/work/other", 400),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    for query in ["ses_other", "别的根", "ses_nested"] {
        send_command(&app, &format!("/sub attach {query}"), "m1").await;
        let text = platform.texts().await.join("\n");
        assert!(
            text.contains("不是当前会话的直接子会话"),
            "query {query} is refused as out of scope: {text}"
        );
        assert!(
            platform.replied_cards().await.is_empty(),
            "query {query} adopts nothing"
        );
        assert_eq!(
            app.sessions.lock().await.get_active(&key()).unwrap().session_id,
            "ses_root",
            "query {query} leaves the Active Session unchanged"
        );
    }
}

/// The owner check matches `/switch`: a child mapped to another chat is
/// refused with its owner info and a `/sub attach ... --force` pointer, and no
/// mapping is written.
#[tokio::test]
async fn sub_attach_owned_child_is_refused_without_force() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let mut platform = RecordingPlatform::new();
    platform
        .chat_names
        .insert("oc_group_other".into(), "隔壁群".into());
    let platform = Arc::new(platform);
    let app = Arc::new(App::new(cfg, Arc::new(backend), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(other.clone(), "ses_c1", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach ses_c1", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(text.contains("隔壁群"), "the owner chat is named: {text}");
    assert!(
        text.contains("/sub attach") && text.contains("--force"),
        "the refusal points at the sanctioned force form: {text}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "a refused adoption sends no card"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the child was not stolen"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&other).unwrap().session_id,
        "ses_c1",
        "the other chat keeps its mapping"
    );
}

/// `--force` steals a child mapped to another chat: this chat adopts it and the
/// other chat becomes sessionless (the `/switch --force` semantics on the
/// scoped path).
#[tokio::test]
async fn sub_attach_force_steals_the_child_from_another_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(other.clone(), "ses_c1", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach ses_c1 --force", "m1").await;

    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1",
        "the child is adopted after the steal"
    );
    assert!(
        app.sessions.lock().await.get_active(&other).is_none(),
        "the old owner becomes sessionless"
    );
    let cards = platform.replied_cards().await;
    assert!(cards.is_empty(), "the steal posts no card: {cards:?}");
    let texts = platform.texts().await;
    assert_eq!(texts.len(), 1, "the steal still ends in one line: {texts:?}");
    assert!(texts[0].contains("已接管「重写渲染」"), "{texts:?}");
}

/// Re-running `/sub attach` for the already-active child is idempotent: the
/// reply says so, no adoption line or card is sent, and the store is not
/// written again.
#[tokio::test]
async fn sub_attach_already_active_child_is_idempotent() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("sessions.json");
    let cfg = test_config(&store_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    // The child was already taken over: it is active, the parent stays mapped.
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_c1", "/work/root"),
    )
    .await;
    let before = std::fs::read(&store_path).expect("the seeded store is persisted");

    send_command(&app, "/sub attach ses_c1", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("已接管「重写渲染」"),
        "the idempotent reply names the child's real title: {text}"
    );
    assert!(
        text.contains(crate::feishu::card::session::IDLE_CHIP),
        "the idempotent reply carries the shared status line: {text}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "an already-active child gets no second card"
    );
    let after = std::fs::read(&store_path).expect("the store is still readable");
    assert_eq!(before, after, "no second mapping write");
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1"
    );
    let mapped = app.sessions.lock().await.list_thread(&key()).len();
    assert_eq!(mapped, 2, "parent and child stay mapped");
}

/// The already-active fallback is only for a server-reported CHILD: naming the
/// Active Session when it is a ROOT is out of scope, so it takes the non-child
/// refusal — never the idempotent adoption line, never a write (the scope gate
/// is not bypassable by the one session every chat has).
#[tokio::test]
async fn sub_attach_naming_the_active_root_is_refused() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("sessions.json");
    let cfg = test_config(&store_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let before = std::fs::read(&store_path).expect("the seeded store is persisted");

    for query in ["ses_root", "根会话"] {
        send_command(&app, &format!("/sub attach {query}"), "m1").await;
        let text = platform.texts().await.join("\n");
        assert!(
            text.contains("不是当前会话的直接子会话"),
            "query {query}: the active root is refused as out of scope: {text}"
        );
        assert!(
            !text.contains("已接管"),
            "query {query}: an active root is not an idempotent child takeover: {text}"
        );
        assert!(
            platform.replied_cards().await.is_empty(),
            "query {query}: no card"
        );
        assert_eq!(
            app.sessions.lock().await.get_active(&key()).unwrap().session_id,
            "ses_root",
            "query {query}: the Active Session is unchanged"
        );
        let after = std::fs::read(&store_path).expect("the store is still readable");
        assert_eq!(before, after, "query {query}: the refusal writes no mapping");
    }
}

/// Taking over a running child succeeds, and the ONE-line confirmation (ADR-0100)
/// reflects its live state (运行中) rather than hiding it.
#[tokio::test]
async fn sub_attach_running_child_line_shows_its_live_state() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    backend.with_session_status("ses_c1", Some(SessionStatus::Busy));
    let prompts = backend.prompt_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach ses_c1", "m1").await;

    let texts = platform.texts().await;
    let line = texts.first().expect("the adoption answers a line");
    assert!(
        line.contains(crate::feishu::card::session::BUSY_CHIP),
        "the confirmation shows the child's live run state: {line}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "the running child's adoption posts no card"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1"
    );
    assert!(
        prompts.lock().await.is_empty(),
        "the running child is never messaged"
    );
}

/// `/switch <child-id> --force` cannot adopt an unmapped child: the general
/// command refuses with the `/sub attach` pointer before any mapping write or
/// card (spec #344).
#[tokio::test]
async fn switch_force_refuses_an_unmapped_child_and_points_at_sub_attach() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("sessions.json");
    let cfg = test_config(&store_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let before = std::fs::read(&store_path).expect("the seeded store is persisted");

    send_command(&app, "/switch ses_c1 --force", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("子任务"),
        "the refusal says why the child is not adoptable: {text}"
    );
    assert!(
        text.contains("/sub attach"),
        "the refusal names the sanctioned path: {text}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "a refused child gets no card"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the Active Session is unchanged"
    );
    assert!(
        app.sessions.lock().await.thread_for_session("ses_c1").is_none(),
        "no mapping was written for the child"
    );
    let after = std::fs::read(&store_path).expect("the store is still readable");
    assert_eq!(before, after, "the refusal writes nothing");
}

/// A child mapped to ANOTHER chat is refused too: `--force` does not steal a
/// child through `/switch` — `/sub attach ... --force` is the sanctioned
/// steal (spec #344).
#[tokio::test]
async fn switch_force_does_not_steal_a_child_mapped_to_another_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let other = crate::config::ThreadKey::new("oc_group_other".into(), "oc_group_other".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(other.clone(), "ses_c1", "/work/root"),
    )
    .await;

    send_command(&app, "/switch ses_c1 --force", "m1").await;

    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("/sub attach"),
        "the refusal names the sanctioned path: {text}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "a refused child gets no card"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the child was not stolen into this chat"
    );
    assert_eq!(
        app.sessions.lock().await.get_active(&other).unwrap().session_id,
        "ses_c1",
        "the other chat keeps its mapped child"
    );
}

/// A child already taken over into this chat behaves like any mapped session
/// (spec #344): `/switch <its keyword>` re-activates it, and the `--force`
/// attach form adopts it too — no refusal for the chat's own child.
#[tokio::test]
async fn switch_reactivates_a_child_mapped_to_this_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    // The sanctioned takeover leaves the child active and both mapped.
    send_command(&app, "/sub attach ses_c1", "m1").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1"
    );

    // The parent is still a normal switch target...
    send_command(&app, "/switch ses_root", "m2").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root"
    );
    // ...and `/switch <its keyword>` re-activates the mapped child.
    send_command(&app, "/switch 重写渲染", "m3").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1",
        "the chat's own child is re-activated like any mapped session"
    );

    // The `--force` attach form passes the child policy for this chat's child.
    send_command(&app, "/switch ses_root", "m4").await;
    send_command(&app, "/switch ses_c1 --force", "m5").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_c1"
    );
    let text = platform.texts().await.join("\n");
    assert!(
        !text.contains("子任务会话"),
        "no child refusal for the chat's own mapped child: {text}"
    );
}

/// The `/switch` card and the global keyword search stay roots-only (spec
/// #344 regression): a child never renders as a card row, a keyword only the
/// child matches finds nothing, and a keyword matching root and child resolves
/// to the root alone.
#[tokio::test]
async fn switch_card_and_search_never_offer_children() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, platform) = build_app(cfg, backend).await;

    // The card lists the root and never the child.
    send_command(&app, "/switch", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("根会话"), "the root still renders: {text}");
    assert!(
        !text.contains("重写渲染"),
        "a child never renders as a card row: {text}"
    );
    assert!(
        !card.to_string().contains("ses_c1"),
        "no child payload rides the card: {card}"
    );

    // A child-only keyword finds no global candidate: the pre-filtered empty
    // card, never an adoption.
    send_command(&app, "/switch 重写渲染", "m2").await;
    assert!(
        app.sessions.lock().await.all_entries().is_empty(),
        "nothing was adopted"
    );
    let mut cards = platform.replied_cards().await;
    let empty = cards.pop().expect("the no-match card");
    assert!(
        card_text(&empty).contains("无匹配会话"),
        "the child is not a candidate: {}",
        card_text(&empty)
    );

    // A keyword matching both resolves to the root alone, never ambiguous.
    send_command(&app, "/switch work/root", "m3").await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root"
    );
    let texts = platform.texts().await.join("\n");
    assert!(
        !texts.contains("找到多个会话"),
        "children are not candidates: {texts}"
    );
}

/// The card's adopt/force_adopt ops run the same child policy as the text
/// path: a stale or forged callback naming a child is refused with the
/// `/sub attach` pointer, and nothing is written (spec #344).
#[tokio::test]
async fn switch_card_adopt_refuses_an_unmapped_child() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("sessions.json");
    let cfg = test_config(&store_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    let before = std::fs::read(&store_path).expect("the seeded store is persisted");

    for op in ["adopt", "force_adopt"] {
        let result = app
            .host_action(serde_json::json!({
                "action": "switch",
                "op": op,
                "chat_id": "chat_1",
                "thread_id": "chat_1",
                "session_id": "ses_c1",
            }))
            .await
            .expect("the op returns a result");
        assert!(result.card.is_none(), "{op}: a refused child gets no card");
        let toast = result.toast.unwrap_or_default();
        assert!(
            toast.contains("/sub attach"),
            "{op}: the refusal names the sanctioned path: {toast}"
        );
    }
    assert_eq!(
        app.sessions.lock().await.get_active(&key()).unwrap().session_id,
        "ses_root",
        "the card ops adopt nothing"
    );
    assert!(
        app.sessions.lock().await.thread_for_session("ses_c1").is_none(),
        "no mapping was written for the child"
    );
    let after = std::fs::read(&store_path).expect("the store is still readable");
    assert_eq!(before, after, "the refusal writes nothing");
}

// ---------------------------------------------------------------------------
// #1122 — the `/sub` card behind the CardAction seam. Its two ops' payload key
// sets and exact results are pinned here before the body leaves `handler.rs`.
// ---------------------------------------------------------------------------

/// The `/sub` card's search submit and pager are its only controls: pin both
/// payloads, then their exact results — a search resets to page 1 narrowed by
/// the typed keyword, a flip rebuilds the payload's page, and any other op is
/// unanswered.
#[tokio::test]
async fn sub_card_controls_pin_their_payload_keys_and_exact_results() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions = vec![list_session("ses_root", "根会话", "/work/root", 100)];
    for i in 1..=8 {
        sessions.push(child_of(
            &format!("ses_c{i}"),
            &format!("子会话{i}"),
            "/work/root",
            i * 100,
            "ses_root",
            "build",
        ));
    }
    backend.given_sessions(sessions);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "msg_sub").await;
    let card = first_card(&platform).await;

    let search = click_value(&card, "search", None);
    assert_eq!(
        value_keys(&search),
        ["action", "chat_id", "op", "thread_id"],
        "the /sub search submit carries exactly these keys: {search}"
    );
    assert_eq!(search["action"], "sub");
    assert_eq!(search["op"], "search");

    let page = click_value(&card, "page", None);
    assert_eq!(
        value_keys(&page),
        ["action", "chat_id", "keyword", "op", "page", "thread_id"],
        "the /sub pager carries exactly these keys: {page}"
    );
    assert_eq!(page["op"], "page");

    // A search clears the cache, narrows by the typed keyword and lands on 1.
    let mut search = search;
    search["keyword"] = serde_json::json!("子会话1");
    let searched = app.host_action(search).await.expect("the search answers");
    let card = searched.card.expect("the search rebuilds the card");
    assert!(searched.toast.is_none(), "a search is silent");
    assert!(
        card_text(&card).contains("子会话1 ·"),
        "the matching child is listed: {}",
        card_text(&card)
    );
    assert!(
        !card_text(&card).contains("子会话8 ·"),
        "the rest are filtered out"
    );

    // A flip rebuilds the payload's page, filter echoed.
    let mut page = page;
    page["keyword"] = serde_json::json!("子会话");
    page["page"] = serde_json::json!(2);
    let flipped = app.host_action(page).await.expect("the flip answers");
    let card = flipped.card.expect("the flip rebuilds the card");
    assert!(flipped.toast.is_none(), "a flip is silent");
    assert!(
        card.to_string().contains("\"default_value\":\"子会话\""),
        "the filter is carried back into the search box"
    );
    assert!(
        card_text(&card).contains("子会话2 ·") && !card_text(&card).contains("子会话8 ·"),
        "page two is the second window: {}",
        card_text(&card)
    );

    // Read-only: an op the card never renders is unanswered.
    let unknown = serde_json::json!({
        "action": "sub",
        "op": "attach",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    assert!(
        app.host_action(unknown).await.is_none(),
        "no /sub op outside search/page is answered"
    );
}

/// #1436: `/sub` queries direct children of the active session with the
/// bounded limit, so a child older than the newest 200 roots is still listed
/// (the query captures ChildrenOf + limit 200).
#[tokio::test]
async fn sub_queries_children_of_active_with_bounded_limit_and_finds_old_child() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions: Vec<_> = (0..205)
        .map(|i| {
            list_session(
                &format!("ses_new_root_{i}"),
                &format!("新根{i}"),
                "/work/other",
                10_000 + i,
            )
        })
        .collect();
    sessions.push(list_session("ses_active", "当前", "/work/root", 500));
    sessions.push(child_of(
        "ses_old_child",
        "老孩子",
        "/work/root",
        1,
        "ses_active",
        "build",
    ));
    backend.given_sessions(sessions);
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_active", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    let text = card_text(&card);
    assert!(text.contains("老孩子"), "the old child is listed: {text}");
    let captured = queries.lock().await.clone();
    assert!(
        captured.iter().any(|query| *query
            == SessionListQuery {
                parent: ParentFilter::ChildrenOf("ses_active".into()),
                directory: None,
                limit: Some(200),
            }),
        "the /sub read is ChildrenOf(active) limited to 200: {captured:?}"
    );
}

/// #1436: the bounded children query carries its truncation flag onto the
/// `/sub` card when it caps at 200 rows.
#[tokio::test]
async fn sub_card_carries_truncation_when_children_query_is_capped() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions = vec![list_session("ses_root", "根会话", "/work/root", 100_000)];
    for i in 1..=201 {
        sessions.push(child_of(
            &format!("ses_c{i}"),
            &format!("子{i}"),
            "/work/root",
            100_000 - i,
            "ses_root",
            "build",
        ));
    }
    backend.given_sessions(sessions);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub", "m1").await;
    let card = first_card(&platform).await;
    assert!(
        card_text(&card).contains(crate::feishu::card::list_notice::TRUNCATED_LIST_NOTICE),
        "the capped children card shows the truncation notice: {}",
        card_text(&card)
    );
}

/// #1436: `/sub attach` issues only the bounded children query on a hit; a
/// miss performs the broader full-list confirmation to keep out-of-scope
/// refusals distinct from no-match.
#[tokio::test]
async fn sub_attach_broadens_to_the_full_list_only_on_a_miss() {
    // Hit: only the children query.
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
    ]);
    let queries = backend.session_list_queries.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    send_command(&app, "/sub attach ses_c1", "m1").await;
    let hit_queries = queries.lock().await.clone();
    assert_eq!(
        hit_queries,
        vec![SessionListQuery {
            parent: ParentFilter::ChildrenOf("ses_root".into()),
            directory: None,
            limit: Some(200),
        }],
        "a hit never walks the broader full list"
    );

    // Miss: children query first, then the broader full list.
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![
        list_session("ses_root", "根会话", "/work/root", 100),
        child_of("ses_c1", "重写渲染", "/work/root", 300, "ses_root", "build"),
        list_session("ses_other", "别的根", "/work/other", 400),
    ]);
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;
    send_command(&app, "/sub attach ses_other", "m1").await;
    let miss_queries = queries.lock().await.clone();
    assert_eq!(
        miss_queries,
        vec![
            SessionListQuery {
                parent: ParentFilter::ChildrenOf("ses_root".into()),
                directory: None,
                limit: Some(200),
            },
            SessionListQuery::default(),
        ],
        "a miss broadens to the full list after the children query"
    );
    let text = platform.texts().await.join("\n");
    assert!(text.contains("不是当前会话的直接子会话"), "{text}");
}

/// #1436: when the bounded children query is capped, a non-exact hit does not
/// walk the broader full list (that confirmation stays miss-only); it also
/// never silently adopts a visible match that an omitted child could shadow.
#[tokio::test]
async fn truncated_sub_attach_non_exact_hit_refuses_partial_adoption() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let mut sessions = vec![list_session("ses_root", "根会话", "/work/root", 100_000)];
    for i in 1..=200 {
        sessions.push(child_of(
            &format!("ses_c{i}"),
            if i == 1 { "build worker alpha" } else { "其他子" },
            "/work/root",
            100_000 - i,
            "ses_root",
            "build",
        ));
    }
    sessions.push(child_of(
        "ses_old_match",
        "build worker beta",
        "/work/root",
        1,
        "ses_root",
        "build",
    ));
    backend.given_sessions(sessions);
    let queries = backend.session_list_queries.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key(), "ses_root", "/work/root"),
    )
    .await;

    send_command(&app, "/sub attach build worker", "m1").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("子会话列表已截断") && text.contains("build worker alpha"),
        "the capped partial hit asks for an exact id: {text}"
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .get_active(&key())
            .map(|entry| entry.session_id.as_str()),
        Some("ses_root"),
        "no partial adoption happens"
    );
    let captured = queries.lock().await.clone();
    assert_eq!(
        captured,
        vec![SessionListQuery {
            parent: ParentFilter::ChildrenOf("ses_root".into()),
            directory: None,
            limit: Some(200),
        }],
        "a capped non-exact hit keeps the broader full-list check miss-only"
    );
}
