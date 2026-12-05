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
    let (app, platform) = build_app(cfg, restartable_backend(RestartOutcome::Restarted)).await;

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
        ack.to_string().contains("已无进行中的回合，正在重启…"),
        "the recount says it is idle now: {ack}"
    );

    // The restart itself is spawned (the service wait can exceed the ack
    // budget); drive the same body directly and prove the outcome lands on the
    // clicked card.
    crate::bridge::restart::perform(
        &app.flow_handles(),
        crate::config::ClientKind::Opencode,
        "om_confirm",
    )
    .await;
    let patched = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_confirm" => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("the outcome is patched onto the clicked card");
    assert!(
        patched.to_string().contains("已重启 OpenCode 服务器"),
        "{patched}"
    );
}
