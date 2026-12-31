//! `/settings` Session Config Option card, callbacks, capability gates and
//! Session Card entry (ADR-0147 ticket #1597).

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionGroup, SessionConfigOptionKind,
    SessionConfigOptionValue,
};
use crate::bridge::snapshot::SnapshotData;
use crate::bridge::test_support::*;

fn choice(value: &str, name: &str, description: Option<&str>) -> SessionConfigOptionChoice {
    SessionConfigOptionChoice {
        value: value.into(),
        name: name.into(),
        description: description.map(str::to_string),
    }
}

fn sample_options() -> Vec<SessionConfigOption> {
    vec![
        SessionConfigOption {
            id: "speed".into(),
            name: "Speed".into(),
            description: Some("Response speed".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::Select,
            current_value: SessionConfigOptionValue::Select("fast".into()),
            options: vec![
                choice("fast", "Fast", Some("Low latency")),
                choice("balanced", "Balanced", None),
            ],
            groups: Vec::new(),
        },
        SessionConfigOption {
            id: "reasoning".into(),
            name: "Reasoning".into(),
            description: Some("Thinking depth".into()),
            category: Some("thought_level".into()),
            kind: SessionConfigOptionKind::GroupedSelect,
            current_value: SessionConfigOptionValue::Select("high".into()),
            options: Vec::new(),
            groups: vec![
                SessionConfigOptionGroup {
                    group: "standard".into(),
                    name: "Standard".into(),
                    description: Some("Normal".into()),
                    options: vec![choice("low", "Low", None), choice("high", "High", None)],
                },
                SessionConfigOptionGroup {
                    group: "extended".into(),
                    name: "Extended".into(),
                    description: None,
                    options: vec![choice("max", "Max", None)],
                },
            ],
        },
        SessionConfigOption {
            id: "auto_approve".into(),
            name: "Auto approve".into(),
            description: Some("Skip permission cards".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::Boolean,
            current_value: SessionConfigOptionValue::Bool(true),
            options: Vec::new(),
            groups: Vec::new(),
        },
    ]
}

async fn settings_fixture(
    capabilities: crate::backend::AgentCapabilities,
    options: Option<Vec<SessionConfigOption>>,
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::bridge::handler::App>,
    std::sync::Arc<RecordingPlatform>,
    MockBackendHandle,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.capabilities = capabilities;
    if let Some(options) = options {
        backend.with_session_config_options("ses_test", options);
    }
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    (dir, app, platform, MockBackendHandle { calls })
}

struct MockBackendHandle {
    calls: std::sync::Arc<tokio::sync::Mutex<Vec<SetConfigOptionCall>>>,
}

async fn reply_card_after_command(
    app: &std::sync::Arc<crate::bridge::handler::App>,
    platform: &RecordingPlatform,
    command: &str,
    message_id: &str,
) -> serde_json::Value {
    send_command(app, command, message_id).await;
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("command reply card")
}

#[tokio::test]
async fn settings_card_pins_json_callbacks_and_selection_write() {
    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings").await;
    assert_eq!(card_header(&card), "⚙️ 会话设置");
    let text = card_text(&card);
    assert!(text.contains("`ses_test`"), "names the active Session: {text}");
    let speed = text.find("Speed").unwrap();
    let reasoning = text.find("Reasoning").unwrap();
    let boolean = text.find("Auto approve").unwrap();
    assert!(speed < reasoning && reasoning < boolean, "agent order: {text}");
    for expected in [
        "Response speed",
        "Thinking depth",
        "Skip permission cards",
        "Standard",
        "Normal",
        "Extended",
        "Fast",
        "Low latency",
        "Balanced",
        "Low",
        "High",
        "Max",
        "开启",
        "关闭",
    ] {
        assert!(
            text.contains(expected),
            "missing {expected:?} in /settings card: {text}"
        );
    }

    let pick = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["option_id"] == "speed" && button["value"]["value"] == "balanced")
        .expect("select button");
    assert_eq!(
        value_keys(&pick["value"]),
        [
            "action",
            "chat_id",
            "op",
            "option_id",
            "session_id",
            "thread_id",
            "value"
        ]
    );
    assert_eq!(pick["value"]["action"], "settings");
    assert_eq!(pick["value"]["op"], "select");
    assert_eq!(pick["value"]["session_id"], "ses_test");
    assert_eq!(pick["value"]["option_id"], "speed");
    assert_eq!(pick["value"]["value"], "balanced");

    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("select click acks");
    let updated = ack.card.expect("the updated settings card replaces the click");
    assert!(card_text(&updated).contains("当前：Balanced"), "{updated}");
    let calls = handle.calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "ses_test");
    assert_eq!(calls[0].1, "speed");
    assert_eq!(calls[0].2, SessionConfigOptionValue::Select("balanced".into()));

    let false_button = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["option_id"] == "auto_approve" && button["value"]["value"] == false)
        .expect("boolean false button");
    let ack = app
        .host_action(false_button["value"].clone())
        .await
        .expect("boolean click acks");
    assert!(ack.card.is_some());
    let calls = handle.calls.lock().await.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1, "auto_approve");
    assert_eq!(calls[1].2, SessionConfigOptionValue::Bool(false));
}

#[tokio::test]
async fn settings_command_and_clicks_obey_the_settings_capability_gate() {
    let mut capabilities = crate::backend::AgentCapabilities::full();
    capabilities.settings = false;
    let (_dir, app, platform, _handle) = settings_fixture(capabilities, Some(sample_options())).await;
    send_command(&app, "/settings", "msg_settings_absent").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("不提供会话设置") && text.contains("`/settings` 不可用"),
        "the command reports the absent surface: {text}"
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .all(|call| !matches!(call, PlatformCall::ReplyCard { .. })),
        "no empty settings card is posted"
    );
    let ack = app
        .host_action(serde_json::json!({
            "action": "settings",
            "op": "select",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "session_id": "ses_test",
            "option_id": "speed",
            "value": "balanced",
        }))
        .await;
    assert!(ack.is_none(), "a settings click on an absent surface is refused");
}

#[tokio::test]
async fn model_command_and_clicks_obey_the_models_capability_gate() {
    let mut capabilities = crate::backend::AgentCapabilities::full();
    capabilities.models = false;
    let (_dir, app, platform, _handle) = settings_fixture(capabilities, None).await;
    send_command(&app, "/model", "msg_model_absent").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("不提供模型选择") && text.contains("`/model` 不可用"),
        "the command reports the absent surface: {text}"
    );
    let ack = app
        .host_action(serde_json::json!({
            "action": "model",
            "level": "model",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "value": "provider/model",
        }))
        .await;
    assert!(ack.is_none(), "a model click on an absent surface is refused");
}

#[tokio::test]
async fn session_card_shows_the_config_summary_entry_only_for_settings_options() {
    let make_read = |options: Option<Vec<SessionConfigOption>>| {
        let mut read = SnapshotData {
            session_id: "ses_test".into(),
            directory: "/work".into(),
            status: Some(crate::backend::types::SessionStatus::Idle),
            waiting: false,
            pending: Vec::new(),
            tail: Vec::new(),
            newest_user_anchor: None,
            newest_user_is_cola_authored: false,
            capabilities: None,
            thread_settings: None,
            config_options: options,
        };
        read.config_options = read.config_options.take();
        read
    };
    let read = make_read(Some(sample_options()));
    let card = crate::feishu::card::session::build_idle_card(&read);
    let text = card_text(&card);
    assert!(text.contains("**会话设置**"), "{text}");
    assert!(text.contains("Speed：Fast"), "{text}");
    assert!(text.contains("Auto approve：开启"), "{text}");
    assert!(
        text.contains("`/settings`"),
        "the entry points to /settings: {text}"
    );

    let model_only = vec![SessionConfigOption {
        id: "model".into(),
        name: "Model".into(),
        description: None,
        category: Some("model".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("m".into()),
        options: vec![choice("m", "M", None)],
        groups: Vec::new(),
    }];
    for absent in [make_read(None), make_read(Some(model_only))] {
        let text = card_text(&crate::feishu::card::session::build_idle_card(&absent));
        assert!(
            !text.contains("**会话设置**"),
            "no entry without /settings options: {text}"
        );
    }
}

#[tokio::test]
async fn card_read_summarizes_session_config_options() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    send_command(&app, "/card", "msg_card_settings").await;
    let cards = platform.replied_cards().await;
    let card = cards.last().expect("a Session Card is posted");
    let text = card_text(card);
    assert!(text.contains("**会话设置**：Speed：Fast"), "{text}");
    assert!(text.contains("Reasoning：High"), "{text}");
    assert!(text.contains("Auto approve：开启"), "{text}");
    assert!(text.contains("`/settings`"), "{text}");
}
