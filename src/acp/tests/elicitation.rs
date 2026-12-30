//! ACP elicitation wire, Backend and bridge/card tests (#1596): advertised
//! form/URL modes, schema mapping and validation, consent controls, completion
//! and Chat routing.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::Backend;
use crate::backend::types::{
    CreateSessionInput, FormAnswer, FormFieldKind, FormValue, Location, QuestionRequest, RequestScope,
    SessionListQuery,
};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    HostCardAction, PlatformCall, RecordingPlatform, card_buttons, card_text, seed_entry, test_config,
};
use crate::config::{SessionEntry, ThreadKey};
use crate::state::StateLayout;

use super::agent::{FakeAcpAgent, config_with_args};
use super::wait_until;

fn script_args(requests: &[(&str, Value)]) -> Vec<String> {
    let mut args = Vec::new();
    for (method, params) in requests {
        args.push("--client-request".to_string());
        args.push(json!({ "method": method, "params": params }).to_string());
    }
    args
}

fn form_params(extra: Value) -> Value {
    let mut params = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "选择部署策略",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "strategy": {
                    "type": "string",
                    "title": "策略",
                    "description": "请选择一种策略",
                    "enum": ["conservative", "balanced"],
                    "default": "conservative"
                },
                "replicas": {
                    "type": "integer",
                    "title": "副本",
                    "minimum": 1,
                    "default": 2
                },
                "confirm": {
                    "type": "boolean",
                    "title": "确认",
                    "description": "是否确认部署"
                },
                "note": {
                    "type": "string",
                    "title": "备注"
                }
            },
            "required": ["strategy", "confirm"]
        }
    });
    if let Value::Object(more) = extra {
        for (key, value) in more {
            params[key] = value;
        }
    }
    params
}

fn bridge_form_params() -> Value {
    json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "选择部署策略",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "strategy": {
                    "type": "string",
                    "title": "策略",
                    "description": "请选择一种策略",
                    "enum": ["conservative", "balanced"],
                    "default": "conservative"
                },
                "confirm": {
                    "type": "boolean",
                    "title": "确认",
                    "description": "是否确认部署"
                }
            },
            "required": ["strategy", "confirm"]
        }
    })
}

fn url_params(elicitation_id: &str, message: &str) -> Value {
    json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": elicitation_id,
        "url": "https://auth.example.test:8443/connect?elicitationId=oauth-1",
        "message": message
    })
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
        })
        .await
        .expect("create session")
        .id
}

async fn trigger(client: &AcpClient, session_id: &str, message_id: &str) {
    client
        .prompt(
            session_id,
            "trigger elicitation",
            &[],
            &[],
            None,
            None,
            None,
            Some(message_id),
        )
        .await
        .expect("trigger prompt");
}

async fn wait_questions(client: &AcpClient, directory: Option<&str>, count: usize) -> Vec<QuestionRequest> {
    wait_until("pending ACP elicitations", || async {
        let questions = client.list_questions(directory).await.expect("list questions");
        (questions.len() == count).then_some(questions)
    })
    .await
}

fn answer(key: &str, value: FormValue) -> FormAnswer {
    FormAnswer {
        key: key.to_string(),
        value: Some(value),
    }
}

#[tokio::test]
async fn form_elicitation_maps_schema_validates_answers_and_accepts_content() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[("elicitation/create", form_params(json!({})))]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_form_map").await;

    let pending = wait_questions(&client, Some(&project.to_string_lossy()), 1).await;
    let request = &pending[0];
    assert_eq!(request.scope, RequestScope::Session);
    assert_eq!(request.session_id, session);
    assert_eq!(request.title, "选择部署策略");
    assert!(!request.is_url());
    let field = |key: &str| {
        request
            .questions
            .iter()
            .find(|field| field.key == key)
            .unwrap_or_else(|| panic!("missing field `{key}`: {:?}", request.questions))
    };
    let strategy = field("strategy");
    assert_eq!(strategy.kind, FormFieldKind::String);
    assert!(strategy.required);
    assert_eq!(strategy.question, "请选择一种策略");
    assert_eq!(
        strategy
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["conservative", "balanced"]
    );
    assert_eq!(
        strategy.default_value,
        Some(FormValue::Text("conservative".into()))
    );
    let replicas = field("replicas");
    assert_eq!(replicas.kind, FormFieldKind::Integer);
    assert_eq!(replicas.default_value, Some(FormValue::Integer(2)));
    assert!(!replicas.required);
    assert_eq!(field("confirm").kind, FormFieldKind::Boolean);
    assert!(field("confirm").required);
    assert_eq!(field("note").kind, FormFieldKind::String);
    assert!(!field("note").required);

    let request_id = request.id.clone();
    let directory = project.to_string_lossy().into_owned();
    let wrong_enum = client
        .reply_question(
            &session,
            &request_id,
            &[
                answer("strategy", FormValue::Text("unknown".into())),
                answer("confirm", FormValue::Bool(true)),
            ],
            Some(&directory),
        )
        .await
        .expect_err("an enum value outside the schema is refused");
    assert!(wrong_enum.to_string().contains("allowed values"), "{wrong_enum}");
    let wrong_primitive = client
        .reply_question(
            &session,
            &request_id,
            &[
                answer("strategy", FormValue::Text("balanced".into())),
                answer("confirm", FormValue::Text("yes".into())),
            ],
            Some(&directory),
        )
        .await
        .expect_err("a boolean field refuses a string");
    assert!(
        wrong_primitive.to_string().contains("expected a boolean"),
        "{wrong_primitive}"
    );
    let missing_required = client
        .reply_question(
            &session,
            &request_id,
            &[answer("strategy", FormValue::Text("balanced".into()))],
            Some(&directory),
        )
        .await
        .expect_err("a required field must be answered");
    assert!(
        missing_required.to_string().contains("required"),
        "{missing_required}"
    );
    assert_eq!(
        client.list_questions(None).await.expect("questions").len(),
        1,
        "failed validation keeps the elicitation pending"
    );
    assert!(fake.client_responses().is_empty());

    client
        .reply_question(
            &session,
            &request_id,
            &[
                answer("strategy", FormValue::Text("balanced".into())),
                answer("confirm", FormValue::Bool(true)),
                answer("note", FormValue::Text("edited by user".into())),
            ],
            Some(&directory),
        )
        .await
        .expect("valid edited answers are accepted");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "strategy": "balanced",
                "replicas": 2,
                "confirm": true,
                "note": "edited by user"
            }
        }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn form_elicitation_decline_and_cancel_reply_matching_actions() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        ("elicitation/create", form_params(json!({}))),
        ("elicitation/create", form_params(json!({}))),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_form_actions").await;

    let first = wait_questions(&client, None, 1).await[0].id.clone();
    client
        .reject_question(&session, &first, None)
        .await
        .expect("decline form elicitation");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "decline" }),
        "{responses:?}"
    );

    let second = wait_questions(&client, None, 1).await[0].id.clone();
    assert_ne!(second, first);
    client
        .cancel_question(&session, &second, None)
        .await
        .expect("cancel form elicitation");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(
        responses[1]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn session_cancel_answers_pending_form_elicitation_with_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", form_params(json!({})))]);
    args.push("--prompt-wait-for-cancel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_form_session_cancel").await;
    let pending = wait_questions(&client, None, 1).await;

    client.interrupt(&session).await.expect("cancel the session");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "session cancel answers pending elicitations with ACP cancel: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
    let _ = pending;
}

#[tokio::test]
async fn url_elicitation_accepts_declines_and_cancels_with_protocol_actions() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        ("elicitation/create", url_params("url-1", "授权 1")),
        ("elicitation/create", url_params("url-2", "授权 2")),
        ("elicitation/create", url_params("url-3", "授权 3")),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;

    trigger(&client, &session, "msg_url_1").await;
    let pending = wait_questions(&client, None, 1).await;
    assert!(pending[0].is_url());
    assert_eq!(
        pending[0].url.as_deref(),
        Some("https://auth.example.test:8443/connect?elicitationId=oauth-1")
    );
    client
        .reply_question(&session, &pending[0].id, &[], None)
        .await
        .expect("accept URL elicitation");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );

    let pending = wait_questions(&client, None, 1).await;
    client
        .reject_question(&session, &pending[0].id, None)
        .await
        .expect("decline URL elicitation");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(
        responses[1]["result"],
        json!({ "action": "decline" }),
        "{responses:?}"
    );

    let pending = wait_questions(&client, None, 1).await;
    client
        .cancel_question(&session, &pending[0].id, None)
        .await
        .expect("cancel URL elicitation");
    let responses = fake.wait_for_client_responses(3).await;
    assert_eq!(
        responses[2]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn elicitation_complete_clears_matching_id_and_ignores_unknown_replays() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", url_params("oauth-1", "授权"))]);
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--prompt-wait-for-cancel".to_string());
    for id in ["unknown-id", "oauth-1", "oauth-1"] {
        args.push("--notify-on-method".to_string());
        args.push("session/list".to_string());
        args.push(
            json!({
                "method": "elicitation/complete",
                "params": { "elicitationId": id }
            })
            .to_string(),
        );
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_url_complete").await;
    let pending = wait_questions(&client, None, 1).await;
    assert_eq!(
        pending[0].url.as_deref(),
        Some("https://auth.example.test:8443/connect?elicitationId=oauth-1")
    );

    client
        .list_sessions(SessionListQuery::default())
        .await
        .expect("session/list triggers completions");
    assert!(
        client.list_questions(None).await.expect("list").is_empty(),
        "matching complete clears the URL elicitation; unknown/replayed ids are ignored"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses.len(),
        1,
        "a completed pending elicitation answers once and replays are ignored: {responses:?}"
    );
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    let _ = client.interrupt(&session).await;
}

#[tokio::test]
async fn elicitation_complete_after_accept_allows_reusing_the_id() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", url_params("oauth-reuse", "授权"))]);
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--notify-on-method".to_string());
    args.push("session/list".to_string());
    args.push(
        json!({
            "method": "elicitation/complete",
            "params": { "elicitationId": "oauth-reuse" }
        })
        .to_string(),
    );
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_url_reuse_1").await;
    let first = wait_questions(&client, None, 1).await[0].id.clone();
    client
        .reply_question(&session, &first, &[], None)
        .await
        .expect("accept first URL elicitation");
    fake.wait_for_client_responses(1).await;

    client
        .list_sessions(SessionListQuery::default())
        .await
        .expect("session/list clears the completed id");
    trigger(&client, &session, "msg_url_reuse_2").await;
    let second = wait_questions(&client, None, 1).await[0].id.clone();
    assert_ne!(second, first, "a fresh request is created after completion");
    client
        .reply_question(&session, &second, &[], None)
        .await
        .expect("the completed id is reusable");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(
        responses[1]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn unadvertised_elicitation_mode_is_refused_with_invalid_params() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[(
        "elicitation/create",
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "_browser",
            "message": "打开浏览器",
            "url": "https://example.test/"
        }),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_unadvertised").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["error"]["code"], json!(-32602), "{responses:?}");
    let message = responses[0]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("not advertised"), "{responses:?}");
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

/// Build an App with one ACP Agent Client and the given `(chat, session,
/// directory)` mappings. Entries are seeded in order; the Host main
/// conversation fixture relies on the oldest p2p lobby mapping winning.
async fn bridge_app(
    fake: &FakeAcpAgent,
    client: Arc<AcpClient>,
    entries: &[(&str, &str, &str)],
) -> (Arc<App>, Arc<RecordingPlatform>) {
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
        .expect("ACP elicitation bridge app"),
    );
    app.runtime_reconcile
        .interval_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    app.completion_notice_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    for (chat, session, directory) in entries {
        seed_entry(
            &app,
            SessionEntry::new(
                ThreadKey::new((*chat).into(), (*chat).into()),
                *session,
                *directory,
            ),
        )
        .await;
    }
    (app, platform)
}

async fn sweep_questions(app: &Arc<App>) {
    let mut seen = HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
}

async fn all_card_targets(platform: &Arc<RecordingPlatform>) -> Vec<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { receive_id, .. } => Some(receive_id.clone()),
            PlatformCall::ReplyCard { reply_to, .. } => Some(reply_to.clone()),
            _ => None,
        })
        .collect()
}

async fn sent_cards_to(platform: &Arc<RecordingPlatform>, chat: &str) -> Vec<Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { receive_id, card } if receive_id == chat => Some(card.clone()),
            _ => None,
        })
        .collect()
}

fn button_with_reply(card: &Value, reply: &str) -> Value {
    card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!(reply))
        .unwrap_or_else(|| panic!("button reply `{reply}` missing: {card}"))["value"]
        .clone()
}

#[tokio::test]
async fn session_scoped_form_card_routes_to_owning_chat_and_accepts_edited_answer() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = script_args(&[("elicitation/create", bridge_form_params())]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_own", &session, &project_text),
            ("chat_unrelated", "ses_unrelated", &project_text),
        ],
    )
    .await;
    trigger(&client, &session, "msg_form_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;

    let sends = sent_cards_to(&platform, "chat_own").await;
    assert_eq!(
        sends.len(),
        1,
        "one form card is delivered to the owning Chat: {:?}",
        all_card_targets(&platform).await
    );
    let card = &sends[0];
    let text = card_text(card);
    assert!(text.contains("选择部署策略"), "{text}");
    assert!(text.contains("策略"), "{text}");
    assert!(text.contains("conservative"), "{text}");
    assert!(text.contains("balanced"), "{text}");
    assert!(
        text.contains("默认：conservative"),
        "default is reviewable: {text}"
    );
    assert_eq!(all_card_targets(&platform).await, vec!["chat_own".to_string()]);

    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone question record")
        .message_id
        .clone();
    let balanced = card_buttons(card)
        .into_iter()
        .find(|button| {
            button["value"]["reply"] == json!("answer") && button["value"]["answer"] == json!("balanced")
        })
        .expect("balanced option button")["value"]
        .clone();
    let progress = app
        .host_action_on_message(balanced, &message_id)
        .await
        .expect("select balanced");
    let progress_card = progress.card.expect("partial form card");
    assert!(
        card_text(&progress_card).contains("balanced"),
        "selection shows in the refreshed card"
    );
    let yes = card_buttons(&progress_card)
        .into_iter()
        .find(|button| {
            button["value"]["reply"] == json!("answer") && button["value"]["answer"] == json!("true")
        })
        .expect("confirm yes button")["value"]
        .clone();
    app.host_action_on_message(yes, &message_id)
        .await
        .expect("confirm boolean");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "strategy": "balanced",
                "confirm": true
            }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn url_elicitation_consent_card_shows_host_and_url_and_accept_returns_link() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = script_args(&[("elicitation/create", url_params("oauth-1", "请授权仓库访问"))]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_own", &session, &project_text),
            ("chat_unrelated", "ses_unrelated", &project_text),
        ],
    )
    .await;
    trigger(&client, &session, "msg_url_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;

    let sends = sent_cards_to(&platform, "chat_own").await;
    assert_eq!(sends.len(), 1, "one consent card is delivered");
    let card = &sends[0];
    let text = card_text(card);
    assert!(
        text.contains("auth.example.test:8443"),
        "full target host: {text}"
    );
    assert!(
        text.contains("https://auth.example.test:8443/connect?elicitationId=oauth-1"),
        "full URL: {text}"
    );
    assert!(
        !text.contains("[https://"),
        "the URL is not a clickable link before explicit accept: {text}"
    );
    assert_eq!(all_card_targets(&platform).await, vec!["chat_own".to_string()]);
    assert!(
        fake.client_responses().is_empty(),
        "no accept is sent before explicit user consent"
    );
    for reply in ["accept", "decline", "cancel"] {
        let _ = button_with_reply(card, reply);
    }
    let accept = button_with_reply(card, "accept");
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone consent record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(accept, &message_id)
        .await
        .expect("accept click");
    let result_text = result.card.as_ref().map(card_text).unwrap_or_default();
    let url = "https://auth.example.test:8443/connect?elicitationId=oauth-1";
    assert!(
        result_text.contains(&format!("[{url}]({url})")),
        "accept exposes a clickable link to open: {result_text}"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn url_consent_card_decline_and_cancel_send_distinct_actions() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let mut args = vec!["--client-requests-parallel".to_string()];
    args.extend(script_args(&[
        ("elicitation/create", url_params("decline-1", "拒绝这个链接")),
        ("elicitation/create", url_params("cancel-1", "取消这个链接")),
    ]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_url_actions").await;
    let pending = wait_questions(&client, Some(&project_text), 2).await;
    sweep_questions(&app).await;
    let cards = platform.sent_cards().await;
    assert_eq!(cards.len(), 2, "both consent cards are delivered: {cards:?}");
    for (pending_request, (title, reply)) in pending
        .iter()
        .zip([("拒绝这个链接", "decline"), ("取消这个链接", "cancel")])
    {
        let card = cards
            .iter()
            .find(|card| card_text(card).contains(title))
            .unwrap_or_else(|| panic!("missing consent card `{title}`: {cards:?}"));
        let button = button_with_reply(card, reply);
        let message_id = app
            .question
            .sent_cards
            .lock()
            .await
            .get(&pending_request.id)
            .expect("standalone consent record")
            .message_id
            .clone();
        app.host_action_on_message(button, &message_id)
            .await
            .expect("consent click");
    }
    let responses = fake.wait_for_client_responses(2).await;
    let actions: Vec<&str> = responses
        .iter()
        .filter_map(|response| response["result"]["action"].as_str())
        .collect();
    assert!(actions.contains(&"decline"), "{responses:?}");
    assert!(actions.contains(&"cancel"), "{responses:?}");
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn request_scoped_elicitation_routes_to_initiating_chat_via_request_id() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "form",
            "message": "继续部署？",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "go": { "type": "boolean", "title": "继续" }
                },
                "required": ["go"]
            }
        }
    });
    let mut args = vec!["--client-request".to_string()];
    args.push(request.to_string());
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_unrelated", "ses_unrelated", &project_text),
            ("chat_initiator", &session, &project_text),
        ],
    )
    .await;
    trigger(&client, &session, "msg_request_route").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert_eq!(pending[0].session_id, session, "initiating session is carried");
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_initiator".to_string()],
        "the request-scoped form reaches the Chat that initiated the operation"
    );
    assert_eq!(sent_cards_to(&platform, "chat_initiator").await.len(), 1);
}

#[tokio::test]
async fn request_scoped_elicitation_without_known_initiator_routes_to_host_main_chat() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": 999_999,
            "mode": "url",
            "elicitationId": "request-url-1",
            "url": "https://auth.example.test/connect",
            "message": "请求认证"
        }
    });
    let args = vec!["--client-request".to_string(), request.to_string()];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_unrelated", "ses_unrelated", &project_text),
            ("chat_trigger", &session, &project_text),
        ],
    )
    .await;
    trigger(&client, &session, "msg_request_main").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert!(pending[0].session_id.is_empty());
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_main".to_string()],
        "no initiating Chat means the Host main conversation, never a broadcast"
    );
    assert_eq!(sent_cards_to(&platform, "chat_main").await.len(), 1);
}
