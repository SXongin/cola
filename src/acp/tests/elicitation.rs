//! ACP elicitation wire, Backend and bridge/card tests (#1596): advertised
//! form/URL modes, schema mapping and validation, consent controls, completion
//! and Chat routing.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{
    CreateSessionInput, FormAnswer, FormFieldKind, FormValue, Location, QuestionRequest, RequestScope,
    SessionListQuery,
};
use crate::backend::{Backend, ServerLifecycle};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    HostCardAction, PlatformCall, RecordingPlatform, TEST_HOST, card_buttons, card_text, seed_entry,
    test_config,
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

fn opencode_question_form_params() -> Value {
    json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "请回答问题",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q0": {
                    "type": "string",
                    "title": "测试",
                    "description": "请选择一个选项，或输入自定义答案",
                    "oneOf": [
                        { "const": "A", "title": "A", "description": "选项 A" },
                        { "const": "B", "title": "B", "description": "选项 B" }
                    ]
                },
                "q0_custom": {
                    "type": "string",
                    "title": "测试 (other)",
                    "description": "Type your own answer"
                }
            },
            "required": []
        }
    })
}

fn codex_question_form_params() -> Value {
    json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "Codex needs your input to continue.",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q0": {
                    "type": "string",
                    "title": "Which color do you choose: red or blue?",
                    "description": "Color",
                    "oneOf": [
                        { "const": "Red (Recommended)", "title": "Red (Recommended)", "description": "Choose red." },
                        { "const": "Blue", "title": "Blue", "description": "Choose blue." },
                        {
                            "const": "None of the above",
                            "title": "None of the above",
                            "description": "Provide a different answer in the note field."
                        }
                    ]
                },
                "q0_note": {
                    "type": "string",
                    "title": "Additional answer or note"
                }
            },
            "required": ["q0"]
        }
    })
}

fn markdown_link_destination(markdown: &str) -> String {
    let start = markdown.find("](").expect("explicit link") + 2;
    let mut out = String::new();
    let mut chars = markdown[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().expect("escaped destination character")),
            ')' => return out,
            other => out.push(other),
        }
    }
    panic!("unterminated link destination in {markdown:?}");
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
            origin_thread: None,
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
async fn primitive_enums_validate_integer_number_and_boolean_answers() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "原生枚举校验",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": { "type": "integer", "title": "数量", "enum": [1, 2] },
                "ratio": { "type": "number", "title": "比例", "enum": [0.5, 1.5] },
                "enabled": { "type": "boolean", "title": "开关", "enum": [true] }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_primitive_enums").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let valid = |count: i64, ratio: f64, enabled: bool| {
        vec![
            answer("count", FormValue::Integer(count)),
            answer("ratio", FormValue::Number(ratio)),
            answer("enabled", FormValue::Bool(enabled)),
        ]
    };
    let wrong_integer = client
        .reply_question(&session, request_id, &valid(3, 1.5, true), directory)
        .await
        .expect_err("integer 3 is outside enum [1,2]");
    assert!(
        wrong_integer.to_string().contains("allowed values"),
        "{wrong_integer}"
    );
    let wrong_number = client
        .reply_question(&session, request_id, &valid(1, 2.5, true), directory)
        .await
        .expect_err("number 2.5 is outside enum [0.5,1.5]");
    assert!(
        wrong_number.to_string().contains("allowed values"),
        "{wrong_number}"
    );
    let wrong_boolean = client
        .reply_question(&session, request_id, &valid(1, 1.5, false), directory)
        .await
        .expect_err("boolean false is outside enum [true]");
    assert!(
        wrong_boolean.to_string().contains("allowed values"),
        "{wrong_boolean}"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "invalid enum answers leave the elicitation pending"
    );
    client
        .reply_question(&session, request_id, &valid(2, 0.5, true), directory)
        .await
        .expect("valid primitive enum answers accepted");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "count": 2, "ratio": 0.5, "enabled": true }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn primitive_one_of_constraints_validate_answers_and_defaults() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "oneOf 校验",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "amount": {
                    "type": "number",
                    "title": "金额",
                    "oneOf": [{ "const": 1 }, { "const": 2.5 }]
                },
                "count": {
                    "type": "integer",
                    "title": "数量",
                    "oneOf": [{ "const": 1 }, { "enum": [2, 3] }]
                },
                "enabled": {
                    "type": "boolean",
                    "title": "开关",
                    "oneOf": [{ "const": true }]
                },
                "choice": {
                    "type": "string",
                    "title": "选择",
                    "oneOf": [{ "const": "a", "title": "A" }, { "enum": ["b", "c"] }]
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_primitive_one_of").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let valid = |amount: f64, count: i64, enabled: bool, choice: &str| {
        vec![
            answer("amount", FormValue::Number(amount)),
            answer("count", FormValue::Integer(count)),
            answer("enabled", FormValue::Bool(enabled)),
            answer("choice", FormValue::Text(choice.to_string())),
        ]
    };
    for (label, answers) in [
        ("number oneOf", valid(3.0, 1, true, "a")),
        ("integer oneOf", valid(1.0, 4, true, "a")),
        ("boolean oneOf", valid(1.0, 1, false, "a")),
        ("string oneOf", valid(1.0, 1, true, "d")),
    ] {
        let error = client
            .reply_question(&session, request_id, &answers, directory)
            .await
            .expect_err("answer outside the oneOf union is refused");
        assert!(error.to_string().contains("allowed values"), "{label}: {error}");
    }
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "invalid oneOf answers leave the elicitation pending"
    );
    client
        .reply_question(&session, request_id, &valid(2.5, 3, true, "c"), directory)
        .await
        .expect("valid oneOf answers accepted");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "amount": 2.5,
                "count": 3,
                "enabled": true,
                "choice": "c"
            }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn fractional_numeric_bounds_validate_answers_and_defaults() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "小数边界",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "title": "数量",
                    "minimum": 1.5,
                    "maximum": 4.5,
                    "default": 2
                },
                "negative": {
                    "type": "integer",
                    "title": "负数量",
                    "minimum": -2.5,
                    "maximum": -1.5,
                    "default": -2
                },
                "ratio": {
                    "type": "number",
                    "title": "比例",
                    "minimum": 1.5,
                    "maximum": 2.5,
                    "default": 2.5
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_fractional_bounds").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let answers = |count: i64, negative: i64, ratio: f64| {
        vec![
            answer("count", FormValue::Integer(count)),
            answer("negative", FormValue::Integer(negative)),
            answer("ratio", FormValue::Number(ratio)),
        ]
    };
    for (label, invalid) in [
        ("integer below fractional minimum", answers(1, -2, 2.0)),
        ("integer above fractional maximum", answers(5, -2, 2.0)),
        ("negative integer below fractional minimum", answers(2, -3, 2.0)),
        ("negative integer above fractional maximum", answers(2, -1, 2.0)),
        ("number below fractional minimum", answers(2, -2, 1.4)),
        ("number above fractional maximum", answers(2, -2, 2.6)),
    ] {
        let error = client
            .reply_question(&session, request_id, &invalid, directory)
            .await
            .expect_err("fractional bounds reject out-of-range answers");
        let text = error.to_string();
        assert!(
            text.contains("below the minimum") || text.contains("above the maximum"),
            "{label}: {text}"
        );
    }
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "invalid fractional-bound answers leave the elicitation pending"
    );
    client
        .reply_question(&session, request_id, &answers(4, -2, 2.5), directory)
        .await
        .expect("fractional bounds accept in-range integers and numbers");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "count": 4, "negative": -2, "ratio": 2.5 }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn fractional_numeric_bounds_validate_defaults_when_blank() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "小数默认",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "title": "数量",
                    "minimum": 1.5,
                    "maximum": 4.5,
                    "default": 2
                },
                "negative": {
                    "type": "integer",
                    "title": "负数量",
                    "minimum": -2.5,
                    "maximum": -1.5,
                    "default": -2
                },
                "ratio": {
                    "type": "number",
                    "title": "比例",
                    "minimum": 1.5,
                    "maximum": 2.5,
                    "default": 2.5
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_fractional_defaults").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    client
        .reply_question(&session, &pending[0].id, &[], Some(&project_text))
        .await
        .expect("fractional-bound defaults are valid");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "count": 2, "negative": -2, "ratio": 2.5 }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn large_integer_bounds_compare_exactly_above_f64_precision() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "大整数边界",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "maxed": { "type": "integer", "title": "上限", "maximum": 9_007_199_254_740_992_i64 },
                "mined": { "type": "integer", "title": "下限", "minimum": 9_007_199_254_740_992_i64 }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_large_integer_bounds").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let answers = |maxed: i64, mined: i64| {
        vec![
            answer("maxed", FormValue::Integer(maxed)),
            answer("mined", FormValue::Integer(mined)),
        ]
    };
    let above = client
        .reply_question(
            &session,
            request_id,
            &answers(9_007_199_254_740_993, 9_007_199_254_740_992),
            directory,
        )
        .await
        .expect_err("2^53 + 1 must not round down to the 2^53 maximum");
    assert!(above.to_string().contains("above the maximum"), "{above}");
    let below = client
        .reply_question(
            &session,
            request_id,
            &answers(9_007_199_254_740_992, 9_007_199_254_740_991),
            directory,
        )
        .await
        .expect_err("2^53 - 1 must not round up to the 2^53 minimum");
    assert!(below.to_string().contains("below the minimum"), "{below}");
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "rejected exact-bound answers leave the elicitation pending"
    );
    client
        .reply_question(
            &session,
            request_id,
            &answers(9_007_199_254_740_992, 9_007_199_254_740_992),
            directory,
        )
        .await
        .expect("inclusive 2^53 bounds accept 2^53 exactly");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "maxed": 9_007_199_254_740_992_i64,
                "mined": 9_007_199_254_740_992_i64
            }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn exclusive_numeric_bounds_validate_answers() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "排他边界",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "number_min": { "type": "number", "exclusiveMinimum": 0 },
                "number_max": { "type": "number", "exclusiveMaximum": 1 },
                "combined": {
                    "type": "number",
                    "minimum": 0,
                    "exclusiveMinimum": 0,
                    "maximum": 10,
                    "exclusiveMaximum": 10
                },
                "legacy_num": { "type": "number", "minimum": 0, "exclusiveMinimum": true },
                "int_min": { "type": "integer", "exclusiveMinimum": 0 },
                "int_frac": {
                    "type": "integer",
                    "exclusiveMinimum": -2.5,
                    "exclusiveMaximum": 1.5
                },
                "int_large": {
                    "type": "integer",
                    "exclusiveMinimum": 9_007_199_254_740_992_i64,
                    "exclusiveMaximum": 9_007_199_254_740_994_i64
                },
                "legacy_int": { "type": "integer", "maximum": 1, "exclusiveMaximum": true }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_exclusive_bounds").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let valid_answers = || {
        vec![
            answer("number_min", FormValue::Number(0.5)),
            answer("number_max", FormValue::Number(0.5)),
            answer("combined", FormValue::Number(5.0)),
            answer("legacy_num", FormValue::Number(0.5)),
            answer("int_min", FormValue::Integer(1)),
            answer("int_frac", FormValue::Integer(-2)),
            answer("int_large", FormValue::Integer(9_007_199_254_740_993)),
            answer("legacy_int", FormValue::Integer(0)),
        ]
    };
    for (label, index, bad) in [
        ("number exclusive minimum boundary", 0, FormValue::Number(0.0)),
        ("number exclusive maximum boundary", 1, FormValue::Number(1.0)),
        ("number combined exclusive minimum", 2, FormValue::Number(0.0)),
        ("number combined exclusive maximum", 2, FormValue::Number(10.0)),
        ("draft-4 number exclusive minimum", 3, FormValue::Number(0.0)),
        ("integer exclusive minimum boundary", 4, FormValue::Integer(0)),
        ("fractional integer exclusive minimum", 5, FormValue::Integer(-3)),
        ("fractional integer exclusive maximum", 5, FormValue::Integer(2)),
        (
            "large integer exclusive minimum",
            6,
            FormValue::Integer(9_007_199_254_740_992),
        ),
        (
            "large integer exclusive maximum",
            6,
            FormValue::Integer(9_007_199_254_740_994),
        ),
        ("draft-4 integer exclusive maximum", 7, FormValue::Integer(1)),
    ] {
        let mut invalid = valid_answers();
        invalid[index].value = Some(bad);
        let error = client
            .reply_question(&session, request_id, &invalid, directory)
            .await
            .expect_err("exclusive bound rejects its boundary value");
        let text = error.to_string();
        assert!(
            text.contains("exclusive minimum") || text.contains("exclusive maximum"),
            "{label}: {text}"
        );
    }
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "rejected exclusive-bound answers leave the elicitation pending"
    );
    client
        .reply_question(&session, request_id, &valid_answers(), directory)
        .await
        .expect("in-range exclusive-bound answers are accepted");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "number_min": 0.5,
                "number_max": 0.5,
                "combined": 5.0,
                "legacy_num": 0.5,
                "int_min": 1,
                "int_frac": -2,
                "int_large": 9_007_199_254_740_993_i64,
                "legacy_int": 0
            }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn exclusive_numeric_bounds_validate_defaults_when_blank() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "排他默认",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "number_min": { "type": "number", "exclusiveMinimum": 0, "default": 0.5 },
                "number_max": { "type": "number", "exclusiveMaximum": 1, "default": 0.5 },
                "int_frac": {
                    "type": "integer",
                    "exclusiveMinimum": -2.5,
                    "exclusiveMaximum": 1.5,
                    "default": -2
                },
                "int_large": {
                    "type": "integer",
                    "exclusiveMinimum": 9_007_199_254_740_992_i64,
                    "exclusiveMaximum": 9_007_199_254_740_994_i64,
                    "default": 9_007_199_254_740_993_i64
                },
                "legacy_num": {
                    "type": "number",
                    "minimum": 0,
                    "exclusiveMinimum": true,
                    "default": 0.5
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_exclusive_defaults").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    client
        .reply_question(&session, &pending[0].id, &[], Some(&project_text))
        .await
        .expect("exclusive-bound defaults are valid");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "number_min": 0.5,
                "number_max": 0.5,
                "int_frac": -2,
                "int_large": 9_007_199_254_740_993_i64,
                "legacy_num": 0.5
            }
        }),
        "{responses:?}"
    );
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

async fn send_card_calls(platform: &Arc<RecordingPlatform>) -> Vec<(String, String)> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard {
                receive_id_type,
                receive_id,
                ..
            } => Some((receive_id_type.clone(), receive_id.clone())),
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
            PlatformCall::SendCard { receive_id, card, .. } if receive_id == chat => Some(card.clone()),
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

/// The REAL Feishu callback shape for a form submit: a submit button may send
/// no `action.value` at all (the measured client), so routing rides the
/// button's `name` and the form's typed inputs ride `form_value`. Build that
/// payload from the rendered card and run it through the production extractor.
fn form_submit_callback(card: &Value, form_value: Value) -> Value {
    let button = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("submit"))
        .unwrap_or_else(|| panic!("submit button missing: {card}"));
    assert_eq!(
        button["form_action_type"],
        json!("submit"),
        "the blank submit must be a real form submit to carry form_value: {button}"
    );
    let name = button["name"]
        .as_str()
        .unwrap_or_else(|| panic!("submit button has no routing name: {button}"));
    let payload = json!({
        "schema": "2.0",
        "event": {
            "action": {
                "tag": "button",
                "name": name,
                "form_value": form_value,
            }
        }
    });
    crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
        .expect("the name-routed form submit decodes")
}

/// The REAL callback for the single-question typed-input submit (`reply:
/// answer`, routing name `submit|...`) with an explicit empty `form_value`.
fn custom_answer_submit_callback(card: &Value, form_value: Value) -> Value {
    let button = card_buttons(card)
        .into_iter()
        .find(|button| {
            button["form_action_type"] == json!("submit")
                && button["value"]["reply"] == json!("answer")
                && button["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("submit|"))
        })
        .unwrap_or_else(|| panic!("custom answer submit button missing: {card}"));
    let name = button["name"]
        .as_str()
        .unwrap_or_else(|| panic!("custom answer submit has no routing name: {button}"));
    let payload = json!({
        "schema": "2.0",
        "event": {
            "action": {
                "tag": "button",
                "name": name,
                "form_value": form_value,
            }
        }
    });
    crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
        .expect("the name-routed custom submit decodes")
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
    let replies: Vec<&str> = card_buttons(card)
        .into_iter()
        .filter_map(|button| button["value"]["reply"].as_str())
        .collect();
    assert!(
        replies.contains(&"reject") && replies.contains(&"cancel"),
        "an ACP form card offers distinct decline and cancel controls: {replies:?}"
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
    let crafted = json!({
        "action": "question",
        "reply": "accept",
        "request_id": pending[0].id,
        "session_id": session,
        "directory": project_text,
    });
    let crafted_result = app.host_action_on_message(crafted, &message_id).await;
    assert!(
        crafted_result.is_none(),
        "a URL action on a non-URL form is ignored without claiming the request"
    );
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
async fn opencode_option_plus_custom_question_card_renders_both_and_option_accepts_base_key() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = script_args(&[("elicitation/create", opencode_question_form_params())]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_opencode_option").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(
        pending[0].questions.len(),
        1,
        "q0 and q0_custom merge into one question: {:?}",
        pending[0].questions
    );
    let field = &pending[0].questions[0];
    assert_eq!(field.key, "q0");
    assert_eq!(field.custom, Some(true));
    assert!(
        !field.required,
        "optional companion fields merge without making the question required: {field:?}"
    );
    assert_eq!(
        field
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["A", "B"]
    );
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let text = card_text(card);
    assert!(text.contains("测试"), "{text}");
    assert!(text.contains("选项 A"), "{text}");
    let input = crate::bridge::test_support::card_tags(card, crate::bridge::test_support::ElementTag::Input);
    assert!(
        !input.is_empty(),
        "the merged question keeps the custom input: {card}"
    );
    let option = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("answer") && button["value"]["answer"] == json!("A"))
        .expect("option A button")["value"]
        .clone();
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone question record")
        .message_id
        .clone();
    app.host_action_on_message(option, &message_id)
        .await
        .expect("select option A");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "q0": "A" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn opencode_option_plus_custom_question_card_routes_custom_text_to_companion_key() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = script_args(&[("elicitation/create", opencode_question_form_params())]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_opencode_custom").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    assert!(
        card_buttons(card)
            .into_iter()
            .any(|button| button["value"]["answer"] == json!("A")),
        "the merged question renders option buttons beside the input: {card}"
    );
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone question record")
        .message_id
        .clone();
    let submit = custom_answer_submit_callback(card, json!({ "custom_0": "我的答案" }));
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("submit custom answer");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "q0_custom": "我的答案" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn codex_option_plus_note_question_card_renders_one_question_and_custom_answer_routes_note() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = script_args(&[("elicitation/create", codex_question_form_params())]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_codex_custom").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(
        pending[0].questions.len(),
        1,
        "q0 and q0_note merge into one question: {:?}",
        pending[0].questions
    );
    let field = &pending[0].questions[0];
    assert_eq!(field.key, "q0");
    assert_eq!(field.custom, Some(true));
    assert!(field.required);
    assert_eq!(
        field
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Red (Recommended)", "Blue"]
    );
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let text = card_text(card);
    assert!(text.contains("Which color do you choose"), "{text}");
    assert!(
        !text.contains("Additional answer or note"),
        "merged question must not render the separate note question: {text}"
    );
    let input = crate::bridge::test_support::card_tags(card, crate::bridge::test_support::ElementTag::Input);
    assert!(
        !input.is_empty(),
        "the merged question renders the custom input: {card}"
    );
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone question record")
        .message_id
        .clone();
    let submit = custom_answer_submit_callback(card, json!({ "custom_0": "purple" }));
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("submit custom answer");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "q0": "None of the above",
                "q0_note": "purple"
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
async fn url_elicitation_preserves_reserved_characters_in_open_and_accepted_link() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let raw = "https://auth.example.test/a(b)/c?next=[x]&tick=`t`";
    let normalized = url::Url::parse(raw).expect("valid URL").as_str().to_string();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "reserved-url-1",
        "url": raw,
        "message": "保留字符授权"
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_reserved_url").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].url.as_deref(), Some(normalized.as_str()));
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let accept = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("accept"))
        .expect("accept control");
    assert_eq!(
        accept["behaviors"][0],
        json!({ "type": "open_url", "default_url": normalized }),
        "consent accept opens the exact normalized URL: {accept}"
    );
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
        .host_action_on_message(button_with_reply(card, "accept"), &message_id)
        .await
        .expect("accept click");
    let result_text = result.card.as_ref().map(card_text).unwrap_or_default();
    assert_eq!(
        markdown_link_destination(&result_text),
        normalized,
        "the accepted card link targets the exact normalized URL: {result_text}"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn url_elicitation_long_url_is_shown_in_full_and_clickable_after_accept() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let long_url = format!("https://auth.example.test/connect/{}", "a".repeat(7_000));
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "long-url-1",
        "url": long_url,
        "message": "长链接授权"
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_long_url").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let text = card_text(card);
    assert!(
        text.contains(&long_url),
        "the consent card shows the full >2000-char URL: {text}"
    );
    assert!(
        text.contains(&format!("`{long_url}`")),
        "the long URL is inert inline code before consent: {text}"
    );
    let accept = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("accept"))
        .expect("accept control");
    assert_eq!(
        accept["behaviors"][0],
        json!({ "type": "open_url", "default_url": long_url }),
        "accept opens the exact consented URL on the first click: {accept}"
    );
    assert_eq!(accept["behaviors"][1]["type"], "callback");
    assert_eq!(accept["behaviors"][1]["value"], accept["value"]);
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
        .host_action_on_message(button_with_reply(card, "accept"), &message_id)
        .await
        .expect("accept click");
    let result_text = result.card.as_ref().map(card_text).unwrap_or_default();
    assert!(
        result_text.contains(&format!("[{long_url}]({long_url})")),
        "the accepted card exposes the full long URL as a clickable link: {result_text}"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );
}

/// Find the largest URL path length that fits the actual consent card for one
/// ACP request shape (representative host request-id length is the same as the
/// generated `acp-elicitation-<12>-1-1`).
fn max_displayable_acp_url_path_chars(project: &str, session: &str, title: &str) -> usize {
    let request = |len: usize| crate::backend::types::QuestionRequest {
        id: "acp-elicitation-000000000000-1-1".into(),
        session_id: session.into(),
        title: title.into(),
        url: Some(format!("https://auth.example.test/connect/{}", "a".repeat(len))),
        supports_cancel: true,
        ..Default::default()
    };
    let mut low = 0usize;
    let mut high = crate::feishu::card::MAX_CARD_JSON_CHARS;
    while low < high {
        let mid = (low + high).div_ceil(2);
        if crate::feishu::card::question::url_elicitation_fits_card(&request(mid), project, None) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

#[tokio::test]
async fn url_elicitation_near_actual_card_budget_fits_and_displays_full_url() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let fixed_session = "boundary-session";
    let max_chars = max_displayable_acp_url_path_chars(&project_text, fixed_session, "边界链接");
    assert!(
        max_chars > 9_500,
        "the new actual-card budget must exceed the old fixed cap: {max_chars}"
    );
    let url = format!("https://auth.example.test/connect/{}", "a".repeat(max_chars));
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "near-budget-url-1",
        "url": url,
        "message": "边界链接"
    });
    let mut args = vec!["--fixed-session-id".to_string(), fixed_session.to_string()];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    assert_eq!(session, fixed_session);
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_near_budget").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].url.as_deref(), Some(url.as_str()));
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let card_json = serde_json::to_string(card).expect("card JSON");
    assert!(
        card_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "near-budget consent card stays under the cap: {}",
        card_json.len()
    );
    let accept = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("accept"))
        .expect("accept control at the achievable maximum");
    assert_eq!(
        accept["behaviors"][0],
        json!({ "type": "open_url", "default_url": url }),
        "accept opens the exact full near-budget URL"
    );
    assert!(
        card_text(card).chars().filter(|c| *c == 'a').count() >= max_chars,
        "the consent card displays every character of the near-budget URL"
    );
}

#[tokio::test]
async fn url_elicitation_just_over_actual_card_budget_is_invalid_params() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let fixed_session = "boundary-session";
    let max_chars = max_displayable_acp_url_path_chars(&project_text, fixed_session, "边界链接");
    let url = format!("https://auth.example.test/connect/{}", "a".repeat(max_chars + 1));
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "over-budget-url-1",
        "url": url,
        "message": "边界链接"
    });
    let mut args = vec!["--fixed-session-id".to_string(), fixed_session.to_string()];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_over_budget").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["error"]["code"],
        json!(-32602),
        "a URL one character past the actual card fit is Invalid params: {responses:?}"
    );
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("too long to display in full")),
        "{responses:?}"
    );
    assert!(
        client.list_questions(None).await.expect("list").is_empty(),
        "no pending consent surface is created past the actual budget"
    );
}

#[tokio::test]
async fn url_elicitation_refuses_url_too_long_to_display_before_consent() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let oversized = format!("https://auth.example.test/connect/{}", "a".repeat(30_000));
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "oversized-url-1",
        "url": oversized,
        "message": "超长链接"
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_oversized_url").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["error"]["code"],
        json!(-32602),
        "an undisplayable URL is refused as Invalid params: {responses:?}"
    );
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("too long to display in full")),
        "the refusal names the display bound: {responses:?}"
    );
    assert!(
        client.list_questions(None).await.expect("list").is_empty(),
        "no consent surface is created for an undisplayable URL"
    );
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
    let cards = sent_cards_to(&platform, "chat_initiator").await;
    assert_eq!(cards.len(), 1);
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("request-scoped question record")
        .message_id
        .clone();
    let yes = card_buttons(&cards[0])
        .into_iter()
        .find(|button| {
            button["value"]["reply"] == json!("answer") && button["value"]["answer"] == json!("true")
        })
        .expect("yes button")["value"]
        .clone();
    app.host_action_on_message(yes, &message_id)
        .await
        .expect("request-scoped form answer");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "go": true } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn request_scoped_elicitation_with_no_mapped_sessions_reaches_host_main_dm() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": 424_242,
            "mode": "form",
            "message": "未映射主机确认",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        }
    });
    let args = vec!["--client-request".to_string(), request.to_string()];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    // Zero mapped Sessions: the Host main conversation must still receive the
    // session-less request-scoped card through the Host open_id fallback.
    let (app, platform) = bridge_app(&fake, Arc::clone(&client), &[]).await;
    trigger(&client, &session, "msg_unmapped_request").await;
    let pending = wait_questions(&client, None, 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert!(pending[0].session_id.is_empty());
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec![TEST_HOST.to_string()],
        "zero mapped Sessions still delivers exactly one card to the Host main conversation"
    );
    assert_eq!(
        send_card_calls(&platform).await,
        vec![("open_id".to_string(), TEST_HOST.to_string())],
        "the Host main fallback sends with receive_id_type=open_id, never a chat broadcast"
    );
    let cards = sent_cards_to(&platform, TEST_HOST).await;
    assert_eq!(cards.len(), 1);
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("host-main request-scoped form record")
        .message_id
        .clone();
    app.host_action_on_message(button_with_reply(&cards[0], "cancel"), &message_id)
        .await
        .expect("cancel from host main card");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["result"], json!({ "action": "cancel" }));
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn zero_mapping_request_card_is_marked_stale_when_completed_server_side() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": 424_243,
        "mode": "url",
        "elicitationId": "unmapped-complete",
        "url": "https://auth.example.test/connect",
        "message": "未映射完成"
    });
    let mut args = script_args(&[("elicitation/create", request)]);
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--notify-on-method".to_string());
    args.push("session/list".to_string());
    args.push(
        json!({
            "method": "elicitation/complete",
            "params": { "elicitationId": "unmapped-complete" }
        })
        .to_string(),
    );
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(&fake, Arc::clone(&client), &[]).await;
    trigger(&client, &session, "msg_unmapped_complete").await;
    let pending = wait_questions(&client, None, 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert!(pending[0].session_id.is_empty());
    let request_id = pending[0].id.clone();

    sweep_questions(&app).await;
    assert_eq!(
        send_card_calls(&platform).await,
        vec![("open_id".to_string(), TEST_HOST.to_string())],
        "the zero-mapping card lands once in the Host p2p conversation"
    );
    let cards = sent_cards_to(&platform, TEST_HOST).await;
    assert_eq!(cards.len(), 1);
    assert!(
        !card_buttons(&cards[0]).is_empty(),
        "the surfaced consent card is live before completion: {}",
        cards[0]
    );
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&request_id)
        .expect("host-main request-scoped card record")
        .message_id
        .clone();
    assert!(
        app.question.surfaces.standalone(&request_id).is_some(),
        "the surfaced card has a persisted standalone surface"
    );

    // The agent completes the elicitation server-side (no card click).
    client
        .list_sessions(SessionListQuery::default())
        .await
        .expect("session/list emits elicitation/complete");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "the completed elicitation resolves with cancel: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());

    // The next sweep must reconcile the zero-mapping card through the unscoped
    // lane and repaint it stale, dropping both the sent-card and persisted
    // standalone records instead of leaving a live-looking card forever.
    sweep_questions(&app).await;
    assert!(
        !app.question.sent_cards.lock().await.contains_key(&request_id),
        "the stale card record is removed"
    );
    assert!(
        app.question.surfaces.standalone(&request_id).is_none(),
        "the persisted standalone surface is pruned"
    );
    let updates: Vec<Value> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::UpdateMessage { message_id: id, card } if id == &message_id => Some(card.clone()),
            _ => None,
        })
        .collect();
    let stale = updates.last().expect("the stale card is repainted in place");
    assert!(
        card_text(stale).contains("已在其他端处理"),
        "stale card missing resolved-elsewhere copy: {stale}"
    );
    assert!(
        card_buttons(stale).is_empty(),
        "no live-looking controls remain on the stale card: {stale}"
    );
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
    let cards = sent_cards_to(&platform, "chat_main").await;
    assert_eq!(cards.len(), 1);
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("request-scoped consent record")
        .message_id
        .clone();
    let accept = button_with_reply(&cards[0], "accept");
    app.host_action_on_message(accept, &message_id)
        .await
        .expect("request-scoped URL accept");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept" }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn url_elicitation_normalizes_injection_and_preserves_explicit_default_port() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let port = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "port-1",
        "url": "https://good.test:443/connect?x=1",
        "message": "port"
    });
    let injected = json!({
        "sessionId": "{{sessionId}}",
        "mode": "url",
        "elicitationId": "inject-1",
        "url": "https://good.test/\n\n[click](https://evil.test)",
        "message": "inject"
    });
    let args = script_args(&[("elicitation/create", port), ("elicitation/create", injected)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_url_normalize").await;

    let first = wait_questions(&client, None, 1).await;
    assert_eq!(
        first[0].url.as_deref(),
        Some("https://good.test:443/connect?x=1"),
        "explicit default port is preserved"
    );
    client
        .reject_question(&session, &first[0].id, None)
        .await
        .expect("decline first");
    let second = wait_questions(&client, None, 1).await;
    let url = second[0].url.as_deref().expect("normalized URL");
    assert!(
        !url.contains('\n') && !url.contains('\r') && !url.contains('\t'),
        "no injected control characters: {url:?}"
    );
    assert!(url.starts_with("https://good.test/"), "normalized URL: {url:?}");
    client
        .reject_question(&session, &second[0].id, None)
        .await
        .expect("decline second");
    fake.wait_for_client_responses(2).await;
}

#[tokio::test]
async fn elicitation_complete_race_before_create_registration_clears_pending() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", url_params("race-1", "竞态"))]);
    args.push("--notify-on-method".to_string());
    args.push("session/prompt".to_string());
    args.push(
        json!({
            "method": "elicitation/complete",
            "params": { "elicitationId": "race-1" }
        })
        .to_string(),
    );
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_url_race").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    assert!(
        client.list_questions(None).await.expect("list").is_empty(),
        "complete in the same read burst clears the create registration"
    );
}

/// Hold create registration back while a same-burst `elicitation/complete`
/// runs: the completion tombstones the arrived id, so the delayed handler
/// answers `cancel` and leaves no pending surface. A genuinely unknown
/// completion before any create arrival remains a no-op.
#[tokio::test]
async fn elicitation_complete_before_delayed_create_registration_leaves_no_pending() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "race-early",
        "url": "https://auth.example.test/connect",
        "message": "竞态"
    });
    let arrival = (handler.arrival)("elicitation/create", &params);
    // Registration has not run yet; completion sees the arrived URL id and
    // tombstones it rather than silently ignoring it as unknown.
    host.handle_notification("elicitation/complete", &json!({ "elicitationId": "race-early" }));
    let (delivery, ack) = ResponseDelivery::channel();
    let _ = ack.send(Ok(()));
    let result = (handler.handle)(
        json!("acp-race-early"),
        "elicitation/create".to_string(),
        params,
        arrival,
        delivery,
    )
    .await
    .expect("delayed create completes");
    assert_eq!(result, json!({ "action": "cancel" }));
    assert!(
        host.list_questions(None).is_empty(),
        "the completed-early create must not leave a pending card"
    );

    // A completion with no matching arrival is ignored and does not poison a
    // later create that happens to use the same id.
    host.handle_notification("elicitation/complete", &json!({ "elicitationId": "future-id" }));
    let later_params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "future-id",
        "url": "https://auth.example.test/future",
        "message": "later"
    });
    let later_arrival = (handler.arrival)("elicitation/create", &later_params);
    let (later_delivery, later_ack) = ResponseDelivery::channel();
    let _ = later_ack.send(Ok(()));
    let later = (handler.handle)(
        json!("acp-future"),
        "elicitation/create".to_string(),
        later_params,
        later_arrival,
        later_delivery,
    );
    tokio::pin!(later);
    tokio::select! {
        result = &mut later => panic!("later create resolved before an answer: {result:?}"),
        _ = wait_until("later URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel later URL elicitation");
    let result = later.await.expect("cancelled later create result");
    assert_eq!(result, json!({ "action": "cancel" }));
}

/// A delayed handler for a malformed URL must validate the schema before it
/// consumes the early-completion tombstone: the agent sees Invalid params
/// (-32602), not a false cancel.
#[tokio::test]
async fn malformed_url_with_matching_early_completion_is_invalid_params_not_cancel() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let _session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            21,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 21, "test-nonce-bad"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "bad-early",
        "url": "file:///etc/passwd",
        "message": "无效竞态"
    });
    let arrival = (handler.arrival)("elicitation/create", &params);
    host.handle_notification("elicitation/complete", &json!({ "elicitationId": "bad-early" }));
    let (delivery, ack) = ResponseDelivery::channel();
    let _ = ack.send(Ok(()));
    let error = (handler.handle)(
        json!("acp-bad-early"),
        "elicitation/create".to_string(),
        params,
        arrival,
        delivery,
    )
    .await
    .expect_err("malformed URL must remain Invalid params, not cancel");
    assert_eq!(error.code, -32602, "{error:?}");
    assert!(host.list_questions(None).is_empty());
}

/// Rejected URL creates clean their synchronous arrival reservation and any
/// same-burst completion tombstone: malformed or unknown-session creates never
/// poison a later valid create reusing the same elicitationId.
#[tokio::test]
async fn rejected_url_creates_clean_reservations_and_allow_id_reuse() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            32,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 32, "test-nonce-reject"));
    let handler = request_handler(Arc::clone(&host));

    // Case 1: malformed URL reserves nothing; an unknown completion for the
    // rejected id cannot tombstone a later valid create reusing it.
    let bad_params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "reuse-malformed",
        "url": "file:///etc/passwd",
        "message": "bad"
    });
    let bad_arrival = (handler.arrival)("elicitation/create", &bad_params);
    let (bad_delivery, bad_ack) = ResponseDelivery::channel();
    let _ = bad_ack.send(Ok(()));
    let error = (handler.handle)(
        json!("acp-reject-bad"),
        "elicitation/create".to_string(),
        bad_params,
        bad_arrival,
        bad_delivery,
    )
    .await
    .expect_err("malformed URL must be Invalid params");
    assert_eq!(error.code, -32602, "{error:?}");
    host.handle_notification(
        "elicitation/complete",
        &json!({ "elicitationId": "reuse-malformed" }),
    );
    let good_params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "reuse-malformed",
        "url": "https://auth.example.test/reused",
        "message": "reused"
    });
    let good_arrival = (handler.arrival)("elicitation/create", &good_params);
    let (good_delivery, good_ack) = ResponseDelivery::channel();
    let _ = good_ack.send(Ok(()));
    let good = (handler.handle)(
        json!("acp-reject-good"),
        "elicitation/create".to_string(),
        good_params,
        good_arrival,
        good_delivery,
    );
    tokio::pin!(good);
    tokio::select! {
        result = &mut good => panic!("valid reused URL id resolved before an answer: {result:?}"),
        _ = wait_until("reused URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    assert_eq!(
        host.list_questions(None)[0].url.as_deref(),
        Some("https://auth.example.test/reused")
    );
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel reused URL elicitation");
    let result = good.await.expect("cancelled reused URL result");
    assert_eq!(result, json!({ "action": "cancel" }));

    // Case 2: a same-burst completion for a create routed to an unknown
    // Session still returns Invalid params and cleans both tokens, so a valid
    // reuse on a real Session surfaces normally.
    let unknown_params = json!({
        "sessionId": "missing-session",
        "mode": "url",
        "elicitationId": "reuse-unknown",
        "url": "https://auth.example.test/unknown",
        "message": "unknown"
    });
    let unknown_arrival = (handler.arrival)("elicitation/create", &unknown_params);
    host.handle_notification(
        "elicitation/complete",
        &json!({ "elicitationId": "reuse-unknown" }),
    );
    let (unknown_delivery, unknown_ack) = ResponseDelivery::channel();
    let _ = unknown_ack.send(Ok(()));
    let error = (handler.handle)(
        json!("acp-reject-unknown"),
        "elicitation/create".to_string(),
        unknown_params,
        unknown_arrival,
        unknown_delivery,
    )
    .await
    .expect_err("unknown session must be Invalid params, not cancel");
    assert_eq!(error.code, -32602, "{error:?}");
    assert!(error.message.contains("unknown ACP session"), "{error:?}");
    let reused_params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "reuse-unknown",
        "url": "https://auth.example.test/reused-unknown",
        "message": "reused"
    });
    let reused_arrival = (handler.arrival)("elicitation/create", &reused_params);
    let (reused_delivery, reused_ack) = ResponseDelivery::channel();
    let _ = reused_ack.send(Ok(()));
    let reused = (handler.handle)(
        json!("acp-reject-reused"),
        "elicitation/create".to_string(),
        reused_params,
        reused_arrival,
        reused_delivery,
    );
    tokio::pin!(reused);
    tokio::select! {
        result = &mut reused => panic!("valid reused URL id resolved before an answer: {result:?}"),
        _ = wait_until("reused unknown-session URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    assert_eq!(
        host.list_questions(None)[0].url.as_deref(),
        Some("https://auth.example.test/reused-unknown")
    );
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel reused unknown-session URL elicitation");
    let result = reused.await.expect("cancelled reused URL result");
    assert_eq!(result, json!({ "action": "cancel" }));
}

/// A duplicate URL id must be checked before its early-completion tombstone
/// is consumed: the duplicate returns Invalid params, not cancel, and its
/// rejected arrival/tombstone tokens do not poison a later reuse.
#[tokio::test]
async fn duplicate_url_id_is_refused_before_early_completion_tombstone() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert("wire".into(), "/tmp/wire-dup-order".into(), 33, 1_000)
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(
        Arc::clone(&store),
        33,
        "test-nonce-dup-order",
    ));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "dup-order",
        "url": "https://auth.example.test/dup",
        "message": "重复"
    });

    // First arrival gets an early completion tombstone, but its handler is
    // delayed; a second arrival registers the id and becomes outstanding.
    let delayed_arrival = (handler.arrival)("elicitation/create", &params);
    host.handle_notification("elicitation/complete", &json!({ "elicitationId": "dup-order" }));
    let winning_arrival = (handler.arrival)("elicitation/create", &params);
    let (winning_delivery, winning_ack) = ResponseDelivery::channel();
    let _ = winning_ack.send(Ok(()));
    let winning = (handler.handle)(
        json!("acp-dup-winning"),
        "elicitation/create".to_string(),
        params.clone(),
        winning_arrival,
        winning_delivery,
    );
    tokio::pin!(winning);
    tokio::select! {
        result = &mut winning => panic!("winning duplicate URL resolved before an answer: {result:?}"),
        _ = wait_until("winning URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }

    let (delayed_delivery, delayed_ack) = ResponseDelivery::channel();
    let _ = delayed_ack.send(Ok(()));
    let error = (handler.handle)(
        json!("acp-dup-delayed"),
        "elicitation/create".to_string(),
        params.clone(),
        delayed_arrival,
        delayed_delivery,
    )
    .await
    .expect_err("duplicate id must return Invalid params, not cancel");
    assert_eq!(error.code, -32602, "{error:?}");
    assert!(error.message.contains("already outstanding"), "{error:?}");

    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel winning URL elicitation");
    let result = winning.await.expect("cancelled winning URL result");
    assert_eq!(result, json!({ "action": "cancel" }));

    // The rejected duplicate's tombstone was cleaned: reuse surfaces normally.
    let reuse_arrival = (handler.arrival)("elicitation/create", &params);
    let (reuse_delivery, reuse_ack) = ResponseDelivery::channel();
    let _ = reuse_ack.send(Ok(()));
    let reuse = (handler.handle)(
        json!("acp-dup-reuse"),
        "elicitation/create".to_string(),
        params,
        reuse_arrival,
        reuse_delivery,
    );
    tokio::pin!(reuse);
    tokio::select! {
        result = &mut reuse => panic!("reused URL id resolved before an answer: {result:?}"),
        _ = wait_until("reused URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel reused URL elicitation");
    let result = reuse.await.expect("cancelled reused URL result");
    assert_eq!(result, json!({ "action": "cancel" }));
}

/// A delayed duplicate create must not register after the outstanding request
/// completes: every pending arrival token for the id is tombstoned, not only
/// the branch where no request was outstanding.
#[tokio::test]
async fn delayed_duplicate_url_id_cannot_register_after_completion() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert("wire".into(), "/tmp/wire-dup-complete".into(), 34, 1_000)
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(
        Arc::clone(&store),
        34,
        "test-nonce-dup-complete",
    ));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "mode": "url",
        "elicitationId": "dup-complete",
        "url": "https://auth.example.test/dup-complete",
        "message": "重复完成"
    });

    let first_arrival = (handler.arrival)("elicitation/create", &params);
    let (first_delivery, first_ack) = ResponseDelivery::channel();
    let _ = first_ack.send(Ok(()));
    let first = (handler.handle)(
        json!("acp-dup-complete-first"),
        "elicitation/create".to_string(),
        params.clone(),
        first_arrival,
        first_delivery,
    );
    tokio::pin!(first);
    tokio::select! {
        result = &mut first => panic!("first URL resolved before an answer: {result:?}"),
        _ = wait_until("first URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }

    // A duplicate create arrives while the first is outstanding, but its
    // handler is delayed until after completion.
    let duplicate_arrival = (handler.arrival)("elicitation/create", &params);
    host.handle_notification(
        "elicitation/complete",
        &json!({ "elicitationId": "dup-complete" }),
    );
    let first_result = first.await.expect("first completion result");
    assert_eq!(first_result, json!({ "action": "cancel" }));

    let (duplicate_delivery, duplicate_ack) = ResponseDelivery::channel();
    let _ = duplicate_ack.send(Ok(()));
    let duplicate_result = (handler.handle)(
        json!("acp-dup-complete-delayed"),
        "elicitation/create".to_string(),
        params.clone(),
        duplicate_arrival,
        duplicate_delivery,
    )
    .await
    .expect("delayed duplicate resolves as completed");
    assert_eq!(duplicate_result, json!({ "action": "cancel" }));
    assert!(
        host.list_questions(None).is_empty(),
        "the delayed duplicate must not register a fresh pending card after completion"
    );

    // Existing id-reuse semantics still hold after the tombstoned duplicate
    // cleans its token: a new create for the same id surfaces normally.
    let reuse_arrival = (handler.arrival)("elicitation/create", &params);
    let (reuse_delivery, reuse_ack) = ResponseDelivery::channel();
    let _ = reuse_ack.send(Ok(()));
    let reuse = (handler.handle)(
        json!("acp-dup-complete-reuse"),
        "elicitation/create".to_string(),
        params,
        reuse_arrival,
        reuse_delivery,
    );
    tokio::pin!(reuse);
    tokio::select! {
        result = &mut reuse => panic!("reused URL id resolved before an answer: {result:?}"),
        _ = wait_until("reused URL elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel reused URL elicitation");
    let result = reuse.await.expect("cancelled reused URL result");
    assert_eq!(result, json!({ "action": "cancel" }));
}

/// A handler that registers after session cancel/close/timeout drained the
/// pending elicitations still answers `cancel` from its arrival stamp and
/// leaves nothing pending; a fresh arrival after the window registers.
#[tokio::test]
async fn cancel_before_elicitation_handler_registration_answers_cancel() {
    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    for (case, detach) in [
        ("session cancel", false),
        ("session close", true),
        ("timeout", false),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(AcpSessionStore::new());
        let session_id = store
            .insert(
                "wire".into(),
                dir.path().to_string_lossy().into_owned(),
                20,
                1_000,
            )
            .expect("insert session");
        let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
        let handler = request_handler(Arc::clone(&host));
        let params = json!({
            "sessionId": "wire",
            "mode": "form",
            "message": "取消竞态",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        });
        let arrival = (handler.arrival)("elicitation/create", &params);
        let window = host.begin_cancellation_window_guard(&session_id);
        host.cancel_session_elicitations(&session_id)
            .await
            .expect("cancel session elicitations");
        if detach {
            store.mark_detached(&session_id, 20).expect("mark detached");
        }
        host.finish_cancellation_window(&session_id)
            .await
            .expect("finish cancellation window");
        drop(window);
        let (delivery, ack) = ResponseDelivery::channel();
        let _ = ack.send(Ok(()));
        let result = (handler.handle)(
            json!("acp-late"),
            "elicitation/create".to_string(),
            params,
            arrival,
            delivery,
        )
        .await
        .expect("late elicitation handler answers cancel");
        assert_eq!(result, json!({ "action": "cancel" }), "{case}");
        assert!(
            host.list_questions(None).is_empty(),
            "{case}: late handler leaves no pending elicitation"
        );
    }

    // Fresh request after the sealed window registers normally.
    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "mode": "form",
        "message": "fresh",
        "requestedSchema": {
            "type": "object",
            "properties": { "ok": { "type": "boolean", "title": "确认" } }
        }
    });
    let window = host.begin_cancellation_window_guard(&session_id);
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel empty session elicitations");
    host.finish_cancellation_window(&session_id)
        .await
        .expect("close cancellation window");
    drop(window);
    let arrival = (handler.arrival)("elicitation/create", &params);
    let (delivery, ack) = ResponseDelivery::channel();
    let _ = ack.send(Ok(()));
    let fresh = (handler.handle)(
        json!("acp-fresh"),
        "elicitation/create".to_string(),
        params,
        arrival,
        delivery,
    );
    tokio::pin!(fresh);
    tokio::select! {
        result = &mut fresh => panic!("fresh elicitation resolved before an answer: {result:?}"),
        _ = wait_until("fresh elicitation pending", || async {
            (host.list_questions(None).len() == 1).then_some(())
        }) => {}
    }
    host.cancel_session_elicitations(&session_id)
        .await
        .expect("cancel fresh elicitation");
    let result = fresh.await.expect("fresh cancellation result");
    assert_eq!(result, json!({ "action": "cancel" }));
}

#[tokio::test]
async fn malformed_elicitation_requests_refused_with_invalid_params() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let requests = [
        json!({"sessionId": "{{sessionId}}", "message": "missing mode"}),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "nested",
            "requestedSchema": {
                "type": "object",
                "properties": { "nested": { "type": "object" } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "empty schema"
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "url",
            "elicitationId": "bad-url",
            "url": "file:///etc/passwd",
            "message": "bad url"
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "url",
            "url": "https://good.test/connect",
            "message": "missing id"
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "bad enum default",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "enum": [1, 2], "default": 3 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "bad number oneOf default",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "amount": { "type": "number", "oneOf": [{ "const": 1 }, { "const": 2 }], "default": 3 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "bad integer oneOf default",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "oneOf": [{ "const": 1 }, { "const": 2 }], "default": 3 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "bad boolean oneOf default",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "enabled": { "type": "boolean", "oneOf": [{ "const": true }], "default": false }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "bad string oneOf default",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "choice": { "type": "string", "oneOf": [{ "const": "a" }], "default": "b" }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "empty oneOf",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "amount": { "type": "number", "oneOf": [] }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "unsupported oneOf constraint",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "amount": { "type": "number", "oneOf": [{ "const": 1, "minimum": 2 }] }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default below fractional minimum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "minimum": 1.5, "default": 1 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default above fractional maximum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "maximum": 1.5, "default": 2 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "number default below fractional minimum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "ratio": { "type": "number", "minimum": 1.5, "default": 1 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default above 2^53 maximum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "maximum": 9_007_199_254_740_992_i64,
                        "default": 9_007_199_254_740_993_i64
                    }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "non-numeric exclusiveMinimum",
            "requestedSchema": {
                "type": "object",
                "properties": { "amount": { "type": "number", "exclusiveMinimum": "0" } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "draft-4 exclusiveMaximum without maximum",
            "requestedSchema": {
                "type": "object",
                "properties": { "count": { "type": "integer", "exclusiveMaximum": true } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "conflicting number exclusive bounds",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "amount": { "type": "number", "exclusiveMinimum": 5, "exclusiveMaximum": 5 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "conflicting integer exclusive bounds",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "exclusiveMinimum": 1, "exclusiveMaximum": 2 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "number default on exclusive minimum boundary",
            "requestedSchema": {
                "type": "object",
                "properties": { "amount": { "type": "number", "exclusiveMinimum": 0, "default": 0 } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "number default on exclusive maximum boundary",
            "requestedSchema": {
                "type": "object",
                "properties": { "amount": { "type": "number", "exclusiveMaximum": 1, "default": 1 } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default on exclusive minimum boundary",
            "requestedSchema": {
                "type": "object",
                "properties": { "count": { "type": "integer", "exclusiveMinimum": 0, "default": 0 } }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default outside fractional exclusive minimum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "exclusiveMinimum": -2.5, "default": -3 }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "large integer default on exclusive maximum boundary",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "exclusiveMaximum": 9_007_199_254_740_992_i64,
                        "default": 9_007_199_254_740_992_i64
                    }
                }
            }
        }),
        json!({
            "sessionId": "{{sessionId}}",
            "mode": "form",
            "message": "integer default below 2^53 minimum",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "minimum": 9_007_199_254_740_992_i64,
                        "default": 9_007_199_254_740_991_i64
                    }
                }
            }
        }),
    ];
    let scripted = requests
        .iter()
        .map(|params| ("elicitation/create", params.clone()))
        .collect::<Vec<_>>();
    let args = script_args(&scripted);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_malformed").await;
    let responses = fake.wait_for_client_responses(requests.len()).await;
    for response in &responses {
        assert_eq!(
            response["error"]["code"],
            json!(-32602),
            "malformed elicitation is Invalid params: {response:?}"
        );
    }
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn duplicate_outstanding_url_elicitation_id_is_refused() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = vec!["--client-requests-parallel".to_string()];
    args.extend(script_args(&[
        ("elicitation/create", url_params("dup-1", "第一份")),
        ("elicitation/create", url_params("dup-1", "第二份")),
    ]));
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_dup_url").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["error"]["code"], json!(-32602), "{responses:?}");
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("already outstanding")),
        "{responses:?}"
    );
    let pending = wait_questions(&client, None, 1).await;
    client
        .cancel_question(&session, &pending[0].id, None)
        .await
        .expect("cancel the first");
    let responses = fake.wait_for_client_responses(2).await;
    assert!(
        responses
            .iter()
            .any(|response| response["result"]["action"] == json!("cancel"))
    );
}

#[tokio::test]
async fn required_string_accepts_explicit_empty_without_min_length() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "姓名",
        "requestedSchema": {
            "type": "object",
            "properties": { "name": { "type": "string", "title": "姓名" } },
            "required": ["name"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_empty_required").await;
    let pending = wait_questions(&client, None, 1).await;
    let missing = client
        .reply_question(&session, &pending[0].id, &[], None)
        .await
        .expect_err("a required field omitted from answers is still refused");
    assert!(missing.to_string().contains("required"), "{missing}");
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "missing required field leaves the elicitation pending"
    );
    client
        .reply_question(
            &session,
            &pending[0].id,
            &[answer("name", FormValue::Text(String::new()))],
            None,
        )
        .await
        .expect("required presence accepts an explicit empty string");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "name": "" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn required_string_min_length_still_rejects_empty() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "姓名",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "title": "姓名", "minLength": 1 }
            },
            "required": ["name"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_min_length").await;
    let pending = wait_questions(&client, None, 1).await;
    let error = client
        .reply_question(
            &session,
            &pending[0].id,
            &[answer("name", FormValue::Text(String::new()))],
            None,
        )
        .await
        .expect_err("minLength rejects empty");
    assert!(error.to_string().contains("shorter"), "{error}");
}

#[tokio::test]
async fn required_string_card_submits_explicit_empty_without_min_length() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "姓名",
        "requestedSchema": {
            "type": "object",
            "properties": { "name": { "type": "string", "title": "姓名" } },
            "required": ["name"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_required_empty_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let submit = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone required form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("empty required string card submit");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "name": "" } }),
        "the card submits an explicit empty required string: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn required_string_card_min_length_rejects_empty_before_reply() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "姓名",
        "requestedSchema": {
            "type": "object",
            "properties": { "name": { "type": "string", "title": "姓名", "minLength": 3 } },
            "required": ["name"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_required_min_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let submit = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone required minLength form record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(submit, &message_id)
        .await
        .expect("minLength validation toast");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("必填") || toast.contains("至少")),
        "the user sees the minLength validation error: {:?}",
        result.toast
    );
    assert!(
        fake.client_responses().is_empty(),
        "minLength rejects empty before replying accept"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "the elicitation remains pending after the rejected empty submit"
    );
    let short = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "ab" }));
    let result = app
        .host_action_on_message(short, &message_id)
        .await
        .expect("minLength validation toast for a short value");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("至少需要 3 个字符")),
        "the user sees the exact minLength message: {:?}",
        result.toast
    );
    assert!(
        fake.client_responses().is_empty(),
        "a too-short value is rejected before replying accept"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "the elicitation remains pending after the too-short submit"
    );
}

#[tokio::test]
async fn integer_enum_card_accepts_large_exact_input_and_rejects_wrong_value() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "大整数枚举",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "title": "数量",
                    "enum": [9_007_199_254_740_993_i64]
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_large_enum_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone large-enum form record")
        .message_id
        .clone();
    for invalid in ["9007199254740992.5", "9223372036854775808"] {
        let submit = custom_answer_submit_callback(&cards[0], json!({ "custom_0": invalid }));
        let result = app
            .host_action_on_message(submit, &message_id)
            .await
            .expect("invalid integer edit returns a validation toast");
        assert!(
            result
                .toast
                .as_deref()
                .is_some_and(|toast| toast.contains("整数")),
            "the user sees the integer validation error for {invalid}: {:?}",
            result.toast
        );
        assert!(
            fake.client_responses().is_empty(),
            "{invalid} must not reply accept"
        );
        assert_eq!(
            client.list_questions(None).await.expect("list").len(),
            1,
            "{invalid} leaves the elicitation pending"
        );
    }
    let wrong = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "9007199254740992" }));
    let result = app
        .host_action_on_message(wrong, &message_id)
        .await
        .expect("off-enum integer returns a failure result");
    assert!(
        result.toast.is_some(),
        "the wrong enum value fails validation: {:?}",
        result.toast
    );
    assert!(
        fake.client_responses().is_empty(),
        "off-enum integer must not accept"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "off-enum integer leaves the elicitation pending"
    );
    let valid = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "9007199254740993" }));
    app.host_action_on_message(valid, &message_id)
        .await
        .expect("exact large enum value submits");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "count": 9_007_199_254_740_993_i64 }
        }),
        "the card path preserves 2^53 + 1 exactly: {responses:?}"
    );
}

#[tokio::test]
async fn large_integer_bounds_card_accept_exact_bound_and_reject_adjacent_values() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "大整数边界卡片",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "title": "数量",
                    "minimum": 9_007_199_254_740_992_i64,
                    "maximum": 9_007_199_254_740_992_i64
                }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_large_bounds_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone large-bounds form record")
        .message_id
        .clone();
    for (invalid, bound_message) in [
        ("9007199254740991", "below the minimum"),
        ("9007199254740993", "above the maximum"),
    ] {
        let submit = custom_answer_submit_callback(&cards[0], json!({ "custom_0": invalid }));
        let result = app
            .host_action_on_message(submit, &message_id)
            .await
            .expect("out-of-bound large integer returns a failure result");
        assert!(
            result.toast.is_some(),
            "the card path enforces the {bound_message} for {invalid}: {:?}",
            result.toast
        );
        assert!(fake.client_responses().is_empty(), "{invalid} must not accept");
        assert_eq!(
            client.list_questions(None).await.expect("list").len(),
            1,
            "{invalid} leaves the elicitation pending"
        );
    }
    let valid = custom_answer_submit_callback(&cards[0], json!({ "custom_0": "9007199254740992" }));
    app.host_action_on_message(valid, &message_id)
        .await
        .expect("exact large bound submits");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "count": 9_007_199_254_740_992_i64 }
        }),
        "the card path accepts the exact inclusive bound: {responses:?}"
    );
}

#[tokio::test]
async fn secret_format_string_fields_are_answerable_and_validate() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "密码表单",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "password": {
                    "type": "string",
                    "title": "密码",
                    "format": "password"
                },
                "token": {
                    "type": "string",
                    "title": "令牌",
                    "format": "secret",
                    "minLength": 4
                },
                "choice": {
                    "type": "string",
                    "title": "选择",
                    "format": "password",
                    "enum": ["alpha", "beta"]
                }
            },
            "required": ["password"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project_text).await;
    trigger(&client, &session, "msg_secret_form").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].uncollectable, None);
    assert!(
        pending[0].questions.iter().all(|field| !field.secret),
        "ACP password/secret formats remain answerable string fields"
    );
    let request_id = &pending[0].id;
    let directory = Some(project_text.as_str());
    let missing = client
        .reply_question(
            &session,
            request_id,
            &[
                answer("token", FormValue::Text("longtoken".into())),
                answer("choice", FormValue::Text("alpha".into())),
            ],
            directory,
        )
        .await
        .expect_err("required password field is still required");
    assert!(missing.to_string().contains("required"), "{missing}");
    let short = client
        .reply_question(
            &session,
            request_id,
            &[
                answer("password", FormValue::Text("s3cr3t".into())),
                answer("token", FormValue::Text("abc".into())),
                answer("choice", FormValue::Text("alpha".into())),
            ],
            directory,
        )
        .await
        .expect_err("secret-format field still enforces minLength");
    assert!(short.to_string().contains("shorter"), "{short}");
    let bad_enum = client
        .reply_question(
            &session,
            request_id,
            &[
                answer("password", FormValue::Text("s3cr3t".into())),
                answer("token", FormValue::Text("longtoken".into())),
                answer("choice", FormValue::Text("gamma".into())),
            ],
            directory,
        )
        .await
        .expect_err("password-format enum still validates");
    assert!(bad_enum.to_string().contains("allowed values"), "{bad_enum}");
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "invalid secret-format answers leave the elicitation pending"
    );
    client
        .reply_question(
            &session,
            request_id,
            &[
                answer("password", FormValue::Text("s3cr3t".into())),
                answer("token", FormValue::Text("longtoken".into())),
                answer("choice", FormValue::Text("beta".into())),
            ],
            directory,
        )
        .await
        .expect("valid secret-format answers are accepted");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": {
                "password": "s3cr3t",
                "token": "longtoken",
                "choice": "beta"
            }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn secret_format_required_card_is_answerable_and_accepts_typed_value() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "输入密码",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "password": {
                    "type": "string",
                    "title": "密码",
                    "format": "password"
                }
            },
            "required": ["password"]
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_secret_card").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].uncollectable, None);
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let text = card_text(card);
    assert!(
        !text.contains("私密输入"),
        "a password-format ACP field is not decline-only: {text}"
    );
    let inputs = crate::bridge::test_support::card_inputs(card);
    assert_eq!(inputs.len(), 1, "the masked field renders one input: {card}");
    let input = inputs[0];
    assert_eq!(input["input_type"], "password", "the input is masked: {input}");
    assert!(
        input.get("rows").is_none(),
        "password input is single-line: {input}"
    );
    assert!(input.get("auto_resize").is_none(), "{input}");
    assert!(input.get("max_rows").is_none(), "{input}");
    assert!(
        input.get("default_value").is_none(),
        "no secret default is echoed: {input}"
    );
    let submit = custom_answer_submit_callback(card, json!({ "custom_0": "s3cr3t" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone password form record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(submit, &message_id)
        .await
        .expect("password card submit");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "password": "s3cr3t" } }),
        "the card sends the exact typed password on accept: {responses:?}"
    );
    assert!(
        !result
            .card
            .as_ref()
            .map(card_text)
            .unwrap_or_default()
            .contains("s3cr3t"),
        "the completion card must not echo the secret"
    );
    let completion = result.card.as_ref().expect("completion card");
    assert!(card_text(completion).contains("已隐藏"), "{completion}");
    let cached = app
        .question
        .answered_result(&pending[0].id)
        .await
        .expect("answered result is cached");
    assert!(
        !cached
            .card
            .as_ref()
            .map(card_text)
            .unwrap_or_default()
            .contains("s3cr3t"),
        "the answered-result cache must not retain the secret"
    );
    assert!(
        !app.question.has_question(&pending[0].id).await,
        "the in-flight question state is dropped after settle"
    );
    assert!(
        !format!("{:?}", platform.calls.lock().await).contains("s3cr3t"),
        "no recorded card call may carry the raw secret"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn optional_only_form_with_defaults_submits_blank_and_accepts_defaults() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选表单",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "备注", "default": "x" },
                "flag": { "type": "boolean", "title": "开关", "default": true }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_defaults").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    assert!(
        card_text(card).contains("默认：x"),
        "default shown: {}",
        card_text(card)
    );
    let submit = card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("submit"))
        .expect("blank submit control on a zero-required form")["value"]
        .clone();
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("blank submit click");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({
            "action": "accept",
            "content": { "note": "x", "flag": true }
        }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn set_title_request_scoped_elicitation_routes_to_initiating_chat() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "form",
            "message": "改名确认",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        }
    });
    let args = vec![
        "--session-capability".to_string(),
        "title".to_string(),
        "--client-request-trigger".to_string(),
        "session/set_title".to_string(),
        "--client-request".to_string(),
        request.to_string(),
    ];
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
    client
        .update_session_title(&session, "renamed")
        .await
        .expect("set title");
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert_eq!(pending[0].session_id, session);
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_initiator".to_string()],
        "set_title request-scoped elicitation reaches the initiating Chat"
    );
    let cards = sent_cards_to(&platform, "chat_initiator").await;
    let card = &cards[0];
    let replies: Vec<&str> = card_buttons(card)
        .into_iter()
        .filter_map(|button| button["value"]["reply"].as_str())
        .collect();
    assert!(
        replies.contains(&"reject") && replies.contains(&"cancel"),
        "the request-scoped form card offers decline and cancel: {replies:?}"
    );
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("request-scoped form record")
        .message_id
        .clone();
    app.host_action_on_message(button_with_reply(card, "reject"), &message_id)
        .await
        .expect("decline click");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "decline" }),
        "the reject control sends ACP decline: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn request_scoped_form_card_cancels_from_ui_without_an_active_prompt() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "form",
            "message": "改名确认",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        }
    });
    let args = vec![
        "--session-capability".to_string(),
        "title".to_string(),
        "--client-request-trigger".to_string(),
        "session/set_title".to_string(),
        "--client-request".to_string(),
        request.to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_initiator", &session, &project_text),
        ],
    )
    .await;
    client
        .update_session_title(&session, "renamed")
        .await
        .expect("set title");
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_initiator").await;
    let card = &cards[0];
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("request-scoped form record")
        .message_id
        .clone();
    app.host_action_on_message(button_with_reply(card, "cancel"), &message_id)
        .await
        .expect("cancel click");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "the cancel control sends ACP cancel without needing a prompt: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn load_request_scoped_elicitation_routes_to_initiating_chat() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "url",
            "elicitationId": "load-url-1",
            "url": "https://auth.example.test/load",
            "message": "加载时认证"
        }
    });
    let args = vec![
        "--load-session".to_string(),
        "--client-request-trigger".to_string(),
        "session/load".to_string(),
        "--client-request".to_string(),
        request.to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_initiator", &session, &project_text),
        ],
    )
    .await;
    client.restart_server().await.expect("restart");
    client
        .session_info(&session, None)
        .await
        .expect("session load restore");
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert_eq!(pending[0].session_id, session);
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_initiator".to_string()],
        "session/load request-scoped elicitation reaches the initiating Chat"
    );
    client
        .cancel_question(&session, &pending[0].id, None)
        .await
        .expect("cleanup");
}

#[tokio::test]
async fn session_close_cancels_pending_elicitation() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", form_params(json!({})))]);
    args.push("--session-capability".to_string());
    args.push("close".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_close_cancel").await;
    let pending = wait_questions(&client, None, 1).await;
    assert!(
        client.release_idle_session(&session).await.expect("release idle"),
        "the idle session closes"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
    let _ = pending;
}

#[tokio::test]
async fn prompt_timeout_cancels_pending_elicitation() {
    use crate::acp::client::AcpTimeouts;
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[("elicitation/create", form_params(json!({})))]);
    args.push("--prompt-wait-for-cancel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: std::time::Duration::from_secs(1),
        prompt: std::time::Duration::from_millis(150),
        cancel_grace: std::time::Duration::from_secs(1),
        auth: std::time::Duration::from_secs(5),
    });
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_timeout_cancel").await;
    wait_questions(&client, None, 1).await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "cancel" }),
        "{responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn optional_only_form_submit_absorbs_a_prefilled_input_edit() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选备注",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "备注", "default": "x" }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_edit").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    let text = card_text(card);
    assert!(text.contains("默认：x"), "{text}");
    assert!(
        crate::bridge::test_support::card_tags(card, crate::bridge::test_support::ElementTag::Input,)
            .iter()
            .any(|input| input["default_value"] == json!("x")),
        "the typed input is prefilled with the default: {card}"
    );
    let submit = form_submit_callback(card, json!({ "custom_0": "y" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("submit edited value");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "note": "y" } }),
        "the edited value replaces the default: {responses:?}"
    );
}

#[tokio::test]
async fn optional_only_form_submit_accepts_a_typed_value_for_an_empty_optional_field() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选说明",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "说明" }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_empty_edit").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let submit = form_submit_callback(&cards[0], json!({ "custom_0": "typed answer" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("submit typed value");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "note": "typed answer" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn optional_only_form_submit_rejects_an_invalid_integer_edit_and_keeps_pending() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选整数",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "count": { "type": "integer", "title": "数量", "default": 2 }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_integer_invalid").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let card = &cards[0];
    assert!(
        crate::bridge::test_support::card_tags(card, crate::bridge::test_support::ElementTag::Input)
            .iter()
            .any(|input| input["default_value"] == json!("2")),
        "the integer input is prefilled with the default: {card}"
    );
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone form record")
        .message_id
        .clone();
    let invalid = form_submit_callback(card, json!({ "custom_0": "1.5" }));
    let result = app
        .host_action_on_message(invalid, &message_id)
        .await
        .expect("invalid submit returns a validation toast");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("整数")),
        "the user sees a clear integer validation error: {:?}",
        result.toast
    );
    assert!(
        fake.client_responses().is_empty(),
        "invalid integer edit must not send ACP accept with the default"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "the pending elicitation remains editable after the rejected edit"
    );

    // A corrected edit still submits through the same card callback shape.
    let valid = form_submit_callback(card, json!({ "custom_0": "7" }));
    app.host_action_on_message(valid, &message_id)
        .await
        .expect("valid corrected edit submits");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "count": 7 } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn optional_only_form_submit_sends_a_cleared_prefilled_default_as_empty() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "清空默认",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "备注", "default": "x" }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_cleared").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    // The measured client sends the cleared input as an explicit empty string.
    let submit = form_submit_callback(&cards[0], json!({ "custom_0": "" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("submit cleared prefilled default");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "note": "" } }),
        "clearing a prefilled default must not resurrect it: {responses:?}"
    );
}

#[tokio::test]
async fn optional_string_min_length_blank_submit_omits_the_field() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选最小长度",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "备注", "minLength": 1 }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_min_blank").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let submit = form_submit_callback(&cards[0], json!({ "custom_0": "" }));
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone optional minLength form record")
        .message_id
        .clone();
    app.host_action_on_message(submit, &message_id)
        .await
        .expect("blank optional minLength submit");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": {} }),
        "an untouched optional minLength field is omitted, not sent as empty: {responses:?}"
    );
    assert!(client.list_questions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn optional_string_min_length_rejects_a_too_short_typed_value() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "sessionId": "{{sessionId}}",
        "mode": "form",
        "message": "可选最小长度",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "note": { "type": "string", "title": "备注", "minLength": 3 }
            }
        }
    });
    let args = script_args(&[("elicitation/create", request)]);
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[("chat_own", &session, &project_text)],
    )
    .await;
    trigger(&client, &session, "msg_optional_min_short").await;
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    sweep_questions(&app).await;
    let cards = sent_cards_to(&platform, "chat_own").await;
    let message_id = app
        .question
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("standalone optional minLength form record")
        .message_id
        .clone();
    let short = form_submit_callback(&cards[0], json!({ "custom_0": "ab" }));
    let result = app
        .host_action_on_message(short, &message_id)
        .await
        .expect("too-short optional edit returns a validation toast");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("至少需要 3 个字符")),
        "the user sees the minLength validation error: {:?}",
        result.toast
    );
    assert!(
        fake.client_responses().is_empty(),
        "a typed too-short optional value must not be omitted or accepted"
    );
    assert_eq!(
        client.list_questions(None).await.expect("list").len(),
        1,
        "the elicitation stays pending for correction"
    );
    let valid = form_submit_callback(&cards[0], json!({ "custom_0": "abc" }));
    app.host_action_on_message(valid, &message_id)
        .await
        .expect("valid optional minLength edit submits");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "action": "accept", "content": { "note": "abc" } }),
        "{responses:?}"
    );
}

#[tokio::test]
async fn resume_request_scoped_elicitation_routes_to_initiating_chat() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "form",
            "message": "恢复确认",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        }
    });
    let args = vec![
        "--session-capability".to_string(),
        "resume".to_string(),
        "--client-request-trigger".to_string(),
        "session/resume".to_string(),
        "--client-request".to_string(),
        request.to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_initiator", &session, &project_text),
        ],
    )
    .await;
    client.restart_server().await.expect("restart");
    client
        .session_info(&session, None)
        .await
        .expect("session resume restore");
    let pending = wait_questions(&client, Some(&project_text), 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert_eq!(pending[0].session_id, session);
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_initiator".to_string()]
    );
    client
        .reject_question(&session, &pending[0].id, None)
        .await
        .expect("cleanup");
}

#[tokio::test]
async fn delete_request_scoped_elicitation_registers_origin_and_routes() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{requestId}}",
            "mode": "form",
            "message": "删除确认",
            "requestedSchema": {
                "type": "object",
                "properties": { "ok": { "type": "boolean", "title": "确认" } }
            }
        }
    });
    let args = vec![
        "--session-capability".to_string(),
        "delete".to_string(),
        "--client-request-trigger".to_string(),
        "session/delete".to_string(),
        "--client-request".to_string(),
        request.to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = create_session(&client, &project_text).await;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_main", "ses_main", &project_text),
            ("chat_initiator", &session, &project_text),
        ],
    )
    .await;
    client.delete_session(&session).await.expect("delete request");
    let pending = wait_questions(&client, None, 1).await;
    assert_eq!(pending[0].scope, RequestScope::Request);
    assert_eq!(
        pending[0].session_id, session,
        "delete request still carries its initiating Session"
    );
    sweep_questions(&app).await;
    assert_eq!(
        all_card_targets(&platform).await,
        vec!["chat_initiator".to_string()]
    );
    client
        .cancel_question(&session, &pending[0].id, None)
        .await
        .expect("cleanup");
}

#[test]
fn request_origin_respawn_id_reuse_does_not_clear_new_registration() {
    use crate::acp::transport::{OriginInfo, RequestOrigins};
    let origins: RequestOrigins = Default::default();
    // Both generations reuse outgoing id 1, as a respawn restarts ids at 1;
    // the registry's shared token allocator gives the second a distinct token.
    let old = origins.register_origin(1, OriginInfo::session("ses_old"));
    let _new = origins.register_origin(1, OriginInfo::session("ses_new"));
    drop(old);
    assert_eq!(
        origins
            .lookup_origin("1")
            .and_then(|info| info.session_id)
            .as_deref(),
        Some("ses_new"),
        "the old generation's drop must not clear the newer registration"
    );
}

fn decode_form_schema(schema: Value) -> crate::acp::elicitation::FormSchema {
    let parsed = crate::acp::elicitation::decode(&json!({
        "sessionId": "ses_test",
        "mode": "form",
        "message": "question",
        "requestedSchema": schema
    }))
    .expect("valid form elicitation");
    match parsed.mode {
        crate::acp::elicitation::ElicitationKind::Form(schema) => schema,
        other => panic!("expected form elicitation, got {other:?}"),
    }
}

fn text_answer(key: &str, value: &str) -> FormAnswer {
    FormAnswer {
        key: key.to_string(),
        value: Some(FormValue::Text(value.to_string())),
    }
}

fn opencode_question_schema(required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "q0": {
                "type": "string",
                "title": "测试",
                "description": "请选择一个选项或输入自定义答案",
                "oneOf": [
                    { "const": "A", "title": "A", "description": "选项 A" },
                    { "const": "B", "title": "B", "description": "选项 B" }
                ]
            },
            "q0_custom": {
                "type": "string",
                "title": "测试 (other)",
                "description": "Type your own answer"
            }
        },
        "required": required
    })
}

#[test]
fn opencode_custom_companion_merges_into_one_field_and_routes_accept_content() {
    let schema = decode_form_schema(opencode_question_schema(&[]));
    assert_eq!(schema.fields.len(), 1, "companion is not a separate question");
    let field = &schema.fields[0];
    assert_eq!(field.info.key, "q0");
    assert_eq!(field.info.custom, Some(true));
    assert!(
        !field.info.required,
        "optional companion fields merge without making the question required"
    );
    assert_eq!(
        field
            .info
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["A", "B"]
    );

    let option =
        crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "A")]).expect("option answer");
    assert_eq!(option.get("q0"), Some(&json!("A")));
    assert!(!option.contains_key("q0_custom"), "{option:?}");

    let custom = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "我的答案")])
        .expect("custom answer");
    assert_eq!(custom.get("q0_custom"), Some(&json!("我的答案")));
    assert!(!custom.contains_key("q0"), "{custom:?}");
}

#[test]
fn multiple_optional_opencode_companions_merge_in_order_and_skip_when_blank() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "q0": { "type": "string", "title": "第一题", "enum": ["A", "B"] },
            "q0_custom": { "type": "string", "title": "第一题 (other)" },
            "q1": { "type": "string", "title": "第二题", "oneOf": [{ "const": "X" }] },
            "q1_custom": { "type": "string", "title": "第二题 (other)" }
        },
        "required": []
    }));
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|field| field.info.key.as_str())
            .collect::<Vec<_>>(),
        vec!["q0", "q1"]
    );
    assert!(
        schema.fields.iter().all(|field| !field.info.required),
        "neither optional merged question is required"
    );

    let both = crate::acp::elicitation::accept_content(
        &schema,
        &[text_answer("q0", "A"), text_answer("q1", "自定义")],
    )
    .expect("mixed option and custom answers");
    assert_eq!(both.get("q0"), Some(&json!("A")));
    assert_eq!(both.get("q1_custom"), Some(&json!("自定义")));
    assert!(
        !both.contains_key("q0_custom") && !both.contains_key("q1"),
        "{both:?}"
    );

    let blank =
        crate::acp::elicitation::accept_content(&schema, &[]).expect("optional merged fields skip both keys");
    assert!(blank.is_empty(), "{blank:?}");
}

#[test]
fn required_companion_fields_are_not_merged_and_keep_required_schema_keys() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "q0": { "type": "string", "title": "第一题", "enum": ["A", "B"] },
            "q0_custom": { "type": "string", "title": "第一题 (other)" },
            "q1": { "type": "string", "title": "第二题", "oneOf": [{ "const": "X" }] },
            "q1_custom": { "type": "string", "title": "第二题 (other)" }
        },
        "required": ["q0_custom", "q1"]
    }));
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|field| field.info.key.as_str())
            .collect::<Vec<_>>(),
        vec!["q0", "q0_custom", "q1", "q1_custom"],
        "a required companion or base is kept as its own field so the schema stays valid"
    );
    assert!(
        schema.fields[1].info.required && schema.fields[2].info.required,
        "required keys stay required on their own fields"
    );

    let complete = crate::acp::elicitation::accept_content(
        &schema,
        &[
            text_answer("q0", "A"),
            text_answer("q0_custom", "补充"),
            text_answer("q1", "X"),
        ],
    )
    .expect("mixed schema answers");
    assert_eq!(complete.get("q0"), Some(&json!("A")));
    assert_eq!(complete.get("q0_custom"), Some(&json!("补充")));
    assert_eq!(complete.get("q1"), Some(&json!("X")));
    assert!(!complete.contains_key("q1_custom"), "{complete:?}");

    let missing = crate::acp::elicitation::accept_content(&schema, &[text_answer("q1", "X")])
        .expect_err("required companion must be answered");
    assert!(
        missing.contains("q0_custom") && missing.contains("required"),
        "{missing}"
    );
}

#[test]
fn codex_note_companion_merges_required_options_and_routes_custom_answer() {
    let schema = decode_form_schema(codex_question_form_params()["requestedSchema"].clone());
    assert_eq!(schema.fields.len(), 1, "q0 and q0_note merge into one question");
    let field = &schema.fields[0];
    assert_eq!(field.info.key, "q0");
    assert_eq!(field.info.custom, Some(true));
    assert!(field.info.required);
    assert_eq!(
        field
            .info
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Red (Recommended)", "Blue"],
        "the synthetic other option is replaced by the custom input"
    );

    let option = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "Blue")])
        .expect("option answer");
    assert_eq!(option.get("q0"), Some(&json!("Blue")));
    assert!(!option.contains_key("q0_note"), "{option:?}");

    let custom = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "我的答案")])
        .expect("custom answer");
    assert_eq!(custom.get("q0"), Some(&json!("None of the above")));
    assert_eq!(custom.get("q0_note"), Some(&json!("我的答案")));

    let missing = crate::acp::elicitation::accept_content(&schema, &[])
        .expect_err("required merged question still needs an answer");
    assert!(
        missing.contains("q0") && missing.contains("required"),
        "{missing}"
    );
}

#[test]
fn titled_multiselect_anyof_items_decode_options_default_and_validate_lists() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "fruit": {
                "type": "array",
                "title": "水果",
                "description": "可多选",
                "minItems": 1,
                "maxItems": 2,
                "default": ["apple"],
                "items": {
                    "anyOf": [
                        { "const": "apple", "title": "Apple", "description": "Red fruit" },
                        { "const": "banana", "title": "Banana" },
                        { "const": "cherry", "title": "Cherry" }
                    ]
                }
            }
        },
        "required": ["fruit"]
    }));
    assert_eq!(schema.fields.len(), 1);
    let field = &schema.fields[0];
    assert_eq!(field.info.kind, FormFieldKind::Multiselect);
    assert_eq!(field.info.key, "fruit");
    assert_eq!(field.info.header, "水果");
    assert_eq!(field.info.question, "可多选");
    assert_eq!(
        field
            .info
            .options
            .iter()
            .map(|option| (
                option.value.as_str(),
                option.label.as_str(),
                option.description.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            ("apple", "Apple", "Red fruit"),
            ("banana", "Banana", ""),
            ("cherry", "Cherry", ""),
        ]
    );
    assert_eq!(
        field.info.default_value,
        Some(FormValue::List(vec!["apple".to_string()]))
    );

    let accepted = crate::acp::elicitation::accept_content(
        &schema,
        &[answer(
            "fruit",
            FormValue::List(vec!["apple".into(), "cherry".into()]),
        )],
    )
    .expect("valid titled multiselect answer");
    assert_eq!(accepted.get("fruit"), Some(&json!(["apple", "cherry"])));

    let invalid = crate::acp::elicitation::accept_content(
        &schema,
        &[answer("fruit", FormValue::List(vec!["carrot".into()]))],
    )
    .expect_err("unknown choice rejected");
    assert!(invalid.contains("allowed values"), "{invalid}");

    let too_many = crate::acp::elicitation::accept_content(
        &schema,
        &[answer(
            "fruit",
            FormValue::List(vec!["apple".into(), "banana".into(), "cherry".into()]),
        )],
    )
    .expect_err("maxItems enforced");
    assert!(too_many.contains("at most 2"), "{too_many}");
}

#[test]
fn claude_multiselect_custom_companion_merges_and_routes_lists() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "question_0": {
                "type": "array",
                "title": "水果",
                "description": "请选择你喜欢的水果（可多选）：",
                "items": {
                    "anyOf": [
                        { "const": "苹果", "title": "苹果", "description": "选择苹果" },
                        { "const": "香蕉", "title": "香蕉" },
                        { "const": "樱桃", "title": "樱桃" }
                    ]
                }
            },
            "question_0_custom": {
                "type": "string",
                "title": "Other",
                "description": "Type your own answer to add to your selection above (optional)."
            }
        }
    }));
    assert_eq!(schema.fields.len(), 1, "question_0 and question_0_custom merge");
    let field = &schema.fields[0];
    assert_eq!(field.info.key, "question_0");
    assert_eq!(field.info.kind, FormFieldKind::Multiselect);
    assert_eq!(field.info.custom, Some(true));
    assert_eq!(
        field
            .info
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        vec!["苹果", "香蕉", "樱桃"]
    );

    let picked = crate::acp::elicitation::accept_content(
        &schema,
        &[answer(
            "question_0",
            FormValue::List(vec!["苹果".into(), "香蕉".into()]),
        )],
    )
    .expect("multi-select option answer");
    assert_eq!(picked.get("question_0"), Some(&json!(["苹果", "香蕉"])));
    assert!(!picked.contains_key("question_0_custom"), "{picked:?}");

    let mixed = crate::acp::elicitation::accept_content(
        &schema,
        &[answer(
            "question_0",
            FormValue::List(vec!["苹果".into(), "芒果".into()]),
        )],
    )
    .expect("multi-select option plus custom answer");
    assert_eq!(mixed.get("question_0"), Some(&json!(["苹果"])));
    assert_eq!(mixed.get("question_0_custom"), Some(&json!("芒果")));

    let custom_only = crate::acp::elicitation::accept_content(
        &schema,
        &[answer("question_0", FormValue::List(vec!["芒果".into()]))],
    )
    .expect("multi-select custom only answer");
    assert!(!custom_only.contains_key("question_0"), "{custom_only:?}");
    assert_eq!(custom_only.get("question_0_custom"), Some(&json!("芒果")));
}

#[test]
fn generic_option_schema_without_companion_disables_custom_and_rejects_non_options() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "choice": {
                "type": "string",
                "title": "选择",
                "oneOf": [{ "const": "A", "title": "A" }, { "const": "B", "title": "B" }]
            }
        }
    }));
    assert_eq!(schema.fields.len(), 1);
    assert_eq!(schema.fields[0].info.custom, Some(false));
    let rejected = crate::acp::elicitation::accept_content(&schema, &[text_answer("choice", "custom")])
        .expect_err("an option-only field rejects custom text");
    assert!(rejected.contains("allowed values"), "{rejected}");
    let accepted = crate::acp::elicitation::accept_content(&schema, &[text_answer("choice", "B")])
        .expect("option answer");
    assert_eq!(accepted.get("choice"), Some(&json!("B")));
}

#[test]
fn companion_custom_text_respects_merged_length_bounds() {
    let schema = decode_form_schema(json!({
        "type": "object",
        "properties": {
            "q0": { "type": "string", "title": "测试", "minLength": 2, "enum": ["A"] },
            "q0_custom": { "type": "string", "title": "测试 (other)", "maxLength": 4 }
        }
    }));
    let short = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "x")])
        .expect_err("below base min");
    assert!(short.contains("shorter"), "{short}");
    let long = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "abcde")])
        .expect_err("above companion max");
    assert!(long.contains("longer"), "{long}");
    let ok = crate::acp::elicitation::accept_content(&schema, &[text_answer("q0", "abc")])
        .expect("within merged bounds");
    assert_eq!(ok.get("q0_custom"), Some(&json!("abc")));
}
