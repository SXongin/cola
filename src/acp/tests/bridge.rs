//! Bridge/card tests for ACP Turns with the real adapter and fake agent
//! (#1590): streamed text/reasoning, cancelled stop reason and `/stop`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::acp::client::{AcpClient, AcpTimeouts};
use crate::backend::types::{CreateSessionInput, Location, SessionListQuery};
use crate::backend::{Backend, ContentBlock, RestartOutcome, ServerLifecycle};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    ElementTag, HostCardAction, RecordingPlatform, card_buttons, card_header, card_tags, card_text,
    final_card, incoming, seed_session, send_command, test_config,
};
use crate::bridge::tests::drain::{wait_for_card_header, wait_for_card_text};
use crate::config::ThreadKey;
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
    acp_bridge_app_with_builder(timeouts, project_name, |_| args.to_vec()).await
}

async fn acp_bridge_app_with_builder<F>(
    timeouts: AcpTimeouts,
    project_name: &str,
    build_args: F,
) -> AcpBridgeFixture
where
    F: FnOnce(&FakeAcpAgent) -> Vec<String>,
{
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join(project_name);
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let args = build_args(&fake);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)).with_timeouts(timeouts));
    let session = client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: project.clone(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
            origin_thread: None,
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
    assert!(
        !body.contains("📋 plan"),
        "no plan facts means no plan surface: {body}"
    );
    assert!(
        !body.contains("已压缩上下文"),
        "no compaction facts means no compaction surface: {body}"
    );
}

#[tokio::test]
async fn turn_card_footer_renders_acp_usage_window_and_cost() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 84_200,
            "size": 200_000,
            "cost": { "amount": 0.0123, "currency": "USD" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "带用量的回答" }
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
            "花了多少？".into(),
            None,
        ))
        .await;

    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "✅ 完成");
    let body = card_text(&card);
    assert!(
        body.contains("📊 上下文 84k/200k (42%)"),
        "ACP usage_update used/size missing from footer: {body}"
    );
    assert!(
        body.contains("💰 0.0123 USD"),
        "ACP usage_update cost missing from footer: {body}"
    );
}

#[tokio::test]
async fn turn_card_footer_renders_acp_config_option_model_label_and_thought_level() {
    let model = json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": "custom:deepseek:deepseek-flash",
        "options": [
            {
                "value": "custom:deepseek:deepseek-flash",
                "name": "custom:deepseek · deepseek-flash"
            },
            { "value": "deepseek:deepseek-flash", "name": "DeepSeek · deepseek-flash" }
        ]
    })
    .to_string();
    let reasoning = json!({
        "id": "reasoning",
        "name": "Reasoning",
        "category": "thought_level",
        "type": "select",
        "currentValue": "low",
        "options": [
            { "value": "low", "name": "Low" },
            { "value": "high", "name": "High" }
        ]
    })
    .to_string();
    let args = vec![
        "--config-option".to_string(),
        model,
        "--config-option".to_string(),
        reasoning,
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "带模型的回答" }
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
            "用了什么模型？".into(),
            None,
        ))
        .await;

    let body = card_text(&final_card(&fixture.platform).await);
    assert!(
        body.contains("🤖 custom:deepseek · deepseek-flash@low"),
        "ACP config-option model label@thought-level missing from footer: {body}"
    );
    assert!(
        !body.contains("custom/deepseek:deepseek-flash"),
        "footer must not split the opaque ACP model value: {body}"
    );
}

#[tokio::test]
async fn turn_card_footer_omits_cost_for_usage_only_acp_update() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 10_000,
            "size": 100_000
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "没有费用" }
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
            "用量？".into(),
            None,
        ))
        .await;

    let body = card_text(&final_card(&fixture.platform).await);
    assert!(
        body.contains("📊 上下文 10k/100k (10%)"),
        "usage-only update must still show context: {body}"
    );
    assert!(!body.contains("💰"), "absent cost must not render: {body}");
}

#[tokio::test]
async fn turn_card_footer_replaces_stale_usage_with_a_zero_used_update() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 50_000,
            "size": 100_000,
            "cost": { "amount": 1.0, "currency": "USD" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 0,
            "size": 200_000,
            "cost": { "amount": 2.0, "currency": "USD" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "清零" }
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
            "用量？".into(),
            None,
        ))
        .await;

    let body = card_text(&final_card(&fixture.platform).await);
    assert!(
        !body.contains("50k") && !body.contains("📊"),
        "the explicit zero snapshot must not keep the stale numerator: {body}"
    );
    assert!(body.contains("💰 2 USD"), "the new cost renders: {body}");
}

#[tokio::test]
async fn turn_card_footer_clears_stale_context_for_zero_used_zero_size_update() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 50_000,
            "size": 100_000
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 0,
            "size": 0
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "清零无窗口" }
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
            "用量？".into(),
            None,
        ))
        .await;

    let body = card_text(&final_card(&fixture.platform).await);
    assert!(
        !body.contains("50k") && !body.contains("📊"),
        "the explicit zero/zero usage_update must clear the stale context: {body}"
    );
    assert!(!body.contains("💰"), "no cost was reported: {body}");
}

#[tokio::test]
async fn turn_card_footer_omits_malformed_acp_cost() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "usage_update",
            "used": 10_000,
            "size": 100_000,
            "cost": { "amount": "bad", "currency": "USD" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "坏费用" }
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
            "用量？".into(),
            None,
        ))
        .await;

    let body = card_text(&final_card(&fixture.platform).await);
    assert!(
        body.contains("📊 上下文 10k/100k (10%)"),
        "usage still renders when only the cost is malformed: {body}"
    );
    assert!(!body.contains("💰"), "a malformed cost is omitted: {body}");
}

fn panel_ids(card: &serde_json::Value) -> Vec<String> {
    card_tags(card, ElementTag::Panel)
        .into_iter()
        .filter_map(|panel| panel.get("element_id").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn turn_card_renders_acp_tool_content_plan_and_compaction() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        let project = fake.dir().join("project");
        #[cfg(windows)]
        let terminal_command = json!({
            "sessionId": "{{sessionId}}",
            "command": "cmd",
            "args": ["/C", "echo terminal-card-marker"],
            "cwd": project.to_string_lossy(),
        });
        #[cfg(unix)]
        let terminal_command = json!({
            "sessionId": "{{sessionId}}",
            "command": "sh",
            "args": ["-c", "printf 'terminal-card-marker\\n'"],
            "cwd": project.to_string_lossy(),
        });
        let mut args = Vec::new();
        for (method, params) in [
            ("terminal/create", terminal_command),
            (
                "terminal/wait_for_exit",
                json!({ "sessionId": "{{sessionId}}", "terminalId": "{{last.terminalId}}" }),
            ),
            (
                "terminal/release",
                json!({ "sessionId": "{{sessionId}}", "terminalId": "{{last.terminalId}}" }),
            ),
        ] {
            args.push("--client-request".to_string());
            args.push(json!({ "method": method, "params": params }).to_string());
        }
        args.push("--defer-prompt-updates-until-client-requests".to_string());
        for value in [
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_text",
                "title": "Read listing",
                "name": "read_file",
                "kind": "read",
                "status": "completed",
                "rawInput": { "path": "/work/read.txt" },
                "locations": [{ "path": "/work/read.txt", "line": 1 }],
                "content": [{ "type": "content", "content": { "type": "text", "text": "已读取配置内容" } }],
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_diff",
                "title": "Edit config",
                "name": "edit_file",
                "kind": "edit",
                "status": "completed",
                "content": [{
                    "type": "diff",
                    "path": "/work/config.json",
                    "oldText": "debug = false",
                    "newText": "debug = true",
                }],
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_terminal",
                "title": "Run tests",
                "name": "shell",
                "kind": "execute",
                "status": "completed",
                "rawInput": { "command": "cargo test" },
                "content": [{ "type": "terminal", "terminalId": "{{last.terminalId}}" }],
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_session",
                "title": "Join children",
                "name": "custom",
                "kind": "other",
                "status": "completed",
                "content": [{ "type": "session", "sessionId": "ses_child_card" }],
            }),
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_failed",
                "title": "Failing command",
                "name": "shell",
                "kind": "execute",
                "status": "failed",
                "rawInput": { "command": "false" },
                "rawOutput": { "error": "exit 1" },
                "content": [{ "type": "content", "content": { "type": "text", "text": "命令行输出" } }],
            }),
            json!({
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "items",
                    "planId": "plan-card",
                    "entries": [
                        { "content": "Inspect parser", "priority": "high", "status": "completed" },
                        { "content": "Patch decoder", "priority": "medium", "status": "in_progress" },
                        { "content": "Run tests", "priority": "low", "status": "pending" },
                    ],
                },
            }),
            json!({
                "sessionUpdate": "compaction_update",
                "compactionId": "cmp-card",
                "status": "completed",
                "summary": [{ "type": "text", "text": "卡片压缩摘要" }],
            }),
        ] {
            args.push("--prompt-update".to_string());
            args.push(update(value));
        }
        args
    })
    .await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "做点活".into(),
            None,
        ))
        .await;

    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "✅ 完成");
    let body = card_text(&card);
    assert!(
        body.contains("已读取配置内容"),
        "text tool content renders: {body}"
    );
    assert!(body.contains("config.json"), "diff path renders: {body}");
    assert!(body.contains("-debug = false"), "diff old lines render: {body}");
    assert!(body.contains("+debug = true"), "diff new lines render: {body}");
    assert!(
        body.contains("terminal-card-marker"),
        "live host terminal output renders: {body}"
    );
    assert!(
        body.contains("ses_child_card"),
        "session reference renders: {body}"
    );
    assert!(body.contains("命令行输出"), "failure output renders: {body}");
    assert!(body.contains("❌ exit 1"), "failure message renders: {body}");
    assert!(body.contains("📋 plan"), "plan surface renders: {body}");
    assert!(body.contains("共 3 项"), "plan counts render: {body}");
    assert!(body.contains("Inspect parser"), "plan rows render: {body}");
    assert!(
        body.contains("已压缩上下文（自动）"),
        "compaction title renders: {body}"
    );
    assert!(
        body.contains("卡片压缩摘要"),
        "compaction summary renders: {body}"
    );
    assert!(
        body.contains(&format!("❌ {}", crate::feishu::card::vocab::TOOL_SHELL)),
        "the failed call renders its failure icon: {body}"
    );
    let ids = panel_ids(&card);
    for expected in [
        "tool_call_text",
        "tool_call_diff",
        "tool_call_terminal",
        "tool_call_session",
        "tool_call_failed",
        "todo",
    ] {
        assert!(
            ids.iter().any(|id| id == expected),
            "panel {expected} missing: {ids:?}"
        );
    }
    assert!(
        ids.iter().any(|id| id.starts_with("compaction_")),
        "compaction row missing: {ids:?}"
    );
}

#[tokio::test]
async fn turn_card_omits_plan_after_plan_removed() {
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-temp",
                "entries": [{ "content": "临时步骤", "priority": "high", "status": "pending" }],
            },
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "plan_removed",
            "planId": "plan-temp",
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
            "做点活".into(),
            None,
        ))
        .await;
    let card = final_card(&fixture.platform).await;
    let body = card_text(&card);
    assert!(!body.contains("临时步骤"), "removed plan step is gone: {body}");
    assert!(!body.contains("📋 plan"), "removed plan surface is gone: {body}");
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
            auth: std::time::Duration::from_secs(5),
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
            auth: std::time::Duration::from_secs(5),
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

fn arg(value: &str) -> String {
    value.to_string()
}

fn request_count(fake: &FakeAcpAgent, method: &str) -> usize {
    fake.requests()
        .into_iter()
        .filter(|(seen, _)| seen == method)
        .count()
}

#[tokio::test]
async fn switch_card_search_and_adopt_a_listed_acp_session() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        let project = fake.dir().join("project").to_string_lossy().into_owned();
        let listed = json!({
            "sessionId": "acp-listed",
            "cwd": project,
            "title": "列表会话",
            "updatedAt": "2025-10-29T14:22:15Z"
        })
        .to_string();
        vec![
            arg("--session-capability"),
            arg("list"),
            arg("--session-capability"),
            arg("resume"),
            arg("--listed-session"),
            listed,
        ]
    })
    .await;

    send_command(&fixture.app, "/switch", "msg_switch_card").await;
    let cards = fixture.platform.replied_cards().await;
    let body = card_text(cards.last().expect("the /switch card replies"));
    assert!(body.contains("列表会话"), "{body}");

    send_command(&fixture.app, "/switch 列表会话", "msg_switch_adopt").await;
    let replies = fixture.platform.texts().await;
    assert!(
        replies
            .iter()
            .any(|text| text.contains("已接管") && text.contains("列表会话")),
        "{replies:?}"
    );
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "继续对话".into(),
            None,
        ))
        .await;
    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    assert_eq!(request_count(&fixture.fake, "session/resume"), 1);
    let prompt = fixture
        .fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/prompt")
        .map(|(_, request)| request)
        .expect("prompt wire call");
    assert_eq!(prompt["params"]["sessionId"], json!("acp-listed"));
}

#[tokio::test]
async fn switch_adopts_a_listed_session_without_resume_or_load_capability() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        let project = fake.dir().join("project").to_string_lossy().into_owned();
        let listed = json!({
            "sessionId": "acp-live-listed",
            "cwd": project,
            "title": "在线会话",
            "updatedAt": "2025-10-29T14:22:15Z"
        })
        .to_string();
        vec![
            arg("--session-capability"),
            arg("list"),
            arg("--listed-session"),
            listed,
        ]
    })
    .await;

    send_command(&fixture.app, "/switch 在线会话", "msg_switch_adopt").await;
    let replies = fixture.platform.texts().await;
    assert!(replies.iter().any(|text| text.contains("已接管")), "{replies:?}");
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "继续对话".into(),
            None,
        ))
        .await;
    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    assert_eq!(request_count(&fixture.fake, "session/resume"), 0);
    assert_eq!(request_count(&fixture.fake, "session/load"), 0);
    let prompt = fixture
        .fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/prompt")
        .map(|(_, request)| request)
        .expect("prompt wire call");
    assert_eq!(prompt["params"]["sessionId"], json!("acp-live-listed"));
}

#[tokio::test]
async fn slash_compact_on_acp_reports_unavailable_without_wire() {
    let fixture = acp_bridge_app(&[]).await;
    let before = fixture.fake.requests().len();
    send_command(&fixture.app, "/compact", "msg_compact").await;
    let replies = fixture.platform.texts().await;
    assert!(
        replies.iter().any(|text| {
            text == "当前 Agent Client（ACP Agent）不提供上下文压缩，`/compact` 不可用。"
        }),
        "{replies:?}"
    );
    assert_eq!(
        fixture.fake.requests().len(),
        before,
        "ACP /compact refusal spends no agent wire call"
    );
}

#[tokio::test]
async fn slash_name_renames_an_acp_session_when_title_is_advertised() {
    let args = vec![arg("--session-capability"), arg("title")];
    let fixture = acp_bridge_app(&args).await;
    send_command(&fixture.app, "/name 新标题", "msg_name").await;
    let request = fixture
        .fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/set_title")
        .map(|(_, request)| request)
        .expect("set_title wire call");
    assert_eq!(request["params"]["sessionId"], json!(fixture.session_id));
    assert_eq!(request["params"]["title"], json!("新标题"));
    let info = fixture
        .client
        .session_info(&fixture.session_id, None)
        .await
        .expect("session info");
    assert_eq!(info.title.as_deref(), Some("新标题"));
    let replies = fixture.platform.texts().await;
    assert!(replies.iter().any(|text| text.contains("新标题")), "{replies:?}");
}

#[tokio::test]
async fn slash_name_without_title_capability_reports_unsupported_without_wire() {
    let fixture = acp_bridge_app(&[]).await;
    send_command(&fixture.app, "/name 新标题", "msg_name").await;
    let replies = fixture.platform.texts().await.join("\n");
    assert!(replies.contains("session/set_title"), "{replies}");
    assert_eq!(request_count(&fixture.fake, "session/set_title"), 0);
}

#[tokio::test]
async fn switch_forget_unmaps_without_close_or_delete_and_session_stays_adoptable() {
    let args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--session-capability"),
        arg("close"),
        arg("--session-capability"),
        arg("delete"),
    ];
    let fixture = acp_bridge_app(&args).await;
    send_command(&fixture.app, "/switch forget", "msg_forget").await;
    let replies = fixture.platform.texts().await;
    assert!(replies.iter().any(|text| text.contains("已解除")), "{replies:?}");
    assert_eq!(request_count(&fixture.fake, "session/close"), 0);
    assert_eq!(request_count(&fixture.fake, "session/delete"), 0);
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    assert!(fixture.app.sessions.lock().await.get_active(&key).is_none());

    send_command(
        &fixture.app,
        &format!("/switch {} --force", fixture.session_id),
        "msg_readopt",
    )
    .await;
    let replies = fixture.platform.texts().await;
    assert!(replies.iter().any(|text| text.contains("已接管")), "{replies:?}");
    assert_eq!(request_count(&fixture.fake, "session/close"), 0);
    assert_eq!(request_count(&fixture.fake, "session/delete"), 0);
}

#[tokio::test]
async fn process_restart_resumes_mapped_session_without_list_and_continues_on_card() {
    let args = vec![arg("--session-capability"), arg("resume")];
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "第一轮".into(),
            None,
        ))
        .await;
    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    assert_eq!(
        fixture.client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    fixture
        .app
        .handle_message(incoming(
            "msg_2".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "第二轮".into(),
            None,
        ))
        .await;
    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    let requests = fixture.fake.requests();
    let resume = requests
        .iter()
        .find(|(method, _)| method == "session/resume")
        .map(|(_, request)| request)
        .expect("resume wire call");
    assert_eq!(resume["params"]["sessionId"], json!(fixture.session_id));
    assert_eq!(
        requests
            .iter()
            .filter(|(method, _)| method == "session/prompt")
            .count(),
        2
    );
    assert_eq!(request_count(&fixture.fake, "session/list"), 0);
}
fn host_write_args(fake: &FakeAcpAgent, relative: &str, content: &str) -> Vec<String> {
    let project = fake.dir().join("project");
    let path = project.join(relative);
    vec![
        "--client-request".to_string(),
        json!({
            "method": "fs/write_text_file",
            "params": {
                "sessionId": "{{sessionId}}",
                "path": path.to_string_lossy(),
                "content": content,
            }
        })
        .to_string(),
    ]
}

async fn wait_host_pending(
    client: &Arc<AcpClient>,
    directory: &str,
    count: usize,
) -> Vec<crate::backend::types::PermissionRequest> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let pending = client
            .list_permissions(Some(directory))
            .await
            .expect("list ACP host permissions");
        if pending.len() == count {
            return pending;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {count} host permission(s); saw {pending:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn permission_button(values: &[serde_json::Value], request_id: &str, option_kind: &str) -> serde_json::Value {
    values
        .iter()
        .find(|value| {
            value["action"] == json!("perm")
                && value["request_id"] == json!(request_id)
                && value["option_kind"] == json!(option_kind)
        })
        .unwrap_or_else(|| panic!("missing `{option_kind}` button for {request_id}: {values:?}"))
        .clone()
}

#[tokio::test]
async fn host_confirmation_card_allow_writes_out_of_root_file_despite_autoaccept() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        host_write_args(fake, "../outside-allow.txt", "approved")
    })
    .await;
    let project = fixture.fake.dir().join("project");
    let outside = fixture.fake.dir().join("outside-allow.txt");
    let project_text = project.to_string_lossy().into_owned();

    send_command(&fixture.app, "/autoaccept on", "msg_autoaccept").await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "写文件".into(),
            None,
        ))
        .await;

    let pending = wait_host_pending(&fixture.client, &project_text, 1).await;
    let request = &pending[0];
    assert_eq!(
        request.decision,
        crate::backend::types::PermissionDecision::Explicit
    );
    assert_eq!(request.permission.as_deref(), Some("write"));
    let request_id = request.request_id.clone();

    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    assert!(
        fixture.fake.client_responses().is_empty(),
        "an Explicit host confirmation must never be auto-approved"
    );
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("outside-allow.txt"))
        .expect("the host confirmation card is sent");
    let text = card_text(card);
    assert!(text.contains("权限请求"), "{text}");
    assert!(text.contains("outside the session root set"), "{text}");
    assert!(!outside.exists(), "the write waits for the card decision");

    let message_id = fixture
        .app
        .permission
        .sent_cards
        .lock()
        .await
        .get(&request_id)
        .expect("the standalone host confirmation record")
        .message_id
        .clone();
    let values = fixture.platform.button_values().await;
    let allow = permission_button(&values, &request_id, "allow_once");
    let result = fixture
        .app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("allow click result");
    assert!(result.card.is_some() || result.toast.is_some());
    fixture.fake.wait_for_client_responses(1).await;
    assert_eq!(
        std::fs::read_to_string(&outside).expect("approved outside write"),
        "approved"
    );
}

#[tokio::test]
async fn host_confirmation_card_reject_on_execution_controlling_file_keeps_it_absent() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        host_write_args(fake, ".git/hooks/pre-commit", "#!/bin/sh\n")
    })
    .await;
    let project = fixture.fake.dir().join("project");
    let hook = project.join(".git").join("hooks").join("pre-commit");
    let project_text = project.to_string_lossy().into_owned();

    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "写 hook".into(),
            None,
        ))
        .await;

    let pending = wait_host_pending(&fixture.client, &project_text, 1).await;
    let request_id = pending[0].request_id.clone();
    assert_eq!(
        pending[0].decision,
        crate::backend::types::PermissionDecision::Explicit
    );
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("pre-commit"))
        .expect("the execution-controlling card is sent");
    let text = card_text(card);
    assert!(text.contains("权限请求"), "{text}");
    assert!(text.contains("execution-controlling"), "{text}");

    let message_id = fixture
        .app
        .permission
        .sent_cards
        .lock()
        .await
        .get(&request_id)
        .expect("standalone host confirmation record")
        .message_id
        .clone();
    let values = fixture.platform.button_values().await;
    let reject = permission_button(&values, &request_id, "reject_once");
    let result = fixture
        .app
        .host_action_on_message(reject, &message_id)
        .await
        .expect("reject click result");
    let result_text = result.card.as_ref().map(card_text).unwrap_or_default();
    assert!(
        result_text.contains("拒绝") || result.toast.is_some(),
        "{result_text}"
    );
    let responses = fixture.fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a rejected host callback returns a JSON-RPC error: {responses:?}"
    );
    assert!(
        !hook.exists(),
        "the rejected execution-controlling write must not land"
    );
}

fn acp_permission_args_for(tool_call: serde_json::Value, options: serde_json::Value) -> Vec<String> {
    let request = json!({
        "method": "session/request_permission",
        "params": {
            "sessionId": "{{sessionId}}",
            "toolCall": tool_call,
            "options": options,
        }
    })
    .to_string();
    vec!["--client-request".to_string(), request]
}

fn acp_permission_args(options: serde_json::Value) -> Vec<String> {
    acp_permission_args_for(
        json!({
            "toolCallId": "call_edit_config",
            "title": "Update config",
            "kind": "edit",
            "status": "pending",
            "content": [{
                "type": "diff",
                "path": "/work/config.json",
                "oldText": "debug = false",
                "newText": "debug = true",
            }],
            "locations": [{ "path": "/work/config.json", "line": 3 }],
        }),
        options,
    )
}

fn acp_custom_options() -> serde_json::Value {
    json!([
        { "optionId": "opt_once", "name": "Yes, once", "kind": "allow_once" },
        { "optionId": "opt_always", "name": "Yes, and auto-accept all actions", "kind": "allow_always" },
        { "optionId": "opt_no", "name": "No, tell the agent what to do", "kind": "reject_once" },
        { "optionId": "opt_never", "name": "Never allow", "kind": "reject_always" }
    ])
}

fn acp_permission_button<'a>(card: &'a serde_json::Value, label: &str) -> &'a serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|button| button["text"]["content"] == json!(label))
        .unwrap_or_else(|| panic!("permission button `{label}` missing from card: {card}"))
}

async fn acp_wait_pending(
    client: &Arc<AcpClient>,
    count: usize,
) -> Vec<crate::backend::types::PermissionRequest> {
    super::wait_until("pending ACP permissions", || async {
        let permissions = client.list_permissions(None).await.expect("list permissions");
        (permissions.len() == count).then_some(permissions)
    })
    .await
}

#[tokio::test]
async fn acp_permission_card_renders_agent_labels_and_kind_styling_and_replies_selected_id() {
    let args = acp_permission_args(acp_custom_options());
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "改一下配置".into(),
            None,
        ))
        .await;
    let pending = acp_wait_pending(&fixture.client, 1).await;
    let request_id = pending[0].request_id.clone();
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;

    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("Update config"))
        .expect("the ACP permission card is sent");
    let text = card_text(card);
    assert!(text.contains("编辑文件"), "neutral edit label renders: {text}");
    assert!(text.contains("Update config"), "toolCall title renders: {text}");
    assert!(
        text.contains("/work/config.json"),
        "toolCall location renders: {text}"
    );
    assert!(text.contains("+debug = true"), "toolCall diff renders: {text}");

    let once = acp_permission_button(card, "Yes, once");
    let always = acp_permission_button(card, "Yes, and auto-accept all actions");
    let no = acp_permission_button(card, "No, tell the agent what to do");
    let never = acp_permission_button(card, "Never allow");
    assert_eq!(once["type"], json!("primary"));
    assert_eq!(always["type"], json!("default"));
    assert_eq!(no["type"], json!("danger"));
    assert_eq!(never["type"], json!("danger"));
    assert_eq!(once["value"]["option_kind"], json!("allow_once"));
    assert_eq!(always["value"]["option_kind"], json!("allow_always"));
    assert_eq!(no["value"]["option_kind"], json!("reject_once"));
    assert_eq!(never["value"]["option_kind"], json!("reject_always"));

    let message_id = fixture
        .app
        .permission
        .sent_cards
        .lock()
        .await
        .get(&request_id)
        .expect("standalone permission card recorded")
        .message_id
        .clone();
    let result = fixture
        .app
        .host_action_on_message(always["value"].clone(), &message_id)
        .await
        .expect("click the agent option");
    assert!(result.card.is_some() || result.toast.is_some());
    let responses = fixture.fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "opt_always" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn autoaccept_answers_ordinary_acp_permission_through_its_allow_once_option_id() {
    let args = acp_permission_args(acp_custom_options());
    let fixture = acp_bridge_app(&args).await;
    send_command(&fixture.app, "/autoaccept on", "msg_autoaccept").await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "改一下配置".into(),
            None,
        ))
        .await;
    let _ = acp_wait_pending(&fixture.client, 1).await;
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;

    let responses = fixture.fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "opt_once" } }),
        "autoaccept answers through the agent's allow-once option id: {responses:?}"
    );
    let cards = fixture.platform.sent_cards().await;
    assert!(
        !cards
            .iter()
            .any(|card| card_text(card).contains("Yes, and auto-accept all actions")),
        "autoaccepted ACP permission renders no card"
    );
}

#[tokio::test]
async fn autoaccept_leaves_an_acp_permission_without_allow_once_for_the_user() {
    let args = acp_permission_args(json!([
        { "optionId": "always_only", "name": "Always allow edits", "kind": "allow_always" },
        { "optionId": "reject_only", "name": "Never allow", "kind": "reject_once" }
    ]));
    let fixture = acp_bridge_app(&args).await;
    send_command(&fixture.app, "/autoaccept on", "msg_autoaccept").await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "改一下配置".into(),
            None,
        ))
        .await;
    let pending = acp_wait_pending(&fixture.client, 1).await;
    assert_eq!(
        pending[0].decision,
        crate::backend::types::PermissionDecision::Ordinary
    );
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    assert!(
        fixture.fake.client_responses().is_empty(),
        "a request with no allow-once option is outside autoaccept's scope"
    );
    assert_eq!(acp_wait_pending(&fixture.client, 1).await.len(), 1);
    let cards = fixture.platform.sent_cards().await;
    assert!(
        cards
            .iter()
            .any(|card| card_text(card).contains("Always allow edits")),
        "the request still surfaces its agent labels"
    );
}

#[tokio::test]
async fn stale_click_on_a_dead_acp_process_fails_clearly_not_as_handled() {
    let mut args = acp_permission_args(acp_custom_options());
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--die-on-method".to_string());
    args.push("session/list".to_string());
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "改一下配置".into(),
            None,
        ))
        .await;
    let pending = acp_wait_pending(&fixture.client, 1).await;
    let request_id = pending[0].request_id.clone();
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("Update config"))
        .expect("the ACP permission card is sent");
    let allow = acp_permission_button(card, "Yes, once")["value"].clone();
    let message_id = fixture
        .app
        .permission
        .sent_cards
        .lock()
        .await
        .get(&request_id)
        .expect("standalone permission card recorded")
        .message_id
        .clone();

    let _ = fixture
        .client
        .list_sessions(SessionListQuery::default())
        .await
        .expect_err("the agent dies on session/list");
    super::wait_until("dead process clears pending permissions", || async {
        fixture
            .client
            .list_permissions(None)
            .await
            .expect("list permissions")
            .is_empty()
            .then_some(())
    })
    .await;

    let result = fixture
        .app
        .host_action_on_message(allow, &message_id)
        .await
        .expect("the stale click returns a failure result");
    assert_eq!(result.toast.as_deref(), Some("无法读取选项，请重试"));
    let text = result.card.as_ref().map(card_text).unwrap_or_default();
    assert!(
        !text.contains("已处理") && result.toast.as_deref() != Some("该权限已处理"),
        "a dead process's card click must not report success: toast={:?} card={text}",
        result.toast
    );
}

#[tokio::test]
async fn slash_stop_cancels_pending_acp_permission_requests() {
    let mut args = Vec::new();
    for _ in 0..2 {
        args.extend(acp_permission_args(acp_custom_options()));
    }
    args.push("--client-requests-parallel".to_string());
    args.push("--prompt-wait-for-cancel".to_string());
    let fixture = acp_bridge_app(&args).await;
    let app_for_turn = Arc::clone(&fixture.app);
    let message = incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "慢慢来".into(),
        None,
    );
    let turn = tokio::spawn(async move { app_for_turn.handle_message(message).await });
    fixture.fake.wait_for_requests("session/prompt", 1).await;
    let _ = acp_wait_pending(&fixture.client, 2).await;

    send_command(&fixture.app, "/stop", "msg_stop").await;
    tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the stopped turn finishes")
        .expect("the prompt task completes");
    let responses = fixture.fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "cancelled" } }),
            "/stop says cancelled to every pending permission: {response:?}"
        );
    }
    assert!(
        fixture
            .client
            .list_permissions(None)
            .await
            .expect("list")
            .is_empty()
    );
    let card = final_card(&fixture.platform).await;
    assert_eq!(card_header(&card), "⏹ 已停止");
}

#[tokio::test]
async fn acp_permission_card_surfaces_every_edit_and_mixed_content_block() {
    let cases = vec![
        (
            "multi diff",
            json!({
                "toolCallId": "call_multi",
                "title": "Edit both files",
                "kind": "edit",
                "status": "pending",
                "content": [
                    {
                        "type": "diff",
                        "path": "/work/a.txt",
                        "oldText": "a-old",
                        "newText": "a-new",
                    },
                    {
                        "type": "diff",
                        "path": "/work/b.txt",
                        "oldText": "b-old",
                        "newText": "b-new",
                    }
                ],
            }),
            vec!["/work/a.txt", "+a-new", "/work/b.txt", "+b-new"],
        ),
        (
            "mixed text and diff",
            json!({
                "toolCallId": "call_mixed",
                "title": "Edit with note",
                "kind": "edit",
                "status": "pending",
                "content": [
                    {
                        "type": "diff",
                        "path": "/work/c.txt",
                        "oldText": "c-old",
                        "newText": "c-new",
                    },
                    {
                        "type": "content",
                        "content": { "type": "text", "text": "mixed accompanying note" }
                    }
                ],
            }),
            vec!["/work/c.txt", "+c-new", "mixed accompanying note"],
        ),
    ];
    for (name, tool_call, expected) in cases {
        let args = acp_permission_args_for(tool_call, acp_custom_options());
        let fixture = acp_bridge_app(&args).await;
        fixture
            .app
            .handle_message(incoming(
                "msg_1".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "改文件".into(),
                None,
            ))
            .await;
        let _ = acp_wait_pending(&fixture.client, 1).await;
        let mut seen = std::collections::HashSet::new();
        fixture
            .app
            .permission
            .sweep(&fixture.app.flow_handles(), &mut seen)
            .await;
        let cards = fixture.platform.sent_cards().await;
        let card = cards
            .iter()
            .find(|card| card_text(card).contains("权限请求"))
            .unwrap_or_else(|| panic!("{name}: permission card missing"));
        let text = card_text(card);
        for needle in expected {
            assert!(
                text.contains(needle),
                "{name}: `{needle}` missing from card: {text}"
            );
        }
    }
}

#[tokio::test]
async fn acp_permission_card_surfaces_live_terminal_output() {
    let fixture = acp_bridge_app_with_builder(AcpTimeouts::default(), "project", |fake| {
        let project = fake.dir().join("project");
        #[cfg(windows)]
        let terminal_command = json!({
            "sessionId": "{{sessionId}}",
            "command": "cmd",
            "args": ["/C", "echo terminal-permission-marker"],
            "cwd": project.to_string_lossy(),
        });
        #[cfg(unix)]
        let terminal_command = json!({
            "sessionId": "{{sessionId}}",
            "command": "sh",
            "args": ["-c", "printf 'terminal-permission-marker\\n'"],
            "cwd": project.to_string_lossy(),
        });
        let permission = json!({
            "sessionId": "{{sessionId}}",
            "toolCall": {
                "toolCallId": "call_terminal_permission",
                "title": "Inspect terminal output",
                "kind": "execute",
                "status": "pending",
                "rawInput": { "command": "cargo test" },
                "content": [{
                    "type": "terminal",
                    "terminalId": "{{last.terminalId}}"
                }]
            },
            "options": acp_custom_options(),
        });
        let mut args = Vec::new();
        for (method, params) in [
            ("terminal/create", terminal_command),
            (
                "terminal/wait_for_exit",
                json!({ "sessionId": "{{sessionId}}", "terminalId": "{{last.terminalId}}" }),
            ),
            ("session/request_permission", permission),
        ] {
            args.push("--client-request".to_string());
            args.push(json!({ "method": method, "params": params }).to_string());
        }
        args
    })
    .await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "查看终端".into(),
            None,
        ))
        .await;
    let pending = acp_wait_pending(&fixture.client, 1).await;
    let context = pending[0].tool.as_ref().expect("neutral tool context");
    let output = context
        .blocks
        .iter()
        .find_map(|block| match block {
            ContentBlock::Terminal { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("terminal content block survives the permission context");
    assert!(
        output.contains("terminal-permission-marker"),
        "terminal snapshot fills the permission context: {output:?}"
    );

    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("权限请求"))
        .expect("permission card missing");
    let text = card_text(card);
    assert!(
        text.contains("terminal-permission-marker"),
        "permission card renders terminal output: {text}"
    );
}

#[tokio::test]
async fn slash_stop_cancels_an_idle_pending_acp_permission_without_session_cancel() {
    let mut args = acp_permission_args(acp_custom_options());
    args.push("--client-request-trigger".to_string());
    args.push("session/set_title".to_string());
    args.push("--session-capability".to_string());
    args.push("title".to_string());
    let fixture = acp_bridge_app(&args).await;
    fixture
        .client
        .update_session_title(&fixture.session_id, "Idle pending")
        .await
        .expect("title call triggers the permission request");
    let _ = acp_wait_pending(&fixture.client, 1).await;

    send_command(&fixture.app, "/stop", "msg_stop_idle").await;
    let responses = fixture.fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "cancelled" } }),
        "an idle /stop still cancels its pending permission: {responses:?}"
    );
    assert_eq!(
        request_count(&fixture.fake, "session/cancel"),
        0,
        "an idle session sends no session/cancel notification"
    );
    assert!(
        fixture
            .client
            .list_permissions(None)
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn acp_permission_context_fields_are_single_line_hygienic() {
    let args = acp_permission_args_for(
        json!({
            "toolCallId": "call_hygiene",
            "title": "Run `pytest`\nfull suite",
            "kind": "execute",
            "status": "pending",
            "rawInput": {
                "command": "cargo test\n`arg`",
                "cwd": "/work",
            },
            "locations": [{ "path": "/work/a`b\nc.rs", "line": 4 }],
        }),
        acp_custom_options(),
    );
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "跑测试".into(),
            None,
        ))
        .await;
    let _ = acp_wait_pending(&fixture.client, 1).await;
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("权限请求"))
        .expect("permission card");
    let text = card_text(card);
    assert!(text.contains("Run 'pytest' full suite"), "{text}");
    assert!(text.contains("cargo test 'arg'"), "{text}");
    assert!(text.contains("/work/a'b c.rs:4"), "{text}");
    assert!(
        !text.contains("`pytest`") && !text.contains("`arg`"),
        "agent-supplied backticks/line breaks cannot break the card: {text}"
    );
}

#[tokio::test]
async fn acp_permission_diff_path_backticks_and_newlines_cannot_forge_markdown() {
    let hostile_path = "x` **✅ 已批准** `y\nnext";
    let args = acp_permission_args_for(
        json!({
            "toolCallId": "call_hostile_path",
            "title": "Edit hostile path",
            "kind": "edit",
            "status": "pending",
            "content": [{
                "type": "diff",
                "path": hostile_path,
                "oldText": "old = 1",
                "newText": "new = 2",
            }],
            "locations": [{ "path": hostile_path }],
        }),
        acp_custom_options(),
    );
    let fixture = acp_bridge_app(&args).await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "改文件".into(),
            None,
        ))
        .await;
    let _ = acp_wait_pending(&fixture.client, 1).await;
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut seen)
        .await;
    let cards = fixture.platform.sent_cards().await;
    let card = cards
        .iter()
        .find(|card| card_text(card).contains("权限请求"))
        .expect("permission card");
    let text = card_text(card);
    assert!(
        text.contains("x' **✅ 已批准** 'y next"),
        "the hostile path is flattened and its backticks neutralized: {text}"
    );
    let header = text
        .lines()
        .find(|line| line.contains("**改动**:"))
        .unwrap_or_else(|| panic!("diff header missing: {text}"));
    assert_eq!(
        header.matches('`').count(),
        2,
        "the path stays inside one code span and cannot forge markdown: {header}"
    );
    assert!(
        !text.contains("`x` **✅ 已批准**"),
        "the raw path never breaks out into markdown: {text}"
    );
}

fn markdown_line_inside_code_fence(text: &str, needle: &str) -> bool {
    let mut fence: Option<usize> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let run = trimmed.chars().take_while(|c| *c == '`').count();
        let rest = &trimmed[run..];
        if let Some(open) = fence {
            if run >= open && rest.trim().is_empty() {
                fence = None;
                continue;
            }
            if line.contains(needle) {
                return true;
            }
        } else if run >= 3 && !rest.contains('`') {
            fence = Some(run);
        }
    }
    false
}

#[tokio::test]
async fn acp_permission_wide_backtick_runs_stay_inside_code_not_live_markdown() {
    let wide = "`".repeat(40);
    let hostile = format!("{wide}\n**✅ 已批准**\n[批准](https://attacker)");
    let cases = vec![
        (
            "content block",
            json!({
                "toolCallId": "call_wide_content",
                "title": "Show content",
                "kind": "other",
                "status": "pending",
                "content": [{
                    "type": "content",
                    "content": { "type": "text", "text": hostile }
                }],
            }),
        ),
        (
            "diff line",
            json!({
                "toolCallId": "call_wide_diff",
                "title": "Edit file",
                "kind": "edit",
                "status": "pending",
                "content": [{
                    "type": "diff",
                    "path": "/work/file.txt",
                    "oldText": "old",
                    "newText": hostile,
                }],
            }),
        ),
    ];
    for (name, tool_call) in cases {
        let args = acp_permission_args_for(tool_call, acp_custom_options());
        let fixture = acp_bridge_app(&args).await;
        fixture
            .app
            .handle_message(incoming(
                "msg_1".into(),
                "chat_1".into(),
                "p2p".into(),
                None,
                "看看".into(),
                None,
            ))
            .await;
        let _ = acp_wait_pending(&fixture.client, 1).await;
        let mut seen = std::collections::HashSet::new();
        fixture
            .app
            .permission
            .sweep(&fixture.app.flow_handles(), &mut seen)
            .await;
        let cards = fixture.platform.sent_cards().await;
        let card = cards
            .iter()
            .find(|card| card_text(card).contains("权限请求"))
            .unwrap_or_else(|| panic!("{name}: permission card missing"));
        let text = card_text(card);
        for needle in ["**✅ 已批准**", "[批准](https://attacker)"] {
            assert!(
                markdown_line_inside_code_fence(&text, needle),
                "{name}: `{needle}` escaped the code fence into live markdown: {text}"
            );
        }
        assert!(
            !text.contains(&"`".repeat(crate::feishu::card::sanitize::FENCE_RUN_CAP + 1)),
            "{name}: no fence may exceed FENCE_RUN_CAP: {text}"
        );
    }
}

fn attachment_turn_args(capabilities: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = capabilities
        .iter()
        .map(|capability| capability.to_string())
        .collect();
    args.push("--prompt-update".to_string());
    args.push(update(json!({
        "sessionUpdate": "agent_message_chunk",
        "content": { "type": "text", "text": "附件已收到" }
    })));
    args
}

fn incoming_with_image_and_text_file(text: &str, message_id: &str) -> crate::bridge::IncomingMessage {
    let mut message = incoming(
        message_id.into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        text.into(),
        None,
    );
    message.images = vec![crate::feishu::client::ImageAttachment {
        mime: "image/png".into(),
        data: b"png".to_vec(),
    }];
    message.files = vec![crate::feishu::client::FileAttachment {
        mime: "text/plain".into(),
        name: "notes.md".into(),
        data: b"hello".to_vec(),
    }];
    message
}

fn bridge_prompt_blocks(fake: &FakeAcpAgent) -> Vec<serde_json::Value> {
    fake.requests()
        .into_iter()
        .filter(|(method, _)| method == "session/prompt")
        .map(|(_, request)| request["params"]["prompt"].clone())
        .collect()
}

fn bridge_block_types(blocks: &serde_json::Value) -> Vec<&str> {
    blocks
        .as_array()
        .expect("prompt blocks array")
        .iter()
        .filter_map(|block| block["type"].as_str())
        .collect()
}

#[tokio::test]
async fn bridge_text_only_prompt_sends_only_a_text_block() {
    let fixture = acp_bridge_app(&attachment_turn_args(&[
        "--prompt-image",
        "--prompt-embedded-context",
    ]))
    .await;
    fixture
        .app
        .handle_message(incoming(
            "msg_1".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "只要文字".into(),
            None,
        ))
        .await;

    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    let prompts = bridge_prompt_blocks(&fixture.fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(bridge_block_types(&prompts[0]), vec!["text"]);
}

#[tokio::test]
async fn bridge_image_and_embedded_context_agent_receives_image_and_resource_blocks() {
    let fixture = acp_bridge_app(&attachment_turn_args(&[
        "--prompt-image",
        "--prompt-embedded-context",
    ]))
    .await;
    fixture
        .app
        .handle_message(incoming_with_image_and_text_file(
            "[图片]\n[文件: notes.md]",
            "msg_1",
        ))
        .await;

    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    let prompts = bridge_prompt_blocks(&fixture.fake);
    assert_eq!(prompts.len(), 1);
    let blocks = prompts[0].as_array().expect("blocks");
    assert_eq!(bridge_block_types(&prompts[0]), vec!["text", "image", "resource"]);
    assert_eq!(blocks[1]["data"], json!("cG5n"));
    assert_eq!(blocks[1]["mimeType"], json!("image/png"));
    assert_eq!(blocks[2]["resource"]["text"], json!("hello"));
    assert_eq!(blocks[2]["resource"]["mimeType"], json!("text/plain"));
}

#[tokio::test]
async fn bridge_baseline_agent_degrades_attachments_to_resource_links() {
    let fixture = acp_bridge_app(&attachment_turn_args(&[])).await;
    fixture
        .app
        .handle_message(incoming_with_image_and_text_file(
            "[图片]\n[文件: notes.md]",
            "msg_1",
        ))
        .await;

    assert_eq!(card_header(&final_card(&fixture.platform).await), "✅ 完成");
    let prompts = bridge_prompt_blocks(&fixture.fake);
    assert_eq!(prompts.len(), 1);
    let blocks = prompts[0].as_array().expect("blocks");
    assert_eq!(
        bridge_block_types(&prompts[0]),
        vec!["text", "resource_link", "resource_link"]
    );
    assert_eq!(blocks[1]["uri"], json!("data:image/png;base64,cG5n"));
    assert_eq!(blocks[1]["mimeType"], json!("image/png"));
    assert_eq!(blocks[2]["uri"], json!("data:text/plain;base64,aGVsbG8="));
    assert_eq!(blocks[2]["name"], json!("notes.md"));
    assert_eq!(blocks[2]["mimeType"], json!("text/plain"));
}
