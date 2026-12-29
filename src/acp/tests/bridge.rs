//! Bridge/card tests for ACP Turns with the real adapter and fake agent
//! (#1590): streamed text/reasoning, cancelled stop reason and `/stop`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::acp::client::{AcpClient, AcpTimeouts};
use crate::backend::types::{CreateSessionInput, Location};
use crate::backend::{Backend, RestartOutcome, ServerLifecycle};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    RecordingPlatform, card_header, card_text, final_card, incoming, seed_session, send_command, test_config,
};
use crate::bridge::tests::drain::{wait_for_card_header, wait_for_card_text};
use crate::feishu::card::CardState;
use crate::state::StateLayout;

use super::agent::{FakeAcpAgent, config_with_args, update};

struct AcpBridgeFixture {
    fake: FakeAcpAgent,
    client: Arc<AcpClient>,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    session_id: String,
}

async fn acp_bridge_app(args: &[String]) -> AcpBridgeFixture {
    acp_bridge_app_with_timeouts(args, AcpTimeouts::default()).await
}

async fn acp_bridge_app_with_timeouts(args: &[String], timeouts: AcpTimeouts) -> AcpBridgeFixture {
    acp_bridge_app_in_project(args, timeouts, "project").await
}

async fn acp_bridge_app_in_project(
    args: &[String],
    timeouts: AcpTimeouts,
    project_name: &str,
) -> AcpBridgeFixture {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join(project_name);
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let client = Arc::new(AcpClient::new(config_with_args(&fake, args)).with_timeouts(timeouts));
    let session = client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: project.clone(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
        })
        .await
        .expect("ACP session/new");
    let session_id = session.id;
    let cfg = test_config(&fake.dir().join("sessions.json"));
    let layout = StateLayout::from_config(&cfg);
    let platform = Arc::new(RecordingPlatform::new());
    let platform_dyn: Arc<dyn crate::feishu::Platform> = Arc::clone(&platform) as _;
    let app = Arc::new(
        App::with_layout(
            cfg,
            layout,
            fake.dir().join("cola.toml"),
            Arc::clone(&client) as Arc<dyn Backend>,
            platform_dyn,
        )
        .expect("ACP bridge app"),
    );
    app.turn_render_poll_ms
        .store(5, std::sync::atomic::Ordering::Relaxed);
    app.turn_follow_grace_ms
        .store(2_000, std::sync::atomic::Ordering::Relaxed);
    app.turn_follow_read_timeout_ms
        .store(500, std::sync::atomic::Ordering::Relaxed);
    app.runtime_reconcile
        .interval_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    app.completion_notice_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    seed_session(&app, &session_id, &project).await;
    AcpBridgeFixture {
        fake,
        client,
        app,
        platform,
        session_id,
    }
}

#[tokio::test]
async fn turn_card_streams_acp_text_and_reasoning_to_done() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "ACP 思考" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "ACP " }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "答案" }
        })),
    ];
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "你好".into(),
            None,
        ))
        .await;

    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "✅ 完成");
    let body = card_text(&card);
    assert!(body.contains("💭 推理过程"), "reasoning panel missing: {body}");
    assert!(body.contains("ACP 思考"), "reasoning text missing: {body}");
    assert!(body.contains("ACP 答案"), "streamed text missing: {body}");
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Done)
    );
    assert_eq!(
        fixture.fake.starts().len(),
        1,
        "the whole Turn runs on the client's one agent process"
    );
}

#[tokio::test]
async fn cancelled_stop_reason_renders_interrupted_not_error() {
    let args = vec![
        "--prompt-stop-reason".to_string(),
        "cancelled".to_string(),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "做到一半" }
        })),
    ];
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "跑一下".into(),
            None,
        ))
        .await;

    wait_for_card_header(&fixture.platform, "已中断").await;
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "⏸ 已中断");
    let body = card_text(&card);
    assert!(body.contains("做到一半"), "partial content stays: {body}");
    assert!(!body.contains("❌"), "cancelled is not an error: {body}");
    assert!(!body.contains("**错误**"), "no failure line: {body}");
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Interrupted)
    );
}

#[tokio::test]
async fn slash_stop_sends_session_cancel_and_renders_stopped_card() {
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "停止前的思考" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "流式回答" }
        })),
    ];
    let fixture = acp_bridge_app(&args).await;
    let app_for_turn = Arc::clone(&fixture.app);
    let message = incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "慢慢回答".into(),
        None,
    );
    let turn = tokio::spawn(async move { app_for_turn.handle_message(message).await });
    fixture.fake.wait_for_requests("session/prompt", 1).await;
    wait_for_card_text(&fixture.platform, "流式回答").await;

    send_command(&fixture.app, "/stop", "msg_stop").await;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the stopped turn finishes")
        .expect("the prompt task completes");

    let cancels: Vec<_> = fixture
        .fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(cancels.len(), 1, "one session/cancel notification");
    assert_eq!(cancels[0]["params"]["sessionId"], json!(fixture.session_id));
    assert!(cancels[0].get("id").is_none(), "cancel is a notification");
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Stopped)
    );
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "⏹ 已停止");
    let body = card_text(&card);
    assert!(body.contains("流式回答"), "streamed content stays: {body}");
    assert!(body.contains("停止前的思考"), "streamed reasoning stays: {body}");
}

#[tokio::test]
async fn agent_error_response_surfaces_as_turn_failure_card() {
    let args = vec![
        "--fail-method".to_string(),
        "session/prompt".to_string(),
        "--fail-message".to_string(),
        "upstream model unavailable".to_string(),
    ];
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "回答我".into(),
            None,
        ))
        .await;

    wait_for_card_header(&fixture.platform, "出错").await;
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "❌ 出错");
    let body = card_text(&card);
    assert!(
        body.contains("upstream model unavailable"),
        "the agent error reaches the card: {body}"
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Error)
    );
}

#[tokio::test]
async fn restarted_agent_process_lost_generation_renders_failure_card() {
    let fixture = acp_bridge_app(&[]).await;
    assert_eq!(
        fixture.client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "继续旧会话".into(),
            None,
        ))
        .await;

    wait_for_card_header(&fixture.platform, "出错").await;
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "❌ 出错");
    let body = card_text(&card);
    assert!(body.contains("lost"), "the card names the lost session: {body}");
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Error)
    );
}

#[tokio::test]
async fn hung_prompt_times_out_to_failure_card() {
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--cancel-delay-ms".to_string(),
        "30".to_string(),
    ];
    let fixture = acp_bridge_app_with_timeouts(
        &args,
        AcpTimeouts {
            request: Duration::from_millis(500),
            prompt: Duration::from_millis(80),
            cancel_grace: Duration::from_millis(500),
        },
    )
    .await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "回答我".into(),
            None,
        ))
        .await;

    wait_for_card_header(&fixture.platform, "出错").await;
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "❌ 出错");
    let body = card_text(&card);
    assert!(
        body.contains("session/prompt") && body.contains("80ms"),
        "the timeout error reaches the card: {body}"
    );
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Error)
    );
}

#[tokio::test]
async fn bridge_turn_uses_spaced_session_directory() {
    let fixture = acp_bridge_app_in_project(&[], AcpTimeouts::default(), " spaced ").await;
    let expected = std::path::absolute(fixture.fake.dir().join(" spaced "))
        .expect("absolute spaced directory")
        .to_string_lossy()
        .into_owned();
    let cwds: Vec<String> = fixture
        .fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/new")
        .filter_map(|(_, request)| request["params"]["cwd"].as_str().map(str::to_string))
        .collect();
    assert_eq!(cwds, vec![expected.clone()]);

    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "你好".into(),
            None,
        ))
        .await;
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "✅ 完成");
}

#[tokio::test]
async fn slash_stop_renders_stopped_card_promptly_when_agent_ignores_cancel() {
    let args = vec!["--hang-prompt-times".to_string(), "1".to_string()];
    let fixture = acp_bridge_app_with_timeouts(
        &args,
        AcpTimeouts {
            request: Duration::from_millis(500),
            prompt: Duration::from_secs(5),
            cancel_grace: Duration::from_secs(2),
        },
    )
    .await;
    let app_for_turn = Arc::clone(&fixture.app);
    let message = incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "慢慢回答".into(),
        None,
    );
    let turn = tokio::spawn(async move { app_for_turn.handle_message(message).await });
    fixture.fake.wait_for_requests("session/prompt", 1).await;

    send_command(&fixture.app, "/stop", "msg_stop").await;
    tokio::time::timeout(Duration::from_secs(1), turn)
        .await
        .expect("stop finalizes the card promptly even if the agent ignores cancel")
        .expect("the prompt task completes");
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "⏹ 已停止");
    assert_eq!(
        crate::bridge::turn::Turn::card_state(&fixture.app.cards_handle(), &fixture.session_id).await,
        Some(CardState::Stopped)
    );
    fixture.fake.wait_for_requests("session/cancel", 1).await;
}
