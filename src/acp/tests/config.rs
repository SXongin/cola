//! Session Config Options and legacy modes: ACP wire seam, Backend seam and
//! bridge/card tests (ADR-0147 ticket #1597).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::ModelSurfaceQuery;
use crate::backend::types::{
    CreateSessionInput, Location, SessionConfigOptionKind, SessionConfigOptionValue, SessionStatus,
};
use crate::backend::{Backend, ServerLifecycle};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    HostCardAction, PlatformCall, RecordingPlatform, card_buttons, card_text, seed_pending, seed_session,
    send_command, test_config,
};
use crate::state::StateLayout;

use super::agent::{FakeAcpAgent, config_with_args, update};
use super::wait_until;

fn arg(value: &str) -> String {
    value.to_string()
}

fn select_option(id: &str, name: &str, category: &str, current: &str, choices: Value) -> String {
    json!({
        "id": id,
        "name": name,
        "description": format!("{name} description"),
        "category": category,
        "type": "select",
        "currentValue": current,
        "options": choices,
    })
    .to_string()
}

fn grouped_option(id: &str, name: &str, category: &str, current: &str) -> String {
    json!({
        "id": id,
        "name": name,
        "description": format!("{name} description"),
        "category": category,
        "type": "select",
        "currentValue": current,
        "options": [
            {
                "group": "standard",
                "name": "Standard",
                "description": "Standard choices",
                "options": [
                    { "value": "low", "name": "Low", "description": "Quick" },
                    { "value": "high", "name": "High" }
                ]
            },
            {
                "group": "extended",
                "name": "Extended",
                "options": [{ "value": "max", "name": "Max" }]
            }
        ],
    })
    .to_string()
}

fn boolean_option(id: &str, name: &str, category: &str, current: bool) -> String {
    json!({
        "id": id,
        "name": name,
        "description": format!("{name} description"),
        "category": category,
        "type": "boolean",
        "currentValue": current,
    })
    .to_string()
}

fn choices(pairs: &[(&str, &str)]) -> Value {
    Value::Array(
        pairs
            .iter()
            .map(|(value, name)| json!({ "value": value, "name": name }))
            .collect(),
    )
}

async fn create_session(client: &AcpClient, directory: &str) -> String {
    client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: directory.to_string(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
            origin_thread: None,
        })
        .await
        .expect("create_session")
        .id
}

fn config_args(options: &[String]) -> Vec<String> {
    let mut args = Vec::new();
    for option in options {
        args.push(arg("--config-option"));
        args.push(option.clone());
    }
    args
}

async fn wait_idle(client: &AcpClient, session_id: &str) {
    wait_until("session idle", || async {
        (client.session_status(session_id, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
}

async fn wait_backend_idle(app: &Arc<App>, session_id: &str) {
    wait_until("session idle", || async {
        (Backend::session_status(&*app.client, session_id, None)
            .await
            .ok()
            .flatten()
            == Some(SessionStatus::Idle))
        .then_some(())
    })
    .await;
}

fn request_count(fake: &FakeAcpAgent, method: &str) -> usize {
    fake.requests()
        .into_iter()
        .filter(|(seen, _)| seen == method)
        .count()
}

#[tokio::test]
async fn session_config_options_expose_select_grouped_boolean_and_capabilities() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        grouped_option("reasoning", "Reasoning", "thought_level", "high"),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let state = client
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("config options read")
        .expect("ACP advertises config options");
    assert_eq!(state.len(), 3, "agent order is preserved: {state:?}");
    assert_eq!(state[0].id, "speed");
    assert_eq!(state[0].name, "Speed");
    assert_eq!(state[0].description.as_deref(), Some("Speed description"));
    assert_eq!(state[0].category.as_deref(), Some("other"));
    assert_eq!(state[0].kind, SessionConfigOptionKind::Select);
    assert_eq!(
        state[0].current_value,
        SessionConfigOptionValue::Select("fast".to_string())
    );
    assert_eq!(state[0].options.len(), 2);
    assert_eq!(state[0].options[1].name, "Balanced");

    assert_eq!(state[1].kind, SessionConfigOptionKind::GroupedSelect);
    assert_eq!(state[1].groups.len(), 2);
    assert_eq!(state[1].groups[0].name, "Standard");
    assert_eq!(
        state[1].groups[0].description.as_deref(),
        Some("Standard choices")
    );
    assert_eq!(state[1].choices().len(), 3);
    assert_eq!(state[1].choices()[2].value, "max");

    assert_eq!(state[2].kind, SessionConfigOptionKind::Boolean);
    assert_eq!(state[2].current_value, SessionConfigOptionValue::Bool(true));

    let capabilities = client.capabilities();
    assert!(capabilities.settings);
    assert!(!capabilities.models);
    assert!(!capabilities.modes);
}

#[tokio::test]
async fn session_without_config_options_answers_not_applicable() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    assert_eq!(
        client
            .session_config_options(&session_id, Some(&directory))
            .await
            .expect("no-options read"),
        None
    );
    let capabilities = client.capabilities();
    assert!(!capabilities.settings);
    assert!(!capabilities.models);
    assert!(!capabilities.modes);
}

#[tokio::test]
async fn config_option_update_replaces_complete_option_state() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let updated = Value::Array(vec![
        json!({
            "id": "reasoning",
            "name": "Reasoning",
            "category": "thought_level",
            "type": "select",
            "currentValue": "max",
            "options": [{ "value": "max", "name": "Max" }]
        }),
        json!({
            "id": "auto_approve",
            "name": "Auto approve",
            "category": "other",
            "type": "boolean",
            "currentValue": false
        }),
    ]);
    let mut args = config_args(&options);
    args.push(arg("--prompt-update"));
    args.push(update(json!({
        "sessionUpdate": "config_option_update",
        "configOptions": updated,
    })));
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    client
        .prompt(
            &session_id,
            "hi",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_config_update"),
        )
        .await
        .expect("prompt");
    wait_idle(&client, &session_id).await;

    let state = client
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("read after update")
        .expect("options remain");
    assert_eq!(state.len(), 2, "the update is a complete replacement: {state:?}");
    assert_eq!(state[0].id, "reasoning");
    assert_eq!(
        state[0].current_value,
        SessionConfigOptionValue::Select("max".to_string())
    );
    assert_eq!(state[1].id, "auto_approve");
    assert_eq!(state[1].current_value, SessionConfigOptionValue::Bool(false));
    assert!(
        state.iter().all(|option| option.id != "speed"),
        "an omitted option is removed: {state:?}"
    );
}

#[tokio::test]
async fn set_config_option_writes_select_and_boolean_and_applies_the_response() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let after = Value::Array(vec![
        json!({
            "id": "speed",
            "name": "Speed",
            "category": "other",
            "type": "select",
            "currentValue": "balanced",
            "options": [
                { "value": "fast", "name": "Fast" },
                { "value": "balanced", "name": "Balanced" }
            ]
        }),
        json!({
            "id": "auto_approve",
            "name": "Auto approve",
            "category": "other",
            "type": "boolean",
            "currentValue": false
        }),
    ]);
    let mut args = config_args(&options);
    args.push(arg("--config-set-result"));
    args.push(after.to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let updated = client
        .set_session_config_option(
            &session_id,
            "speed",
            &SessionConfigOptionValue::Select("balanced".to_string()),
            Some(&directory),
        )
        .await
        .expect("select write")
        .expect("options returned");
    assert_eq!(
        updated[0].current_value,
        SessionConfigOptionValue::Select("balanced".into())
    );

    let updated = client
        .set_session_config_option(
            &session_id,
            "auto_approve",
            &SessionConfigOptionValue::Bool(false),
            Some(&directory),
        )
        .await
        .expect("boolean write")
        .expect("options returned");
    assert_eq!(updated[1].current_value, SessionConfigOptionValue::Bool(false));

    let requests: Vec<Value> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/set_config_option")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["params"]["sessionId"],
        request_wire_id(&requests[0], &session_id)
    );
    assert_eq!(requests[0]["params"]["configId"], "speed");
    assert_eq!(requests[0]["params"]["value"], "balanced");
    assert!(requests[0]["params"].get("type").is_none());
    assert_eq!(requests[1]["params"]["configId"], "auto_approve");
    assert_eq!(requests[1]["params"]["type"], "boolean");
    assert_eq!(requests[1]["params"]["value"], false);
}

fn request_wire_id(request: &Value, session_id: &str) -> String {
    request["params"]["sessionId"]
        .as_str()
        .unwrap_or(session_id)
        .to_string()
}

#[tokio::test]
async fn dependent_option_update_on_set_replaces_choices_and_current_value() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
        ),
        select_option(
            "reasoning",
            "Reasoning",
            "thought_level",
            "low",
            choices(&[("low", "Low"), ("high", "High")]),
        ),
    ];
    let updated = Value::Array(vec![
        json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "model-b",
            "options": [
                { "value": "model-a", "name": "Model A" },
                { "value": "model-b", "name": "Model B" }
            ]
        }),
        json!({
            "id": "reasoning",
            "name": "Reasoning",
            "category": "thought_level",
            "type": "select",
            "currentValue": "ultra",
            "options": [
                { "value": "ultra", "name": "Ultra" },
                { "value": "max", "name": "Max" }
            ]
        }),
    ]);
    let mut args = config_args(&options);
    args.push(arg("--config-set-result"));
    args.push(updated.to_string());
    args.push(arg("--config-update-on-set"));
    args.push(updated.to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let updated = client
        .set_session_config_option(
            &session_id,
            "model",
            &SessionConfigOptionValue::Select("model-b".to_string()),
            Some(&directory),
        )
        .await
        .expect("model option write")
        .expect("updated options");
    let reasoning = updated
        .iter()
        .find(|option| option.id == "reasoning")
        .expect("dependent option present");
    assert_eq!(
        reasoning.current_value,
        SessionConfigOptionValue::Select("ultra".to_string())
    );
    assert_eq!(
        reasoning
            .options
            .iter()
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>(),
        vec!["ultra", "max"],
        "the dependent option's choices are replaced"
    );
}

#[tokio::test]
async fn legacy_modes_feed_mode_surface_and_pick_writes_set_mode() {
    let fake = FakeAcpAgent::new();
    let modes = json!({
        "currentModeId": "code",
        "availableModes": [
            { "id": "code", "name": "Code" },
            { "id": "architect", "name": "Architect", "description": "Plan first" }
        ],
    });
    let args = vec![arg("--config-modes"), modes.to_string()];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let option = Backend::session_mode_option(&client, &session_id, None)
        .await
        .expect("mode option read")
        .expect("legacy modes feed /mode");
    assert_eq!(option.id, "mode");
    assert_eq!(option.category.as_deref(), Some("mode"));
    assert_eq!(
        option
            .choices()
            .iter()
            .map(|choice| choice.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Code", "Architect"]
    );
    assert_eq!(
        option
            .choices()
            .into_iter()
            .find(|choice| choice.name == "Architect")
            .unwrap()
            .description
            .as_deref(),
        Some("Plan first")
    );
    assert_eq!(
        option.current_value,
        SessionConfigOptionValue::Select("code".into())
    );
    assert!(!client.capabilities().modes, "ACP has no agent picker");
    assert!(
        !Backend::session_supports_agent(&client, Some(&session_id), None)
            .await
            .expect("agent gate")
    );

    let updated = Backend::set_session_mode(&client, &session_id, "Architect", None)
        .await
        .expect("legacy mode switch")
        .expect("updated legacy mode option");
    assert_eq!(
        updated.current_value,
        SessionConfigOptionValue::Select("architect".into())
    );
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/set_mode")
        .map(|(_, request)| request)
        .expect("session/set_mode wire call");
    assert_eq!(request["params"]["modeId"], "architect");
    assert_eq!(request_count(&fake, "session/set_config_option"), 0);
}

#[tokio::test]
async fn mode_config_option_feeds_mode_surface_and_pick_writes_config_option() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "code",
        choices(&[("code", "Code"), ("architect", "Architect")]),
    )];
    let after = Value::Array(vec![json!({
        "id": "mode",
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": "architect",
        "options": [
            { "value": "code", "name": "Code" },
            { "value": "architect", "name": "Architect" }
        ]
    })]);
    let mut args = config_args(&options);
    args.push(arg("--config-set-result"));
    args.push(after.to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let option = Backend::session_mode_option(&client, &session_id, None)
        .await
        .expect("mode option read")
        .expect("mode config option feeds /mode");
    assert_eq!(
        option
            .choices()
            .iter()
            .map(|choice| choice.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Code", "Architect"]
    );
    assert!(!client.capabilities().modes, "ACP has no agent picker");
    assert!(!client.capabilities().models);
    let updated = Backend::set_session_mode(&client, &session_id, "Architect", None)
        .await
        .expect("mode option switch")
        .expect("updated mode option");
    assert_eq!(
        updated.current_value,
        SessionConfigOptionValue::Select("architect".into())
    );
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/set_config_option")
        .map(|(_, request)| request)
        .expect("session/set_config_option wire call");
    assert_eq!(request["params"]["configId"], "mode");
    assert_eq!(request["params"]["value"], "architect");
    assert_eq!(request_count(&fake, "session/set_mode"), 0);
}

#[tokio::test]
async fn model_category_option_feeds_model_surface_without_provider_tree() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "claude-sonnet",
        choices(&[("claude-sonnet", "Claude Sonnet"), ("openai/gpt-5", "GPT-5")]),
    )];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    assert!(client.capabilities().models);
    assert!(!client.capabilities().settings);
    let surface = client
        .model_surface(ModelSurfaceQuery {
            session_id: Some(&session_id),
            directory: Some(&directory),
            ..Default::default()
        })
        .await;
    assert_eq!(
        surface.current.as_ref().map(|current| current.label.as_str()),
        Some("Claude Sonnet")
    );
    assert_eq!(surface.scopes.len(), 1, "one flat scope, no provider tree");
    let scope = &surface.scopes[0];
    assert_eq!(scope.id, "model");
    assert_eq!(scope.pick, crate::backend::types::PickKind::ConfigOption);
    assert_eq!(
        scope
            .options
            .iter()
            .map(|option| option.callback_value())
            .collect::<Vec<_>>(),
        vec!["claude-sonnet", "openai/gpt-5"]
    );
    assert_eq!(scope.options[1].display_label(), "GPT-5");
}

#[tokio::test]
async fn model_config_option_supplies_current_selection_for_status() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "deepseek/deepseek-chat",
        choices(&[("deepseek/deepseek-chat", "DeepSeek Chat")]),
    )];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let selection = client
        .current_model_selection(&session_id, Some(&directory))
        .await
        .expect("model option supplies the current selection");
    assert_eq!(selection.provider_id, "deepseek");
    assert_eq!(selection.id, "deepseek-chat");
}

#[tokio::test]
async fn current_model_selection_splits_colon_provider_prefix() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "deepseek:deepseek-flash",
        choices(&[("deepseek:deepseek-flash", "DeepSeek · deepseek-flash")]),
    )];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let selection = client
        .current_model_selection(&session_id, Some(&directory))
        .await
        .expect("colon-prefixed model option supplies the current selection");
    assert_eq!(selection.provider_id, "deepseek");
    assert_eq!(selection.id, "deepseek-flash");
}

#[tokio::test]
async fn prompt_with_model_footer_snapshots_the_prompt_lock_model_and_variant() {
    let updated = Value::Array(vec![
        json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "model-b",
            "options": [
                { "value": "model-a", "name": "Model A" },
                { "value": "model-b", "name": "Model B" }
            ]
        }),
        json!({
            "id": "reasoning",
            "name": "Reasoning",
            "category": "thought_level",
            "type": "select",
            "currentValue": "high",
            "options": [
                { "value": "low", "name": "Low" },
                { "value": "high", "name": "High" }
            ]
        }),
    ]);
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
        ),
        select_option(
            "reasoning",
            "Reasoning",
            "thought_level",
            "low",
            choices(&[("low", "Low"), ("high", "High")]),
        ),
    ];
    let mut args = config_args(&options);
    args.extend([
        arg("--set-config-delay-ms"),
        arg("300"),
        arg("--config-set-result"),
        updated.to_string(),
    ]);
    let fake = FakeAcpAgent::new();
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let setter = {
        let client = Arc::clone(&client);
        let directory = directory.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            client
                .set_session_config_option(
                    &session_id,
                    "model",
                    &SessionConfigOptionValue::Select("model-b".into()),
                    Some(&directory),
                )
                .await
        })
    };
    fake.wait_for_requests("session/set_config_option", 1).await;
    let footer = client
        .prompt_with_model_footer(
            &session_id,
            "hi",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_prompt_footer_snapshot"),
        )
        .await
        .expect("prompt")
        .expect("ACP footer snapshot");
    setter
        .await
        .expect("set task")
        .expect("set config")
        .expect("updated options");
    assert_eq!(footer.label, "Model B");
    assert_eq!(footer.variant.as_deref(), Some("high"));
}

#[tokio::test]
async fn status_command_reports_the_acp_model_config_option_current_value() {
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "deepseek/deepseek-chat",
        choices(&[("deepseek/deepseek-chat", "DeepSeek Chat")]),
    )];
    let args = config_args(&options);
    let (_fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;

    send_command(&app, "/status", "msg_status").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前：DeepSeek Chat"),
        "/status reports the ACP model config option choice name: {text}"
    );
}

#[tokio::test]
async fn status_command_uses_the_agent_model_choice_label_for_custom_colon_values() {
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "custom:deepseek:deepseek-flash",
        choices(&[
            (
                "custom:deepseek:deepseek-flash",
                "custom:deepseek · deepseek-flash",
            ),
            ("deepseek:deepseek-flash", "DeepSeek · deepseek-flash"),
        ]),
    )];
    let args = config_args(&options);
    let (_fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/status", "msg_status").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前：custom:deepseek · deepseek-flash"),
        "/status shows Hermes's choice name instead of splitting the opaque value: {text}"
    );
    assert!(
        !text.contains("custom/deepseek:deepseek-flash"),
        "status must not invent a provider/model split from the ACP value: {text}"
    );
}

#[tokio::test]
async fn status_command_falls_back_to_the_raw_model_value_without_a_choice_label() {
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "raw:opaque:value",
        choices(&[("other", "Other")]),
    )];
    let args = config_args(&options);
    let (_fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/status", "msg_status").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前：raw:opaque:value"),
        "/status falls back to the raw opaque value when no choice matches: {text}"
    );
    assert!(
        !text.contains("raw/opaque:value"),
        "status must not split an unmatched opaque value: {text}"
    );
}

#[tokio::test]
async fn status_command_reports_acp_thought_level_config_option_on_current_model() {
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "deepseek/deepseek-chat",
            choices(&[("deepseek/deepseek-chat", "DeepSeek Chat")]),
        ),
        select_option(
            "reasoning",
            "Reasoning",
            "thought_level",
            "high",
            choices(&[("low", "Low"), ("high", "High")]),
        ),
    ];
    let args = config_args(&options);
    let (_fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/status", "msg_status").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前：DeepSeek Chat@high"),
        "/status includes the ACP thought_level config option: {text}"
    );
    assert!(
        !text.contains("Agent："),
        "/status does not present an ACP session as an agent selection: {text}"
    );
}

fn config_bridge_args() -> Vec<String> {
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        grouped_option("reasoning", "Reasoning", "other", "high"),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    config_args(&options)
}

async fn acp_bridge_app(args: &[String]) -> (FakeAcpAgent, Arc<App>, Arc<RecordingPlatform>, String, String) {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let client = Arc::new(AcpClient::new(config_with_args(&fake, args)));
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
    seed_session(&app, &session_id, &project).await;
    (fake, app, platform, session_id, project)
}

#[tokio::test]
async fn settings_card_renders_agent_order_labels_descriptions_and_writes_selection() {
    let args = config_bridge_args();
    let (fake, app, platform, session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/settings", "msg_settings").await;
    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .find_map(|call| match call {
            crate::bridge::test_support::PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("settings card");
    let header = crate::bridge::test_support::card_header(&card);
    assert_eq!(header, "⚙️ 会话设置");
    let text = card_text(&card);
    assert!(
        text.contains(&session_id),
        "the card names the active Session: {text}"
    );
    let speed = text.find("Speed").expect("Speed option");
    let reasoning = text.find("Reasoning").expect("Reasoning option");
    let auto_approve = text.find("Auto approve").expect("boolean option");
    assert!(
        speed < reasoning && reasoning < auto_approve,
        "agent order: {text}"
    );
    for expected in [
        "Speed description",
        "Reasoning description",
        "Auto approve description",
        "Standard",
        "Standard choices",
        "Extended",
        "Fast",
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

    let pick =
        crate::bridge::test_support::card_button_by_label(&card, "Balanced").expect("speed pick button");
    assert_eq!(
        crate::bridge::test_support::value_keys(&pick["value"]),
        [
            "action",
            "chat_id",
            "choice",
            "op",
            "page",
            "page_token",
            "thread_id"
        ]
    );
    assert_eq!(pick["value"]["action"], "settings");
    assert_eq!(pick["value"]["op"], "select");
    assert_eq!(pick["value"]["chat_id"], "chat_1");
    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("settings click ack");
    assert!(
        ack.card.is_some(),
        "the click replaces the card with the updated state"
    );
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/set_config_option")
        .map(|(_, request)| request)
        .expect("session/set_config_option wire call");
    assert_eq!(request["params"]["configId"], "speed");
    assert_eq!(request["params"]["value"], "balanced");

    let boolean_pick =
        crate::bridge::test_support::card_button_by_label(&card, "关闭").expect("boolean false button");
    app.host_action(boolean_pick["value"].clone())
        .await
        .expect("boolean click ack");
    wait_until("boolean config option wire write", || async {
        (fake
            .requests()
            .into_iter()
            .filter(|(method, _)| method == "session/set_config_option")
            .count()
            >= 2)
            .then_some(())
    })
    .await;
    let boolean_request = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/set_config_option")
        .map(|(_, request)| request)
        .nth(1)
        .expect("second config option write");
    assert_eq!(boolean_request["params"]["configId"], "auto_approve");
    assert_eq!(boolean_request["params"]["type"], "boolean");
    assert_eq!(boolean_request["params"]["value"], false);
}

#[tokio::test]
async fn settings_card_reflects_config_option_update() {
    let updated = Value::Array(vec![json!({
        "id": "speed",
        "name": "Speed",
        "description": "Updated speed",
        "category": "other",
        "type": "select",
        "currentValue": "slow",
        "options": [
            { "value": "fast", "name": "Fast" },
            { "value": "slow", "name": "Slow" }
        ]
    })]);
    let mut args = config_bridge_args();
    args.push(arg("--prompt-update"));
    args.push(update(json!({
        "sessionUpdate": "config_option_update",
        "configOptions": updated,
    })));
    let (_fake, app, platform, session_id, _project) = acp_bridge_app(&args).await;
    app.client
        .prompt(
            &session_id,
            "hi",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_settings_update"),
        )
        .await
        .expect("prompt");
    wait_backend_idle(&app, &session_id).await;
    send_command(&app, "/settings", "msg_settings_after_update").await;
    let calls = platform.calls.lock().await.clone();
    let card = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            crate::bridge::test_support::PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("settings card after update");
    let text = card_text(&card);
    assert!(text.contains("Updated speed"), "{text}");
    assert!(
        text.contains("Slow"),
        "the updated current choice renders: {text}"
    );
    assert!(
        !text.contains("Reasoning") && !text.contains("Auto approve"),
        "the complete replacement removes old options: {text}"
    );
}

#[tokio::test]
async fn model_and_mode_picks_write_their_acp_config_options() {
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "claude-sonnet",
            choices(&[("claude-sonnet", "Claude Sonnet"), ("openai/gpt-5", "GPT-5")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("architect", "Architect")]),
        ),
    ];
    let args = config_args(&options);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;

    send_command(&app, "/model", "msg_model_card").await;
    let calls = platform.calls.lock().await.clone();
    let model_card = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            crate::bridge::test_support::PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("model card");
    assert!(card_text(&model_card).contains("Claude Sonnet"));
    let model_pick = card_buttons(&model_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "model" && button["value"]["value"] == "openai/gpt-5")
        .expect("model option button");
    app.host_action(model_pick["value"].clone())
        .await
        .expect("model pick ack");
    wait_until("model config option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model"
                    && request["params"]["value"] == "openai/gpt-5"
            })
            .then_some(())
    })
    .await;

    send_command(&app, "/mode", "msg_mode_card").await;
    let calls = platform.calls.lock().await.clone();
    let mode_card = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            crate::bridge::test_support::PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("mode card");
    assert!(card_text(&mode_card).contains("Architect"));
    let mode_pick = card_buttons(&mode_card)
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "mode"
                && button["value"]["op"] == "choose"
                && button["value"]["value"] == "architect"
        })
        .expect("mode option button");
    app.host_action_on_message(mode_pick["value"].clone(), "msg_mode_card_click")
        .await
        .expect("mode pick ack");
    wait_until("mode config option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "architect"
            })
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn duplicate_mode_display_names_select_each_distinct_value() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "plan-a",
        choices(&[("plan-a", "Plan"), ("plan-b", "Plan")]),
    )];
    let after = Value::Array(vec![json!({
        "id": "mode",
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": "plan-b",
        "options": [
            { "value": "plan-a", "name": "Plan" },
            { "value": "plan-b", "name": "Plan" }
        ]
    })]);
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), after.to_string()]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode", "msg_mode_duplicate").await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("mode card");
    let text = card_text(&card);
    assert!(
        text.contains("Plan — plan-a") && text.contains("Plan — plan-b"),
        "duplicate display names are disambiguated: {text}"
    );
    let buttons = card_buttons(&card)
        .into_iter()
        .filter(|button| button["value"]["action"] == "mode" && button["value"]["op"] == "choose")
        .collect::<Vec<_>>();
    assert_eq!(buttons.len(), 2, "both mode choices render: {buttons:?}");
    let second = buttons
        .into_iter()
        .find(|button| button["value"]["value"] == "plan-b")
        .expect("second duplicate-name choice carries its exact value");
    app.host_action_on_message(second["value"].clone(), "msg_mode_duplicate_click")
        .await
        .expect("duplicate-name pick acks");
    wait_until("plan-b mode write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "plan-b"
            })
            .then_some(())
    })
    .await;
    let refreshed = wait_until("refreshed mode card shows plan-b", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .rev()
            .find_map(|call| match call {
                PlatformCall::UpdateMessage { message_id, card }
                    if message_id == "msg_mode_duplicate_click" =>
                {
                    card_text(card).contains("plan-b").then(|| card.clone())
                }
                _ => None,
            })
    })
    .await;
    let first = card_buttons(&refreshed)
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "mode"
                && button["value"]["op"] == "choose"
                && button["value"]["value"] == "plan-a"
        })
        .expect("first duplicate-name choice carries its exact value")
        .clone();
    app.host_action_on_message(first["value"].clone(), "msg_mode_duplicate_click")
        .await
        .expect("first duplicate-name pick acks");
    wait_until("plan-a mode write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "plan-a"
            })
            .then_some(())
    })
    .await;
    let writes = fake
        .requests()
        .into_iter()
        .filter(|(method, request)| {
            method == "session/set_config_option" && request["params"]["configId"] == "mode"
        })
        .map(|(_, request)| {
            request["params"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        vec!["plan-b".to_string(), "plan-a".to_string()],
        "each duplicate-name choice selects its exact distinct value"
    );
}

#[tokio::test]
async fn help_lists_settings_and_missing_categories_leave_surfaces_absent() {
    let fake = FakeAcpAgent::new();
    let (app, platform, _session_id) = {
        let project = fake.dir().join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project = project.to_string_lossy().into_owned();
        let client = Arc::new(AcpClient::new(fake.config(&[])));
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
            .expect("session");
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
            .expect("app"),
        );
        seed_session(&app, &session.id, &project).await;
        (app, platform, session.id)
    };
    send_command(&app, "/help", "msg_help").await;
    let calls = platform.calls.lock().await.clone();
    let help_card = calls
        .iter()
        .rev()
        .find_map(|call| match call {
            crate::bridge::test_support::PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("help card");
    assert!(card_text(&help_card).contains("/settings"));

    for command in ["/model", "/agent", "/settings"] {
        let before = platform.texts().await.len();
        send_command(&app, command, &format!("msg_{}", command.trim_start_matches('/'))).await;
        let texts = platform.texts().await;
        assert!(
            texts[before..].iter().any(|text| text.contains("不可用")),
            "{command} on an optionless ACP agent reports unavailable: {texts:?}"
        );
    }
}

#[tokio::test]
async fn empty_and_malformed_config_options_degrade_to_not_applicable() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(config_with_args(&fake, &[arg("--empty-config-options")]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert_eq!(
        client
            .session_config_options(&session_id, Some(&directory))
            .await
            .expect("empty options read"),
        None,
        "an empty configOptions array is not-applicable, not Some(empty)"
    );
    assert!(!client.capabilities().settings);

    let fake = FakeAcpAgent::new();
    let options = vec![
        r#"{"id":"","name":"Empty id","type":"select","currentValue":"x","options":[]}"#.to_string(),
        r#"{"id":"bad","name":"Bad type","type":"number","currentValue":"x"}"#.to_string(),
        boolean_option("keep", "Keep", "other", true),
    ];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let state = client
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("filtered read")
        .expect("valid option remains");
    assert_eq!(state.len(), 1, "malformed options are skipped: {state:?}");
    assert_eq!(state[0].id, "keep");
}

#[tokio::test]
async fn set_response_without_config_options_falls_back_to_local_current_value() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "speed",
        "Speed",
        "other",
        "fast",
        choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
    )];
    let mut args = config_args(&options);
    args.push(arg("--config-set-omit-options"));
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let updated = client
        .set_session_config_option(
            &session_id,
            "speed",
            &SessionConfigOptionValue::Select("balanced".to_string()),
            Some(&directory),
        )
        .await
        .expect("write")
        .expect("local fallback options");
    assert_eq!(
        updated[0].current_value,
        SessionConfigOptionValue::Select("balanced".to_string())
    );
    assert_eq!(request_count(&fake, "session/set_config_option"), 1);
}

#[tokio::test]
async fn current_mode_update_updates_legacy_mode_current() {
    let fake = FakeAcpAgent::new();
    let modes = json!({
        "currentModeId": "code",
        "availableModes": [
            { "id": "code", "name": "Code" },
            { "id": "architect", "name": "Architect" }
        ],
    });
    let args = vec![
        arg("--config-modes"),
        modes.to_string(),
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "current_mode_update",
            "currentModeId": "architect"
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    client
        .prompt(
            &session_id,
            "hi",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_current_mode"),
        )
        .await
        .expect("prompt");
    wait_idle(&client, &session_id).await;
    let option = Backend::session_mode_option(&client, &session_id, None)
        .await
        .expect("mode option read")
        .expect("legacy mode option");
    assert_eq!(
        option.current_value,
        SessionConfigOptionValue::Select("architect".into())
    );
}

#[tokio::test]
async fn idle_restore_sends_cached_config_options_when_session_options_advertised() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("architect", "Architect")]),
        ),
        boolean_option("ultracode", "Ultracode", "other", false),
    ];
    let updated = Value::Array(vec![
        json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "model-b",
            "options": [
                { "value": "model-a", "name": "Model A" },
                { "value": "model-b", "name": "Model B" }
            ]
        }),
        json!({
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": "architect",
            "options": [
                { "value": "code", "name": "Code" },
                { "value": "architect", "name": "Architect" }
            ]
        }),
        json!({
            "id": "ultracode",
            "name": "Ultracode",
            "category": "other",
            "type": "boolean",
            "currentValue": true
        }),
    ]);
    let mut args = config_args(&options);
    args.extend([
        arg("--session-capability"),
        arg("options"),
        arg("--session-capability"),
        arg("resume"),
        arg("--session-capability"),
        arg("close"),
        arg("--config-set-result"),
        updated.to_string(),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let after = client
        .set_session_config_option(
            &session_id,
            "model",
            &SessionConfigOptionValue::Select("model-b".into()),
            Some(&directory),
        )
        .await
        .expect("set config")
        .expect("updated options");
    assert_eq!(
        after
            .iter()
            .find(|option| option.id == "model")
            .map(|option| &option.current_value),
        Some(&SessionConfigOptionValue::Select("model-b".into()))
    );
    assert!(
        client
            .release_idle_session(&session_id)
            .await
            .expect("idle close")
    );
    client
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("restore read")
        .expect("restored options");
    let resume = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/resume")
        .map(|(_, request)| request)
        .expect("session/resume restore call");
    assert_eq!(
        resume["params"]["configOptions"],
        json!([
            { "configId": "model", "value": "model-b" },
            { "configId": "mode", "value": "architect" },
            { "configId": "ultracode", "type": "boolean", "value": true }
        ])
    );
}

#[tokio::test]
async fn idle_restore_omits_config_options_without_session_options_capability() {
    let fake = FakeAcpAgent::new();
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "model-a",
        choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
    )];
    let mut args = config_args(&options);
    args.extend([
        arg("--session-capability"),
        arg("resume"),
        arg("--session-capability"),
        arg("close"),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert!(
        client
            .release_idle_session(&session_id)
            .await
            .expect("idle close")
    );
    client
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("restore read")
        .expect("restored options");
    let resume = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/resume")
        .map(|(_, request)| request)
        .expect("session/resume restore call");
    assert!(resume["params"].get("configOptions").is_none(), "{resume}");
}

fn persistent_client(fake: &FakeAcpAgent, args: &[String], path: &std::path::Path) -> AcpClient {
    AcpClient::with_sessions_file(
        config_with_args(fake, args),
        crate::codex::Authorship::in_memory(),
        path.to_path_buf(),
        "acp",
    )
    .expect("persistent ACP client")
}

async fn resume_restart_seeds_options_and_modes(load_only: bool) {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("architect", "Architect")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let modes = json!({
        "currentModeId": "code",
        "availableModes": [
            { "id": "code", "name": "Code" },
            { "id": "architect", "name": "Architect" }
        ],
    });
    let mut args = config_args(&options);
    args.extend([arg("--config-modes"), modes.to_string()]);
    if load_only {
        args.push(arg("--load-session"));
    } else {
        args.extend([arg("--session-capability"), arg("resume")]);
    }
    let session_file = fake.dir().join("acp_sessions.json");
    let directory = fake.dir().to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &directory).await;
    first.detach(Duration::from_secs(1)).await;

    let restarted = persistent_client(&fake, &args, &session_file);
    assert!(
        !restarted.capabilities().models,
        "restored metadata has no options before resume/load"
    );
    let state = restarted
        .session_config_options(&session_id, Some(&directory))
        .await
        .expect("restore read")
        .expect("restore seeds options");
    assert_eq!(state.len(), 3);
    assert!(state.iter().any(|option| option.is_model()));
    assert!(state.iter().any(|option| option.is_mode()));
    assert!(restarted.capabilities().settings);
    assert!(!restarted.capabilities().modes);
    let mode = Backend::session_mode_option(&restarted, &session_id, Some(&directory))
        .await
        .expect("restored mode option read")
        .expect("restore keeps /mode");
    assert_eq!(
        mode.current_value,
        SessionConfigOptionValue::Select("code".into())
    );
    assert_eq!(
        request_count(
            &fake,
            if load_only {
                "session/load"
            } else {
                "session/resume"
            }
        ),
        1
    );
}

#[tokio::test]
async fn resume_seeds_options_and_modes_after_restart() {
    resume_restart_seeds_options_and_modes(false).await;
}

#[tokio::test]
async fn load_seeds_options_and_modes_after_restart() {
    resume_restart_seeds_options_and_modes(true).await;
}

#[tokio::test]
async fn mixed_sessions_and_lost_sessions_do_not_leak_capabilities() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let args = config_args(&options);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let first = create_session(&client, &directory).await;
    assert!(client.capabilities().models);
    assert!(client.capabilities().settings);

    let _ = &first;
    let store = crate::acp::session::AcpSessionStore::new();
    let abandoned = store
        .insert("wire-abandoned".into(), "/work".into(), 1, 1)
        .expect("insert store session");
    store.set_initial_config_options(
        &abandoned,
        Some(
            client
                .session_config_options(&first, Some(&directory))
                .await
                .unwrap()
                .unwrap(),
        ),
    );
    assert!(store.observed_config_capabilities().models);
    store.mark_lost(&abandoned, "lost").expect("mark lost");
    assert!(!store.observed_config_capabilities().models);

    let abandoned_store = crate::acp::session::AcpSessionStore::new();
    let running = abandoned_store
        .insert("wire-running".into(), "/work".into(), 1, 1)
        .expect("insert running session");
    abandoned_store.set_initial_config_options(
        &running,
        Some(
            client
                .session_config_options(&first, Some(&directory))
                .await
                .unwrap()
                .unwrap(),
        ),
    );
    assert!(abandoned_store.observed_config_capabilities().models);
    let (turn, _cancel_rx) = abandoned_store
        .begin_prompt(&running, 1, "msg_abandon", "hi")
        .expect("begin prompt");
    abandoned_store.timeout_prompt(
        &running,
        1,
        turn,
        crate::backend::MessageError::unclassified("timed out"),
    );
    assert!(abandoned_store.abandon_active_turn(&running, 1, turn));
    assert!(
        !abandoned_store.observed_config_capabilities().models,
        "an abandoned Session must not keep capabilities alive"
    );

    // An update on one Session replaces only that Session's options.
    let update_args = {
        let mut args = config_args(&options);
        args.push(arg("--prompt-update"));
        args.push(update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": []
        })));
        args
    };
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(config_with_args(&fake, &update_args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let a = create_session(&client, &directory).await;
    let b = create_session(&client, &directory).await;
    client
        .prompt(
            &b,
            "clear options",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_clear_b"),
        )
        .await
        .expect("prompt B");
    wait_idle(&client, &b).await;
    assert!(
        client
            .session_supports_model(Some(&a), Some(&directory))
            .await
            .expect("support read A")
    );
    assert!(
        !client
            .session_supports_model(Some(&b), Some(&directory))
            .await
            .expect("support read B")
    );
    assert!(
        !client
            .session_supports_settings(Some(&b), Some(&directory))
            .await
            .expect("settings support read B")
    );
    assert_eq!(
        client.session_config_options(&b, Some(&directory)).await.unwrap(),
        None
    );
    assert!(
        client
            .session_config_options(&a, Some(&directory))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        !client.capabilities().models,
        "mixed Sessions do not leak globally"
    );
    assert!(!client.capabilities().settings);
}

#[tokio::test]
async fn optionless_and_pending_model_text_refuses_instead_of_legacy_success() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let client = Arc::new(AcpClient::new(fake.config(&[])));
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
        .expect("session");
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
        .expect("app"),
    );
    seed_session(&app, &session.id, &project).await;
    send_command(&app, "/model provider/model", "msg_model_text").await;
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains("不提供模型选择") && texts.contains("`/model` 不可用"),
        "optionless session refuses /model text: {texts}"
    );
    assert!(!texts.contains("生效"), "no fake legacy success: {texts}");

    let pending_cfg = test_config(&fake.dir().join("pending_sessions.json"));
    let pending_platform = Arc::new(RecordingPlatform::new());
    let pending_platform_dyn: Arc<dyn crate::feishu::Platform> = Arc::clone(&pending_platform) as _;
    let app_pending = Arc::new(
        App::with_layout(
            pending_cfg.clone(),
            StateLayout::from_config(&pending_cfg),
            fake.dir().join("pending_cola.toml"),
            Arc::clone(&client) as Arc<dyn Backend>,
            pending_platform_dyn,
        )
        .expect("pending app"),
    );
    seed_pending(
        &app_pending,
        crate::bridge::session::PendingEntry::new(
            crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            project.clone(),
        ),
    )
    .await;
    send_command(&app_pending, "/model provider/model", "msg_pending_model").await;
    let texts = pending_platform.texts().await.join("\n");
    assert!(
        texts.contains("不提供模型选择") && texts.contains("`/model` 不可用"),
        "pending session refuses /model text: {texts}"
    );
}

fn cold_start_app(fake: &FakeAcpAgent, client: Arc<AcpClient>) -> (Arc<App>, Arc<RecordingPlatform>) {
    let cfg = test_config(&fake.dir().join("sessions.json"));
    let layout = StateLayout::from_config(&cfg);
    let platform = Arc::new(RecordingPlatform::new());
    let platform_dyn: Arc<dyn crate::feishu::Platform> = Arc::clone(&platform) as _;
    let app = Arc::new(
        App::with_layout(
            cfg,
            layout,
            fake.dir().join("cola.toml"),
            client as Arc<dyn Backend>,
            platform_dyn,
        )
        .expect("app"),
    );
    (app, platform)
}

#[tokio::test]
async fn cold_start_commands_restore_persisted_session_before_absence_check() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A"), ("model-b", "Model B")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("architect", "Architect")]),
        ),
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
    ];
    let mut args = config_args(&options);
    args.extend([arg("--session-capability"), arg("resume")]);
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &project).await;
    first.detach(Duration::from_secs(1)).await;

    let restarted = Arc::new(persistent_client(&fake, &args, &session_file));
    assert!(!restarted.capabilities().models);
    let (app, platform) = cold_start_app(&fake, Arc::clone(&restarted));
    seed_session(&app, &session_id, &project).await;

    for (command, expected, message_id) in [
        ("/model", "Model A", "msg_cold_model"),
        ("/mode", "Architect", "msg_cold_mode"),
        ("/settings", "Speed", "msg_cold_settings"),
    ] {
        send_command(&app, command, message_id).await;
        let cards: Vec<Value> = platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
                _ => None,
            })
            .collect();
        let card = cards.last().expect("a surface card after restore");
        assert!(
            card_text(card).contains(expected),
            "{command} restored card missing {expected:?}: {}",
            card_text(card)
        );
        assert!(
            !card_text(card).contains("不可用"),
            "{command} must not answer unavailable after restore"
        );
    }

    let settings_card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("settings card after restore");
    let pick = crate::bridge::test_support::card_button_by_label(&settings_card, "Balanced")
        .expect("restored settings button")
        .clone();
    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("restored settings click acks");
    assert!(ack.card.is_some(), "restored click rebuilds the settings card");
    wait_until("restored settings config option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "speed"
                    && request["params"]["value"] == "balanced"
            })
            .then_some(())
    })
    .await;

    send_command(&app, "/card", "msg_cold_card").await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("Session Card after restart");
    assert!(
        card_text(&card).contains("**会话设置**"),
        "the Session Card config entry works after restart: {}",
        card_text(&card)
    );
}

#[tokio::test]
async fn acp_model_text_pick_writes_config_option() {
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "claude-sonnet",
        choices(&[("claude-sonnet", "Claude Sonnet"), ("openai/gpt-5", "GPT-5")]),
    )];
    let args = config_args(&options);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/model GPT-5", "msg_model_text_pick").await;
    wait_until("config option model text write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model"
                    && request["params"]["value"] == "openai/gpt-5"
            })
            .then_some(())
    })
    .await;
    let texts = platform.texts().await.join("\n");
    assert!(texts.contains("Model: GPT-5（已更新）"), "{texts}");
}

#[tokio::test]
async fn acp_mode_config_option_leaves_agent_picker_unavailable() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "ask",
        choices(&[("ask", "Default"), ("plan", "Plan")]),
    )];
    let args = config_args(&options);
    let (_fake, app, platform, session_id, directory) = acp_bridge_app(&args).await;
    assert!(
        !Backend::session_supports_agent(&*app.client, Some(&session_id), Some(&directory))
            .await
            .expect("agent gate"),
        "ACP carries no agent-selection surface"
    );
    send_command(&app, "/agent", "msg_agent_absent").await;
    send_command(&app, "/agent default", "msg_agent_text_absent").await;
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains("不提供 Agent 选择") && texts.contains("`/agent` 不可用"),
        "ACP /agent must report unavailable instead of showing session modes: {texts}"
    );
    assert!(
        platform.replied_cards().await.is_empty(),
        "no agent picker card is posted"
    );
}

#[tokio::test]
async fn mode_text_pick_writes_config_option_and_invalid_values_refuse() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "ask",
        choices(&[("ask", "Default"), ("plan", "Plan")]),
    )];
    let updated = Value::Array(vec![json!({
        "id": "mode",
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": "plan",
        "options": [
            { "value": "ask", "name": "Default" },
            { "value": "plan", "name": "Plan" }
        ]
    })]);
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), updated.to_string()]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode plan", "msg_mode_text_pick").await;
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains("会话模式已更新") && texts.contains("Plan"),
        "{texts}"
    );
    let requests = fake
        .requests()
        .into_iter()
        .filter(|(method, request)| {
            method == "session/set_config_option"
                && request["params"]["configId"] == "mode"
                && request["params"]["value"] == "plan"
        })
        .count();
    assert_eq!(requests, 1);
    send_command(&app, "/mode bogus", "msg_mode_text_bad").await;
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains("无效的会话模式") && texts.contains("bogus"),
        "invalid mode value is refused by name: {texts}"
    );
    assert_eq!(
        request_count(&fake, "session/set_config_option"),
        1,
        "an invalid value sends no mutation"
    );
}

#[tokio::test]
async fn mode_text_usage_on_acp_names_session_mode_syntax_without_mutation() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "ask",
        choices(&[("ask", "Default"), ("plan", "Plan")]),
    )];
    let args = config_args(&options);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode one two three", "msg_mode_usage").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("`/mode <模式>`") && text.contains("`/mode --reset`"),
        "ACP usage names the session mode syntax: {text}"
    );
    assert!(
        !text.contains("/mode <approval> [sandbox]"),
        "ACP usage does not show Codex approval/sandbox syntax: {text}"
    );
    assert_eq!(request_count(&fake, "session/set_config_option"), 0);
}

#[tokio::test]
async fn mode_set_with_empty_config_options_reports_success() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "ask",
        choices(&[("ask", "Default"), ("plan", "Plan")]),
    )];
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), arg("[]")]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode plan", "msg_mode_empty_result").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("会话模式已更新") && text.contains("Plan"),
        "a successful set with an empty option list is still success: {text}"
    );
    assert!(
        !text.contains("不提供会话模式"),
        "an empty option list must not be reported as an absent capability: {text}"
    );
    assert_eq!(request_count(&fake, "session/set_config_option"), 1);
}

#[tokio::test]
async fn slow_think_option_click_acks_progress_and_patches_after_completion() {
    let updated = Value::Array(vec![json!({
        "id": "reasoning",
        "name": "Reasoning",
        "description": "Reasoning description",
        "category": "thought_level",
        "type": "select",
        "currentValue": "high",
        "options": [
            { "value": "low", "name": "Low" },
            { "value": "high", "name": "High" }
        ]
    })]);
    let options = vec![select_option(
        "reasoning",
        "Reasoning",
        "thought_level",
        "low",
        choices(&[("low", "Low"), ("high", "High")]),
    )];
    let mut args = config_args(&options);
    args.extend([
        arg("--set-config-delay-ms"),
        arg("1500"),
        arg("--config-set-result"),
        updated.to_string(),
    ]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/think", "msg_slow_think_card").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .last()
        .expect("think option card");
    assert!(card_text(&card).contains("当前：Low"), "{}", card_text(&card));
    let high = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "think" && button["value"]["value"] == "high")
        .expect("high button")
        .clone();
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(high["value"].clone(), "msg_slow_think_click")
        .await
        .expect("slow think click acks");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新思考等级"),
        "slow think click returns a progress card"
    );
    wait_until("slow think patch shows the updated current value", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_slow_think_click" => {
                    card_text(card).contains("当前：High")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/set_config_option"), 1);
}

#[tokio::test]
async fn think_error_uses_agent_choice_label_without_leading_slash_for_providerless_model() {
    let options = vec![select_option(
        "model",
        "Model",
        "model",
        "deepseek-flash",
        choices(&[("deepseek-flash", "deepseek-flash")]),
    )];
    let args = config_args(&options);
    let (_fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/think", "msg_think_no_levels").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前模型 `deepseek-flash` 没有思考等级可选。"),
        "/think names the agent model label without a leading slash: {text}"
    );
    assert!(!text.contains("`/deepseek-flash`"), "{text}");
}

#[tokio::test]
async fn thought_level_maps_to_think_and_dedicated_categories_stay_out_of_settings() {
    let updated = Value::Array(vec![
        json!({
            "id": "speed",
            "name": "Speed",
            "description": "Speed description",
            "category": "other",
            "type": "select",
            "currentValue": "fast",
            "options": [
                { "value": "fast", "name": "Fast" },
                { "value": "balanced", "name": "Balanced" }
            ]
        }),
        json!({
            "id": "reasoning",
            "name": "Reasoning",
            "description": "Reasoning description",
            "category": "thought_level",
            "type": "select",
            "currentValue": "max",
            "options": [
                { "value": "low", "name": "Low" },
                { "value": "high", "name": "High" },
                { "value": "max", "name": "Max" }
            ]
        }),
        json!({
            "id": "mode",
            "name": "Mode",
            "description": "Mode description",
            "category": "mode",
            "type": "select",
            "currentValue": "code",
            "options": [
                { "value": "code", "name": "Code" },
                { "value": "plan", "name": "Plan" }
            ]
        }),
        json!({
            "id": "model",
            "name": "Model",
            "description": "Model description",
            "category": "model",
            "type": "select",
            "currentValue": "model-a",
            "options": [{ "value": "model-a", "name": "Model A" }]
        }),
    ]);
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        select_option(
            "reasoning",
            "Reasoning",
            "thought_level",
            "high",
            choices(&[("low", "Low"), ("high", "High"), ("max", "Max")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("plan", "Plan")]),
        ),
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A")]),
        ),
    ];
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), updated.to_string()]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;

    send_command(&app, "/settings", "msg_settings_dedicated").await;
    let settings_card = platform
        .replied_cards()
        .await
        .into_iter()
        .last()
        .expect("settings card");
    let settings_text = card_text(&settings_card);
    assert!(settings_text.contains("Speed"), "{settings_text}");
    assert!(
        !settings_text.contains("Reasoning")
            && !settings_text.contains("Mode")
            && !settings_text.contains("Model A"),
        "model/mode/thought_level options stay out of /settings: {settings_text}"
    );

    send_command(&app, "/think", "msg_think_option_card").await;
    let think_card = platform
        .replied_cards()
        .await
        .into_iter()
        .last()
        .expect("think option card");
    assert_eq!(
        crate::bridge::test_support::card_header(&think_card),
        "🧠 思考等级"
    );
    let text = card_text(&think_card);
    assert!(
        text.contains("Reasoning") && text.contains("当前：High"),
        "the think card shows the option and its current value: {text}"
    );
    let max_button = card_buttons(&think_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "think" && button["value"]["value"] == "max")
        .expect("max thought-level button")
        .clone();
    let ack = app
        .host_action_on_message(max_button["value"].clone(), "msg_think_option_click")
        .await
        .expect("think option click acks");
    let refreshed = ack.card.expect("think click returns the refreshed card");
    assert!(
        card_text(&refreshed).contains("当前：Max"),
        "think card refreshes to the selected value: {}",
        card_text(&refreshed)
    );
    wait_until("thought-level config option write from card", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "reasoning"
                    && request["params"]["value"] == "max"
            })
            .then_some(())
    })
    .await;

    send_command(&app, "/think low", "msg_think_option_text").await;
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "reasoning"
                    && request["params"]["value"] == "low"
            })
            .count(),
        1,
        "text /think writes the thought_level config option"
    );
    let text = platform.texts().await.join("\n");
    assert!(text.contains("Thinking: Low（已更新）"), "{text}");
}

#[tokio::test]
async fn settings_is_unavailable_when_only_dedicated_category_options_exist() {
    let options = vec![
        select_option("model", "Model", "model", "m1", choices(&[("m1", "M1")])),
        select_option("mode", "Mode", "mode", "ask", choices(&[("ask", "Ask")])),
        select_option(
            "reasoning",
            "Reasoning",
            "thought_level",
            "high",
            choices(&[("high", "High")]),
        ),
    ];
    let args = config_args(&options);
    let (_fake, app, platform, session_id, directory) = acp_bridge_app(&args).await;
    assert!(
        !Backend::session_supports_settings(&*app.client, Some(&session_id), Some(&directory))
            .await
            .expect("settings support")
    );
    send_command(&app, "/settings", "msg_settings_only_dedicated").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("不提供会话设置") && text.contains("`/settings` 不可用"),
        "{text}"
    );
}

fn updated_mode_result(current: &str) -> Value {
    Value::Array(vec![json!({
        "id": "mode",
        "name": "Mode",
        "category": "mode",
        "type": "select",
        "currentValue": current,
        "options": [
            { "value": "code", "name": "Code" },
            { "value": "architect", "name": "Architect" }
        ]
    })])
}

#[tokio::test]
async fn slow_agent_pick_acks_progress_and_patches_after_completion() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "code",
        choices(&[("code", "Code"), ("architect", "Architect")]),
    )];
    let mut args = config_args(&options);
    args.extend([
        arg("--set-config-delay-ms"),
        arg("1500"),
        arg("--config-set-result"),
        updated_mode_result("architect").to_string(),
    ]);
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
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
        .expect("session");
    let (app, platform) = cold_start_app(&fake, Arc::clone(&client));
    seed_session(&app, &session.id, &project).await;
    send_command(&app, "/mode", "msg_mode_slow_card").await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("mode card");
    let pick = card_buttons(&card)
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "mode"
                && button["value"]["op"] == "choose"
                && button["value"]["value"] == "architect"
        })
        .expect("mode button")
        .clone();
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(pick["value"].clone(), "msg_mode_slow_click")
        .await
        .expect("slow mode pick acks");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在切换会话模式"),
        "slow mode pick returns a progress card"
    );
    wait_until("slow mode pick patches the clicked card", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_mode_slow_click" => {
                    card_text(card).contains("会话模式已更新")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/set_config_option"), 1);
}

#[tokio::test]
async fn slow_settings_set_applies_and_updates_surface_after_callbacks() {
    let options = vec![
        select_option(
            "speed",
            "Speed",
            "other",
            "fast",
            choices(&[("fast", "Fast"), ("balanced", "Balanced")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let updated = Value::Array(vec![
        json!({
            "id": "speed",
            "name": "Speed",
            "category": "other",
            "type": "select",
            "currentValue": "balanced",
            "options": [
                { "value": "fast", "name": "Fast" },
                { "value": "balanced", "name": "Balanced" }
            ]
        }),
        json!({
            "id": "auto_approve",
            "name": "Auto approve",
            "category": "other",
            "type": "boolean",
            "currentValue": true
        }),
    ]);
    let mut args = config_args(&options);
    args.extend([
        arg("--set-config-delay-ms"),
        arg("1500"),
        arg("--config-set-result"),
        updated.to_string(),
    ]);
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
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
        .expect("session");
    let (app, platform) = cold_start_app(&fake, Arc::clone(&client));
    seed_session(&app, &session.id, &project).await;
    send_command(&app, "/settings", "msg_slow_settings").await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("settings card");
    let pick = crate::bridge::test_support::card_button_by_label(&card, "Balanced")
        .expect("speed balanced button")
        .clone();
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(pick["value"].clone(), "msg_slow_settings_click")
        .await
        .expect("slow settings click acks");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新会话设置"),
        "slow settings click returns a progress card"
    );
    wait_until("slow settings patch shows the updated current value", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card }
                    if message_id == "msg_slow_settings_click" =>
                {
                    card_text(card).contains("当前：Balanced")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/set_config_option"), 1);
    let state = client
        .session_config_options(&session.id, Some(&project))
        .await
        .expect("read after slow write")
        .expect("options remain");
    assert_eq!(
        state[0].current_value,
        SessionConfigOptionValue::Select("balanced".to_string())
    );
}

#[tokio::test]
async fn slow_cold_session_load_completes_and_patches_after_callback_deadline() {
    let fake = FakeAcpAgent::new();
    let options = vec![
        select_option(
            "model",
            "Model",
            "model",
            "model-a",
            choices(&[("model-a", "Model A")]),
        ),
        select_option(
            "mode",
            "Mode",
            "mode",
            "code",
            choices(&[("code", "Code"), ("architect", "Architect")]),
        ),
        boolean_option("auto_approve", "Auto approve", "other", true),
    ];
    let mut args = config_args(&options);
    args.extend([
        arg("--load-session"),
        arg("--load-delay-ms"),
        arg("1600"),
        arg("--config-set-result"),
        updated_mode_result("architect").to_string(),
    ]);
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &project).await;
    first.detach(Duration::from_secs(1)).await;

    let restarted = Arc::new(persistent_client(&fake, &args, &session_file));
    assert!(!restarted.capabilities().models);
    let (app, platform) = cold_start_app(&fake, Arc::clone(&restarted));
    seed_session(&app, &session_id, &project).await;
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(
            serde_json::json!({
                "action": "mode",
                "op": "choose",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
                "value": "Architect",
            }),
            "msg_slow_load_click",
        )
        .await
        .expect("slow restore click acks");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在切换会话模式"),
        "slow restore returns a progress card"
    );
    wait_until("slow session/load completes and patches", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_slow_load_click" => {
                    card_text(card).contains("会话模式已更新")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/load"), 1);
    assert!(
        restarted
            .session_config_options(&session_id, Some(&project))
            .await
            .expect("restored session is live")
            .is_some(),
        "the restored Session's options survive the slow load"
    );
}

#[tokio::test]
async fn successful_set_with_empty_config_options_is_not_unsupported() {
    let fake = FakeAcpAgent::new();
    let options = vec![boolean_option("auto_approve", "Auto approve", "other", true)];
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), arg("[]")]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let updated = client
        .set_session_config_option(
            &session_id,
            "auto_approve",
            &SessionConfigOptionValue::Bool(false),
            Some(&directory),
        )
        .await
        .expect("set succeeds")
        .expect("valid empty option state is Some(empty), not unsupported");
    assert!(updated.is_empty());
    assert_eq!(
        client
            .session_config_options(&session_id, Some(&directory))
            .await
            .expect("read"),
        None,
        "an empty option state reads as not-applicable"
    );
}

#[tokio::test]
async fn restore_failure_reports_typed_lost_session_with_new_remedy() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &[], &session_file);
    let session_id = create_session(&first, &project).await;
    first.detach(Duration::from_secs(1)).await;

    let restarted = Arc::new(persistent_client(&fake, &[], &session_file));
    let (app, platform) = cold_start_app(&fake, Arc::clone(&restarted));
    seed_session(&app, &session_id, &project).await;
    send_command(&app, "/model", "msg_lost_model").await;
    let texts = platform.texts().await.join("\n");
    assert!(
        texts.contains("was lost") && texts.contains("/new"),
        "restore failure keeps the typed lost-session /new remedy: {texts}"
    );
    assert!(
        !texts.contains("不可用"),
        "a lost Session is not reported as an absent surface: {texts}"
    );
}

fn assert_picker_card_fits(card: &Value) {
    let limit = crate::feishu::card::MAX_CARD_JSON_CHARS;
    assert!(
        crate::feishu::card::session::fits_card(card),
        "picker card exceeds budget: {} bytes, {} components",
        card.to_string().len(),
        crate::feishu::card::session::card_components(card)
    );
    assert!(card.to_string().len() <= limit);
}

fn assert_picker_payloads_bounded(card: &Value, forbidden: &str) {
    for button in card_buttons(card) {
        let payload = button["value"].to_string();
        assert!(payload.len() < 512, "picker callback stays tiny: {payload}");
        assert!(
            !payload.contains(forbidden),
            "oversized agent value must not enter the callback payload"
        );
    }
}

#[tokio::test]
async fn oversized_model_option_cards_fit_and_click_writes_exact_value_and_id() {
    let limit = crate::feishu::card::MAX_CARD_JSON_CHARS;
    let huge_value = format!("model_value_{}", "v".repeat(limit + 300));
    let huge_id = format!("model_id_{}", "i".repeat(limit + 200));
    let huge_choice_name = format!("HugeModelChoice_{}", "N".repeat(limit + 100));
    let option_name = format!("Model {}", "T".repeat(4_000));
    let options = vec![select_option(
        &huge_id,
        &option_name,
        "model",
        "small",
        choices(&[(&huge_value, &huge_choice_name), ("small", "Small")]),
    )];
    let args = config_args(&options);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/model", "msg_huge_model").await;
    let cards: Vec<Value> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    assert!(!cards.is_empty());
    for card in &cards {
        assert_picker_card_fits(card);
        assert_picker_payloads_bounded(card, "model_value_vv");
    }
    let huge_button = card_buttons(&cards[0])
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "model"
                && button["text"]["content"]
                    .as_str()
                    .is_some_and(|label| label.starts_with("HugeModelChoice_"))
        })
        .expect("huge model choice button")
        .clone();
    let ack = app
        .host_action(huge_button["value"].clone())
        .await
        .expect("huge model click acks");
    if let Some(card) = ack.card {
        assert_picker_card_fits(&card);
        assert_picker_payloads_bounded(&card, "model_value_vv");
    }
    wait_until("huge model option exact write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == huge_id
                    && request["params"]["value"] == huge_value
            })
            .then_some(())
    })
    .await;
    let calls = platform.calls.lock().await.clone();
    for call in calls {
        if let PlatformCall::UpdateMessage { card, .. } = call {
            assert_picker_card_fits(&card);
        }
    }
}

#[tokio::test]
async fn oversized_mode_option_cards_fit_and_click_writes_exact_value() {
    let limit = crate::feishu::card::MAX_CARD_JSON_CHARS;
    let huge_value = format!("mode_value_{}", "v".repeat(limit + 300));
    let huge_name = format!("HugeAgent_{}", "A".repeat(limit + 100));
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "code",
        choices(&[(&huge_value, &huge_name), ("code", "Code")]),
    )];
    let args = config_args(&options);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode", "msg_huge_mode").await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("mode card");
    assert_picker_card_fits(&card);
    assert_picker_payloads_bounded(&card, "mode_value_vv");
    let huge_button = card_buttons(&card)
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "mode"
                && button["text"]["content"]
                    .as_str()
                    .is_some_and(|label| label.starts_with("HugeAgent_"))
        })
        .expect("huge mode button")
        .clone();
    app.host_action_on_message(huge_button["value"].clone(), "msg_huge_mode_click")
        .await
        .expect("huge mode click acks");
    wait_until("huge mode exact write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == huge_value
            })
            .then_some(())
    })
    .await;
    let calls = platform.calls.lock().await.clone();
    for call in calls {
        if let PlatformCall::UpdateMessage { card, .. } = call {
            assert_picker_card_fits(&card);
        }
    }
}

#[tokio::test]
async fn mode_reset_uses_recorded_config_mode_default_not_first_choice() {
    let options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "second",
        choices(&[("first", "First"), ("second", "Second")]),
    )];
    let (fake, app, platform, session_id, _project) = acp_bridge_app(&config_args(&options)).await;
    send_command(&app, "/mode --reset", "msg_reset_default").await;
    wait_until("reset writes recorded default second", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "second"
            })
            .then_some(())
    })
    .await;
    let writes = fake
        .requests()
        .into_iter()
        .filter(|(method, request)| {
            method == "session/set_config_option" && request["params"]["configId"] == "mode"
        })
        .map(|(_, request)| {
            request["params"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        vec!["second".to_string()],
        "reset must target the recorded server default, not options[0]"
    );
    let option = Backend::session_mode_option(&*app.client, &session_id, None)
        .await
        .expect("mode read")
        .expect("mode option");
    assert_eq!(
        option.current_value,
        SessionConfigOptionValue::Select("second".into())
    );
    assert!(
        platform.texts().await.iter().all(|text| !text.contains("first")),
        "no first-option write was attempted"
    );
}

#[tokio::test]
async fn mode_reset_uses_recorded_legacy_default_not_first_mode() {
    let modes = json!({
        "currentModeId": "second",
        "availableModes": [
            { "id": "first", "name": "First" },
            { "id": "second", "name": "Second" }
        ],
    });
    let args = vec![arg("--config-modes"), modes.to_string()];
    let (fake, app, _platform, session_id, _project) = acp_bridge_app(&args).await;
    send_command(&app, "/mode --reset", "msg_reset_legacy_default").await;
    wait_until("legacy reset writes recorded default second", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| method == "session/set_mode" && request["params"]["modeId"] == "second")
            .then_some(())
    })
    .await;
    let writes = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/set_mode")
        .map(|(_, request)| {
            request["params"]["modeId"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        vec!["second".to_string()],
        "legacy reset must target the recorded currentModeId default"
    );
    let option = Backend::session_mode_option(&*app.client, &session_id, None)
        .await
        .expect("mode read")
        .expect("legacy mode option");
    assert_eq!(
        option.current_value,
        SessionConfigOptionValue::Select("second".into())
    );
}

#[tokio::test]
async fn persisted_restore_retains_recorded_default_mode() {
    let first_options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "second",
        choices(&[("first", "First"), ("second", "Second")]),
    )];
    let restored_options = vec![select_option(
        "mode",
        "Mode",
        "mode",
        "first",
        choices(&[("first", "First"), ("second", "Second")]),
    )];
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &config_args(&first_options), &session_file);
    let session_id = create_session(&first, &project).await;
    let persisted = std::fs::read_to_string(&session_file).expect("persisted metadata");
    assert!(
        persisted.contains("\"default_mode\":\"second\""),
        "default mode persists with session metadata: {persisted}"
    );
    first.detach(Duration::from_secs(1)).await;

    let mut restored_args = config_args(&restored_options);
    restored_args.push(arg("--load-session"));
    let restarted = Arc::new(persistent_client(&fake, &restored_args, &session_file));
    let (app, _platform) = cold_start_app(&fake, Arc::clone(&restarted));
    seed_session(&app, &session_id, &project).await;
    send_command(&app, "/mode --reset", "msg_reset_persisted").await;
    wait_until("restored reset writes persisted default second", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "mode"
                    && request["params"]["value"] == "second"
            })
            .then_some(())
    })
    .await;
    let writes = fake
        .requests()
        .into_iter()
        .filter(|(method, request)| {
            method == "session/set_config_option" && request["params"]["configId"] == "mode"
        })
        .map(|(_, request)| {
            request["params"]["value"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        writes,
        vec!["second".to_string()],
        "restore keeps the persisted default even when the restored currentValue differs"
    );
}

#[tokio::test]
async fn two_model_options_render_both_scopes_and_route_clicks_and_text() {
    let options = vec![
        select_option(
            "model_primary",
            "Primary Model",
            "model",
            "p1",
            choices(&[("p1", "P1"), ("p2", "P2")]),
        ),
        grouped_option("model_secondary", "Secondary Model", "model", "low"),
    ];
    let (fake, app, platform, session_id, _project) = acp_bridge_app(&config_args(&options)).await;
    assert!(
        !Backend::session_supports_settings(&*app.client, Some(&session_id), None)
            .await
            .expect("settings support"),
        "model-category options stay out of /settings"
    );
    let surface = Backend::try_model_surface(
        &*app.client,
        ModelSurfaceQuery {
            session_id: Some(&session_id),
            ..Default::default()
        },
    )
    .await
    .expect("model surface");
    assert_eq!(surface.scopes.len(), 2, "both model options get scopes");
    assert_eq!(
        surface
            .scopes
            .iter()
            .map(|scope| scope.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model_primary", "model_secondary"]
    );
    assert!(
        surface.scopes[0]
            .intro
            .as_deref()
            .is_some_and(|intro| intro.contains("P1")),
        "first scope shows its own current value"
    );
    assert!(
        surface.scopes[1]
            .intro
            .as_deref()
            .is_some_and(|intro| intro.contains("Low")),
        "second scope shows its own current value"
    );

    send_command(&app, "/model", "msg_multiple_models").await;
    let cards = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .take_while(|call| matches!(call, PlatformCall::ReplyCard { .. }))
        .filter_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let all_text = cards.iter().map(card_text).collect::<Vec<_>>().join("\n");
    assert!(all_text.contains("Primary Model"), "{all_text}");
    assert!(all_text.contains("Secondary Model"), "{all_text}");
    let find_button = |label: &str| {
        cards
            .iter()
            .find_map(|card| crate::bridge::test_support::card_button_by_label(card, label).cloned())
            .unwrap_or_else(|| panic!("button {label} across rendered model cards"))
    };
    let primary = find_button("P2");
    app.host_action(primary["value"].clone())
        .await
        .expect("primary model click acks");
    wait_until("primary model option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model_primary"
                    && request["params"]["value"] == "p2"
            })
            .then_some(())
    })
    .await;
    let secondary = find_button("High");
    app.host_action(secondary["value"].clone())
        .await
        .expect("secondary model click acks");
    wait_until("secondary model option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model_secondary"
                    && request["params"]["value"] == "high"
            })
            .then_some(())
    })
    .await;

    send_command(&app, "/model max", "msg_multiple_models_text").await;
    wait_until("text model write targets second option", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model_secondary"
                    && request["params"]["value"] == "max"
            })
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn ambiguous_model_text_name_refuses_while_exact_value_selects() {
    let options = vec![
        select_option(
            "model_a",
            "Model A",
            "model",
            "a1",
            choices(&[("a1", "Same"), ("a2", "A2")]),
        ),
        select_option(
            "model_b",
            "Model B",
            "model",
            "b1",
            choices(&[("b1", "Same"), ("b2", "B2")]),
        ),
    ];
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&config_args(&options)).await;
    send_command(&app, "/model Same", "msg_model_ambiguous").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("多个匹配项") && text.contains("model_a") && text.contains("model_b"),
        "ambiguous display name is refused clearly: {text}"
    );
    assert_eq!(
        request_count(&fake, "session/set_config_option"),
        0,
        "ambiguous name must not write either option"
    );
    send_command(&app, "/model b1", "msg_model_exact").await;
    wait_until("exact model value targets second option", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model_b"
                    && request["params"]["value"] == "b1"
            })
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn lost_session_between_support_and_surface_or_agent_reads_propagates_error() {
    let options = vec![
        select_option("model", "Model", "model", "m1", choices(&[("m1", "M1")])),
        select_option(
            "mode",
            "Mode",
            "mode",
            "second",
            choices(&[("first", "First"), ("second", "Second")]),
        ),
    ];
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(config_with_args(&fake, &config_args(&options)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert!(
        Backend::session_supports_model(&client, Some(&session_id), Some(&directory))
            .await
            .expect("support check before loss")
    );
    client
        .sessions
        .mark_lost(&session_id, "simulated process exit between reads")
        .expect("mark lost");

    let model_error = Backend::try_model_surface(
        &client,
        ModelSurfaceQuery {
            session_id: Some(&session_id),
            directory: Some(&directory),
            ..Default::default()
        },
    )
    .await
    .expect_err("model surface must propagate lost restore");
    assert!(
        model_error.to_string().contains("was lost") && model_error.to_string().contains("/new"),
        "model surface error keeps /new remedy: {model_error}"
    );
    let mode_error = Backend::session_mode_option(&client, &session_id, Some(&directory))
        .await
        .expect_err("mode surface must propagate lost restore");
    assert!(
        mode_error.to_string().contains("was lost") && mode_error.to_string().contains("/new"),
        "mode surface error keeps /new remedy: {mode_error}"
    );
    let mode_write_error = Backend::set_session_mode(&client, &session_id, "second", Some(&directory))
        .await
        .expect_err("mode write must propagate lost restore");
    assert!(
        mode_write_error.to_string().contains("was lost") && mode_write_error.to_string().contains("/new"),
        "mode write error keeps /new remedy: {mode_write_error}"
    );
}

fn many_model_options(count: usize, current: &str) -> (Vec<String>, String, String) {
    let pairs = (0..count)
        .map(|index| (format!("m{index}"), format!("Choice {index}")))
        .collect::<Vec<_>>();
    let choice_value = Value::Array(
        pairs
            .iter()
            .map(|(value, name)| json!({ "value": value, "name": name }))
            .collect(),
    );
    let initial = select_option("model", "Model", "model", current, choice_value.clone());
    let updated = select_option(
        "model",
        "Model",
        "model",
        &format!("m{}", count - 1),
        choice_value,
    );
    let set_result = Value::Array(vec![serde_json::from_str::<Value>(&updated).unwrap()]).to_string();
    (vec![initial], set_result, updated)
}

#[tokio::test]
async fn slow_model_pick_on_later_page_patches_that_page_and_sibling_without_repost() {
    let (options, set_result, _updated) = many_model_options(100, "m0");
    let mut args = config_args(&options);
    args.extend([
        arg("--set-config-delay-ms"),
        arg("1500"),
        arg("--config-set-result"),
        set_result,
    ]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    for index in 0..30 {
        platform.given_reply_id(&format!("msg_model_page_{index}"));
    }
    send_command(&app, "/model", "msg_multi_model_slow").await;
    let cards = platform.replied_cards().await;
    assert!(cards.len() > 1, "100 model choices must span multiple cards");
    let total = cards.len();
    for card in &cards {
        assert_picker_card_fits(card);
    }
    let (page_index, clicked) = cards
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, card)| {
            crate::bridge::test_support::card_button_by_label(card, "Choice 99")
                .map(|button| (index, button.clone()))
        })
        .expect("last choice button on a later page");
    assert!(page_index > 0, "clicked choice is on page 2+");
    let clicked_message_id = format!("msg_model_page_{page_index}");
    let posts_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    assert_eq!(posts_before, total);
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(clicked["value"].clone(), &clicked_message_id)
        .await
        .expect("slow model click acks");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新模型"),
        "slow model pick returns a progress card"
    );
    let clicked_page_hint = format!("（第 {} / {} 页）", page_index + 1, total);
    wait_until(
        "clicked later model page is patched with its rebuilt page",
        || async {
            platform
                .calls
                .lock()
                .await
                .iter()
                .any(|call| match call {
                    PlatformCall::UpdateMessage { message_id, card } if message_id == &clicked_message_id => {
                        let text = card_text(card);
                        text.contains(&clicked_page_hint)
                            && text.contains("当前：Choice 99")
                            && text.contains("Choice 99")
                    }
                    _ => false,
                })
                .then_some(())
        },
    )
    .await;
    wait_until(
        "sibling model page is patched with the updated current value",
        || async {
            platform
                .calls
                .lock()
                .await
                .iter()
                .any(|call| match call {
                    PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_model_page_0" => {
                        card_text(card).contains("当前：Choice 99")
                    }
                    _ => false,
                })
                .then_some(())
        },
    )
    .await;
    let posts_after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    assert_eq!(posts_after, posts_before, "slow completion must not repost pages");
    let calls = platform.calls.lock().await.clone();
    for call in calls {
        if let PlatformCall::UpdateMessage { card, .. } = call {
            assert_picker_card_fits(&card);
        }
    }
    wait_until("exact model option write", || async {
        fake.requests()
            .into_iter()
            .any(|(method, request)| {
                method == "session/set_config_option"
                    && request["params"]["configId"] == "model"
                    && request["params"]["value"] == "m99"
            })
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn fast_model_pick_on_later_page_returns_its_page_and_patches_sibling() {
    let (options, set_result, _updated) = many_model_options(100, "m0");
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), set_result]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    for index in 0..30 {
        platform.given_reply_id(&format!("msg_model_fast_page_{index}"));
    }
    send_command(&app, "/model", "msg_multi_model_fast").await;
    let cards = platform.replied_cards().await;
    assert!(cards.len() > 1);
    let total = cards.len();
    let (page_index, clicked) = cards
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, card)| {
            crate::bridge::test_support::card_button_by_label(card, "Choice 99")
                .map(|button| (index, button.clone()))
        })
        .expect("last choice button on a later page");
    assert!(page_index > 0);
    let clicked_message_id = format!("msg_model_fast_page_{page_index}");
    let ack = app
        .host_action_on_message(clicked["value"].clone(), &clicked_message_id)
        .await
        .expect("fast model click acks");
    let card = ack
        .card
        .expect("fast model pick returns its updated clicked page");
    assert_picker_card_fits(&card);
    let text = card_text(&card);
    assert!(
        text.contains(&format!("（第 {} / {} 页）", page_index + 1, total))
            && text.contains("当前：Choice 99"),
        "fast ack returns the clicked page with its updated current value: {text}"
    );
    wait_until("fast sibling model page patched", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_model_fast_page_0" => {
                    card_text(card).contains("当前：Choice 99")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert!(fake.requests().into_iter().any(|(method, request)| {
        method == "session/set_config_option"
            && request["params"]["configId"] == "model"
            && request["params"]["value"] == "m99"
    }));
}

#[tokio::test]
async fn fast_model_pick_does_not_wait_for_sibling_patches_and_new_token_works_immediately() {
    let (options, set_result, _updated) = many_model_options(250, "m0");
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), set_result]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    for index in 0..40 {
        platform.given_reply_id(&format!("msg_model_gate_page_{index}"));
    }
    send_command(&app, "/model", "msg_multi_model_gate").await;
    let cards = platform.replied_cards().await;
    assert!(cards.len() >= 4, "250 choices span several cards");
    let total = cards.len();
    let (page_index, clicked) = cards
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, card)| {
            crate::bridge::test_support::card_button_by_label(card, "Choice 249")
                .map(|button| (index, button.clone()))
        })
        .expect("last choice button on a later page");
    assert!(page_index > 0);
    let clicked_message_id = format!("msg_model_gate_page_{page_index}");
    let sibling_message_id = "msg_model_gate_page_0";
    let (entered, release) = platform.pause("update", sibling_message_id);
    let started = std::time::Instant::now();
    let ack = tokio::time::timeout(
        Duration::from_secs(1),
        app.host_action_on_message(clicked["value"].clone(), &clicked_message_id),
    )
    .await
    .expect("fast model callback does not await sibling update_message")
    .expect("fast model click acks");
    assert!(started.elapsed() < Duration::from_secs(1));
    let clicked_card = ack.card.expect("fast ack returns clicked page card");
    assert_picker_card_fits(&clicked_card);
    let text = card_text(&clicked_card);
    assert!(
        text.contains(&format!("（第 {} / {} 页）", page_index + 1, total))
            && text.contains("当前：Choice 249"),
        "clicked page ack has rebuilt clicked-page content: {text}"
    );
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("background sibling patch reaches the gate");

    // A sibling card carrying the NEW page token is valid immediately, even
    // while the first sibling patch is still blocked.
    let mut sibling_click = crate::bridge::test_support::card_button_by_label(&clicked_card, "Choice 249")
        .expect("clicked rebuilt button carries the new page token")["value"]
        .clone();
    sibling_click["picker_page"] = json!(0);
    let writes_before = request_count(&fake, "session/set_config_option");
    let sibling_ack = tokio::time::timeout(
        Duration::from_secs(1),
        app.host_action_on_message(sibling_click, sibling_message_id),
    )
    .await
    .expect("sibling click with new token returns promptly")
    .expect("sibling click acks");
    let sibling_card = sibling_ack.card.expect("sibling click returns updated page 1");
    assert_picker_card_fits(&sibling_card);
    assert!(
        card_text(&sibling_card).contains(&format!("（第 1 / {total} 页）")),
        "sibling click resolves the rebuilt page 1: {}",
        card_text(&sibling_card)
    );
    assert!(
        request_count(&fake, "session/set_config_option") > writes_before,
        "sibling click with new token writes instead of failing expired"
    );

    release.notify_one();
    wait_until("blocked sibling patch eventually lands", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == sibling_message_id => {
                    card_text(card).contains("当前：Choice 249")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
}

#[test]
fn model_page_tokens_bind_owner_and_fail_closed_after_eviction() {
    let store = crate::bridge::picker_choices::PickerChoiceStore::new();
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let other = crate::config::ThreadKey::new("chat_2".into(), "chat_2".into());
    store.register_pages(&owner, "page_token_00001", 2);
    assert_eq!(
        store
            .page_slots(&owner, "page_token_00001")
            .expect("owner resolves")
            .len(),
        2
    );
    assert!(
        store.page_slots(&other, "page_token_00001").is_none(),
        "wrong owner fails closed"
    );
    assert!(
        !store.complete_page(&other, "page_token_00001", 0, "msg_bad".into()),
        "wrong owner cannot record a page"
    );
    assert!(store.complete_page(&owner, "page_token_00001", 0, "msg_ok".into()));
    assert_eq!(
        store.page_slots(&owner, "page_token_00001").unwrap()[0],
        crate::bridge::picker_choices::PickerPageSlot::Written("msg_ok".into())
    );
    for index in 0..128 {
        store.register_pages(&owner, &format!("page_token_evict_{index:03}"), 1);
    }
    assert!(
        store.page_slots(&owner, "page_token_00001").is_none(),
        "evicted page token fails closed"
    );
}

fn growing_model_options(
    initial_count: usize,
    updated_count: usize,
    updated_current: &str,
) -> (Vec<String>, String) {
    let make = |count: usize, current: &str| {
        let pairs = (0..count)
            .map(|index| (format!("m{index}"), format!("Choice {index}")))
            .collect::<Vec<_>>();
        let choice_value = Value::Array(
            pairs
                .iter()
                .map(|(value, name)| json!({ "value": value, "name": name }))
                .collect(),
        );
        select_option("model", "Model", "model", current, choice_value)
    };
    let initial = make(initial_count, "m0");
    let updated = make(updated_count, updated_current);
    let set_result = Value::Array(vec![serde_json::from_str::<Value>(&updated).unwrap()]).to_string();
    (vec![initial], set_result)
}

fn model_page_token(card: &Value) -> String {
    card_buttons(card)
        .into_iter()
        .find_map(|button| button["value"]["picker_page_token"].as_str().map(str::to_string))
        .expect("multi-page model card carries a page token")
}

fn model_page_position(card: &Value) -> (usize, usize) {
    let text = card_text(card);
    let rest = text
        .split("（第 ")
        .nth(1)
        .expect("card carries a page position")
        .split(" 页）")
        .next()
        .expect("page position closes");
    let (current, total) = rest.split_once(" / ").expect("page position has a total");
    (
        current.parse().expect("current page number"),
        total.parse().expect("total page number"),
    )
}

fn first_model_option_value(card: &Value) -> Value {
    card_buttons(card)
        .into_iter()
        .find_map(|button| {
            let value = &button["value"];
            (value["action"] == "model"
                && value["value"]
                    .as_str()
                    .is_some_and(|picked| picked.starts_with('m')))
            .then(|| value.clone())
        })
        .expect("model option button")
}

async fn reply_cards_with_hint(platform: &RecordingPlatform, hint: &str) -> usize {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| match call {
            PlatformCall::ReplyCard { card, .. } => card_text(card).contains(hint),
            _ => false,
        })
        .count()
}

async fn update_count_for(platform: &RecordingPlatform, target: &str) -> usize {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| matches!(call, PlatformCall::UpdateMessage { message_id, .. } if message_id == target))
        .count()
}

#[tokio::test]
async fn failed_model_growth_page_retries_and_ambiguous_growth_is_not_duplicated() {
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let (options, set_result) = growing_model_options(60, 160, "m159");

    // Definite failure on the first growth page: it stays retryable while the
    // remaining growth pages land.
    {
        let mut args = config_args(&options);
        args.extend([arg("--config-set-result"), set_result.clone()]);
        let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
        platform.given_reply_id("msg_retry_page_0");
        platform.given_reply_id("msg_retry_page_1");
        send_command(&app, "/model", "msg_model_retry_root").await;
        let cards = platform.replied_cards().await;
        let initial_pages = cards.len();
        assert_eq!(initial_pages, 2, "60 initial choices span 2 cards");
        let token = model_page_token(&cards[0]);
        let clicked = first_model_option_value(&cards[0]);
        for index in 0..20 {
            platform.given_reply_id(&format!("msg_retry_growth_{index}"));
        }
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Refused(429));
        let ack = app
            .host_action_on_message(clicked, "msg_retry_page_0")
            .await
            .expect("growth pick acks");
        let clicked_card = ack.card.expect("fast ack returns clicked page");
        let (_, updated_pages) = model_page_position(&clicked_card);
        assert_eq!(updated_pages, 4, "160 updated choices span 4 cards");
        let failed_hint = format!("（第 {} / {} 页）", initial_pages + 1, updated_pages);
        let next_hint = format!("（第 {} / {} 页）", initial_pages + 2, updated_pages);
        wait_until(
            "first growth page retryable and remaining growth tracked",
            || async {
                let slots = app.picker_choices.page_slots(&owner, &token)?;
                (slots.len() == updated_pages
                    && matches!(
                        slots.get(initial_pages),
                        Some(crate::bridge::picker_choices::PickerPageSlot::Missing)
                    )
                    && slots.iter().skip(initial_pages + 1).all(|slot| {
                        matches!(slot, crate::bridge::picker_choices::PickerPageSlot::Written(_))
                    }))
                .then_some(())
            },
        )
        .await;
        assert_eq!(
            reply_cards_with_hint(&platform, &failed_hint).await,
            0,
            "the definite failure did not post the failed growth page"
        );
        assert_eq!(reply_cards_with_hint(&platform, &next_hint).await, 1);

        let retry_click = first_model_option_value(&clicked_card);
        app.host_action_on_message(retry_click, "msg_retry_page_0")
            .await
            .expect("retry click acks");
        wait_until("failed growth page retried and tracked", || async {
            let slots = app.picker_choices.page_slots(&owner, &token)?;
            matches!(
                slots.get(initial_pages),
                Some(crate::bridge::picker_choices::PickerPageSlot::Written(_))
            )
            .then_some(())
        })
        .await;
        assert_eq!(
            reply_cards_with_hint(&platform, &failed_hint).await,
            1,
            "the next click retries the failed page exactly once"
        );
        assert_eq!(reply_cards_with_hint(&platform, &next_hint).await, 1);

        let updates_before = update_count_for(&platform, "msg_retry_page_1").await;
        let third_click = first_model_option_value(&clicked_card);
        app.host_action_on_message(third_click, "msg_retry_page_0")
            .await
            .expect("tracked deck click acks");
        wait_until("third refresh patches sibling", || async {
            (update_count_for(&platform, "msg_retry_page_1").await > updates_before).then_some(())
        })
        .await;
        assert_eq!(
            reply_cards_with_hint(&platform, &failed_hint).await,
            1,
            "tracked growth page is never reposted"
        );
        assert_eq!(reply_cards_with_hint(&platform, &next_hint).await, 1);
        let _ = fake;
    }

    // Accepted-but-lost growth page is ambiguous: never reposted on a later click.
    {
        let mut args = config_args(&options);
        args.extend([arg("--config-set-result"), set_result]);
        let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
        platform.given_reply_id("msg_ambig_page_0");
        platform.given_reply_id("msg_ambig_page_1");
        send_command(&app, "/model", "msg_model_ambig_root").await;
        let cards = platform.replied_cards().await;
        let initial_pages = cards.len();
        assert_eq!(initial_pages, 2);
        let token = model_page_token(&cards[0]);
        let clicked = first_model_option_value(&cards[0]);
        for index in 0..20 {
            platform.given_reply_id(&format!("msg_ambig_growth_{index}"));
        }
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::AfterSend);
        let ack = app
            .host_action_on_message(clicked, "msg_ambig_page_0")
            .await
            .expect("ambiguous growth pick acks");
        let clicked_card = ack.card.expect("fast ack returns clicked page");
        let (_, updated_pages) = model_page_position(&clicked_card);
        assert_eq!(updated_pages, 4);
        let ambiguous_hint = format!("（第 {} / {} 页）", initial_pages + 1, updated_pages);
        let next_hint = format!("（第 {} / {} 页）", initial_pages + 2, updated_pages);
        wait_until("ambiguous growth page and remaining tracked", || async {
            let slots = app.picker_choices.page_slots(&owner, &token)?;
            (matches!(
                slots.get(initial_pages),
                Some(crate::bridge::picker_choices::PickerPageSlot::Ambiguous)
            ) && slots
                .iter()
                .skip(initial_pages + 1)
                .all(|slot| matches!(slot, crate::bridge::picker_choices::PickerPageSlot::Written(_))))
            .then_some(())
        })
        .await;
        assert_eq!(reply_cards_with_hint(&platform, &ambiguous_hint).await, 1);
        assert_eq!(reply_cards_with_hint(&platform, &next_hint).await, 1);

        let updates_before = update_count_for(&platform, "msg_ambig_page_1").await;
        let next_click = first_model_option_value(&clicked_card);
        app.host_action_on_message(next_click, "msg_ambig_page_0")
            .await
            .expect("click after ambiguous growth acks");
        wait_until("click patches sibling", || async {
            (update_count_for(&platform, "msg_ambig_page_1").await > updates_before).then_some(())
        })
        .await;
        assert_eq!(
            reply_cards_with_hint(&platform, &ambiguous_hint).await,
            1,
            "ambiguous growth page is not duplicated"
        );
        assert_eq!(reply_cards_with_hint(&platform, &next_hint).await, 1);
        let slots = app.picker_choices.page_slots(&owner, &token).unwrap();
        assert!(matches!(
            slots.get(initial_pages),
            Some(crate::bridge::picker_choices::PickerPageSlot::Ambiguous)
        ));
        let _ = fake;
    }
}

#[tokio::test]
async fn overlapping_model_clicks_share_growth_reservations_without_duplicate_pages() {
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let (options, set_result) = growing_model_options(60, 160, "m159");
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), set_result]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
    platform.given_reply_id("msg_overlap_page_0");
    platform.given_reply_id("msg_overlap_page_1");
    send_command(&app, "/model", "msg_model_overlap_root").await;
    let cards = platform.replied_cards().await;
    let initial_pages = cards.len();
    assert_eq!(initial_pages, 2);
    let token = model_page_token(&cards[0]);
    platform.given_reply_id("msg_overlap_growth_0");
    platform.given_reply_id("msg_overlap_growth_1");

    let (entered, release) = platform.pause("update", "msg_overlap_page_1");
    let first_click = first_model_option_value(&cards[0]);
    let first_ack = tokio::time::timeout(
        Duration::from_secs(2),
        app.host_action_on_message(first_click, "msg_overlap_page_0"),
    )
    .await
    .expect("first overlapping click returns promptly")
    .expect("first click acks")
    .card
    .expect("first ack card");
    assert_picker_card_fits(&first_ack);
    assert_eq!(model_page_token(&first_ack), token);
    let (_, updated_pages) = model_page_position(&first_ack);
    assert_eq!(updated_pages, 4);
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("first refresh parks on the sibling patch");

    let second_click = first_model_option_value(&cards[1]);
    let second_ack = tokio::time::timeout(
        Duration::from_secs(2),
        app.host_action_on_message(second_click, "msg_overlap_page_1"),
    )
    .await
    .expect("second overlapping click returns promptly")
    .expect("second click acks")
    .card
    .expect("second ack card");
    assert_picker_card_fits(&second_ack);
    assert_eq!(model_page_token(&second_ack), token);
    assert_eq!(model_page_position(&second_ack), (2, updated_pages));
    let first_growth_hint = format!("（第 {} / {} 页）", initial_pages + 1, updated_pages);
    let second_growth_hint = format!("（第 {} / {} 页）", initial_pages + 2, updated_pages);
    assert_eq!(
        reply_cards_with_hint(&platform, &first_growth_hint).await,
        0,
        "overlap arrives before the first growth send starts"
    );

    release.notify_one();
    wait_until("all page slots tracked once", || async {
        let slots = app.picker_choices.page_slots(&owner, &token)?;
        (slots.len() == updated_pages
            && matches!(&slots[0], crate::bridge::picker_choices::PickerPageSlot::Written(id) if id == "msg_overlap_page_0")
            && matches!(&slots[1], crate::bridge::picker_choices::PickerPageSlot::Written(id) if id == "msg_overlap_page_1")
            && matches!(&slots[2], crate::bridge::picker_choices::PickerPageSlot::Written(id) if id == "msg_overlap_growth_0")
            && matches!(&slots[3], crate::bridge::picker_choices::PickerPageSlot::Written(id) if id == "msg_overlap_growth_1"))
        .then_some(())
    })
    .await;
    wait_until("newest refresh patches the growth page", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_overlap_growth_0" => {
                    card_text(card).contains(&first_growth_hint)
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(
        reply_cards_with_hint(&platform, &first_growth_hint).await,
        1,
        "first growth page is posted exactly once across overlapping clicks"
    );
    assert_eq!(
        reply_cards_with_hint(&platform, &second_growth_hint).await,
        1,
        "second growth page is posted exactly once across overlapping clicks"
    );
    let growth_card = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } if card_text(card).contains(&first_growth_hint) => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("posted growth page card");
    assert_eq!(model_page_token(&growth_card), token);
    let updated_cards = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::UpdateMessage { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        updated_cards.iter().all(|card| model_page_token(card) == token),
        "every refreshed page carries the single shared page token"
    );

    let later_click = first_model_option_value(&growth_card);
    let writes_before = request_count(&fake, "session/set_config_option");
    let later_ack = tokio::time::timeout(
        Duration::from_secs(2),
        app.host_action_on_message(later_click, "msg_overlap_growth_0"),
    )
    .await
    .expect("grown card click returns promptly")
    .expect("grown card click acks")
    .card
    .expect("grown card ack");
    assert_picker_card_fits(&later_ack);
    let later_text = card_text(&later_ack);
    assert!(
        later_text.contains(&first_growth_hint) && !later_text.contains("过期"),
        "grown page card remains live after the overlapping refresh: {later_text}"
    );
    wait_until("grown page click writes the model option", || async {
        (request_count(&fake, "session/set_config_option") > writes_before).then_some(())
    })
    .await;
    assert_eq!(reply_cards_with_hint(&platform, &first_growth_hint).await, 1);
    assert_eq!(reply_cards_with_hint(&platform, &second_growth_hint).await, 1);
}

#[tokio::test]
async fn older_model_deck_refreshes_only_its_own_pages_and_never_corrupts_newer_deck() {
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let (options, set_result) = growing_model_options(60, 60, "m59");
    let mut args = config_args(&options);
    args.extend([arg("--config-set-result"), set_result]);
    let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;

    platform.given_reply_id("msg_deck1_0");
    platform.given_reply_id("msg_deck1_1");
    send_command(&app, "/model", "msg_model_deck1_root").await;
    let deck1 = platform.replied_cards().await;
    assert_eq!(deck1.len(), 2);
    let token1 = model_page_token(&deck1[0]);

    platform.given_reply_id("msg_deck2_0");
    platform.given_reply_id("msg_deck2_1");
    send_command(&app, "/model", "msg_model_deck2_root").await;
    let all = platform.replied_cards().await;
    assert_eq!(all.len(), 4);
    let deck2 = all[2..].to_vec();
    let token2 = model_page_token(&deck2[0]);
    assert_ne!(token1, token2, "each /model deck owns a distinct page token");
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token1).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_1".into()),
        ]
    );
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token2).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_1".into()),
        ]
    );

    let old_deck_click = first_model_option_value(&deck1[0]);
    let old_ack = app
        .host_action_on_message(old_deck_click, "msg_deck1_0")
        .await
        .expect("old deck click acks")
        .card
        .expect("old deck ack card");
    assert_picker_card_fits(&old_ack);
    assert_eq!(
        model_page_token(&old_ack),
        token1,
        "old deck refresh keeps its own token"
    );
    assert_eq!(model_page_position(&old_ack), (1, 2));
    wait_until("old deck sibling page patched", || async {
        (update_count_for(&platform, "msg_deck1_1").await > 0).then_some(())
    })
    .await;
    assert!(
        platform.calls.lock().await.iter().all(|call| !matches!(
            call,
            PlatformCall::UpdateMessage { message_id, .. }
                if message_id == "msg_deck2_0" || message_id == "msg_deck2_1"
        )),
        "refreshing the old deck must not patch any newer-deck message"
    );
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token1).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_1".into()),
        ],
        "old deck slots are preserved"
    );
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token2).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_1".into()),
        ],
        "newer deck slots are not overwritten"
    );

    let newer_deck_click = first_model_option_value(&deck2[1]);
    let newer_ack = app
        .host_action_on_message(newer_deck_click, "msg_deck2_1")
        .await
        .expect("newer deck click acks")
        .card
        .expect("newer deck ack card");
    assert_picker_card_fits(&newer_ack);
    assert_eq!(model_page_token(&newer_ack), token2);
    assert_eq!(model_page_position(&newer_ack), (2, 2));
    wait_until("newer deck sibling page patched", || async {
        (update_count_for(&platform, "msg_deck2_0").await > 0).then_some(())
    })
    .await;
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token1).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck1_1".into()),
        ]
    );
    assert_eq!(
        app.picker_choices.page_slots(&owner, &token2).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_deck2_1".into()),
        ]
    );
    let _ = fake;
}

#[tokio::test]
async fn old_single_page_model_card_does_not_displace_active_multi_page_deck_slot() {
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let (_multi_options, multi_result) = growing_model_options(160, 160, "m159");
    let single = select_option(
        "model",
        "Model",
        "model",
        "m0",
        choices(&[("m0", "M0"), ("m1", "M1")]),
    );
    let mut args = config_args(&[single]);
    args.extend([arg("--config-set-result"), multi_result]);
    let (fake, app, platform, session_id, project) = acp_bridge_app(&args).await;
    platform.given_reply_id("msg_old_single");
    send_command(&app, "/model", "msg_model_single_root").await;
    let old_cards = platform.replied_cards().await;
    assert_eq!(old_cards.len(), 1);
    let old_card = old_cards[0].clone();
    assert!(
        card_buttons(&old_card)
            .iter()
            .all(|button| button["value"].get("picker_page_token").is_none()),
        "a single-page model card carries no page token"
    );
    let old_click = crate::bridge::test_support::card_button_by_label(&old_card, "M0")
        .expect("old single-page option")["value"]
        .clone();

    app.client
        .set_session_config_option(
            &session_id,
            "model",
            &SessionConfigOptionValue::Select("m0".into()),
            Some(&project),
        )
        .await
        .expect("grow session options to a multi-page surface")
        .expect("options returned");
    for index in 0..4 {
        platform.given_reply_id(&format!("msg_active_{index}"));
    }
    send_command(&app, "/model", "msg_model_multi_root").await;
    let all = platform.replied_cards().await;
    assert_eq!(all.len(), 5);
    let active_cards = all[1..].to_vec();
    let active_token = model_page_token(&active_cards[0]);
    assert_eq!(
        app.picker_choices.page_slots(&owner, &active_token).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_1".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_2".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_3".into()),
        ]
    );
    for index in 0..3 {
        platform.given_reply_id(&format!("msg_old_growth_{index}"));
    }
    let old_ack = app
        .host_action_on_message(old_click, "msg_old_single")
        .await
        .expect("old single-page click acks")
        .card
        .expect("old single-page click returns a card");
    assert_picker_card_fits(&old_ack);
    let old_token = model_page_token(&old_ack);
    assert_ne!(
        old_token, active_token,
        "clicking an old single-page card starts its own deck, not the active one"
    );
    assert_eq!(
        app.picker_choices.page_slots(&owner, &active_token).unwrap(),
        vec![
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_0".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_1".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_2".into()),
            crate::bridge::picker_choices::PickerPageSlot::Written("msg_active_3".into()),
        ],
        "the active multi-page deck keeps every one of its slots"
    );
    assert!(
        platform.calls.lock().await.iter().all(|call| !matches!(
            call,
            PlatformCall::UpdateMessage { message_id, .. }
                if message_id.starts_with("msg_active_")
        )),
        "the old single-page click must not patch the active deck's messages"
    );

    let active_click = first_model_option_value(&active_cards[1]);
    let active_ack = app
        .host_action_on_message(active_click, "msg_active_1")
        .await
        .expect("active deck remains clickable")
        .card
        .expect("active deck ack card");
    assert_picker_card_fits(&active_ack);
    assert_eq!(
        model_page_token(&active_ack),
        active_token,
        "the active deck still resolves its own token"
    );
    assert_eq!(model_page_position(&active_ack), (2, 4));
    wait_until("active deck refreshes its sibling pages", || async {
        (update_count_for(&platform, "msg_active_0").await > 0).then_some(())
    })
    .await;
    let _ = fake;
}

#[tokio::test]
async fn failed_initial_model_page_slots_are_retryable_or_ambiguous_not_in_flight() {
    let owner = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let (options, set_result) = growing_model_options(60, 60, "m59");

    // Definite initial page-2 failure: slot is Missing and a later click retries it.
    {
        let mut args = config_args(&options);
        args.extend([arg("--config-set-result"), set_result.clone()]);
        let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
        platform.given_reply_id("msg_init_fail_0");
        platform.given_reply_id("msg_init_fail_1");
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Lands);
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Refused(429));
        send_command(&app, "/model", "msg_model_init_fail_root").await;
        let cards = platform.replied_cards().await;
        assert_eq!(cards.len(), 1, "only page 1 of the initial deck lands");
        let token = model_page_token(&cards[0]);
        assert_eq!(
            app.picker_choices.page_slots(&owner, &token).unwrap(),
            vec![
                crate::bridge::picker_choices::PickerPageSlot::Written("msg_init_fail_0".into()),
                crate::bridge::picker_choices::PickerPageSlot::Missing,
            ],
            "a definite initial page failure is retryable Missing, never InFlight"
        );
        platform.given_reply_id("msg_init_retry_page_1");
        let click = first_model_option_value(&cards[0]);
        app.host_action_on_message(click, "msg_init_fail_0")
            .await
            .expect("click on the sent initial page acks");
        wait_until("failed initial page retried and tracked", || async {
            let slots = app.picker_choices.page_slots(&owner, &token)?;
            matches!(
                slots.get(1),
                Some(crate::bridge::picker_choices::PickerPageSlot::Written(id))
                    if id == "msg_init_retry_page_1"
            )
            .then_some(())
        })
        .await;
        let hint = format!("（第 2 / {} 页）", initial_total_page_hint(&cards[0]));
        assert_eq!(reply_cards_with_hint(&platform, &hint).await, 1);
        let _ = fake;
    }

    // Accepted-but-lost initial page-2 failure: slot is Ambiguous and never reposted.
    {
        let mut args = config_args(&options);
        args.extend([arg("--config-set-result"), set_result]);
        let (fake, app, platform, _session_id, _project) = acp_bridge_app(&args).await;
        platform.given_reply_id("msg_init_ambig_0");
        platform.given_reply_id("msg_init_ambig_1");
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Lands);
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::AfterSend);
        send_command(&app, "/model", "msg_model_init_ambig_root").await;
        let cards = platform.replied_cards().await;
        let sent_page = cards
            .iter()
            .find(|card| model_page_position(card).0 == 1)
            .expect("initial page 1 card");
        let token = model_page_token(sent_page);
        assert_eq!(
            app.picker_choices.page_slots(&owner, &token).unwrap(),
            vec![
                crate::bridge::picker_choices::PickerPageSlot::Written("msg_init_ambig_0".into()),
                crate::bridge::picker_choices::PickerPageSlot::Ambiguous,
            ],
            "an accepted-but-lost initial page is Ambiguous, never InFlight"
        );
        let hint = format!("（第 2 / {} 页）", model_page_position(sent_page).1);
        assert_eq!(reply_cards_with_hint(&platform, &hint).await, 1);
        let click = first_model_option_value(sent_page);
        app.host_action_on_message(click, "msg_init_ambig_0")
            .await
            .expect("click after ambiguous initial page acks");
        wait_until("click writes the model option", || async {
            (request_count(&fake, "session/set_config_option") > 0).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            reply_cards_with_hint(&platform, &hint).await,
            1,
            "ambiguous initial page is not reposted"
        );
        assert!(matches!(
            app.picker_choices.page_slots(&owner, &token).unwrap().get(1),
            Some(crate::bridge::picker_choices::PickerPageSlot::Ambiguous)
        ));
    }
}

fn initial_total_page_hint(card: &Value) -> usize {
    model_page_position(card).1
}
