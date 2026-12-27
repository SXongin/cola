//! `/restart-runtime` (ADR-0128): the plan decides the reply before anything
//! asks for a confirmation, a busy cola gets one card, and the card's two
//! buttons close or run it.

use crate::backend::{RestartOutcome, RestartPlan};
use crate::bridge::test_support::*;
use crate::config::{ConversationKind, ThreadKey};

/// A backend whose runtime cola owns, and which claims the restart succeeded.
fn restartable_backend(outcome: RestartOutcome) -> MockBackend {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(RestartPlan::Restartable, outcome);
    backend
}

fn key() -> ThreadKey {
    ThreadKey::new("chat_1".into(), "chat_1".into())
}

/// The one card a command posted, if any.
async fn posted_card(platform: &RecordingPlatform) -> Option<serde_json::Value> {
    platform.calls.lock().await.iter().find_map(|call| match call {
        PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
        _ => None,
    })
}

/// The text replies a command posted, in order.
async fn replied_texts(platform: &RecordingPlatform) -> Vec<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_idle_owned_runtime_restarts_and_reports_the_outcome() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    assert_eq!(
        replied_texts(&platform).await,
        vec!["♻️ 已重启 OpenCode 服务器。".to_string()]
    );
    assert!(
        posted_card(&platform).await.is_none(),
        "an idle restart never asks for confirmation"
    );
}

#[tokio::test]
async fn a_busy_restartable_runtime_asks_first_on_one_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    app.inflight.lock().await.insert("ses_busy".to_string());

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    let card = posted_card(&platform).await.expect("the busy restart asks first");
    let text = card.to_string();
    assert!(text.contains("将中断 1 个正在进行的回合"), "{text}");
    assert!(text.contains("cola 看不到它们"), "{text}");
    assert!(
        text.contains("restart_runtime") && text.contains("cancel"),
        "{text}"
    );
    assert!(
        replied_texts(&platform).await.is_empty(),
        "the command answers with the card, not a text reply"
    );
}

#[tokio::test]
async fn a_runtime_another_tool_owns_is_reported_without_a_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(RestartPlan::NotOwned, RestartOutcome::NotOwned);
    let (app, platform) = build_app(cfg, backend).await;
    app.inflight.lock().await.insert("ses_busy".to_string());

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    let texts = replied_texts(&platform).await;
    assert!(texts.iter().any(|t| t.contains("由其他程序启动")), "{texts:?}");
    assert!(
        posted_card(&platform).await.is_none(),
        "a runtime cola does not own never reaches a confirmation"
    );
}

#[tokio::test]
async fn no_runtime_points_at_the_start_policy_and_starts_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(
        RestartPlan::NoServer { may_start: true },
        RestartOutcome::NoServer,
    );
    let attached = backend.ensure_attached_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    let texts = replied_texts(&platform).await;
    assert!(
        texts.iter().any(|t| t.contains("下一条消息会在需要时启动一个")),
        "{texts:?}"
    );
    assert_eq!(
        attached.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the command never spawns a runtime"
    );
}

#[tokio::test]
async fn no_runtime_with_a_never_policy_says_cola_will_not_start_one() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(
        RestartPlan::NoServer { may_start: false },
        RestartOutcome::NoServer,
    );
    let (app, platform) = build_app(cfg, backend).await;

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    let texts = replied_texts(&platform).await;
    assert!(
        texts.iter().any(|t| t.contains("start_server = \"never\"")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn a_replayed_confirm_does_not_start_a_second_restart() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;

    let click = || {
        serde_json::json!({
            "action": "restart_runtime",
            "op": "confirm",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        })
    };
    let first = app
        .host_action_on_message(click(), "om_confirm")
        .await
        .expect("the first confirm is answered");
    assert!(!first.card.expect("ack card").to_string().contains("已经在重启"));

    let second = app
        .host_action_on_message(click(), "om_confirm")
        .await
        .expect("the replay is answered");
    let card = second.card.expect("the replay acks");
    assert!(
        card.to_string().contains("已经在重启 runtime 了"),
        "the claim refuses a second restart: {card}"
    );

    // A cancel racing the running restart must not claim to have stopped it.
    let cancel = app
        .host_action_on_message(
            serde_json::json!({
                "action": "restart_runtime",
                "op": "cancel",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
            }),
            "om_confirm",
        )
        .await
        .expect("the cancel is answered");
    let card = cancel.card.expect("the cancel acks");
    assert!(
        card.to_string().contains("已经在重启 runtime 了"),
        "a late cancel loses the claim: {card}"
    );
}

#[tokio::test]
async fn the_confirmation_cancel_closes_the_card_without_restarting() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;

    let result = app
        .host_action_on_message(
            serde_json::json!({
                "action": "restart_runtime",
                "op": "cancel",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
            }),
            "om_confirm",
        )
        .await
        .expect("the cancel is answered");

    let card = result.card.expect("cancel replaces the card");
    assert!(card.to_string().contains("已取消重启。"), "{card}");
}

#[tokio::test]
async fn the_confirmation_confirm_acks_the_recount_and_patches_the_outcome() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = restartable_backend(RestartOutcome::Restarted);
    let restart_calls = backend.restart_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    let result = app
        .host_action_on_message(
            serde_json::json!({
                "action": "restart_runtime",
                "op": "confirm",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
            }),
            "om_confirm",
        )
        .await
        .expect("the confirm is answered");

    let ack = result.card.expect("confirm acks with the progress card");
    assert!(
        ack.to_string().contains("正在重启 runtime…"),
        "the click acks without waiting for the claim: {ack}"
    );

    // The click spawns the restart; wait for it to reach the backend. Without
    // this the ack assertion alone would pass even if the spawn were dropped.
    for _ in 0..100 {
        if restart_calls.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "the confirm click executes the restart"
    );

    // The click spawns the restart and, after the ack budget, PATCHes the very
    // card that was clicked. Wait for the real PATCH: this fails if the spawn
    // is dropped, if it targets another message, or if it skips the wait.
    let mut patches = Vec::new();
    for _ in 0..200 {
        patches = platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "om_confirm" => {
                    Some(card.to_string())
                }
                _ => None,
            })
            .collect();
        if patches.iter().any(|text| text.contains("已重启 OpenCode 服务器")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        patches.iter().any(|text| text.contains("已重启 OpenCode 服务器")),
        "the spawned restart patches the clicked card: {patches:?}"
    );
}

/// ADR-0128's admission guarantee: while the claim is held nothing is
/// submitted, and the user is told to re-send rather than losing the message to
/// a restart.
#[tokio::test]
async fn a_prompt_during_the_restart_is_refused_without_submitting() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    let claim = crate::bridge::restart::RestartClaim::take(&app.flow_handles())
        .await
        .expect("nothing else holds the claim");

    app.handle_message(incoming(
        "msg_prompt".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hello".into(),
        None,
    ))
    .await;

    let texts = replied_texts(&platform).await;
    assert!(
        texts.iter().any(|t| t.contains("正在重启 runtime，请稍后再发")),
        "{texts:?}"
    );
    assert!(
        app.inflight.lock().await.is_empty(),
        "the refused prompt claimed no in-flight guard"
    );
    drop(claim);
}

/// `/restart-runtime`'s claim does not freeze pending declarations: only a
/// Client switch clears Pending Sessions and freezes new declarations, so
/// `/new` keeps working during a runtime restart.
#[tokio::test]
async fn a_restart_runtime_claim_does_not_freeze_pending_declarations() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    let claim = crate::bridge::restart::RestartClaim::take(&app.flow_handles())
        .await
        .expect("nothing else holds the claim");
    assert!(
        !app.flow_handles()
            .waits
            .declarations_frozen
            .load(std::sync::atomic::Ordering::SeqCst),
        "a runtime restart leaves declarations unfrozen"
    );

    send_command_in(
        &app,
        "/new",
        key(),
        "msg_new_runtime_restart",
        ConversationKind::P2p,
    )
    .await;

    let texts = replied_texts(&platform).await;
    assert!(
        texts.iter().any(|text| text.contains("下一条消息将创建会话")),
        "the pending declaration succeeded during the runtime restart: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("暂不能声明新的待建会话")),
        "the runtime restart does not freeze pending declarations: {texts:?}"
    );
    assert!(
        app.sessions.lock().await.pending_for(&key()).is_some(),
        "the pending was persisted"
    );
    drop(claim);
}

/// ADR-0128: a cancelled confirmation is remembered by card id, so a replayed
/// confirm callback from that card cannot start the restart the user declined.
#[tokio::test]
async fn a_confirm_after_a_cancel_does_not_restart() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = restartable_backend(RestartOutcome::Restarted);
    let restart_calls = backend.restart_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    let click = |op: &str| {
        serde_json::json!({
            "action": "restart_runtime",
            "op": op,
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        })
    };
    let cancel = app
        .host_action_on_message(click("cancel"), "om_cancelled")
        .await
        .expect("the cancel is answered");
    assert!(
        cancel
            .card
            .expect("cancel replaces the card")
            .to_string()
            .contains("已取消重启。")
    );

    let replay = app
        .host_action_on_message(click("confirm"), "om_cancelled")
        .await
        .expect("the replayed confirm is answered");
    assert!(
        replay
            .card
            .expect("the replay acks")
            .to_string()
            .contains("已取消重启。"),
        "the cancelled card stays cancelled"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a cancelled confirmation never starts a restart"
    );
}

/// ADR-0128: a pending request that renders on its own standalone card is
/// counted too — the restart kills it just the same, and it has no inline
/// block on a live card.
#[tokio::test]
async fn the_confirmation_counts_a_standalone_request() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    app.flow_handles()
        .requests
        .permission
        .sent_cards
        .lock()
        .await
        .insert(
            "req_perm".into(),
            crate::bridge::request::flow::SentCard {
                message_id: "om_perm".into(),
                summary: "run `cargo test`".into(),
                directory: "/tmp/aa".into(),
                session_id: "ses_1".into(),
                session_title: String::new(),
            },
        );

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;

    let card = posted_card(&platform)
        .await
        .expect("the pending request asks first");
    assert!(
        card.to_string().contains("1 个待回答请求"),
        "the standalone request is counted: {card}"
    );
}

/// ADR-0128: the card's decision outlives the restart. A replayed confirm that
/// arrives after the restart finished — but before its outcome replaced the
/// buttons — must not start a second one.
#[tokio::test]
async fn a_replay_after_the_restart_finished_starts_nothing() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = restartable_backend(RestartOutcome::Restarted);
    let restart_calls = backend.restart_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    let confirm = || {
        serde_json::json!({
            "action": "restart_runtime",
            "op": "confirm",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        })
    };
    app.host_action_on_message(confirm(), "om_card")
        .await
        .expect("the first confirm is answered");
    for _ in 0..100 {
        if restart_calls.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first click restarted once"
    );

    let replay = app
        .host_action_on_message(confirm(), "om_card")
        .await
        .expect("the replay is answered");
    // Either the restart is still running (progress) or its outcome already
    // landed (the stored result) — both are terminal, and neither starts a
    // second restart.
    let replay_card = replay.card.expect("the replay acks").to_string();
    assert!(
        replay_card.contains("已经在重启 runtime 了") || replay_card.contains("已重启 OpenCode"),
        "the decided card stays terminal: {replay_card}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the replay starts nothing"
    );
}

/// ADR-0128: a card whose confirm lost the global claim (another card's restart
/// is running) is closed too, so its own redelivery cannot start a restart once
/// that claim is free.
#[tokio::test]
async fn a_card_that_lost_the_claim_stays_closed() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = restartable_backend(RestartOutcome::Restarted);
    let restart_calls = backend.restart_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let claim = crate::bridge::restart::RestartClaim::take(&app.flow_handles())
        .await
        .expect("the test holds the claim");

    let click = || {
        serde_json::json!({
            "action": "restart_runtime",
            "op": "confirm",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        })
    };
    let lost = app
        .host_action_on_message(click(), "om_second")
        .await
        .expect("the losing confirm is answered");
    assert!(
        lost.card
            .expect("the losing card acks")
            .to_string()
            .contains("已经在重启 runtime 了"),
        "a second card stands down instead of queuing behind the running restart"
    );
    drop(claim);

    let replay = app
        .host_action_on_message(click(), "om_second")
        .await
        .expect("the replay is answered");
    assert!(
        replay
            .card
            .expect("the replay acks")
            .to_string()
            .contains("已经在重启 runtime 了"),
        "the closed card stays closed after the claim is free"
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the lost card never starts a restart"
    );
}

/// ADR-0128's submission gate: the claim takes the write guard, so it cannot
/// begin while a prompt is still submitting — that submission finishes first,
/// and only then does the flag that refuses the next one get set.
#[tokio::test]
async fn the_claim_waits_for_an_in_flight_submission() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    let flow = app.flow_handles();
    let gate = std::sync::Arc::clone(&flow.waits.submission_gate);
    let submitting = gate.read().await;

    let claiming =
        tokio::spawn(async move { crate::bridge::restart::RestartClaim::take(&flow).await.is_some() });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !claiming.is_finished(),
        "the claim waits for the in-flight submission"
    );
    drop(submitting);
    assert!(
        claiming.await.expect("the claim task joins"),
        "the claim is granted once the submission ends"
    );
}

/// ADR-0128: the Unreceived card's 重新发起 is a runtime write (interrupt +
/// resume), so it is refused while a restart holds the claim instead of running
/// work the restart would kill.
#[tokio::test]
async fn the_unreceived_resume_click_is_refused_during_a_restart() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    let claim = crate::bridge::restart::RestartClaim::take(&app.flow_handles())
        .await
        .expect("the test holds the claim");

    let result = app
        .host_action_on_message(
            serde_json::json!({
                "action": "resume",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
            }),
            "om_resume",
        )
        .await
        .expect("the resume click is answered");

    assert!(
        result.toast.unwrap_or_default().contains("正在重启 runtime"),
        "the click is refused with a toast"
    );
    drop(claim);
}

/// Issue #965's acceptance: the confirmation is a snapshot. If the work it
/// counted finished while the card waited, the click recounts and says so
/// before the restart's outcome.
#[tokio::test]
async fn the_click_recounts_a_world_that_went_idle() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    app.inflight.lock().await.insert("ses_busy".to_string());

    send_command_in(
        &app,
        "/restart-runtime",
        key(),
        "msg_restart",
        ConversationKind::P2p,
    )
    .await;
    assert!(
        posted_card(&platform).await.is_some(),
        "a busy runtime asks first"
    );
    // The work finishes while the confirmation card is waiting.
    app.inflight.lock().await.clear();

    app.host_action_on_message(
        serde_json::json!({
            "action": "restart_runtime",
            "op": "confirm",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }),
        "om_confirm",
    )
    .await
    .expect("the confirm is answered");

    let mut seen = Vec::new();
    for _ in 0..200 {
        seen = platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "om_confirm" => {
                    Some(card.to_string())
                }
                _ => None,
            })
            .collect();
        if seen.iter().any(|text| text.contains("已重启 OpenCode 服务器")) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        seen.iter().any(|text| text.contains("已无进行中的回合")),
        "the click recounts the snapshot: {seen:?}"
    );
    assert!(
        seen.iter().any(|text| text.contains("已重启 OpenCode 服务器")),
        "the restart still runs: {seen:?}"
    );
}

/// ADR-0128: when the claim's gate wait gives up on a stalled transport, the
/// submission it left behind is still counted — the flag is set before the
/// wait, and a submission counts itself before it reads the flag.
#[tokio::test]
async fn a_claim_that_timed_out_counts_the_submission_it_left() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;
    let flow = app.flow_handles();
    let gate = std::sync::Arc::clone(&flow.waits.submission_gate);
    let submitting = gate.read().await;
    let slot = crate::bridge::restart::SubmissionSlot::new(&flow.waits);

    let claim =
        crate::bridge::restart::RestartClaim::take_within(&flow, std::time::Duration::from_millis(20))
            .await
            .expect("the claim still proceeds after the bound");
    assert!(claim.unsettled(), "the claim knows it left a submission behind");
    let interruption = crate::bridge::restart::count(&flow).await;
    assert_eq!(
        interruption.submitting, 1,
        "the in-flight submission is counted, so the restart asks first"
    );

    drop(slot);
    drop(submitting);
    drop(claim);
}

/// ADR-0128: a replayed confirm that arrives after the outcome PATCH landed is
/// acknowledged with the SAME result, not a progress card that would overwrite
/// it.
#[tokio::test]
async fn a_replay_after_the_outcome_landed_keeps_the_result() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = restartable_backend(RestartOutcome::Restarted);
    let restart_calls = backend.restart_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;

    let confirm = || {
        serde_json::json!({
            "action": "restart_runtime",
            "op": "confirm",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        })
    };
    app.host_action_on_message(confirm(), "om_done")
        .await
        .expect("the first confirm is answered");
    // Wait until the outcome has landed (the restart runs, then the card is
    // written after the ack budget).
    for _ in 0..250 {
        if app
            .restart_cards
            .lock()
            .unwrap()
            .get("om_done")
            .is_some_and(|record| record.decided == crate::bridge::restart::Decided::Done)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let replay = app
        .host_action_on_message(confirm(), "om_done")
        .await
        .expect("the replay is answered");
    let card = replay.card.expect("the replay acks").to_string();
    assert!(
        card.contains("已重启 OpenCode 服务器"),
        "the replay acks with the landed result, not a progress card: {card}"
    );
    assert_eq!(
        restart_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the replay starts nothing"
    );
}
