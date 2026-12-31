//! ACP authentication card tests (ADR-0147, ticket #1598): agent-only methods,
//! failure/loopback fallback with retry, terminal instructions and originating
//! Chat routing.

use std::sync::Arc;

use serde_json::json;

use crate::backend::types::{AuthFallback, AuthMethod, AuthMethodKind, AuthRequest};
use crate::bridge::test_support::*;
use crate::config::{SessionEntry, ThreadKey};

fn auth_request(session_id: &str) -> AuthRequest {
    AuthRequest {
        id: "acp-auth-1".into(),
        session_id: session_id.into(),
        agent: "Fake Agent 1.2.3".into(),
        methods: vec![
            AuthMethod {
                id: "login".into(),
                name: "浏览器登录".into(),
                description: Some("打开授权链接".into()),
                kind: AuthMethodKind::Agent,
            },
            AuthMethod {
                id: "setup".into(),
                name: "主机登录".into(),
                description: Some("在主机运行 agent login".into()),
                kind: AuthMethodKind::Terminal,
            },
        ],
        url: None,
        instructions: None,
        failure: None,
        fallback: None,
        retryable: false,
    }
}

async fn app_with_auth(
    request: AuthRequest,
    configure: impl FnOnce(&mut MockBackend),
) -> (Arc<App>, Arc<RecordingPlatform>, MockBackend, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.auth_requests.lock().await.push(request);
    configure(&mut backend);
    let auth_replies = Arc::clone(&backend.auth_replies);
    let failure = Arc::clone(&backend.auth_select_failure);
    let fallback = Arc::clone(&backend.auth_select_fallback);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        SessionEntry::new(
            ThreadKey::new("chat_orig".into(), "chat_orig".into()),
            "ses_1",
            "/work",
        ),
    )
    .await;
    // Keep the scripted knobs reachable after build_app consumed the backend.
    let mut backend = MockBackend::new(realistic_parts());
    backend.auth_replies = auth_replies;
    backend.auth_select_failure = failure;
    backend.auth_select_fallback = fallback;
    (app, platform, backend, dir)
}

async fn sweep_auth(app: &Arc<App>, seen: &mut std::collections::HashSet<String>) {
    app.auth.sweep(&app.flow_handles(), seen).await;
}

#[tokio::test]
async fn auth_card_lists_agent_methods_only_and_routes_to_originating_chat() {
    let (app, platform, backend, _dir) = app_with_auth(auth_request("ses_1"), |_| {}).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;

    let sends: Vec<_> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { receive_id, card, .. } => Some((receive_id.clone(), card.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(sends.len(), 1, "one auth card");
    assert_eq!(sends[0].0, "chat_orig", "routed to the originating Chat");
    let card = &sends[0].1;
    let text = card_text(card);
    assert!(text.contains("Fake Agent 1.2.3"), "{text}");
    assert!(text.contains("浏览器登录"), "{text}");
    assert!(text.contains("主机登录"), "{text}");
    assert!(text.contains("不能在卡片中交互"), "{text}");
    assert!(!text.contains("退出登录"), "no logout surface: {text}");
    let buttons = card_buttons(card);
    assert_eq!(buttons.len(), 1, "only the agent method has a button: {card}");
    let value = buttons[0]["value"].clone();
    assert_eq!(value["action"], json!("auth"));
    assert_eq!(value["reply"], json!("select"));
    assert_eq!(value["method_index"], json!(0));
    assert!(!value.to_string().contains("setup"), "{value}");

    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get("acp-auth-1")
        .expect("standalone auth record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(value, &message_id)
        .await
        .expect("auth click");
    let ack = result.card.expect("completion card");
    assert!(card_text(&ack).contains("认证已完成"), "{}", card_text(&ack));
    assert_eq!(
        backend.auth_replies.lock().await.as_slice(),
        &[(
            "select".to_string(),
            "acp-auth-1".to_string(),
            Some("login".to_string())
        )]
    );
    assert!(
        app.auth.sent_cards.lock().await.get("acp-auth-1").is_none(),
        "success clears the standalone record"
    );
}

#[tokio::test]
async fn auth_failure_renders_reason_and_retry_resolves() {
    let (app, platform, backend, _dir) = app_with_auth(auth_request("ses_1"), |backend| {
        *backend.auth_select_failure.try_lock().expect("uncontended") = Some("bad credentials".into());
    })
    .await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let card = platform.sent_cards().await.into_iter().last().expect("auth card");
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get("acp-auth-1")
        .expect("standalone auth record")
        .message_id
        .clone();
    let select = card_buttons(&card)[0]["value"].clone();
    let result = app
        .host_action_on_message(select, &message_id)
        .await
        .expect("select click");
    let failed = result.card.expect("failure card");
    let text = card_text(&failed);
    assert!(text.contains("bad credentials"), "failure reason missing: {text}");
    assert!(text.contains("🔄 重试"), "retry control missing: {text}");
    assert!(!text.contains("认证已完成"), "{text}");
    let retry = card_buttons(&failed)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("retry"))
        .expect("retry button")["value"]
        .clone();
    *backend.auth_select_failure.lock().await = None;
    let result = app
        .host_action_on_message(retry, &message_id)
        .await
        .expect("retry click");
    let done = result.card.expect("retry completion card");
    assert!(card_text(&done).contains("认证已完成"), "{}", card_text(&done));
    let replies = backend.auth_replies.lock().await.clone();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0].0, "select");
    assert_eq!(replies[1].0, "retry");
}

#[tokio::test]
async fn loopback_fallback_shows_host_guidance_retry_and_never_success() {
    let mut request = auth_request("ses_1");
    request.url = Some("http://localhost:1455/callback".into());
    request.fallback = Some(AuthFallback::Loopback);
    request.retryable = true;
    let (app, platform, backend, _dir) = app_with_auth(request, |_| {}).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let card = platform.sent_cards().await.into_iter().last().expect("auth card");
    let text = card_text(&card);
    assert!(text.contains("本机回环地址"), "{text}");
    assert!(text.contains("不会代理或隧道"), "{text}");
    assert!(text.contains("🔄 重试"), "{text}");
    assert!(!text.contains("认证已完成"), "{text}");
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get("acp-auth-1")
        .expect("standalone auth record")
        .message_id
        .clone();
    let retry = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("retry"))
        .expect("retry button")["value"]
        .clone();
    let result = app
        .host_action_on_message(retry, &message_id)
        .await
        .expect("retry click");
    assert!(
        card_text(&result.card.expect("completion card")).contains("认证已完成"),
        "retry after host login completes the pending operation"
    );
    assert_eq!(backend.auth_replies.lock().await[0].0, "retry");
}

#[tokio::test]
async fn directory_scoped_auth_card_routes_to_the_pending_chat() {
    let mut request = auth_request("");
    request.id = "acp-auth-new".into();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    backend.auth_requests.lock().await.push(request);
    let (app, platform) = build_app(cfg, backend).await;
    seed_pending(
        &app,
        crate::bridge::session::PendingEntry::new(
            ThreadKey::new("chat_pending".into(), "chat_pending".into()),
            "/work",
        ),
    )
    .await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let target = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard { receive_id, .. } => Some(receive_id.clone()),
            _ => None,
        })
        .expect("directory-scoped auth card");
    assert_eq!(
        target, "chat_pending",
        "session/new auth routes to its originating Chat"
    );
}

#[tokio::test]
async fn terminal_only_auth_card_offers_instructions_and_retry_without_agent_buttons() {
    let mut request = auth_request("ses_1");
    request.methods = vec![AuthMethod {
        id: "setup".into(),
        name: "主机登录".into(),
        description: Some("在主机运行 agent login".into()),
        kind: AuthMethodKind::Terminal,
    }];
    let (app, platform, _backend, _dir) = app_with_auth(request, |_| {}).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let card = platform.sent_cards().await.into_iter().last().expect("auth card");
    let text = card_text(&card);
    assert!(text.contains("在主机运行 agent login"), "{text}");
    let buttons = card_buttons(&card);
    assert_eq!(buttons.len(), 1, "only retry, no terminal method button: {card}");
    assert_eq!(buttons[0]["value"]["reply"], json!("retry"));
}

#[test]
fn auth_card_timeout_fallback_shows_host_guidance_retry_and_never_success() {
    let mut request = auth_request("ses_1");
    request.fallback = Some(AuthFallback::Timeout);
    request.retryable = true;
    let card = crate::feishu::card::auth::build_auth_card(&request, "/work");
    let text = card_text(&card);
    assert!(text.contains("认证超时"), "{text}");
    assert!(text.contains("运行 cola 的主机"), "{text}");
    assert!(text.contains("🔄 重试"), "{text}");
    assert!(!text.contains("认证已完成"), "{text}");
}

#[test]
fn auth_card_url_and_instructions_render_on_the_auth_card() {
    let mut request = auth_request("ses_1");
    request.url = Some("https://auth.example.test:8443/connect".into());
    request.instructions = Some("请授权仓库访问".into());
    let card = crate::feishu::card::auth::build_auth_card(&request, "/work");
    let text = card_text(&card);
    assert!(text.contains("请授权仓库访问"), "{text}");
    assert!(text.contains("https://auth.example.test:8443/connect"), "{text}");
}

#[tokio::test]
async fn unmapped_directory_scoped_auth_card_falls_back_to_host_main_conversation() {
    let mut request = auth_request("");
    request.id = "acp-auth-unmapped".into();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    backend.auth_requests.lock().await.push(request);
    let (app, platform) = build_app(cfg, backend).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let send = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard {
                receive_id_type,
                receive_id,
                ..
            } => Some((receive_id_type.clone(), receive_id.clone())),
            _ => None,
        })
        .expect("unmapped directory auth card");
    assert_eq!(send, ("open_id".to_string(), TEST_HOST.to_string()));
}
