//! ACP authentication card tests (ADR-0147, ticket #1598): agent-only methods,
//! failure/loopback fallback with retry, terminal instructions, originating
//! Chat routing and bounded click handling.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::time::Instant;

use serde_json::json;
use tokio::sync::Mutex;

use crate::backend::types::{AuthFallback, AuthMethod, AuthMethodKind, AuthRequest};
use crate::bridge::test_support::*;
use crate::config::{SessionEntry, ThreadKey};
use crate::feishu::card::MAX_CARD_JSON_CHARS;
use crate::feishu::card::session::card_components;

fn auth_request(session_id: &str) -> AuthRequest {
    AuthRequest {
        id: "acp-auth-1".into(),
        session_id: session_id.into(),
        directory: "/work".into(),
        origin_thread: None,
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

#[derive(Clone)]
struct AuthProbe {
    replies: Arc<Mutex<Vec<AuthReplyRecord>>>,
    failure: Arc<Mutex<Option<String>>>,
    fallback: Arc<Mutex<Option<AuthFallback>>>,
    hang_list: Arc<AtomicUsize>,
    fail_list: Arc<AtomicUsize>,
}

async fn app_with_auth(
    request: AuthRequest,
    configure: impl FnOnce(&mut MockBackend),
) -> (Arc<App>, Arc<RecordingPlatform>, AuthProbe, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.auth_requests.lock().await.push(request);
    configure(&mut backend);
    let probe = AuthProbe {
        replies: Arc::clone(&backend.auth_replies),
        failure: Arc::clone(&backend.auth_select_failure),
        fallback: Arc::clone(&backend.auth_select_fallback),
        hang_list: Arc::clone(&backend.hang_list_auth_requests),
        fail_list: Arc::clone(&backend.fail_list_auth_requests),
    };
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
    (app, platform, probe, dir)
}

async fn sweep_auth(app: &Arc<App>, seen: &mut std::collections::HashSet<String>) {
    app.auth.sweep(&app.flow_handles(), seen).await;
}

#[tokio::test]
async fn auth_card_lists_agent_methods_only_and_routes_to_originating_chat() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |_| {}).await;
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
    assert_eq!(value["directory"], json!("/work"));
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
        probe.replies.lock().await.as_slice(),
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
    assert!(
        !app.core
            .requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("acp-auth-1"),
        "success releases the answered claim"
    );
}

#[tokio::test]
async fn auth_failure_renders_reason_and_retry_resolves() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |backend| {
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
    *probe.failure.lock().await = None;
    let result = app
        .host_action_on_message(retry, &message_id)
        .await
        .expect("retry click");
    let done = result.card.expect("retry completion card");
    assert!(card_text(&done).contains("认证已完成"), "{}", card_text(&done));
    let replies = probe.replies.lock().await.clone();
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0].0, "select");
    assert_eq!(replies[1].0, "retry");
}

#[tokio::test]
async fn loopback_fallback_retry_never_reports_success_until_real_auth_succeeds() {
    let mut request = auth_request("ses_1");
    request.url = Some("http://localhost:1455/callback".into());
    request.fallback = Some(AuthFallback::Loopback);
    request.retryable = true;
    let (app, platform, probe, _dir) = app_with_auth(request, |backend| {
        *backend.auth_select_fallback.try_lock().expect("uncontended") = Some(AuthFallback::Loopback);
    })
    .await;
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
    let still_fallback = app
        .host_action_on_message(retry.clone(), &message_id)
        .await
        .expect("retry click")
        .card
        .expect("fallback card");
    assert!(
        !card_text(&still_fallback).contains("认证已完成"),
        "retry while still loopback must not report success: {}",
        card_text(&still_fallback)
    );
    assert!(card_text(&still_fallback).contains("本机回环地址"));
    assert_eq!(probe.replies.lock().await[0].0, "retry");
    *probe.fallback.lock().await = None;
    let done = app
        .host_action_on_message(retry, &message_id)
        .await
        .expect("retry after real auth")
        .card
        .expect("completion card");
    assert!(card_text(&done).contains("认证已完成"), "{}", card_text(&done));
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
    seed_entry(
        &app,
        SessionEntry::new(ThreadKey::new("chat_a".into(), "chat_a".into()), "ses_a", "/work"),
    )
    .await;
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
        "pending originating chat wins over an unrelated mapped chat in the same directory"
    );
}

#[tokio::test]
async fn directory_scoped_url_consent_card_also_prefers_the_pending_chat() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let question = crate::backend::types::QuestionRequest::directory_scoped(
        "que_dir_url",
        "请授权".into(),
        Vec::new(),
        Some("https://auth.example.test/connect".into()),
        None,
    );
    backend.questions.push(question);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        SessionEntry::new(ThreadKey::new("chat_a".into(), "chat_a".into()), "ses_a", "/work"),
    )
    .await;
    seed_pending(
        &app,
        crate::bridge::session::PendingEntry::new(
            ThreadKey::new("chat_pending".into(), "chat_pending".into()),
            "/work",
        ),
    )
    .await;
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    let target = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard { receive_id, .. } => Some(receive_id.clone()),
            _ => None,
        })
        .expect("directory-scoped consent card");
    assert_eq!(target, "chat_pending");
}

#[tokio::test]
async fn terminal_only_retry_while_unauthenticated_reposts_instructions_without_success() {
    let mut request = auth_request("ses_1");
    request.methods = vec![AuthMethod {
        id: "setup".into(),
        name: "主机登录".into(),
        description: Some("在主机运行 agent login".into()),
        kind: AuthMethodKind::Terminal,
    }];
    let (app, platform, probe, _dir) = app_with_auth(request, |_| {}).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let card = platform.sent_cards().await.into_iter().last().expect("auth card");
    let text = card_text(&card);
    assert!(text.contains("在主机运行 agent login"), "{text}");
    let buttons = card_buttons(&card);
    assert_eq!(buttons.len(), 1, "only retry, no terminal method button: {card}");
    assert_eq!(buttons[0]["value"]["reply"], json!("retry"));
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
        .host_action_on_message(buttons[0]["value"].clone(), &message_id)
        .await
        .expect("retry click");
    let toast = result.toast.clone().unwrap_or_default();
    assert!(toast.contains("确认登录状态"), "{toast}");
    let neutral = result.card.expect("neutral retry card");
    let neutral_text = card_text(&neutral);
    assert!(neutral_text.contains("正在确认登录状态"), "{neutral_text}");
    assert!(!neutral_text.contains("认证已完成"), "{neutral_text}");
    assert!(
        app.auth.sent_cards.lock().await.get("acp-auth-1").is_none(),
        "the old request surface is cleared while the pending operation re-checks auth"
    );
    assert_eq!(
        probe.replies.lock().await.as_slice(),
        &[("retry".to_string(), "acp-auth-1".to_string(), None)],
        "terminal-only retry never invokes authenticate/select"
    );
    let requests = app
        .flow_handles()
        .backend
        .list_auth_requests(Some("/work"))
        .await
        .expect("list auth requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].id, "acp-auth-1-next");
    assert!(
        requests[0]
            .methods
            .iter()
            .all(|m| m.kind == AuthMethodKind::Terminal)
    );

    sweep_auth(&app, &mut seen).await;
    let reposted = platform
        .sent_cards()
        .await
        .into_iter()
        .last()
        .expect("fresh terminal auth card");
    let reposted_text = card_text(&reposted);
    assert!(
        reposted_text.contains("在主机运行 agent login"),
        "{reposted_text}"
    );
    assert!(reposted_text.contains("🔄 重试"), "{reposted_text}");
    assert!(!reposted_text.contains("认证已完成"), "{reposted_text}");
    assert!(app.auth.sent_cards.lock().await.contains_key("acp-auth-1-next"));
}

#[tokio::test]
async fn terminal_only_retry_after_host_login_clears_surface_without_success_claim() {
    let mut request = auth_request("ses_1");
    request.methods = vec![AuthMethod {
        id: "setup".into(),
        name: "主机登录".into(),
        description: Some("在主机运行 agent login".into()),
        kind: AuthMethodKind::Terminal,
    }];
    let (app, platform, probe, _dir) = app_with_auth(request, |backend| {
        backend.terminal_auth_authenticated = true;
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
    let result = app
        .host_action_on_message(card_buttons(&card)[0]["value"].clone(), &message_id)
        .await
        .expect("retry click");
    let neutral = result.card.expect("neutral retry card");
    let text = card_text(&neutral);
    assert!(text.contains("正在确认登录状态"), "{text}");
    assert!(!text.contains("认证已完成"), "{text}");
    assert!(
        app.flow_handles()
            .backend
            .list_auth_requests(Some("/work"))
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        app.auth.sent_cards.lock().await.is_empty(),
        "the old request surface is cleared after resuming the pending operation"
    );
    let sent_before = platform.sent_cards().await.len();
    sweep_auth(&app, &mut seen).await;
    assert_eq!(
        platform.sent_cards().await.len(),
        sent_before,
        "a successful host login resumes without posting a fresh auth card"
    );
    assert_eq!(
        probe.replies.lock().await.as_slice(),
        &[("retry".to_string(), "acp-auth-1".to_string(), None)],
        "terminal-only retry never invokes authenticate/select"
    );
}

#[tokio::test]
async fn unmapped_directory_scoped_auth_card_buttons_work() {
    let mut request = auth_request("");
    request.id = "acp-auth-unmapped".into();
    request.directory = "/fresh/work".into();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    backend.auth_requests.lock().await.push(request);
    let replies = Arc::clone(&backend.auth_replies);
    let (app, platform) = build_app(cfg, backend).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let (receive_id_type, receive_id, card) = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard {
                receive_id_type,
                receive_id,
                card,
            } => Some((receive_id_type.clone(), receive_id.clone(), card.clone())),
            _ => None,
        })
        .expect("unmapped directory auth card");
    assert_eq!(
        (receive_id_type, receive_id),
        ("open_id".to_string(), TEST_HOST.to_string())
    );
    let button = card_buttons(&card)[0]["value"].clone();
    assert_eq!(button["directory"], json!("/fresh/work"));
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get("acp-auth-unmapped")
        .expect("standalone auth record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(button, &message_id)
        .await
        .expect("unmapped click");
    assert!(card_text(&result.card.expect("completion card")).contains("认证已完成"));
    assert_eq!(replies.lock().await[0].2.as_deref(), Some("login"));
}

#[tokio::test]
async fn auth_backend_failure_renders_failure_card_and_allows_retry() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |backend| {
        backend.fail_auth_reply_count.store(1, Ordering::SeqCst);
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
    let failed_result = app
        .host_action_on_message(select, &message_id)
        .await
        .expect("select click");
    let failed = failed_result.card.expect("failure card");
    let failed_text = card_text(&failed);
    assert!(
        failed_text.contains("simulated auth failure"),
        "concrete backend failure reason is shown: {failed_text}"
    );
    assert!(
        failed_text.contains("🔄 重试"),
        "failure card keeps retry: {failed_text}"
    );
    assert!(
        !app.core
            .requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("acp-auth-1"),
        "a failed reply releases the answered claim for retry"
    );
    let retry = card_buttons(&failed)
        .into_iter()
        .find(|button| button["value"]["reply"] == json!("retry"))
        .expect("retry button from the failure card")["value"]
        .clone();
    let done = app
        .host_action_on_message(retry, &message_id)
        .await
        .expect("retry click")
        .card
        .expect("completion card");
    assert!(card_text(&done).contains("认证已完成"));
    assert_eq!(probe.replies.lock().await.len(), 2);
}

#[tokio::test]
async fn auth_already_handled_click_renders_neutral_card_and_clears_surface() {
    let (app, platform, _probe, _dir) = app_with_auth(auth_request("ses_1"), |backend| {
        backend.auth_reply_not_found = true;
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
    let result = app
        .host_action_on_message(card_buttons(&card)[0]["value"].clone(), &message_id)
        .await
        .expect("click");
    let neutral = result.card.expect("neutral card");
    assert!(
        card_text(&neutral).contains("已在其他端处理"),
        "{}",
        card_text(&neutral)
    );
    assert!(app.auth.sent_cards.lock().await.get("acp-auth-1").is_none());
}

#[tokio::test]
async fn stale_or_terminal_method_click_is_refused_without_backend_call() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |_| {}).await;
    let mut seen = std::collections::HashSet::new();
    sweep_auth(&app, &mut seen).await;
    let _card = platform.sent_cards().await.into_iter().last().expect("auth card");
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get("acp-auth-1")
        .expect("standalone auth record")
        .message_id
        .clone();
    let terminal = json!({
        "action": "auth",
        "reply": "select",
        "request_id": "acp-auth-1",
        "session_id": "ses_1",
        "directory": "/work",
        "method_index": 1,
    });
    let refused = app
        .host_action_on_message(terminal, &message_id)
        .await
        .expect("terminal click")
        .card
        .expect("refusal card");
    assert!(
        card_text(&refused).contains("仅可在主机完成"),
        "{}",
        card_text(&refused)
    );
    let stale = json!({
        "action": "auth",
        "reply": "select",
        "request_id": "acp-auth-1",
        "session_id": "ses_1",
        "directory": "/work",
        "method_index": 99,
    });
    let refused = app
        .host_action_on_message(stale, &message_id)
        .await
        .expect("stale click")
        .card
        .expect("stale card");
    assert!(card_text(&refused).contains("已过期"), "{}", card_text(&refused));
    assert!(
        probe.replies.lock().await.is_empty(),
        "no backend call on refused clicks"
    );
    assert!(
        !app.core
            .requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("acp-auth-1"),
        "refused clicks leave the request answerable"
    );
}

#[tokio::test]
async fn slow_auth_reply_returns_progress_then_patches_clicked_card() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |backend| {
        backend.auth_reply_delay_ms.store(150, Ordering::SeqCst);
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
    let mut value = card_buttons(&card)[0]["value"].clone();
    value["open_message_id"] = json!(message_id);
    let result = app
        .auth
        .handle_auth_action(
            &app.flow_handles(),
            &value,
            Instant::now() + Duration::from_millis(30),
        )
        .await
        .expect("progress result");
    let progress = result.card.expect("progress card");
    assert!(
        card_header(&progress).contains("正在认证"),
        "{}",
        card_header(&progress)
    );
    wait_for("late auth completion patch", || async {
        let calls = platform.calls.lock().await;
        calls
            .iter()
            .any(|call| {
                matches!(
                    call,
                    PlatformCall::UpdateMessage { message_id: id, card }
                        if id == &message_id && card_text(card).contains("认证已完成")
                )
            })
            .then_some(())
    })
    .await;
    assert!(app.auth.sent_cards.lock().await.get("acp-auth-1").is_none());
    assert_eq!(probe.replies.lock().await.len(), 1);
}

#[tokio::test]
async fn hung_auth_snapshot_read_is_bounded_and_does_not_mark_answered() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |_| {}).await;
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
    let mut value = card_buttons(&card)[0]["value"].clone();
    value["open_message_id"] = json!(message_id);
    probe.hang_list.store(1, Ordering::SeqCst);
    let started = Instant::now();
    let result = app
        .auth
        .handle_auth_action(
            &app.flow_handles(),
            &value,
            Instant::now() + Duration::from_millis(40),
        )
        .await
        .expect("bounded result");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "callback must stay bounded"
    );
    assert!(
        result.card.is_none(),
        "snapshot timeout preserves the original clickable auth card"
    );
    assert!(
        result.toast.unwrap_or_default().contains("正在读取认证信息"),
        "the toast explains the bounded read"
    );
    let original_buttons = card_buttons(&card);
    assert_eq!(
        original_buttons.len(),
        1,
        "the original card still carries its control"
    );
    assert_eq!(original_buttons[0]["value"]["reply"], json!("select"));
    assert!(
        app.auth.sent_cards.lock().await.contains_key("acp-auth-1"),
        "the standalone surface remains tracked"
    );
    assert!(
        !app.core
            .requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("acp-auth-1"),
        "a hung snapshot read must not mark the request answered"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    let retry = app
        .host_action_on_message(value, &message_id)
        .await
        .expect("second click")
        .card
        .expect("completion card");
    assert!(card_text(&retry).contains("认证已完成"), "{}", card_text(&retry));
    assert_eq!(probe.replies.lock().await.len(), 1);
}

#[tokio::test]
async fn transient_auth_list_error_preserves_card_and_retry_works() {
    let (app, platform, probe, _dir) = app_with_auth(auth_request("ses_1"), |_| {}).await;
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
    let button = card_buttons(&card)[0]["value"].clone();
    probe.fail_list.store(1, Ordering::SeqCst);
    let failed = app
        .host_action_on_message(button.clone(), &message_id)
        .await
        .expect("click during list failure");
    assert!(
        failed.card.is_none(),
        "a transient read error keeps the original clickable card"
    );
    assert!(
        failed.toast.unwrap_or_default().contains("读取认证信息失败"),
        "the toast reports the read failure"
    );
    assert!(
        app.auth.sent_cards.lock().await.contains_key("acp-auth-1"),
        "a read failure must not drop the surface as already handled"
    );
    assert!(
        !app.core
            .requests_handle()
            .answered_requests
            .lock()
            .await
            .contains("acp-auth-1"),
        "a read failure must not mark the request answered"
    );
    let done = app
        .host_action_on_message(button, &message_id)
        .await
        .expect("retry after read failure")
        .card
        .expect("completion card");
    assert!(card_text(&done).contains("认证已完成"));
    assert_eq!(probe.replies.lock().await.len(), 1);
}

#[tokio::test]
async fn large_auth_content_is_capped_under_card_limits() {
    let mut request = auth_request("ses_1");
    request.agent = "Agent ".repeat(100);
    request.instructions = Some("说明".repeat(2_000));
    request.url = Some(format!("https://auth.example.test/{}", "a".repeat(8_000)));
    request.failure = Some("失败".repeat(2_000));
    request.fallback = Some(AuthFallback::Loopback);
    request.retryable = true;
    request.methods = (0..100)
        .map(|index| AuthMethod {
            id: format!("agent-{index}"),
            name: format!("Agent 登录方式 {index} {}", "名".repeat(80)),
            description: Some("描述".repeat(200)),
            kind: AuthMethodKind::Agent,
        })
        .chain((0..50).map(|index| AuthMethod {
            id: format!("terminal-{index}"),
            name: format!("终端方式 {index}"),
            description: Some("说明".repeat(200)),
            kind: AuthMethodKind::Terminal,
        }))
        .collect();
    let card = crate::feishu::card::auth::build_auth_card(&request, "/work");
    let serialized = serde_json::to_string(&card).expect("card json");
    assert!(
        serialized.len() <= MAX_CARD_JSON_CHARS,
        "auth card is {} bytes",
        serialized.len()
    );
    assert!(
        card_components(&card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "auth card has {} components",
        card_components(&card)
    );
    let text = card_text(&card);
    assert!(text.contains("卡片仅显示前"), "{text}");
    assert!(text.contains("已省略") || text.contains("已截断显示"), "{text}");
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
async fn fresh_chat_creation_is_ephemeral_and_second_message_is_busy() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let mut backend = MockBackend::new(realistic_parts());
    let gate = backend.hold_create_session();
    let entered = backend.create_session_gate_entered.clone();
    backend
        .questions
        .push(crate::backend::types::QuestionRequest::directory_scoped(
            "que_fresh_consent",
            "请授权".into(),
            Vec::new(),
            Some("https://auth.example.test/connect".into()),
            None,
        ));
    let (app, platform) = build_app(cfg, backend).await;
    let key = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = app.default_session_directory();
    seed_entry(
        &app,
        SessionEntry::new(
            ThreadKey::new("chat_old".into(), "chat_old".into()),
            "ses_old",
            directory.clone(),
        ),
    )
    .await;
    let first = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_fresh_first".into(),
                "chat_fresh".into(),
                "p2p".into(),
                None,
                "第一条".into(),
                None,
            ))
            .await;
        })
    };
    wait_for("fresh creation enters create_session", || async {
        (entered.load(Ordering::SeqCst) >= 1).then_some(())
    })
    .await;
    {
        let store = app.sessions.lock().await;
        assert!(
            store.pending_for(&key).is_none(),
            "a fresh creation waiting on auth is not a durable Pending Session"
        );
        assert!(
            store.pending_directories().contains(&directory),
            "the fresh origin directory is polled for directory-scoped auth/consent"
        );
        assert_eq!(
            store.newest_thread_for_directory(&directory),
            Some(key.clone()),
            "the transient fresh origin routes directory cards to this Chat"
        );
    }
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    let consent_targets: Vec<String> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { receive_id, .. } => Some(receive_id.clone()),
            _ => None,
        })
        .collect();
    assert!(
        consent_targets.iter().any(|target| target == "chat_fresh"),
        "the transient fresh origin routes a directory-scoped consent card to the originating Chat: {consent_targets:?}"
    );
    assert!(
        !consent_targets.iter().any(|target| target == "chat_old"),
        "a mapped Chat in the same directory must not steal the fresh creation's consent card: {consent_targets:?}"
    );
    let reloaded =
        crate::bridge::session::SessionStore::for_client(sessions_path, crate::config::DEFAULT_CLIENT_ID)
            .expect("reload sessions");
    assert!(
        reloaded.pending_for(&key).is_none(),
        "a crash during the auth wait leaves no durable pending"
    );
    app.handle_message(incoming(
        "msg_fresh_second".into(),
        "chat_fresh".into(),
        "p2p".into(),
        None,
        "第二条".into(),
        None,
    ))
    .await;
    assert_eq!(
        entered.load(Ordering::SeqCst),
        1,
        "the second message must not start a concurrent session/new"
    );
    let texts: Vec<String> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|text| text.contains("正在创建中")),
        "the second message is told the creation is in flight: {texts:?}"
    );
    gate.add_permits(1);
    wait_for("fresh session mapped", || async {
        app.sessions.lock().await.get_active(&key).is_some().then_some(())
    })
    .await;
    first.await.expect("first message task");
    {
        let store = app.sessions.lock().await;
        assert!(store.pending_for(&key).is_none(), "no residual pending");
        assert!(
            !store.pending_directories().contains(&directory),
            "the transient fresh origin is cleaned after activation"
        );
    }
}

#[tokio::test]
async fn fresh_chat_activation_failure_releases_claim_and_allows_retry() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let backend = MockBackend::new(realistic_parts());
    let (app, _platform) = build_app(cfg, backend).await;
    let key = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = app.default_session_directory();
    app.sessions.lock().await.fail_writes_after(0);
    app.handle_message(incoming(
        "msg_fresh_fail".into(),
        "chat_fresh".into(),
        "p2p".into(),
        None,
        "第一条".into(),
        None,
    ))
    .await;
    {
        let store = app.sessions.lock().await;
        assert!(
            store.pending_for(&key).is_none(),
            "no pending after activation failure"
        );
        assert!(
            store.get_active(&key).is_none(),
            "no mapping after activation failure"
        );
        assert!(
            !store.pending_directories().contains(&directory),
            "the transient fresh origin is cleaned after activation failure"
        );
        assert_eq!(
            store.newest_thread_for_directory(&directory),
            None,
            "no stale origin remains after activation failure"
        );
    }
    app.handle_message(incoming(
        "msg_fresh_retry".into(),
        "chat_fresh".into(),
        "p2p".into(),
        None,
        "重试".into(),
        None,
    ))
    .await;
    wait_for("retry creates and maps the session", || async {
        app.sessions.lock().await.get_active(&key).is_some().then_some(())
    })
    .await;
    let store = app.sessions.lock().await;
    assert!(store.pending_for(&key).is_none());
    assert!(!store.pending_directories().contains(&directory));
}

#[tokio::test]
async fn replacement_pending_survives_fresh_creation_and_cleans_transient_origin() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let backend = MockBackend::new(realistic_parts());
    let session_id = backend.session_id.clone();
    let gate = backend.hold_create_session();
    let entered = backend.create_session_gate_entered.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = app.default_session_directory();
    let first = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_fresh_first".into(),
                "chat_fresh".into(),
                "p2p".into(),
                None,
                "第一条".into(),
                None,
            ))
            .await;
        })
    };
    wait_for("fresh creation enters create_session", || async {
        (entered.load(Ordering::SeqCst) >= 1).then_some(())
    })
    .await;
    let replacement_directory = fixture_dir("work/replacement");
    let replacement = crate::bridge::session::PendingEntry::new(key.clone(), replacement_directory.clone());
    app.sessions
        .lock()
        .await
        .set_pending(replacement)
        .expect("replacement pending declared");
    gate.add_permits(1);
    wait_for("fresh session mapped beside replacement", || async {
        app.sessions
            .lock()
            .await
            .thread_for_session(&session_id)
            .is_some()
            .then_some(())
    })
    .await;
    first.await.expect("first message task");
    let store = app.sessions.lock().await;
    let pending = store
        .pending_for(&key)
        .expect("the replacement pending must survive the older fresh creation");
    assert_eq!(pending.directory, replacement_directory);
    assert!(
        !store.pending_directories().contains(&directory),
        "the transient origin of the completed fresh creation is removed"
    );
}

#[tokio::test]
async fn fresh_creation_collects_displaced_waiting_card_and_releases_mirror() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let backend = MockBackend::new(realistic_parts());
    let release_calls = Arc::clone(&backend.release_calls);
    let fresh_id = backend.session_id.clone();
    let (app, platform) = build_app(cfg, backend).await;
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let directory = fixture_dir("work/fresh-collect");
    seed_entry(
        &app,
        SessionEntry::new(key.clone(), "ses_older", directory.clone()),
    )
    .await;
    seed_entry(
        &app,
        SessionEntry::new(key.clone(), "ses_displaced", directory.clone()),
    )
    .await;
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_displaced", Some("om_displaced")).await;
    Turn::set_card_state(&cards, "ses_displaced", crate::feishu::card::CardState::Waiting).await;

    let created = app
        .flow_handles()
        .create_fresh_session(&key, directory, None, None)
        .await
        .expect("fresh session created");
    assert_eq!(created, fresh_id);
    assert_eq!(
        Turn::card_state(&cards, "ses_displaced").await,
        Some(crate::feishu::card::CardState::SwitchedAway),
        "the displaced Session's waiting card is collected"
    );
    let patched = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_displaced" => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("the displaced card is patched");
    assert!(
        card_header(&patched).contains("已切换会话"),
        "{}",
        card_header(&patched)
    );
    assert!(
        release_calls.lock().await.iter().any(|id| id == "ses_displaced"),
        "the displaced Session's mirror is released: {:?}",
        release_calls.lock().await
    );
    let store = app.sessions.lock().await;
    assert_eq!(
        store.get_active(&key).map(|entry| entry.session_id.as_str()),
        Some(fresh_id.as_str())
    );
    assert!(store.pending_for(&key).is_none());
}

#[tokio::test]
async fn cancelled_fresh_creation_releases_claim_and_origin() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let gate = backend.hold_create_session();
    let entered = backend.create_session_gate_entered.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    let key = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = app.default_session_directory();
    let task = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_fresh_cancel".into(),
                "chat_fresh".into(),
                "p2p".into(),
                None,
                "第一条".into(),
                None,
            ))
            .await;
        })
    };
    wait_for("fresh creation enters create_session", || async {
        (entered.load(Ordering::SeqCst) >= 1).then_some(())
    })
    .await;
    task.abort();
    let _ = task.await;
    wait_for(
        "fresh creation claim and origin released on cancellation",
        || async {
            let store = app.sessions.lock().await;
            (!store.pending_directories().contains(&directory)
                && store.newest_thread_for_directory(&directory).is_none())
            .then_some(())
        },
    )
    .await;
    gate.add_permits(1);
    app.handle_message(incoming(
        "msg_fresh_after_cancel".into(),
        "chat_fresh".into(),
        "p2p".into(),
        None,
        "重试".into(),
        None,
    ))
    .await;
    wait_for("fresh creation succeeds after cancellation", || async {
        app.sessions.lock().await.get_active(&key).is_some().then_some(())
    })
    .await;
}

#[test]
fn clear_pendings_and_gone_records_clear_fresh_creation_claim_and_origin() {
    use crate::bridge::session::{PendingEntry, SessionStore};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.json");
    let mut store = SessionStore::for_client(path, crate::config::DEFAULT_CLIENT_ID).unwrap();
    let key = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = "/work/fresh-switch";
    assert!(store.begin_fresh_creation(&key, directory).is_some());
    assert!(store.pending_directories().contains(&directory.to_string()));
    assert_eq!(store.clear_pendings().unwrap(), 0);
    assert!(!store.pending_directories().contains(&directory.to_string()));
    assert_eq!(store.newest_thread_for_directory(directory), None);
    assert!(
        store.begin_fresh_creation(&key, directory).is_some(),
        "clear_pendings releases the in-flight fresh creation claim"
    );

    let gone_dir = "/gone/fresh";
    let gone_key = ThreadKey::new("chat_gone".into(), "chat_gone".into());
    let pending_key = ThreadKey::new("chat_pending".into(), "chat_pending".into());
    assert!(store.begin_fresh_creation(&gone_key, gone_dir).is_some());
    store
        .set_pending(PendingEntry::new(pending_key.clone(), gone_dir.to_string()))
        .unwrap();
    let gone: std::collections::BTreeSet<String> = std::iter::once(gone_dir.to_string()).collect();
    let records = store.gone_records(&gone);
    assert!(!records.is_empty());
    store.remove_gone_records(&gone, &records).unwrap();
    assert!(!store.pending_directories().contains(&gone_dir.to_string()));
    assert_eq!(store.newest_thread_for_directory(gone_dir), None);
    assert!(
        store.begin_fresh_creation(&gone_key, gone_dir).is_some(),
        "gone-directory cleanup releases the fresh creation claim"
    );
}
