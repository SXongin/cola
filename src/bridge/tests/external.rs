use super::drain::{noticed, spawn_sync};
use super::wake::wait_for_any_card;
use crate::backend::{
    Compaction, CompactionReason, CompactionStatus, ContentBlock, FileContent, FinishReason, MessageId,
    MessageRole, Part, ReasoningPart, SessionTranscript, StepFinish, StepStart, ToolCall, ToolIdentity,
    ToolOutput, ToolStatus, TranscriptMessage, TurnAnchor,
};
use crate::bridge::chain::AdoptedFollow;
use crate::bridge::test_support::*;
use crate::bridge::turn::ExternalCardLead;

/// A user message's typed view; the Session Transcript's newest-user projection
/// decides the external message from it.
fn user(id: &str, created: i64, message_text: &str) -> TranscriptMessage {
    typed_message(
        id,
        MessageRole::User,
        Some(created),
        vec![text_part(message_text)],
    )
}

/// An assistant message whose terminal `step-finish` completes the turn.
fn finished(id: &str, created: i64, reason: FinishReason) -> TranscriptMessage {
    typed_message(
        id,
        MessageRole::Assistant,
        Some(created),
        vec![Part::StepFinish(StepFinish { reason })],
    )
}

/// The Turn anchor a typed user message would carry, for direct
/// `start_reply_render` calls (message identity + server time, one fact).
fn anchor(created_ms: i64) -> TurnAnchor {
    TurnAnchor {
        message_id: MessageId::new(format!("msg_user_{created_ms}")),
        created_ms,
    }
}

/// An assistant turn whose only moving part is a running tool call's output:
/// a panel revision every snapshot, with no new text part.
fn running_tool_reply(created: i64, output: &str) -> TranscriptMessage {
    typed_message(
        "msg_ext_assist",
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "shell".into(),
                call_id: "call_ext".into(),
            },
            status: ToolStatus::Running,
            started_at: Some(created),
            input: None,
            metadata: None,
            output: ToolOutput {
                raw: None,
                blocks: vec![ContentBlock::Text(output.into())],
                error: None,
            },
            ..ToolCall::default()
        })],
    )
}

/// An assistant turn carrying a live `subagent` panel for `child`: the panel
/// whose child liveness every render gathers (spec #501).
fn live_subagent_reply(created: i64, child: &str) -> TranscriptMessage {
    subagent_reply(created, child, ToolStatus::Running)
}

fn subagent_reply(created: i64, child: &str, status: ToolStatus) -> TranscriptMessage {
    typed_message(
        "msg_ext_assist",
        MessageRole::Assistant,
        Some(created),
        vec![Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            status,
            started_at: Some(created),
            input: None,
            metadata: Some(serde_json::json!({ "sessionId": child })),
            output: ToolOutput {
                raw: None,
                blocks: vec![],
                error: None,
            },
            // The launch relation (spec #1057's P4): the panel joins its run
            // and the child liveness gather reads the child the run names.
            detail: crate::backend::ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: child.to_string(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..ToolCall::default()
        })],
    )
}

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[tokio::test]
async fn external_message_from_shared_store_notifies_feishu() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The external message is scripted as a typed transcript: the poller's
    // newest-user/preview read must come from its projection (spec #332).
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "OpenChamber 里发的消息",
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    // A known session whose chat the notification goes to.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    // Baseline: a minute ago, so the fresh user message is "new".
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let calls = platform.calls.lock().await.clone();
    let notify = calls.iter().find_map(|c| match c {
        PlatformCall::SendCard { card, .. } if card_text(card).contains("有新消息") => Some(card.clone()),
        _ => None,
    });
    let notify = notify.expect("external message should produce a notification card");
    assert!(
        card_text(&notify).contains("OpenChamber 里发的消息"),
        "notification should preview the message: {}",
        notify
    );
}

/// The client, not the id's spelling, decides authorship (ADR-0090). A client
/// that assigns its own ids answers through the seam; a message it reports as
/// cola's never notifies — while a genuinely external one still does, so the
/// assertion is not vacuous.
#[tokio::test]
async fn a_client_authored_message_never_notifies_the_chat() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    let now = now_ms();
    mock.given_transcript(
        "ses_own",
        vec![SessionTranscript::new(vec![user(
            "item_from_codex",
            now,
            "cola 自己的一轮（服务端分配的 id）",
        )])],
    );
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now,
            "OpenChamber 里发的消息",
        )])],
    );
    // The client vouches for its own item — the id carries no `msg_cola_`.
    mock.with_authored_id("item_from_codex");
    let (app, platform) = build_app(cfg, mock).await;

    for (chat, session) in [("oc_own", "ses_own"), ("oc_ext", "ses_ext")] {
        seed_entry(
            &app,
            crate::config::SessionEntry {
                requester_open_id: None,
                is_group: false,
                client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                thread_key: crate::config::ThreadKey::new(chat.into(), chat.into()),
                session_id: session.into(),
                directory: "/tmp/ext".into(),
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
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .insert(session.into(), now - 60_000);
    }
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let notifications: Vec<serde_json::Value> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { card, receive_id } if card_text(card).contains("有新消息") => {
                if receive_id == "oc_own" {
                    panic!("cola's own message was notified as external: {card}");
                }
                Some(card.clone())
            }
            _ => None,
        })
        .collect();

    assert_eq!(
        notifications.len(),
        1,
        "exactly the genuine external message notifies"
    );
    assert!(card_text(&notifications[0]).contains("OpenChamber 里发的消息"));
}

/// A V1 compaction carrier is not a user message (ADR-0082, ticket #724): a
/// session whose NEWEST message is a compaction pair still routes its External
/// Message to the real user message the pair follows, never to the carrier —
/// so the notification previews the message the user actually sent instead of
/// arming a Turn against the compaction. The transcript shape here is exactly
/// what V1's decoder produces (`compaction` role on both messages, the typed
/// fact on the carrier), pinned by the decoder test
/// `a_carrier_is_never_a_turn_anchor_and_a_summary_never_answers`; this test
/// drives the routing that shape decides.
#[tokio::test]
async fn a_compaction_carrier_is_never_the_external_message() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The pair lies NEWER than the real user message, exactly as V1 writes it:
    // the carrier and its summary message are both `compaction`-role, so the
    // session's newest USER is still the message the person sent.
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![
            user("msg_ext_user", now_ms() - 30_000, "OpenChamber 里发的消息"),
            typed_message(
                "msg_comp_carrier",
                MessageRole::Other("compaction".into()),
                Some(now_ms() - 10_000),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Completed,
                    reason: CompactionReason::Auto,
                    summary: String::new(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
            typed_message(
                "msg_comp_summary",
                MessageRole::Other("compaction".into()),
                Some(now_ms() - 9_000),
                Vec::new(),
            ),
        ])],
    );
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    let watermark = now_ms() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let calls = platform.calls.lock().await.clone();
    let notify = calls.iter().find_map(|c| match c {
        PlatformCall::SendCard { card, .. } if card_text(card).contains("有新消息") => Some(card.clone()),
        _ => None,
    });
    let notify = notify.expect("the real user message should produce a notification card");
    assert!(
        card_text(&notify).contains("OpenChamber 里发的消息"),
        "the notification previews the real user message, not the carrier: {notify}"
    );
}

/// ADR-0076 (ticket #648): a user message carrying a File Content is notified
/// with its record line — `📎 name · mime · size` — and the bytes are never
/// re-delivered: the notification card is the only thing cola sends for it, no
/// File Message.
#[tokio::test]
async fn external_file_message_notifies_with_the_record_line() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let content = FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some("shot.png"))
        .expect("an inline payload is a File Content");
    let mut mock = MockBackend::new(realistic_parts());
    // A files-only user message: no text, one record line to preview.
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![typed_message(
            "msg_ext_user",
            MessageRole::User,
            Some(now_ms()),
            vec![Part::File(content)],
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let calls = platform.calls.lock().await.clone();
    let notify = calls
        .iter()
        .find_map(|c| match c {
            PlatformCall::SendCard { card, .. } if card_text(card).contains("有新消息") => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("external file message should produce a notification card");
    assert!(
        card_text(&notify).contains("📎 shot.png · image/png · 3 B"),
        "notification should record the file line: {notify}"
    );
    // No File Message: the record line is a preview on the one notification the
    // poll sends, never a second message for the bytes.
    let sends = calls
        .iter()
        .filter(|c| matches!(c, PlatformCall::SendCard { .. }))
        .count();
    assert_eq!(
        sends, 1,
        "exactly one card is sent, no separate File Message: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::SendMessageReply { .. })),
        "a user file is never delivered as a File Message: {calls:?}"
    );
}

/// A hung per-session message read (a half-open connection left by a server
/// restart) must not freeze the external poller forever: the read is
/// bounded, so a later poll still notifies about the external message.
#[tokio::test]
async fn external_poller_recovers_when_messages_hangs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "OpenChamber 里发的消息",
        )])],
    );
    // The first per-session read hangs forever, like a request in flight
    // when the server was SIGTERM'd; later calls serve normally.
    mock.hang_transcript_reads(1);
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    // Baseline: a minute ago, so the fresh user message is "new".
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    app.external
        .request_timeout_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });

    // Without a bound on the per-session read the poller sits on the first
    // hung call forever and the notification never arrives.
    wait_for(
        "the external poller recovers from the hung messages call",
        || async {
            let notified = platform.calls.lock().await.iter().any(|c| {
                matches!(
                    c,
                    PlatformCall::SendCard { card, .. }
                        if card_text(card).contains("有新消息")
                )
            });
            if notified { Some(()) } else { None }
        },
    )
    .await
}

/// Completion detection reads the Session Transcript's turn projection: the
/// scripted transcript's assistant message finishes the turn, so the card must
/// be finalized as Done.
#[tokio::test]
async fn external_reply_completion_comes_from_the_transcript() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = now_ms();
    // The typed transcript answers the external message and finishes the turn.
    let mut mock = MockBackend::new(Vec::new());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![
            user("msg_ext_user", now - 30_000, "OpenChamber 里发的消息"),
            finished("msg_ext_assist", now - 29_000, FinishReason::Stop),
        ])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    // The watermark sits before the external message, so it is "new".
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), now - 60_000);
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    // The completion arrives from the transcript's turn projection: wait for
    // the final update instead of a fixed sleep — a loaded runner can delay
    // the poll's first pass past any short sleep (this test flaked on
    // Windows CI with zero recorded updates).
    wait_for_card_update(&platform, "the finalized card", CardUpdates::Latest, card_is_done).await;
}

/// ADR-0026 regression (observed 2026-09-09): when a server dies mid-turn and
/// cola heals by starting its own server on the same store, cola's OWN
/// persisted user message (`msg_cola_` id) surfaces as newer than the stale
/// Sync Watermark. It must NOT be re-notified into Feishu as an external
/// message — authorship is carried by the id prefix, not by the watermark.
#[tokio::test]
async fn cola_own_message_after_heal_is_never_notified_external() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // cola's own prompt persisted on the store before the crash (a
    // `msg_cola_` id, exactly what the real server echoes back).
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_cola_mock_user",
            now_ms(),
            "可以把我本地的 openchamber serve 杀掉吗？",
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    // Stale watermark: the old run_prompt-era epoch predates the message the
    // dying server actually persisted — the exact state that caused the bug.
    let stale = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), stale);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    // No external-message card: cola's own round is recognised, not echoed.
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| match c {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                card_text(card).contains("有新消息")
            }
            _ => false,
        }),
        "cola's own message must never be notified as external: {calls:?}"
    );
    // The watermark advanced PAST cola's message (so a later genuine
    // external message is still detected).
    let watermark = app
        .external
        .last_user_msg_epoch
        .lock()
        .await
        .get("ses_ext")
        .copied();
    assert!(
        watermark.is_some_and(|w| w > stale),
        "watermark should advance over cola's own message: {watermark:?}"
    );
}

/// ADR-0026: a GENUINE external message posted AFTER cola's own (the heal
/// scenario) is still notified — recognising cola's authorship must not
/// swallow real OpenChamber traffic.
#[tokio::test]
async fn newer_external_message_after_cola_own_still_notifies() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    let now = now_ms();
    // cola's own round, then a genuine external message after it.
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![
            user("msg_cola_mock_user", now - 20_000, "cola 自己的一轮"),
            user("msg_ext_user", now - 10_000, "OpenChamber 后来发的消息"),
        ])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    let stale = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), stale);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let calls = platform.calls.lock().await.clone();
    let notify = calls.iter().find_map(|c| match c {
        PlatformCall::SendCard { card, .. } if card_text(card).contains("有新消息") => Some(card.clone()),
        _ => None,
    });
    let notify = notify.expect("the genuine external message should be notified");
    assert!(
        card_text(&notify).contains("OpenChamber 后来发的消息"),
        "notification should preview the external message: {}",
        notify
    );
}

/// ADR-0017: an external message on a HISTORICAL (non-active) lobby session
/// must NOT be notified into the chat — only the thread's active session is
/// synced. Its watermark is also cleared so a later /switch back re-syncs.
#[tokio::test]
async fn external_message_to_historical_session_is_not_notified() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // External message ONLY on the historical session; the active session
    // has none (otherwise BOTH would get an external message and the test
    // couldn't isolate the historical one being suppressed).
    mock.given_transcript(
        "ses_historical",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "历史会话的外部消息",
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    // Active session A; historical session B mapped to the SAME lobby.
    // set_active pushes to the front, so the LAST call is the active one.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_historical".into(),
            directory: "/tmp/hist".into(),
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
            thread_key: key.clone(),
            session_id: "ses_active".into(),
            directory: "/tmp/active".into(),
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
    // The ACTIVE session is `ses_active` (last set_active pushes to front).
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_active"
    );
    // Both sessions have a watermark from before the external message.
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_active".into(), watermark);
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_historical".into(), watermark);

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    // No notification card at all: the only external message is on the
    // historical session, which must be suppressed.
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| match c {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                card_text(card).contains("有新消息")
            }
            _ => false,
        }),
        "historical session external message must NOT be notified: {calls:?}"
    );
    // The historical session's watermark was cleared (ready to re-sync
    // silently when it becomes active again).
    assert!(
        !app.external
            .last_user_msg_epoch
            .lock()
            .await
            .contains_key("ses_historical"),
        "historical session watermark should be cleared"
    );
}

/// ADR-0017: switching back to a historical session makes it the active one
/// and re-syncs SILENTLY — external messages received while it was
/// inactive are marked read, not replayed as a stale notification.
#[tokio::test]
async fn reactivated_session_resyncs_silently() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The external message is on the session that is being REACTIVATED.
    mock.given_transcript(
        "ses_old",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "离开期间的外部消息",
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

    // set_active pushes to the front, so the LAST call is the active one
    // (ses_old, the session being reactivated by /switch).
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: key.clone(),
            session_id: "ses_new".into(),
            directory: "/tmp/new".into(),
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
            thread_key: key.clone(),
            session_id: "ses_old".into(),
            directory: "/tmp/old".into(),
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
    // ses_old is the active session after the /switch back.
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_old"
    );
    // While ses_old was historical, the poller cleared its watermark (see the
    // test above). So on the first poll after reactivation the map has NO
    // entry for it → first-observation path → silent re-sync, no notify.
    assert!(
        !app.external
            .last_user_msg_epoch
            .lock()
            .await
            .contains_key("ses_old"),
        "precondition: watermark was cleared while inactive"
    );

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    // No notification: the external message was marked read on first
    // observation (silent re-sync), not replayed as stale.
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| match c {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                card_text(card).contains("有新消息")
            }
            _ => false,
        }),
        "reactivated session must re-sync silently, no notification: {calls:?}"
    );
    // The watermark is now recorded for the reactivated session.
    assert!(
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .contains_key("ses_old"),
        "reactivated session should have a recorded watermark"
    );
}

/// External messages to a TOPIC-backed session are notified by replying to
/// a message INSIDE the topic, not sent to the chat top level. Covers the
/// no-persisted-anchor case (session created before `/topic` stored the
/// anchor): `resolve_topic_anchor` queries the thread for the newest bot
/// message and replies to it.
#[tokio::test]
async fn external_message_to_topic_session_notifies_into_thread() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "话题里的外部消息",
        )])],
    );
    let (app, platform) = build_app(cfg, mock).await;

    // A TOPIC-backed session (thread_id != chat_id) with NO persisted
    // anchor (like the old /topic sessions) — the anchor must be resolved
    // by querying the thread.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "omt_topic_ext".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);

    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyCard { reply_to, card } if reply_to == "msg_in_topic_anchor" && card_text(card).contains("有新消息")
        )),
        "topic external notification should reply into the topic (resolved anchor): {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, PlatformCall::SendCard { receive_id, .. } if receive_id == "chat_1")),
        "topic external notification must NOT go to chat top level: {calls:?}"
    );
}

/// The model's reply to an external (OpenChamber-posted) message must render
/// INTO the notification card — update in place, so the Feishu side sees the
/// answer without a second card. The reply is scripted to arrive on a LATER
/// poll: the renderer must idle (no card update) while the reply is absent,
/// then stream reasoning/tools/text in and finalize Done when the turn
/// completes.
///
/// The clock is paused (issue #958): the renderer's first tick is a poll
/// interval away, and a real 1.5 s span under load could let it tick — and
/// PATCH the header — between the completed sync pass and the "no update yet"
/// assertion below. With tokio's clock paused the tick cannot happen until the
/// test advances time, so the assertion is a statement about the state, not a
/// race against a span. Everything here is in-memory (no real I/O), so pausing
/// cannot starve a round trip the way it can for a TCP fixture.
#[tokio::test(start_paused = true)]
async fn external_message_reply_renders_into_notification_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.external_message("OpenChamber 里发的消息");
    // ADR-0087: the external follow's terminal card resolves the same
    // `session.diff` index a normal Turn does.
    mock.given_session_diff(crate::backend::TurnDiff(vec![crate::backend::TurnDiffFile {
        path: "src/a.rs".into(),
        patch: String::new(),
        additions: 2,
        deletions: 1,
        status: "modified".into(),
    }]));
    // OpenCode's reply to that message: reasoning → tool → text → stop.
    let reply_ready = mock.external_reply(vec![
        Part::StepStart(StepStart),
        Part::Reasoning(ReasoningPart {
            text: "我来看看目录。".into(),
            started_at: None,
        }),
        tool_part(
            "bash",
            "call_1",
            ToolStatus::Completed,
            serde_json::json!({ "command": "ls" }),
            "src",
        ),
        text_part("目录里有 src。"),
        Part::StepFinish(StepFinish {
            reason: FinishReason::Stop,
        }),
    ]);
    let (app, platform) = build_app(cfg, mock).await;

    // A known session whose chat the notification goes to.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: repo.path().to_string_lossy().to_string(),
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
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    // The pass sends the notification and arms the renderer. The renderer's
    // first tick is a whole poll interval away (its own cadence), so the card
    // is still exactly as sent.
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    // The renderer must NOT have touched the card yet — the reply hasn't
    // arrived, so the notification card stays as sent.
    let calls_before = platform.calls.lock().await.clone();
    assert!(
        calls_before
            .iter()
            .all(|c| !matches!(c, PlatformCall::UpdateMessage { .. })),
        "no card update while the reply is absent: {calls_before:?}"
    );
    assert!(
        calls_before
            .iter()
            .any(|c| matches!(c, PlatformCall::SendCard { receive_id, .. } if receive_id == "oc_group_1")),
        "notification card should be sent: {calls_before:?}"
    );

    // The turn's work: the AI switched branches before its reply landed —
    // the final card must show where it landed (ADR-0019 end refresh).
    git_in(repo.path(), &["switch", "-c", "feat/ext"]);
    // Now the model replies; the renderer picks it up on its next poll. Wait
    // for the card that carries the ending (footer included) rather than
    // assuming a fixed span is enough on a loaded runner.
    reply_ready.store(true, std::sync::atomic::Ordering::SeqCst);
    wait_for_card_update(&platform, "the finalized card", CardUpdates::Latest, |card| {
        // Every field the assertions below read: the ending, the end footer and
        // the settled work-state index can land in different PATCHes.
        let text = card.to_string();
        text.contains("✅")
            && text.contains("feat/ext")
            && text.contains("📝 本轮期间工作区变化 · 1 files · +2 −1")
    })
    .await;

    let calls = platform.calls.lock().await.clone();
    let sent_card = calls.iter().find_map(|c| match c {
        PlatformCall::SendCard { receive_id, card } if receive_id == "oc_group_1" => Some(card.clone()),
        _ => None,
    });
    let sent_card = sent_card.expect("notification card should be sent");
    // The reply rendered IN PLACE on the SAME card (msg_sent): it shows the
    // external user's message and the AI's reasoning/tool/text, finalized Done.
    // The LAST update is the finalized card (earlier flushes streamed while
    // the model was still working).
    let final_card = calls.iter().rev().find_map(|c| match c {
        PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_sent" => Some(card.clone()),
        _ => None,
    });
    let final_card = final_card.expect("the notification card must be updated in place");
    let text = final_card.to_string();
    assert!(text.contains("✅"), "reply card should be Done: {}", text);
    assert!(
        text.contains("OpenChamber 里发的消息"),
        "the external user message must stay visible: {}",
        text
    );
    assert!(text.contains("我来看看目录"), "reasoning missing: {}", text);
    assert!(text.contains("bash"), "tool panel missing: {}", text);
    assert!(text.contains("目录里有 src。"), "reply text missing: {}", text);
    assert!(
        text.contains("· feat/ext"),
        "final footer must show the end branch: {}",
        text
    );
    // ADR-0087: the out-of-turn (external follow) ending resolves the same
    // terminal index as a normal Turn — the shared seam, not only `finish`.
    assert!(
        text.contains("📝 本轮期间工作区变化 · 1 files · +2 −1"),
        "the followed run's terminal card carries the settle index: {text}"
    );

    // No SECOND card was sent — the reply lives entirely on the notification.
    let second_cards = calls
        .iter()
        .filter(|c| matches!(c, PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }))
        .count();
    assert_eq!(
        second_cards, 1,
        "only the notification card should be sent, got: {calls:?}"
    );
    // Sanity: the notification card was NOT replaced by a different one.
    assert!(card_text(&sent_card).contains("有新消息"));
}

/// The renderer guard: arming a renderer for the SAME external message must
/// be a no-op (no clobbering of the armed card), while a NEWER message must
/// replace the armed renderer so the old one exits on the next poll.
#[tokio::test]
async fn external_reply_render_guard_replaces_only_newer_messages() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // No reply parts: the armed loops just idle/exit; we assert state only.
    mock.external_message("外部消息");
    let (app, _platform) = build_app(cfg, mock).await;

    // Arm once for the first external message.
    app.external
        .start_reply_render(&app.flow_handles(), "ses_ext", &anchor(1000), "n1", "第一条")
        .await;
    {
        let cards = app.cards_handle();
        assert_eq!(
            Turn::armed_turn_anchor(&cards, "ses_ext").await,
            Some(anchor(1000))
        );
        assert_eq!(Turn::reply_target(&cards, "ses_ext").await.as_deref(), Some("n1"));
        assert_eq!(
            Turn::card_message_id(&cards, "ses_ext").await.as_deref(),
            Some("n1")
        );
    }

    // Re-arming for the SAME message (e.g. a duplicate poll) is a no-op:
    // the armed card id and anchor must not be clobbered.
    app.external
        .start_reply_render(&app.flow_handles(), "ses_ext", &anchor(1000), "n1b", "第一条")
        .await;
    {
        let cards = app.cards_handle();
        assert_eq!(
            Turn::armed_turn_anchor(&cards, "ses_ext").await,
            Some(anchor(1000))
        );
        assert_eq!(Turn::reply_target(&cards, "ses_ext").await.as_deref(), Some("n1"));
        assert_eq!(
            Turn::card_message_id(&cards, "ses_ext").await.as_deref(),
            Some("n1")
        );
    }

    // A NEWER external message replaces the armed renderer (its card id and
    // anchor move to the new notification).
    app.external
        .start_reply_render(&app.flow_handles(), "ses_ext", &anchor(2000), "n2", "第二条")
        .await;
    {
        let cards = app.cards_handle();
        assert_eq!(
            Turn::armed_turn_anchor(&cards, "ses_ext").await,
            Some(anchor(2000))
        );
        assert_eq!(Turn::reply_target(&cards, "ses_ext").await.as_deref(), Some("n2"));
        assert_eq!(
            Turn::card_message_id(&cards, "ses_ext").await.as_deref(),
            Some("n2")
        );
    }
}

/// Two user messages can share a millisecond. The armed-renderer guard compares
/// the FULL anchor (message id + server time), so a DIFFERENT message in the
/// same millisecond is a different turn and must replace the armed renderer —
/// not be suppressed as a duplicate of it (the old time-only comparison did
/// suppress it, silently dropping the new message's reply).
#[tokio::test]
async fn external_reply_render_guard_distinguishes_same_millisecond_messages() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // No reply parts: the armed loops just idle/exit; we assert state only.
    mock.external_message("外部消息");
    let (app, _platform) = build_app(cfg, mock).await;

    // Arm once for the first external message at T.
    app.external
        .start_reply_render(&app.flow_handles(), "ses_ext", &anchor(1000), "n1", "第一条")
        .await;
    let cards = app.cards_handle();
    assert_eq!(
        Turn::armed_turn_anchor(&cards, "ses_ext").await,
        Some(anchor(1000))
    );

    // A DIFFERENT user message created in the same millisecond: the guard must
    // re-arm (the identity differs), or the new message's reply renders
    // nowhere.
    let same_ms = TurnAnchor {
        message_id: MessageId::new("msg_user_other"),
        created_ms: 1000,
    };
    app.external
        .start_reply_render(&app.flow_handles(), "ses_ext", &same_ms, "n2", "第二条")
        .await;
    assert_eq!(
        Turn::armed_turn_anchor(&cards, "ses_ext").await,
        Some(same_ms),
        "a same-millisecond message with a different id must replace the armed renderer"
    );
    assert_eq!(Turn::reply_target(&cards, "ses_ext").await.as_deref(), Some("n2"));
    assert_eq!(
        Turn::card_message_id(&cards, "ses_ext").await.as_deref(),
        Some("n2")
    );
}

/// The external-reply renderer's idle-bound branch: a partial reply is
/// rendered but the model never produces anything more, so the loop finalizes
/// the card as Done when the (injected, tiny) idle bound elapses — the card
/// never sits on an eternal spinner. Exercises the bound with millisecond
/// fields instead of the production 10-minute default.
#[tokio::test]
async fn external_reply_render_times_out_and_finalizes_partial_content() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.external_message("OpenChamber 里发的消息");
    // A partial reply: reasoning + text, but NO step-finish — the turn never
    // completes, so the loop must be stopped by the timeout.
    mock.external_reply(vec![
        Part::StepStart(StepStart),
        Part::Reasoning(ReasoningPart {
            text: "我在想。".into(),
            started_at: None,
        }),
        text_part("部分回答。"),
    ])
    .store(true, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, mock).await;

    // A known session whose chat the notification goes to.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    // Tiny cadences + timeout so the whole branch runs in milliseconds.
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    // The poll loop detects the external message, sends the notification,
    // arms the renderer with the REAL message epoch, and the renderer
    // renders the partial reply then times out and finalizes it Done.
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    // The renderer is its own task, so the pass alone does not finalize the
    // card: wait for the update that carries the ending.
    wait_for_card_update(&platform, "the finalized card", CardUpdates::Latest, card_is_done).await;

    // The partial content was rendered AND the card finalized as Done (the
    // final update carries the terminal state).
    let calls = platform.calls.lock().await.clone();
    let updates: Vec<serde_json::Value> = calls
        .iter()
        .filter_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    let last = updates.last().expect("card was updated at least once");
    assert!(
        card_text(last).contains("部分回答"),
        "partial text must render: {}",
        last
    );
    let done_header = last["header"]["title"]["content"].as_str().unwrap_or("");
    assert!(
        done_header.contains("完成") || done_header.contains("✓"),
        "the idle bound must finalize the card as Done, header: {}",
        done_header
    );
}

/// #457: the external renderer's bound is an IDLE bound, not a total deadline.
/// A run that keeps gaining parts resets the clock on every poll that renders
/// content, so production past the old total bound keeps streaming. Scripted
/// small: the idle bound is 60 ms while the scripted turn keeps producing for
/// ~120 ms (one snapshot per 5 ms poll), so the last part is only reachable
/// with the renewal.
#[tokio::test]
async fn external_reply_render_renews_its_idle_bound_while_parts_arrive() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // Every snapshot is the same external turn with one more text part; the
    // loop consumes one snapshot per poll, so production outlives the bound.
    let snapshots: Vec<SessionTranscript> = (1..=24)
        .map(|i| {
            let mut messages = vec![user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息")];
            let parts: Vec<Part> = (1..=i).map(|j| text_part(&format!("第{j}段。"))).collect();
            messages.push(typed_message(
                "msg_ext_assist",
                MessageRole::Assistant,
                Some(2_001_000 + i),
                parts,
            ));
            SessionTranscript::new(messages)
        })
        .collect();
    mock.given_transcript("ses_ext", snapshots);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(60, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;

    // Only the renewal can carry the renderer past its original 60 ms bound
    // to the scripted last part.
    wait_for_card_update(&platform, "the last produced part", CardUpdates::Latest, |card| {
        card_text(card).contains("第24段")
    })
    .await;
    // The script stops producing after that: the idle bound then closes the
    // card Done under the partial-content rule.
    wait_for_card_update(&platform, "the idle bound's Done", CardUpdates::Latest, |card| {
        card_header(card).contains("完成") || card_header(card).contains("✓")
    })
    .await;
}

/// #457's safety net kept: a message that never produces anything still ends
/// at the idle bound, and the renderer then leaves the 有新消息 notification
/// card exactly as it was — no content means no finalization. The exit is
/// proven directly: output injected after the bound never reaches the card.
#[tokio::test]
async fn external_reply_render_leaves_the_notification_card_when_nothing_produces() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The external message with NO reply scripted: no assistant turn ever
    // appears, so the renderer has nothing to render.
    mock.external_message("OpenChamber 里发的消息");
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    // The renderer only arms after the poller's first pass; wait for the arm
    // (bounded), then leave ample time for the 30 ms idle bound to run out.
    let armed = async {
        wait_for(
            "the poller arms the renderer for the external message",
            || async {
                if Turn::armed_turn_anchor(&app.cards_handle(), "ses_ext")
                    .await
                    .is_some()
                {
                    Some(())
                } else {
                    None
                }
            },
        )
        .await
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), armed)
        .await
        .expect("the poller arms the renderer for the external message");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // The renderer must have STOPPED at the bound — proven directly, not by
    // poll cadence: a part arriving now would be rendered by a live loop (the
    // arm guard keeps the poller from re-arming), so the card must never show
    // it.
    let anchor = Turn::armed_turn_anchor(&app.cards_handle(), "ses_ext")
        .await
        .expect("the renderer armed");
    backend
        .given_transcript_after_build(
            "ses_ext",
            vec![SessionTranscript::new(vec![
                typed_message(
                    anchor.message_id.as_str(),
                    MessageRole::User,
                    Some(anchor.created_ms),
                    vec![text_part("OpenChamber 里发的消息")],
                ),
                typed_message(
                    "msg_ext_assist",
                    MessageRole::Assistant,
                    Some(anchor.created_ms + 1_000),
                    vec![text_part("迟到的输出。")],
                ),
            ])],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let calls = platform.calls.lock().await.clone();
    let notify = calls.iter().find_map(|c| match c {
        PlatformCall::SendCard { card, .. } if card_text(card).contains("有新消息") => Some(card.clone()),
        _ => None,
    });
    let notify = notify.expect("the external message produces the notification card");
    assert!(
        card_text(&notify).contains("OpenChamber 里发的消息"),
        "the notification previews the message: {notify}"
    );
    // No update may carry the late part or turn the silent card terminal: the
    // renderer stopped at the bound and the notification stays.
    for card in calls.iter().filter_map(|c| match c {
        PlatformCall::UpdateMessage { card, .. } => Some(card),
        _ => None,
    }) {
        assert!(
            !card_text(card).contains("迟到的输出"),
            "a stopped renderer must not render content arriving after its bound: {card}"
        );
        let header = card["header"]["title"]["content"].as_str().unwrap_or("");
        assert!(
            !header.contains("完成") && !header.contains("✓") && !header.contains("出错"),
            "a run that never produced must not finalize: {card}"
        );
        assert!(
            card_text(card).contains("OpenChamber 里发的消息"),
            "the notification stays intact: {card}"
        );
    }
}

/// #457's tool-revision renewal: a panel whose call gains output is progress
/// even when no new text part arrives. Scripted small: the idle bound is 60 ms
/// while the tool keeps gaining output for ~120 ms, so the last revision is
/// only reachable with the renewal.
#[tokio::test]
async fn external_reply_render_renews_on_tool_panel_revisions() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    let snapshots: Vec<SessionTranscript> = (1..=24)
        .map(|i| {
            SessionTranscript::new(vec![
                user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息"),
                running_tool_reply(2_001_000, &format!("工具输出第{i}段。")),
            ])
        })
        .collect();
    mock.given_transcript("ses_ext", snapshots);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(60, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;

    // Only the renewal can carry the renderer to the scripted last revision.
    wait_for_card_update(&platform, "the last tool revision", CardUpdates::Latest, |card| {
        card_text(card).contains("工具输出第24段")
    })
    .await;
    wait_for_card_update(&platform, "the idle bound's Done", CardUpdates::Latest, |card| {
        card_header(card).contains("完成") || card_header(card).contains("✓")
    })
    .await;
}

/// #457: failed transcript reads are no progress either — the renderer must
/// idle out on them. A part arriving after the bound (reads healed) would be
/// rendered by a still-polling loop, so the card never showing it, with no
/// terminal stamp, is the exit.
#[tokio::test]
async fn external_reply_render_idles_out_when_reads_fail() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            2_000_000,
            "OpenChamber 里发的消息",
        )])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);
    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;
    let anchor = Turn::armed_turn_anchor(&app.cards_handle(), "ses_ext")
        .await
        .expect("the renderer armed");

    backend.fail_transcript_for("ses_ext").await;
    // Well past the bound: every read failed, so the renderer must have given
    // up instead of polling the wedged Backend forever.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    backend.heal_transcript("ses_ext").await;
    backend
        .given_transcript_after_build(
            "ses_ext",
            vec![SessionTranscript::new(vec![
                typed_message(
                    anchor.message_id.as_str(),
                    MessageRole::User,
                    Some(anchor.created_ms),
                    vec![text_part("OpenChamber 里发的消息")],
                ),
                typed_message(
                    "msg_ext_assist",
                    MessageRole::Assistant,
                    Some(anchor.created_ms + 1_000),
                    vec![text_part("迟到的输出。")],
                ),
            ])],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let calls = platform.calls.lock().await.clone();
    for card in calls.iter().filter_map(|c| match c {
        PlatformCall::UpdateMessage { card, .. } => Some(card),
        _ => None,
    }) {
        assert!(
            !card_text(card).contains("迟到的输出"),
            "a renderer that idled out on failed reads must not render a later part: {card}"
        );
        let header = card["header"]["title"]["content"].as_str().unwrap_or("");
        assert!(
            !header.contains("完成") && !header.contains("✓") && !header.contains("出错"),
            "an unobservable run must not finalize: {card}"
        );
    }
    assert_ne!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Done),
        "the silent card must not be stamped Done"
    );
}

/// #457's liveness renewal: a live subagent panel whose child keeps working is
/// progress even while the parent transcript is byte-identical. Scripted
/// small: the child advances for ~500 ms against a 200 ms idle bound, and the
/// parent turn completes only at the end — its final text is reachable only
/// with the renewal, since a total deadline would cut the loop at the bound
/// with the parent unchanged.
#[tokio::test]
async fn external_reply_render_renews_on_child_liveness() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    let live_parent = || {
        SessionTranscript::new(vec![
            user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息"),
            live_subagent_reply(2_001_000, "ses_child"),
        ])
    };
    let mut parents: Vec<SessionTranscript> = (0..100).map(|_| live_parent()).collect();
    parents.push(SessionTranscript::new(vec![
        user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息"),
        typed_message(
            "msg_ext_assist",
            MessageRole::Assistant,
            Some(2_050_000),
            vec![text_part("父回合的最后输出。")],
        ),
    ]));
    mock.given_transcript("ses_ext", parents);
    // The child's transcript advances on every liveness read.
    let children: Vec<SessionTranscript> = (0..200)
        .map(|i| {
            SessionTranscript::new(vec![typed_message(
                "msg_child_assist",
                MessageRole::Assistant,
                Some(2_100_000 + i * 1_000),
                vec![text_part("子任务进行中。")],
            )])
        })
        .collect();
    mock.given_transcript("ses_child", children);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(200, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;

    wait_for_card_update(
        &platform,
        "the parent turn's true end",
        CardUpdates::Latest,
        |card| card_text(card).contains("父回合的最后输出"),
    )
    .await;
    wait_for_card_update(
        &platform,
        "the finalized liveness-renewed card",
        CardUpdates::Latest,
        |card| card_header(card).contains("完成") || card_header(card).contains("✓"),
    )
    .await;
}

/// #457: a transcript read that never resolves must not park the loop past
/// its idle bound — the read is bounded, so a half-open connection idles out
/// like any failed read. A part injected after the bound (gate released) must
/// never render.
#[tokio::test]
async fn external_reply_render_idles_out_when_reads_hang() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            2_000_000,
            "OpenChamber 里发的消息",
        )])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .request_timeout_ms
        .store(10, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);

    // Park every transcript read on the gate BEFORE the renderer polls.
    let gate = backend.hold_transcripts();
    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;
    let anchor = Turn::armed_turn_anchor(&app.cards_handle(), "ses_ext")
        .await
        .expect("the renderer armed");

    // Well past the bound: every read hit its 10 ms timeout, so the renderer
    // must have given up rather than park on the half-open connection.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    gate.add_permits(64);
    backend
        .given_transcript_after_build(
            "ses_ext",
            vec![SessionTranscript::new(vec![
                typed_message(
                    anchor.message_id.as_str(),
                    MessageRole::User,
                    Some(anchor.created_ms),
                    vec![text_part("OpenChamber 里发的消息")],
                ),
                typed_message(
                    "msg_ext_assist",
                    MessageRole::Assistant,
                    Some(anchor.created_ms + 1_000),
                    vec![text_part("迟到的输出。")],
                ),
            ])],
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let calls = platform.calls.lock().await.clone();
    for card in calls.iter().filter_map(|c| match c {
        PlatformCall::UpdateMessage { card, .. } => Some(card),
        _ => None,
    }) {
        assert!(
            !card_text(card).contains("迟到的输出"),
            "a renderer that idled out on hung reads must not render a later part: {card}"
        );
    }
    assert_ne!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Done),
        "the silent card must not be stamped Done"
    );
}

/// #457: a failed read must not let this renderer finalize SOMEONE ELSE'S
/// card. Renderer A's reads fail while a newer arm replaces its accumulator;
/// A's bound firing must exit silently — the replacement card, already
/// carrying content, stays live.
#[tokio::test]
async fn external_reply_render_does_not_finalize_a_replacement_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            2_000_000,
            "OpenChamber 里发的消息",
        )])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent_a",
            "OpenChamber 里发的消息",
        )
        .await;
    backend.fail_transcript_for("ses_ext").await;

    // A newer external message replaces the accumulator while A's reads fail,
    // and its card already carries content.
    let anchor_b = anchor(3_000_000);
    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "msg_sent_b",
        &anchor_b,
        "sub",
        "/tmp/ext",
        None,
        Some(ExternalCardLead::UserMessage("👤 新消息")),
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    {
        let flow = app.flow_handles();
        let transcript = SessionTranscript::new(vec![
            typed_message(
                anchor_b.message_id.as_str(),
                MessageRole::User,
                Some(anchor_b.created_ms),
                vec![text_part("新消息")],
            ),
            typed_message(
                "msg_ext_assist_b",
                MessageRole::Assistant,
                Some(anchor_b.created_ms + 1_000),
                vec![text_part("B 的进行中内容。")],
            ),
        ]);
        assert!(
            Turn::render_and_flush(
                &flow.cards,
                &flow.sessions,
                &flow.backend,
                &flow.requests,
                "ses_ext",
                &transcript,
            )
            .await
            .is_some(),
            "the replacement card renders content"
        );
    }

    // The guard's contract directly: a stale anchor must not finalize the
    // card its successor owns.
    let flow = app.flow_handles();
    assert!(
        !Turn::finalize_done_if_anchor(
            flow.backend.as_ref(),
            &app.cards_handle(),
            "ses_ext",
            &anchor(2_000_000)
        )
        .await,
        "a stale anchor must not finalize the replacement card"
    );

    // Let A's bound fire: it must leave the replacement card alone.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Streaming),
        "the replacement card must stay live — A must not finalize it"
    );
    let calls = platform.calls.lock().await.clone();
    for card in calls.iter().filter_map(|c| match c {
        PlatformCall::UpdateMessage { card, .. } => Some(card),
        _ => None,
    }) {
        let header = card["header"]["title"]["content"].as_str().unwrap_or("");
        assert!(
            !header.contains("完成") && !header.contains("✓") && !header.contains("出错"),
            "A's bound must not stamp a terminal on the replacement card: {card}"
        );
    }
}

/// #457: a hung CHILD read in the liveness gather must not park the loop past
/// its idle bound either — the whole render pass is bounded, so a live
/// subagent whose child transcript never resolves still lets the bound fire
/// and close the partial card. Without the pass bound the card stays live
/// indefinitely (the loop never reaches its bound check).
#[tokio::test]
async fn external_reply_render_idles_out_when_a_child_read_hangs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // The parent carries a live subagent panel; its child read is the hang.
    mock.given_transcript(
        "ses_ext",
        vec![SessionTranscript::new(vec![
            user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息"),
            live_subagent_reply(2_001_000, "ses_child"),
        ])],
    );
    mock.given_transcript(
        "ses_child",
        vec![SessionTranscript::new(vec![typed_message(
            "msg_child_assist",
            MessageRole::Assistant,
            Some(2_100_000),
            vec![text_part("子任务进行中。")],
        )])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .request_timeout_ms
        .store(10, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);

    // The child read never resolves: every pass parks in the gather and must
    // be abandoned by the pass bound, so the idle ending still runs. The live
    // subagent panel rendered on the first pass, so the ending is Done.
    backend.hang_transcript_for("ses_child").await;
    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;

    wait_for_card_update(&platform, "the idle bound's Done", CardUpdates::Latest, |card| {
        card_header(card).contains("完成") || card_header(card).contains("✓")
    })
    .await;
    backend.release_transcript_for("ses_child").await;
}

/// #457: progress a pass rendered BEFORE its timeout abandoned it still
/// renews. The parent gains a text part every tick while the child read hangs,
/// so every pass renders then stalls: the accumulator's progress mark is what
/// keeps the loop alive past its bound, and the scripted last part is only
/// reachable with it.
#[tokio::test]
async fn external_reply_render_renews_on_progress_rendered_before_a_stall() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // Each snapshot adds one text part; the parent's live subagent hangs the
    // pass in the gather AFTER the part rendered.
    let snapshots: Vec<SessionTranscript> = (1..=30)
        .map(|i| {
            let mut messages = vec![
                user("msg_ext_user", 2_000_000, "OpenChamber 里发的消息"),
                live_subagent_reply(2_001_000, "ses_child"),
            ];
            let parts: Vec<Part> = (1..=i).map(|j| text_part(&format!("第{j}段。"))).collect();
            messages.push(typed_message(
                "msg_ext_assist",
                MessageRole::Assistant,
                Some(2_002_000),
                parts,
            ));
            SessionTranscript::new(messages)
        })
        .collect();
    mock.given_transcript("ses_ext", snapshots);
    mock.given_transcript(
        "ses_child",
        vec![SessionTranscript::new(vec![typed_message(
            "msg_child_assist",
            MessageRole::Assistant,
            Some(2_100_000),
            vec![text_part("子任务进行中。")],
        )])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .request_timeout_ms
        .store(10, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(60, std::sync::atomic::Ordering::Relaxed);

    backend.hang_transcript_for("ses_child").await;
    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(2_000_000),
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;

    // Each pass renders one more part and is then abandoned by the 10 ms pass
    // bound; the 60 ms idle bound must not fire while that rendering keeps
    // happening, so the last part is only reachable through the progress mark.
    wait_for_card_update(
        &platform,
        "the last part rendered before the stalls",
        CardUpdates::Latest,
        |card| card_text(card).contains("第30段"),
    )
    .await;
    backend.release_transcript_for("ses_child").await;
}

/// #451: a Feishu Supplement landing during an external follow is a
/// cola-authored message merged into the SAME run — only a newer EXTERNAL
/// message is a turn boundary (ADR-0028). Before the fix the follow's renderer
/// exited silently on the newest-user check; the Wake step then declined (the
/// chain was still owned) and the reap deferred (the card was still held), so
/// the card stranded while the run kept working. The follow must keep
/// streaming the continuation into the same card until the true end.
#[tokio::test]
async fn external_render_follows_a_supplement_into_the_continuation() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // A fixed server time so the supplement is unambiguously newer than the
    // external turn's anchor.
    mock.external_message("OpenChamber 里发的消息");
    mock.external_message_created_at(2_000_000);
    mock.external_reply(vec![text_part("前半回答。")])
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // Keep the concrete backend: the test swaps its scripted transcript
    // mid-life to land the supplement and the continuation.
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    // The production 10-minute cap stays out of the way: the terminal
    // step-finish is the true end this test drives.
    app.external
        .render_idle_timeout_ms
        .store(3_600_000, std::sync::atomic::Ordering::Relaxed);

    let anchor = TurnAnchor {
        message_id: MessageId::new("msg_ext_user"),
        created_ms: 2_000_000,
    };
    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor,
            "msg_sent",
            "OpenChamber 里发的消息",
        )
        .await;
    wait_for_card_update(
        &platform,
        "the pre-supplement reply",
        CardUpdates::Latest,
        |card| card_text(card).contains("前半回答"),
    )
    .await;

    // The Supplement lands (a cola-authored user message merged into THIS
    // run) and the run keeps working: more output, no terminal finish yet.
    // Consuming THIS read is the render the old boundary check killed.
    let external = || {
        typed_message(
            "msg_ext_user",
            MessageRole::User,
            Some(2_000_000),
            vec![text_part("OpenChamber 里发的消息")],
        )
    };
    let first_reply = || {
        typed_message(
            "msg_ext_assist",
            MessageRole::Assistant,
            Some(2_001_000),
            vec![text_part("前半回答。")],
        )
    };
    let supplement = || {
        typed_message(
            "msg_cola_supplement",
            MessageRole::User,
            Some(2_002_000),
            vec![text_part("补充")],
        )
    };
    let mid = || {
        typed_message(
            "msg_ext_assist_2",
            MessageRole::Assistant,
            Some(2_003_000),
            vec![text_part("补充后的中间内容。")],
        )
    };
    backend
        .given_transcript_after_build(
            "ses_ext",
            vec![SessionTranscript::new(vec![
                external(),
                first_reply(),
                supplement(),
                mid(),
            ])],
        )
        .await;
    wait_for_card_update(
        &platform,
        "the merged continuation",
        CardUpdates::Latest,
        |card| card_text(card).contains("补充后的中间内容"),
    )
    .await;

    // The merged run finishes: the follow must still be attached, render the
    // rest and end the card Done.
    let tail = || {
        typed_message(
            "msg_ext_assist_3",
            MessageRole::Assistant,
            Some(2_004_000),
            vec![
                text_part("补充之后的回答。"),
                Part::StepFinish(StepFinish {
                    reason: FinishReason::Stop,
                }),
            ],
        )
    };
    backend
        .given_transcript_after_build(
            "ses_ext",
            vec![SessionTranscript::new(vec![
                external(),
                first_reply(),
                supplement(),
                mid(),
                tail(),
            ])],
        )
        .await;
    wait_for_card_update(
        &platform,
        "the continuation's true end",
        CardUpdates::Latest,
        |card| card_text(card).contains("补充之后的回答"),
    )
    .await;
    wait_for_card_update(
        &platform,
        "the finalized continuation",
        CardUpdates::Latest,
        |card| card_header(card).contains("完成") || card_header(card).contains("✓"),
    )
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Done),
        "the follow rendered the merged run to its true end"
    );
}

/// A deliberate `/stop` on a live EXTERNAL run finalizes the notification card
/// ⏹ 已停止, never ✅ (#394) — the external renderer owns that card, so it must
/// hold up the "a render-owned card stamps the stop" invariant the command
/// relies on. A stale marker from before the run is dropped when the renderer
/// arms (the same rule a fresh Turn applies), or an earlier stop would end a
/// healthy new turn.
#[tokio::test]
async fn external_reply_render_honors_a_stop_and_drops_a_stale_marker() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.external_message("OpenChamber 里发的消息");
    // A partial reply with NO step-finish: the turn never completes, so only
    // the stop can end the render (the production render timeout stays long).
    mock.external_reply(vec![
        Part::StepStart(StepStart),
        Part::Reasoning(ReasoningPart {
            text: "我在想。".into(),
            started_at: None,
        }),
        text_part("部分回答。"),
    ])
    .store(true, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, mock).await;

    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: "/tmp/ext".into(),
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
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    let watermark = jiff::Timestamp::now().as_millisecond() - 60_000;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), watermark);

    // A stop from BEFORE this run: arming must drop it, or the renderer would
    // stamp ⏹ over a healthy new turn on its first tick.
    app.stopped_sessions.lock().await.insert("ses_ext".to_string());
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_card_update(
        &platform,
        "the streamed external reply",
        CardUpdates::Latest,
        |card| card_text(card).contains("部分回答"),
    )
    .await;
    assert!(
        !app.stopped_sessions.lock().await.contains("ses_ext"),
        "arming a new external run clears a stale stop marker"
    );
    let running = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&running).contains("已停止"),
        "a stale marker must not end the new run: {running}"
    );

    // The operator stops THIS run: the renderer stamps the stop terminal.
    app.stopped_sessions.lock().await.insert("ses_ext".to_string());
    wait_for_card_update(
        &platform,
        "the external stop terminal",
        CardUpdates::Latest,
        |card| card_header(card).contains("已停止"),
    )
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Stopped),
        "the external renderer's stop must land as Stopped, never Done"
    );
    let stopped = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        !card_header(&stopped).contains("完成"),
        "a deliberate stop is never ✅: {stopped}"
    );
}

/// The user's external message stays ABOVE the streamed reply even though the
/// reply's parts carry server times (the preview is keyed just before the
/// turn's epoch): keying the whole timeline by part time must not reorder the
/// synthetic preview against the in-flight turn (regression guard for the
/// external-reply card composition, ADR-0028).
#[tokio::test]
async fn external_reply_keeps_the_user_message_above_it() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let mut mock = MockBackend::new(realistic_parts());
    mock.external_message("OpenChamber 里发的消息");
    // The external message was posted half a minute ago; the reply's parts
    // carry real server times after it but well before cola renders them.
    mock.external_message_created_at(now - 30_000);
    let reply_ready = mock.external_reply(vec![
        Part::StepStart(StepStart),
        Part::Reasoning(ReasoningPart {
            text: "我来看看目录。".into(),
            started_at: Some(now - 20_000),
        }),
        Part::Text(crate::backend::TextPart {
            text: "目录里有 src。".into(),
            started_at: Some(now - 18_000),
        }),
        Part::StepFinish(StepFinish {
            reason: FinishReason::Stop,
        }),
    ]);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: dir.path().to_string_lossy().to_string(),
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
    // The watermark sits before the external message, so it is "new".
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), now - 60_000);
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;
    reply_ready.store(true, std::sync::atomic::Ordering::SeqCst);
    wait_for_card_update(
        &platform,
        "the reply above the user's message",
        CardUpdates::Latest,
        |card| card_text(card).contains("目录里有 src。"),
    )
    .await;

    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("the notification card must be updated in place");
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
    let user_message = index_of("OpenChamber 里发的消息");
    let reasoning = index_of("推理过程");
    let reply = index_of("目录里有 src。");
    assert!(
        user_message < reasoning && reasoning < reply,
        "the user's message must stay above the streamed reply: {}",
        card
    );
    assert_user_block(&card, user_message, "OpenChamber 里发的消息", reply);
}

/// Assert timeline element `user` is the External Message's own quoted user
/// block — marked 👤, wholly quoted, and holding none of the reply — and that
/// the reply element `reply` does not carry the user's text back. The live
/// 2026-10-26 defect made the two indistinguishable: the preview and the
/// answer's first text were consecutive plain-text entries, which the card
/// merges into ONE markdown element.
fn assert_user_block(card: &serde_json::Value, user: usize, message: &str, reply: usize) {
    let elements = card["body"]["elements"].as_array().expect("elements");
    assert_ne!(
        user, reply,
        "the External Message and the reply must be separate elements: {card}"
    );
    let block = elements[user]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("the user message element carries no markdown: {card}"));
    assert!(
        block.contains("👤") && block.contains("用户"),
        "the External Message must be marked as the user's own: {block}"
    );
    assert!(
        block.lines().all(|line| line.starts_with('>')),
        "the External Message must render as one quoted block: {block}"
    );
    assert!(
        block.contains(message),
        "the user block carries the message: {block}"
    );
    let reply_text = elements[reply]["content"].as_str().unwrap_or_default();
    assert!(
        !reply_text.contains(message),
        "the reply must not absorb the user's message: {reply_text}"
    );
}

/// The same distinction WITHOUT a reasoning panel between the two: the External
/// Message and the answer's first text are consecutive timeline entries, which
/// is exactly the shape that merged them into one paragraph in the live test
/// (the TUI's "这是个什么项目？" read as the opening of the answer).
#[tokio::test]
async fn external_reply_renders_its_user_message_as_a_separate_block() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let now = jiff::Timestamp::now().as_millisecond();
    let mut mock = MockBackend::new(realistic_parts());
    mock.external_message("这是个什么项目？");
    mock.external_message_created_at(now - 30_000);
    // The answer opens with a text part — no reasoning before it — so a plain
    // text preview would be merged straight into the reply's text run.
    let reply_ready = mock.external_reply(vec![
        Part::Text(crate::backend::TextPart {
            text: "这是一个把 OpenCode 接进飞书的桥接项目。".into(),
            started_at: Some(now - 18_000),
        }),
        Part::StepFinish(StepFinish {
            reason: FinishReason::Stop,
        }),
    ]);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
            session_id: "ses_ext".into(),
            directory: dir.path().to_string_lossy().to_string(),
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
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), now - 60_000);
    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;
    reply_ready.store(true, std::sync::atomic::Ordering::SeqCst);
    wait_for_card_update(&platform, "the reply on the card", CardUpdates::Latest, |card| {
        card_text(card).contains("这是一个把 OpenCode 接进飞书的桥接项目。")
    })
    .await;

    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .rev()
        .find_map(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("the notification card must be updated in place");
    let elements = card["body"]["elements"].as_array().expect("elements");
    let index_of = |needle: &str| {
        elements
            .iter()
            .position(|e| e["content"].as_str().is_some_and(|c| c.contains(needle)))
            .unwrap_or_else(|| panic!("{} not on the card: {}", needle, card))
    };
    let user = index_of("这是个什么项目？");
    let reply = index_of("这是一个把 OpenCode 接进飞书的桥接项目。");
    assert!(user < reply, "the message heads the card: {card}");
    assert_user_block(&card, user, "这是个什么项目？", reply);
}

/// ADR-0041 / ADR-0017 parity: while a Pending Session supersedes the active
/// session, the external poller stops following the old session and drops its
/// Sync Watermark. Switching back re-baselines silently — the external message
/// received while the pending was declared is marked read, never replayed.
/// This is exactly the eager `/new` behaviour before Lazy Session Creation.
#[tokio::test]
async fn new_pending_stops_syncing_and_switch_back_resyncs_silently() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // An external message on the superseded session, written after /new.
    mock.given_transcript(
        "ses_old",
        vec![SessionTranscript::new(vec![user(
            "msg_ext_user",
            now_ms(),
            "离开期间的外部消息",
        )])],
    );
    // The /switch back resolves through the shared session list.
    mock.given_sessions(vec![list_session("ses_old", "旧会话", "/work/proj", 100)]);
    let (app, platform) = build_app(cfg, mock).await;
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key.clone(), "ses_old", "/work/proj"),
    )
    .await;
    // A watermark from before /new: the poller must drop it while the pending
    // supersedes the session.
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_old".into(), jiff::Timestamp::now().as_millisecond());

    send_command_in(
        &app,
        "/new",
        key.clone(),
        "msg_new",
        crate::config::ConversationKind::P2p,
    )
    .await;
    assert!(
        app.sessions.lock().await.get_active(&key).is_none(),
        "the pending means no active session"
    );

    app.external
        .poll_interval_ms
        .store(50, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.external.poll_passes, "the external sync pass").await;

    // No notification for the old session, and its watermark is gone.
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| match c {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                card_text(card).contains("有新消息")
            }
            _ => false,
        }),
        "the superseded session must not be notified: {calls:?}"
    );
    assert!(
        !app.external
            .last_user_msg_epoch
            .lock()
            .await
            .contains_key("ses_old"),
        "the superseded session's watermark is dropped"
    );

    // Switch back: the pending is replaced, and the first poll re-baselines
    // silently instead of replaying the stale external message. The baseline is
    // captured first so the wait cannot be satisfied by a pass that ran before
    // the switch; the watermark is written MID-pass, so requiring a completed
    // pass beyond the baseline is what orders the no-notification assertion
    // after the rest of that pass.
    let baseline = app
        .external
        .poll_passes
        .load(std::sync::atomic::Ordering::Relaxed);
    send_command_in(
        &app,
        "/switch ses_old",
        key.clone(),
        "msg_switch",
        crate::config::ConversationKind::P2p,
    )
    .await;
    assert_eq!(
        app.sessions.lock().await.get_active(&key).unwrap().session_id,
        "ses_old",
        "switching back makes the old session active again"
    );

    wait_for(
        "the reactivated session's watermark is re-baselined after a completed pass",
        || async {
            (app.external
                .poll_passes
                .load(std::sync::atomic::Ordering::Relaxed)
                > baseline
                && app
                    .external
                    .last_user_msg_epoch
                    .lock()
                    .await
                    .contains_key("ses_old"))
            .then_some(())
        },
    )
    .await;
    let calls = platform.calls.lock().await.clone();
    assert!(
        !calls.iter().any(|c| match c {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => {
                card_text(card).contains("有新消息")
            }
            _ => false,
        }),
        "the reactivated session must re-sync silently: {calls:?}"
    );
    assert!(
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .contains_key("ses_old"),
        "the reactivated session re-records its watermark"
    );
}

/// A Session can move itself to another directory mid-life (#433): the sync
/// pass follows the server-reported location, so the directory-routed sweeps
/// (and the next turn's work context) target the new directory. The mapping's
/// other fields — the per-session override here — stay untouched.
#[tokio::test]
async fn session_sync_follows_a_moved_session_to_its_new_directory() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    // `session_info` reports the session at its new location: an agent created
    // a git worktree and moved the session into it.
    mock.with_session_directory("ses_moved", "/work/.worktrees/zh-user-guide");
    let list_calls = mock.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;

    let key = crate::config::ThreadKey::new("oc_moved".into(), "oc_moved".into());
    let mut entry = crate::config::SessionEntry::new(key.clone(), "ses_moved", "/work/old");
    entry.model = Some("provider/model-a".into());
    seed_entry(&app, entry).await;
    // Baseline the watermark so the pass stays off the notify path.
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_moved".into(), now_ms());

    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });

    wait_for("the thread stays mapped", || async {
        let moved = app
            .sessions
            .lock()
            .await
            .directory_for_session("ses_moved")
            .as_deref()
            == Some("/work/.worktrees/zh-user-guide");
        if moved { Some(()) } else { None }
    })
    .await;

    let entry = app
        .sessions
        .lock()
        .await
        .entry_for_session("ses_moved")
        .cloned()
        .expect("the thread stays mapped");
    assert_eq!(
        entry.model.as_deref(),
        Some("provider/model-a"),
        "the move must not reset the per-session override"
    );
    assert_eq!(entry.thread_key, key);
    // The sweep's directory set follows: the old location is gone and the new
    // one is listed, so requests raised there are found.
    let dirs = app.sessions.lock().await.directories();
    assert!(
        dirs.contains(&"/work/.worktrees/zh-user-guide".to_string()),
        "the new directory must be swept: {dirs:?}"
    );
    assert!(
        !dirs.contains(&"/work/old".to_string()),
        "the old directory must be dropped: {dirs:?}"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Session Sync follows locations through session_info, never list_sessions"
    );
}

/// Issue #1392: a `session.moved` event drained on the next Session Sync pass
/// updates the mapped session without a `list_sessions` call and without a
/// `session_info` read for that session; an unmapped session id creates no
/// mapping.
#[tokio::test]
async fn session_sync_applies_event_moves_without_list_or_session_info() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_moved", "/work/old");
    mock.push_session_move("ses_moved", "/work/event-new");
    mock.push_session_move("ses_ghost", "/work/ghost");
    let list_calls = mock.list_sessions_calls.clone();
    let info_calls = mock.session_info_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;

    let key = crate::config::ThreadKey::new("oc_event_move".into(), "oc_event_move".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_moved", "/work/old"),
    )
    .await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_moved".into(), now_ms());
    // Warm the shared list cache at the pre-move location: a move must drop
    // it so discovery cannot adopt a stale row (review on #1430).
    app.core
        .cached_session_list(crate::backend::types::SessionListQuery::default())
        .await
        .unwrap();
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the seed read warms the list cache once"
    );

    spawn_sync(&app);
    wait_for("the event move reaches the mapping", || async {
        (app.sessions
            .lock()
            .await
            .directory_for_session("ses_moved")
            .as_deref()
            == Some("/work/event-new"))
        .then_some(())
    })
    .await;
    wait_for_first_poll_pass(&app.external.poll_passes, "the event move sync pass").await;
    wait_for_poll_passes(&app.external.poll_passes, 1, 1, "the next sync pass").await;

    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "Session Sync never walks the full store list (only the seed cache read)"
    );
    assert!(
        info_calls.lock().await.is_empty(),
        "the moved session came from the event, not a session_info read: {:?}",
        info_calls.lock().await
    );
    assert!(
        app.sessions.lock().await.entry_for_session("ses_ghost").is_none(),
        "an unmapped session's move creates no mapping"
    );
    app.core
        .cached_session_list(crate::backend::types::SessionListQuery::default())
        .await
        .unwrap();
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the mapping move invalidated the cached list"
    );
}

/// Issue #1392: a hung `session_info` reconcile must not serialize N mapped
/// sessions' timeouts into one long pass (review on #1430). All reads are in
/// flight together, so the pass waits one read bound, not N.
#[tokio::test]
async fn session_sync_reconcile_bounds_hung_reads_to_one_timeout() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mock = MockBackend::new(realistic_parts());
    mock.hang_session_info_reads(usize::MAX);
    let (app, _platform) = build_app(cfg, mock).await;
    for i in 0..8 {
        let thread = format!("oc_hung_{i}");
        let session = format!("ses_hung_{i}");
        seed_entry(
            &app,
            crate::config::SessionEntry::new(
                crate::config::ThreadKey::new(thread.clone(), thread),
                &session,
                "/work",
            ),
        )
        .await;
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .insert(session, now_ms());
    }
    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    app.external
        .request_timeout_ms
        .store(100, std::sync::atomic::Ordering::Relaxed);
    let app_clone = app.clone();
    tokio::spawn(async move {
        let _ = app_clone.external.poll_loop(&app_clone.flow_handles()).await;
    });

    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        wait_for_first_poll_pass(&app.external.poll_passes, "the hung reconcile pass"),
    )
    .await
    .expect("8 hung session_info reads must share one 100ms timeout, not serialize to 800ms");
}

/// Review on #1430: a failed reconcile must retry on the next pass instead of
/// waiting out the throttle (V1/Codex have no reconnect epoch); a successful
/// retry then starts the throttle window.
#[tokio::test]
async fn session_sync_retries_a_failed_reconcile_on_the_next_pass() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_retry", "/work/retry-new");
    mock.fail_session_infos(1);
    let info_calls = mock.session_info_calls.clone();
    let list_calls = mock.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    app.external
        .location_reconcile_interval_ms
        .store(60_000, std::sync::atomic::Ordering::Relaxed);
    let key = crate::config::ThreadKey::new("oc_retry".into(), "oc_retry".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_retry", "/work/retry-old"),
    )
    .await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_retry".into(), now_ms());

    spawn_sync(&app);
    wait_for("the failed reconcile retries and applies the move", || async {
        (info_calls.lock().await.len() >= 2
            && app
                .sessions
                .lock()
                .await
                .directory_for_session("ses_retry")
                .as_deref()
                == Some("/work/retry-new"))
        .then_some(())
    })
    .await;
    let calls_after_success = info_calls.lock().await.len();
    let baseline = app
        .external
        .poll_passes
        .load(std::sync::atomic::Ordering::Relaxed);
    wait_for_poll_passes(
        &app.external.poll_passes,
        baseline,
        3,
        "passes after the successful retry",
    )
    .await;
    assert_eq!(
        info_calls.lock().await.len(),
        calls_after_success,
        "a successful retry starts the 30 s throttle"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Session Sync retries through session_info, never the full store list"
    );
}

/// Review on #1430: a hung reconcile read times out as a failure and retries
/// on the next pass without waiting out the location throttle.
#[tokio::test]
async fn session_sync_retries_a_timed_out_reconcile_on_the_next_pass() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_hang", "/work/hang-new");
    mock.hang_session_info_on_call(1);
    let info_calls = mock.session_info_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    app.external
        .location_reconcile_interval_ms
        .store(60_000, std::sync::atomic::Ordering::Relaxed);
    let key = crate::config::ThreadKey::new("oc_hang".into(), "oc_hang".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_hang", "/work/hang-old"),
    )
    .await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_hang".into(), now_ms());

    spawn_sync(&app);
    wait_for("the timed-out reconcile retries and applies the move", || async {
        (info_calls.lock().await.len() >= 2
            && app
                .sessions
                .lock()
                .await
                .directory_for_session("ses_hang")
                .as_deref()
                == Some("/work/hang-new"))
        .then_some(())
    })
    .await;
}

/// Review on #1430: a drained `session.moved` event whose mapping write fails
/// must force a reconcile even inside the active throttle window, so the move
/// is retried on the next pass rather than lost until the throttle elapses.
#[tokio::test]
async fn session_sync_retries_a_failed_event_move_inside_the_throttle() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_apply_fail", "/work/old");
    let session_directories = mock.session_directories.clone();
    let pending_moves = mock.pending_session_moves.clone();
    let list_calls = mock.list_sessions_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    app.external
        .location_reconcile_interval_ms
        .store(60_000, std::sync::atomic::Ordering::Relaxed);
    let key = crate::config::ThreadKey::new("oc_apply_fail".into(), "oc_apply_fail".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_apply_fail", "/work/old"),
    )
    .await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_apply_fail".into(), now_ms());

    spawn_sync(&app);
    wait_for("the initial reconcile completes", || async {
        (app.external
            .poll_passes
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1)
            .then_some(())
    })
    .await;
    // The first reconcile succeeded, so the 60 s throttle is active now.
    session_directories
        .lock()
        .expect("session directories lock")
        .insert("ses_apply_fail".into(), "/work/applied-new".into());
    app.sessions.lock().await.fail_writes_after(0);
    pending_moves
        .lock()
        .expect("pending moves lock")
        .push(("ses_apply_fail".into(), "/work/applied-new".into()));

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for("the failed event apply is retried by reconcile", || async {
            (app.sessions
                .lock()
                .await
                .directory_for_session("ses_apply_fail")
                .as_deref()
                == Some("/work/applied-new"))
            .then_some(())
        }),
    )
    .await
    .expect("a failed drained move must force reconcile inside the throttle window");
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "retry stays on session_info, never list_sessions"
    );
}

/// Issue #1392: after the event-stream reconnect epoch changes, the next
/// Session Sync pass reconciles every mapped session once through
/// `session_info` and applies changed directories.
#[tokio::test]
async fn session_sync_reconciles_all_mapped_sessions_when_the_stream_reconnects() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_a", "/work/a");
    mock.with_session_directory("ses_b", "/work/b");
    let session_directories = mock.session_directories.clone();
    let epoch = mock.event_stream_epoch.clone();
    let list_calls = mock.list_sessions_calls.clone();
    let info_calls = mock.session_info_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    app.external
        .location_reconcile_interval_ms
        .store(60_000, std::sync::atomic::Ordering::Relaxed);

    for (thread, session, directory) in [("oc_a", "ses_a", "/work/a"), ("oc_b", "ses_b", "/work/b")] {
        seed_entry(
            &app,
            crate::config::SessionEntry::new(
                crate::config::ThreadKey::new(thread.into(), thread.into()),
                session,
                directory,
            ),
        )
        .await;
        app.external
            .last_user_msg_epoch
            .lock()
            .await
            .insert(session.into(), now_ms());
    }

    spawn_sync(&app);
    wait_for("the initial reconcile reads both sessions", || async {
        (info_calls.lock().await.len() >= 2).then_some(())
    })
    .await;
    let baseline = app
        .external
        .poll_passes
        .load(std::sync::atomic::Ordering::Relaxed);
    info_calls.lock().await.clear();

    session_directories
        .lock()
        .expect("session directories lock")
        .insert("ses_a".into(), "/work/a-moved".into());
    epoch.store(1, std::sync::atomic::Ordering::SeqCst);

    wait_for_poll_passes(&app.external.poll_passes, baseline, 1, "the reconnect sync pass").await;
    wait_for(
        "the reconnect reconcile calls session_info once per mapped session",
        || async { (info_calls.lock().await.len() >= 2).then_some(()) },
    )
    .await;
    let mut calls = info_calls.lock().await.clone();
    calls.sort();
    assert_eq!(
        calls,
        vec!["ses_a".to_string(), "ses_b".to_string()],
        "one session_info read per mapped session on the reconnect pass"
    );
    assert_eq!(
        app.sessions
            .lock()
            .await
            .directory_for_session("ses_a")
            .as_deref(),
        Some("/work/a-moved"),
        "the changed directory applies to the mapping"
    );
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the reconnect reconcile never walks the full store list"
    );
}

/// Issue #1392: the periodic per-mapped-session `session_info` reconcile runs
/// after its throttle elapses, applies changed directories, and does not repeat
/// inside the throttle window.
#[tokio::test]
async fn session_sync_reconciles_on_the_location_throttle() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_t", "/work/t");
    let session_directories = mock.session_directories.clone();
    let list_calls = mock.list_sessions_calls.clone();
    let info_calls = mock.session_info_calls.clone();
    let (app, _platform) = build_app(cfg, mock).await;
    app.external
        .location_reconcile_interval_ms
        .store(1_000, std::sync::atomic::Ordering::Relaxed);

    let key = crate::config::ThreadKey::new("oc_t".into(), "oc_t".into());
    seed_entry(&app, crate::config::SessionEntry::new(key, "ses_t", "/work/t")).await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_t".into(), now_ms());

    spawn_sync(&app);
    wait_for("the first reconcile reads ses_t", || async {
        (info_calls.lock().await.len() == 1).then_some(())
    })
    .await;
    let first_pass = app
        .external
        .poll_passes
        .load(std::sync::atomic::Ordering::Relaxed);
    // Several faster passes stay inside the 1 s throttle: no new reads.
    wait_for_poll_passes(
        &app.external.poll_passes,
        first_pass,
        3,
        "fast passes inside throttle",
    )
    .await;
    assert_eq!(
        info_calls.lock().await.len(),
        1,
        "session_info is not re-read inside the location throttle"
    );

    session_directories
        .lock()
        .expect("session directories lock")
        .insert("ses_t".into(), "/work/t-moved".into());
    wait_for("the throttled reconcile reads ses_t again", || async {
        (info_calls.lock().await.len() >= 2
            && app
                .sessions
                .lock()
                .await
                .directory_for_session("ses_t")
                .as_deref()
                == Some("/work/t-moved"))
        .then_some(())
    })
    .await;
    assert_eq!(
        list_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the throttled reconcile never walks the full store list"
    );
}

/// #450: the follow re-points a live card captured at the pre-move directory,
/// so a card that settles after the move shows the new worktree — its 📁 name,
/// 🌲 marker and branch — instead of the turn-start checkout.
#[tokio::test]
async fn a_followed_move_repoints_the_live_card_footer() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    git_in(
        repo.path(),
        &["worktree", "add", "-b", "wt/moved", ".worktrees/moved"],
    );
    let old = crate::git::plain_path(std::fs::canonicalize(repo.path()).unwrap());
    let new = crate::git::plain_path(std::fs::canonicalize(repo.path().join(".worktrees/moved")).unwrap());

    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_moved_card", &new.to_string_lossy());
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, mock).await;

    let key = crate::config::ThreadKey::new("oc_moved".into(), "oc_moved".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_moved_card", old.to_string_lossy()),
    )
    .await;
    // The live card a Turn started before the move would carry: captured at
    // the old checkout and still tracked while the Session moves.
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_moved_card", Some("om_live")).await;
    Turn::seed_work_context(&cards, "ses_moved_card", &old.to_string_lossy()).await;
    assert_eq!(
        Turn::card_work_context(&cards, "ses_moved_card")
            .await
            .map(|(directory, branch, _, _, _)| (directory, branch)),
        Some((Some(old.to_string_lossy().to_string()), Some("main".to_string()))),
        "the card starts at the pre-move checkout"
    );
    // Baseline the watermark so the pass stays off the notify path.
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_moved_card".into(), now_ms());

    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });

    wait_for_card_work_context(&cards, "ses_moved_card", &new).await;

    let (directory, branch, worktree, _, project_name) = Turn::card_work_context(&cards, "ses_moved_card")
        .await
        .expect("the card is still tracked");
    assert_eq!(directory, Some(new.to_string_lossy().to_string()));
    assert_eq!(
        branch.as_deref(),
        Some("wt/moved"),
        "the footer shows the new checkout's branch, not the pre-move one"
    );
    assert!(worktree, "and the 🌲 marker is on");
    assert_eq!(
        project_name.as_deref(),
        Some("moved"),
        "the 📁 segment names the new checkout, not the pre-move project"
    );
}

/// #450: a move to a directory that is not a git checkout REPLACES the card's
/// git halves — the pre-move branch and 🌲 belong to a path the card no longer
/// shows, so they must not survive a follow to a plain directory.
#[tokio::test]
async fn a_followed_move_to_a_plain_directory_clears_the_old_git_state() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let old = crate::git::plain_path(std::fs::canonicalize(repo.path()).unwrap());
    // A real directory with no repository in it.
    let plain = tempfile::tempdir().unwrap();
    let new = crate::git::plain_path(std::fs::canonicalize(plain.path()).unwrap());
    assert_ne!(old, new);

    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_moved_plain", &new.to_string_lossy());
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, mock).await;

    let key = crate::config::ThreadKey::new("oc_plain".into(), "oc_plain".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_moved_plain", old.to_string_lossy()),
    )
    .await;
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_moved_plain", Some("om_plain")).await;
    Turn::seed_work_context(&cards, "ses_moved_plain", &old.to_string_lossy()).await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_moved_plain".into(), now_ms());

    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });

    wait_for_card_work_context(&cards, "ses_moved_plain", &new).await;

    let (directory, branch, worktree, _, project_name) = Turn::card_work_context(&cards, "ses_moved_plain")
        .await
        .expect("the card is still tracked");
    assert_eq!(directory, Some(new.to_string_lossy().to_string()));
    assert_eq!(
        branch, None,
        "the pre-move checkout's branch must not label a plain directory"
    );
    assert!(!worktree, "and the 🌲 marker is gone");
    assert_eq!(
        project_name,
        new.file_name().map(|name| name.to_string_lossy().into_owned()),
        "the 📁 segment names the directory the Session moved to"
    );
}

/// #450: the Session Sync can report a move to a checkout that is already gone
/// by the time the card follows (a worktree removed in between). The card still
/// moves — the store did — and drops the old checkout's branch and 🌲 rather
/// than keeping facts from a path it no longer shows.
#[tokio::test]
async fn a_followed_move_to_a_vanished_target_still_moves_the_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let repo = git_repo();
    let old = crate::git::plain_path(std::fs::canonicalize(repo.path()).unwrap());
    // The target exists in the session list but not on disk: removed between
    // that read and the follow.
    let parent = tempfile::tempdir().unwrap();
    let new = parent.path().join("already-gone");
    assert!(!new.exists());

    let mut mock = MockBackend::new(realistic_parts());
    mock.with_session_directory("ses_moved_gone", &new.to_string_lossy());
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, mock).await;

    let key = crate::config::ThreadKey::new("oc_gone".into(), "oc_gone".into());
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key, "ses_moved_gone", old.to_string_lossy()),
    )
    .await;
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_moved_gone", Some("om_gone")).await;
    Turn::seed_work_context(&cards, "ses_moved_gone", &old.to_string_lossy()).await;
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_moved_gone".into(), now_ms());

    app.external
        .poll_interval_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn({
        let app = app.clone();
        async move {
            let _ = app.external.poll_loop(&app.flow_handles()).await;
        }
    });

    wait_for_card_work_context(&cards, "ses_moved_gone", &new).await;

    let (directory, branch, worktree, _, project_name) = Turn::card_work_context(&cards, "ses_moved_gone")
        .await
        .expect("the card is still tracked");
    assert_eq!(directory, Some(new.to_string_lossy().to_string()));
    assert_eq!(
        branch, None,
        "a vanished target has no branch to show, and the old one must not survive"
    );
    assert!(!worktree, "nor the old checkout's 🌲");
    assert_eq!(project_name.as_deref(), Some("already-gone"));
}

// ---------------------------------------------------------------------------
// #568: an external follow's wait is served like a cola request's — the render
// loop yields ⏳ on live Background Tasks (never ✅), Session Sync resumes the
// completion Wake in place, and the true end settles the card.
// ---------------------------------------------------------------------------

/// The waiting read: the external message answered, then the Session idled
/// with a live background shell — the `⏳` yield's shape (ADR-0059).
fn external_waiting_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![background_shell(2_100)])
}

/// The woke read: the shell Wake retired the task and its run landed the
/// answer, with the Execution boundary after the Wake answering it.
fn external_woken_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
        assistant_text("msg_ext_resumed", 3_600, "CI 通过了。"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)])
}

/// The undecided read: a fired shell Wake whose Execution boundary has not
/// landed — `settle` keeps observing while the resumed run's content renders.
fn external_observing_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
        assistant_text("msg_ext_resumed", 3_600, "恢复中…"),
    ])
    .with_executions(vec![execution(2_500)])
    .with_wakes(vec![shell_wake(2_900)])
}

/// [`external_observing_read`] with the Wake's Execution boundary landed: the
/// read is the chain's true end.
fn external_resumed_end_read() -> SessionTranscript {
    external_observing_read().with_executions(vec![execution(2_500), execution(4_000)])
}

/// The read whose newest user message is a NEWER external one, with the old
/// chain's completion Wake already recorded — the notify path's turn.
fn external_superseding_read() -> SessionTranscript {
    SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
        user("msg_ext_new", 3_000, "新消息"),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)])
}

/// An assistant text message for the resumed work a Wake's run lands.
fn assistant_text(id: &str, created: i64, text: &str) -> TranscriptMessage {
    typed_message(id, MessageRole::Assistant, Some(created), vec![text_part(text)])
}

/// The mapped entry every test in this batch follows.
fn external_entry() -> crate::config::SessionEntry {
    crate::config::SessionEntry {
        requester_open_id: None,
        is_group: false,
        client_id: crate::config::DEFAULT_CLIENT_ID.into(),
        thread_key: crate::config::ThreadKey::new("oc_group_1".into(), "oc_group_1".into()),
        session_id: "ses_ext".into(),
        directory: "/tmp/ext".into(),
        agent: None,
        model: None,
        auto_accept: false,
        topic_anchor: None,
        topic_root: None,
        variant: None,
        origin: crate::config::ThreadOrigin::Unknown,
    }
}

/// #568: an external follow whose turn idles with a live Background Task
/// yields the waiting card (⏳ + its ledger) instead of ✅'ing. Before the fix
/// the loop stamped ✅ on the first terminal step and exited, freezing the
/// chain until the user spoke again.
#[tokio::test]
async fn external_reply_render_yields_waiting_on_a_live_background_task() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![external_waiting_read()]);
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(&app, external_entry()).await;
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(1_000),
            "om_wait",
            "跑一下 CI",
        )
        .await;

    wait_for_card_update(&platform, "the waiting card", CardUpdates::Latest, |card| {
        card_header(card).contains("等待后台任务")
    })
    .await;
    assert_eq!(
        Turn::card_state(&app.cards_handle(), "ses_ext").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the yield is not a terminal"
    );
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&card).contains("后台任务（1）"),
        "the yield carries the live task's ledger: {card}"
    );
}

/// #568: the completion Wake resumes the yielded external card IN PLACE — no
/// continuation card, no notice — and the true end settles it ✅ there.
#[tokio::test]
async fn external_waiting_chain_resumes_in_place_to_the_true_end() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![external_waiting_read()]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    spawn_sync(&app);
    // The Sync Watermark already covers the first message, so a later external
    // one reads as an External Message (a first observation is a silent
    // baseline, ADR-0017) — never racing the sync pass's own baseline.
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), 1_000);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(1_000),
            "om_wait",
            "跑一下 CI",
        )
        .await;
    wait_for_card_update(&platform, "the waiting card", CardUpdates::Latest, |card| {
        card_header(card).contains("等待后台任务")
    })
    .await;

    // The shell retires, its Wake's run lands the answer, and the read
    // settles: the waiting card resumes in place and ends ✅.
    backend
        .given_transcript_after_build("ses_ext", vec![external_woken_read()])
        .await;
    wait_for_card_update(&platform, "the true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;

    let calls = platform.calls.lock().await.clone();
    let last = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::UpdateMessage { message_id, card } => Some((message_id.clone(), card.clone())),
            _ => None,
        })
        .expect("the card was updated");
    assert_eq!(last.0, "om_wait", "the same card resumes in place");
    let text = card_text(&last.1);
    assert!(
        text.contains("CI 通过了。"),
        "the resumed run's content lands: {last:?}"
    );
    assert!(
        text.contains("🔔 shell 完成：gh run watch"),
        "the completion entry lands on the same card: {last:?}"
    );
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "an in-place resume posts no continuation card: {calls:?}"
    );
    assert!(
        !noticed(&platform).await,
        "an external chain owes no Completion Notice"
    );
}

/// #568 (the adopted follow's full acceptance): the restart-adopted follow
/// yields ⏳ on a live Background Task instead of ✅'ing, keeps observing while
/// a fired Wake's run has not landed (the 00:17 shape the bare terminal step
/// used to ✅ one poll in), and settles ✅ at the true end — Session Sync
/// serving the wait from the yield onward.
#[tokio::test]
async fn external_adopted_follow_yields_and_observes_until_the_true_end() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // Phase 1: the run idles with a live background shell — the adopted follow
    // must yield ⏳ on this, never ✅.
    let live = SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![background_shell(2_100)]);
    // Phase 2: the shell retires (its Wake) but the resumed run's content has
    // no Execution boundary after the Wake yet: the settlement is undecided
    // and the card must keep observing, not ✅.
    let pending = external_observing_read();
    // Phase 3: the boundary lands; the read settles the true end.
    let closed = external_resumed_end_read();
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![live]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    spawn_sync(&app);

    // The successor card an adoption arms, and the follow the reap spawns on
    // it — the anchor turn is already complete by the time the follow starts.
    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "om_adopted",
        &anchor(1_000),
        "sub",
        "/tmp/ext",
        None,
        None,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    app.external
        .start_adopted_follow(
            &app.flow_handles(),
            "ses_ext",
            &AdoptedFollow {
                card_message_id: "om_adopted".into(),
                anchor: anchor(1_000),
            },
        )
        .await;

    // Phase 1: the wait yields in place, ledger included — never ✅.
    wait_for_card_update(&platform, "the waiting card", CardUpdates::Latest, |card| {
        card_header(card).contains("等待后台任务")
    })
    .await;
    let yielded = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&yielded).contains("后台任务（1）"),
        "the adopted yield carries the ledger: {yielded}"
    );

    // Phase 2: the Wake fired but its run has not landed; the card keeps
    // observing and renders what arrives.
    backend
        .given_transcript_after_build("ses_ext", vec![pending])
        .await;
    wait_for_card_update(&platform, "the resumed content", CardUpdates::Any, |card| {
        card_text(card).contains("恢复中")
    })
    .await;
    let early = platform.updated_cards().await;
    assert!(
        !early.iter().any(|card| card_header(card).contains("✅")),
        "no ✅ before the pending Wake's run lands: {early:?}"
    );

    // Phase 3: the boundary lands; the read now settles the true end.
    backend
        .given_transcript_after_build("ses_ext", vec![closed])
        .await;
    wait_for_card_update(&platform, "the true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;
}

/// #568: a settled failure ends the external card ❌ through the same settle
/// mapping — and the promptless card offers no dead Retry.
#[tokio::test]
async fn external_failed_run_ends_error_not_done() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut failed = finished("msg_ext_assist", 2_000, FinishReason::Error);
    failed.error = Some("provider 503".into());
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript(
        "ses_ext",
        vec![
            SessionTranscript::new(vec![user("msg_user_1000", 1_000, "跑一下 CI"), failed])
                .with_executions(vec![execution(2_500)]),
        ],
    );
    let (app, platform) = build_app(cfg, mock).await;
    seed_entry(&app, external_entry()).await;
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(1_000),
            "om_fail",
            "跑一下 CI",
        )
        .await;

    wait_for_card_update(&platform, "the error card", CardUpdates::Latest, |card| {
        card_header(card).contains("出错")
    })
    .await;
    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&card).contains("provider 503"),
        "the server's failure line lands: {card}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "a promptless external Error offers no dead Continue: {card}"
    );
}

/// #568's gate boundary: once a NEWER external message arrives, the waiting
/// card is the notify path's to supersede — the widened Wake step must not
/// resume it under the new message (the #408 exclusion, ownership-scoped).
#[tokio::test]
async fn a_newer_external_message_supersedes_a_waiting_card_without_a_wake_race() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![external_waiting_read()]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    spawn_sync(&app);
    // The Sync Watermark already covers the first message, so a later external
    // one reads as an External Message (a first observation is a silent
    // baseline, ADR-0017) — never racing the sync pass's own baseline.
    app.external
        .last_user_msg_epoch
        .lock()
        .await
        .insert("ses_ext".into(), 1_000);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(1_000),
            "om_wait",
            "跑一下 CI",
        )
        .await;
    wait_for_card_update(&platform, "the waiting card", CardUpdates::Latest, |card| {
        card_header(card).contains("等待后台任务")
    })
    .await;

    // The user posts a new external message while the task waits, and the old
    // chain's completion Wake is already in the same read.
    backend
        .given_transcript_after_build("ses_ext", vec![external_superseding_read()])
        .await;
    wait_for_any_card(&platform, "新消息").await;

    // The old card was superseded, never wake-resumed: no completion entry
    // may land on it (the notify path's collect owns its ending).
    let resumed_old = platform.calls.lock().await.iter().any(|call| {
        matches!(call, PlatformCall::UpdateMessage { message_id, card }
            if message_id == "om_wait" && card_text(card).contains("🔔 shell 完成"))
    });
    assert!(!resumed_old, "a superseded waiting card must not be wake-resumed");
}

/// #568: the quiet true end (the task retires and nothing renders) settles the
/// yielded external card through the refresh path — and owes no Completion
/// Notice there either (the card carries no Turn clock).
#[tokio::test]
async fn external_quiet_true_end_sends_no_notice() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // The task retires with no new content: the read is the chain's true end.
    let quiet_end = SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
    ])
    .with_executions(vec![execution(2_500), execution(4_000)])
    .with_wakes(vec![shell_wake(2_900)]);
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![external_waiting_read()]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    spawn_sync(&app);

    app.external
        .start_reply_render(
            &app.flow_handles(),
            "ses_ext",
            &anchor(1_000),
            "om_wait",
            "跑一下 CI",
        )
        .await;
    wait_for_card_update(&platform, "the waiting card", CardUpdates::Latest, |card| {
        card_header(card).contains("等待后台任务")
    })
    .await;

    backend
        .given_transcript_after_build("ses_ext", vec![quiet_end])
        .await;
    wait_for_card_update(&platform, "the quiet true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;

    let card = platform.updated_cards().await.last().cloned().unwrap();
    assert!(
        card_text(&card).contains("🔔 shell 完成：gh run watch"),
        "the completion entry stays on the card the task lived on: {card}"
    );
    assert!(
        continuation_sends(&platform).await.is_empty(),
        "a quiet true end owes no continuation"
    );
    assert!(
        !noticed(&platform).await,
        "an external chain owes no Completion Notice: {:?}",
        platform.calls.lock().await
    );
}

/// #568's no-progress boundary: while the settlement is undecided (a fired
/// Wake's Execution boundary is still owed), the render idle bound must not
/// end the card — the wait has no time bound (ADR-0059) — so a quiet resumed
/// run past the bound still reaches its true ending instead of a premature ✅.
#[tokio::test]
async fn external_undecided_settlement_survives_the_idle_bound() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let observing = external_observing_read();
    let closed = external_resumed_end_read();
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![observing]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(150, std::sync::atomic::Ordering::Relaxed);

    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "om_adopted",
        &anchor(1_000),
        "sub",
        "/tmp/ext",
        None,
        None,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    app.external
        .start_adopted_follow(
            &app.flow_handles(),
            "ses_ext",
            &AdoptedFollow {
                card_message_id: "om_adopted".into(),
                anchor: anchor(1_000),
            },
        )
        .await;

    // The resumed content renders; then the read stays identical well past the
    // (injected) idle bound — the undecided settlement must keep the card open.
    wait_for_card_update(&platform, "the resumed content", CardUpdates::Any, |card| {
        card_text(card).contains("恢复中")
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let held = platform.updated_cards().await;
    assert!(
        !held.iter().any(|card| card_header(card).contains("✅")),
        "an undecided settlement must survive the idle bound: {held:?}"
    );

    // The boundary lands; the loop still owned the card and settles the true end.
    backend
        .given_transcript_after_build("ses_ext", vec![closed])
        .await;
    wait_for_card_update(&platform, "the true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;
}

/// #568: the undecided exemption survives FAILED reads too — a read that goes
/// bad while a fired Wake's boundary is still owed must not become the blind
/// spot through which the no-progress bound stamps ✅.
#[tokio::test]
async fn external_undecided_settlement_survives_failed_reads() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let observing = external_observing_read();
    let closed = external_resumed_end_read();
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![observing]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(150, std::sync::atomic::Ordering::Relaxed);

    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "om_adopted",
        &anchor(1_000),
        "sub",
        "/tmp/ext",
        None,
        None,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    app.external
        .start_adopted_follow(
            &app.flow_handles(),
            "ses_ext",
            &AdoptedFollow {
                card_message_id: "om_adopted".into(),
                anchor: anchor(1_000),
            },
        )
        .await;

    // The resumed content renders, leaving the settlement undecided; then every
    // read fails for well past the (injected) idle bound.
    wait_for_card_update(&platform, "the resumed content", CardUpdates::Any, |card| {
        card_text(card).contains("恢复中")
    })
    .await;
    backend.fail_transcript_for("ses_ext").await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let held = platform.updated_cards().await;
    assert!(
        !held.iter().any(|card| card_header(card).contains("✅")),
        "a failed read must not end an undecided settlement: {held:?}"
    );

    // The reads heal and the boundary lands: the loop still owns the card and
    // settles the true end.
    backend.heal_transcript("ses_ext").await;
    backend
        .given_transcript_after_build("ses_ext", vec![closed])
        .await;
    wait_for_card_update(&platform, "the true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;
}

/// #568: the same exemption through a TIMED-OUT read — a hung transcript past
/// its bound is `None`, not an `Err`, and it must not become the blind spot
/// through which the no-progress bound stamps ✅ either.
#[tokio::test]
async fn external_undecided_settlement_survives_timed_out_reads() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let observing = external_observing_read();
    let closed = external_resumed_end_read();
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![observing]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_entry(&app, external_entry()).await;
    app.external
        .render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.external
        .render_idle_timeout_ms
        .store(150, std::sync::atomic::Ordering::Relaxed);
    // The transcript read and the render pass share this bound: small enough
    // for the hung read to time out inside the test, loose enough that a
    // render pass on a loaded runner still lands.
    app.external
        .request_timeout_ms
        .store(100, std::sync::atomic::Ordering::Relaxed);

    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "om_adopted",
        &anchor(1_000),
        "sub",
        "/tmp/ext",
        None,
        None,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    app.external
        .start_adopted_follow(
            &app.flow_handles(),
            "ses_ext",
            &AdoptedFollow {
                card_message_id: "om_adopted".into(),
                anchor: anchor(1_000),
            },
        )
        .await;

    // The resumed content renders; then every read hangs past its bound for
    // well past the (injected) idle bound.
    wait_for_card_update(&platform, "the resumed content", CardUpdates::Any, |card| {
        card_text(card).contains("恢复中")
    })
    .await;
    backend.hang_transcript_for("ses_ext").await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let held = platform.updated_cards().await;
    assert!(
        !held.iter().any(|card| card_header(card).contains("✅")),
        "a timed-out read must not end an undecided settlement: {held:?}"
    );

    // The read recovers and the boundary lands: the true end settles.
    backend.release_transcript_for("ses_ext").await;
    backend
        .given_transcript_after_build("ses_ext", vec![closed])
        .await;
    wait_for_card_update(&platform, "the true end", CardUpdates::Latest, |card| {
        card_header(card).contains("✅")
    })
    .await;
}

/// Wait until the session's card names `expected` as its work context.
async fn wait_for_card_work_context(
    cards: &crate::bridge::handles::CardsHandle,
    session_id: &str,
    expected: &std::path::Path,
) {
    wait_for(&format!("the card's work context names {expected:?}"), || async {
        (Turn::card_work_context(cards, session_id)
            .await
            .and_then(|(directory, _, _, _, _)| directory)
            .as_deref()
            == Some(expected.to_string_lossy().as_ref()))
        .then_some(())
    })
    .await;
}

/// #1086 / ADR-0113: a user message the adapter cannot steer (no live run)
/// asks the out-of-turn renderer that owns the guard to YIELD. The loop stops
/// before its next write, releases its lease, and the waiting message starts
/// the Turn that submits it — exactly once, with no "not submitted" notice and
/// no second writer.
#[tokio::test]
async fn a_waiting_message_retires_the_adopted_follow_and_is_submitted() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // A live run with a background shell: the adopted follow stays in its
    // window (⏳) and holds the guard.
    let live = SessionTranscript::new(vec![
        user("msg_user_1000", 1_000, "跑一下 CI"),
        finished("msg_ext_assist", 2_000, FinishReason::Stop),
    ])
    .with_executions(vec![execution(2_500)])
    .with_background_tasks(vec![background_shell(2_100)]);
    let mut mock = MockBackend::new(realistic_parts());
    mock.given_transcript("ses_ext", vec![live]);
    // The message's merge-only steer is refused: the adapter sees no run it
    // can steer into, which is what justifies asking the renderer to yield.
    mock.refuse_steer_no_live_run_once();
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_session(&app, "ses_ext", &fixture_dir("ext")).await;
    app.external
        .render_poll_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    app.turn_render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);

    Turn::arm_external_render(
        &app.cards_handle(),
        "ses_ext",
        "om_adopted",
        &anchor(1_000),
        "sub",
        "/tmp/ext",
        None,
        None,
        crate::backend::AgentCapabilities::full(),
    )
    .await;
    app.external
        .start_adopted_follow(
            &app.flow_handles(),
            "ses_ext",
            &AdoptedFollow {
                card_message_id: "om_adopted".into(),
                anchor: anchor(1_000),
            },
        )
        .await;
    // The renderer owns the guard.
    wait_for("the adopted follow's guard", || async {
        app.inflight.lock().await.contains("ses_ext").then_some(())
    })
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

    assert_eq!(
        backend.prompt_calls.lock().await.clone(),
        vec!["补充一下".to_string()],
        "the message is submitted exactly once, by the Turn the yield unblocked"
    );
    assert!(
        !platform
            .texts()
            .await
            .iter()
            .any(|t| t.contains("这条消息未被提交")),
        "the yielding message is never reported unsubmitted: {:?}",
        platform.calls.lock().await
    );
    assert!(
        platform.calls.lock().await.iter().any(|c| matches!(
            c,
            PlatformCall::ReplyCard { reply_to, .. } if reply_to == "msg_sup"
        )),
        "the Turn's own card answers the message: {:?}",
        platform.calls.lock().await
    );
}
