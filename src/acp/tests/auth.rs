//! ACP authentication wire and bridge/card tests (ADR-0147, ticket #1598).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::acp::client::{AcpClient, AcpTimeouts};
use crate::backend::types::{
    AuthFallback, AuthMethodKind, AuthRetryOutcome, CreateSessionInput, Location, SessionStatus,
};
use crate::backend::{Backend, ServerLifecycle};
use crate::bridge::handler::App;
use crate::bridge::test_support::{
    HostCardAction, PlatformCall, RecordingPlatform, card_buttons, card_text, incoming, seed_entry,
    seed_pending, test_config, wait_for,
};
use crate::config::{SessionEntry, ThreadKey};
use crate::state::StateLayout;

use super::agent::{FakeAcpAgent, config_with_args};
use super::wait_until;

fn session_input(directory: &str) -> CreateSessionInput {
    CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: Some(Location {
            directory: directory.to_string(),
        }),
        origin: crate::config::ThreadOrigin::Unknown,
        origin_thread: None,
    }
}

fn auth_method(id: &str, name: &str) -> String {
    json!({"id": id, "name": name}).to_string()
}

fn terminal_auth_method(id: &str, name: &str) -> String {
    json!({"type": "terminal", "id": id, "name": name, "description": "在主机运行 agent login"}).to_string()
}

fn script_args(requests: &[(&str, serde_json::Value)]) -> Vec<String> {
    let mut args = Vec::new();
    for (method, params) in requests {
        args.push("--client-request".to_string());
        args.push(json!({ "method": method, "params": params }).to_string());
    }
    args
}

async fn wait_auth(
    client: &AcpClient,
    directory: &str,
    count: usize,
) -> Vec<crate::backend::types::AuthRequest> {
    wait_until("pending ACP auth requests", || async {
        let requests = client
            .list_auth_requests(Some(directory))
            .await
            .expect("list auth requests");
        (requests.len() == count).then_some(requests)
    })
    .await
}

fn request_count(fake: &FakeAcpAgent, method: &str) -> usize {
    fake.requests()
        .into_iter()
        .filter(|(seen, _)| seen == method)
        .count()
}

fn authenticate_request_id(fake: &FakeAcpAgent) -> String {
    let (_, request) = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "authenticate")
        .expect("authenticate request in trace");
    request["id"].to_string()
}

#[tokio::test]
async fn auth_required_on_session_new_lists_methods_and_retries_after_authenticate() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-method".to_string(),
        terminal_auth_method("setup", "主机登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });

    let pending = wait_auth(&client, &project_text, 1).await;
    let request = &pending[0];
    assert!(
        request.session_id.is_empty(),
        "session/new auth has no session yet"
    );
    assert_eq!(request.methods.len(), 2);
    assert_eq!(request.methods[0].kind, AuthMethodKind::Agent);
    assert_eq!(request.methods[1].kind, AuthMethodKind::Terminal);

    // A terminal method is refused before any wire call.
    let terminal = client
        .select_auth_method("", &request.id, "setup", Some(&project_text))
        .await
        .expect_err("terminal auth method must never be invoked");
    assert!(terminal.to_string().contains("terminal"), "{terminal}");
    assert_eq!(request_count(&fake, "authenticate"), 0);

    client
        .select_auth_method("", &request.id, "login", Some(&project_text))
        .await
        .expect("agent method resolves")
        .expect_none("success resolves the auth surface");
    let session = create.await.expect("create task").expect("session/new retried");
    assert!(!session.id.is_empty());
    let authenticate = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "authenticate")
        .expect("authenticate called")
        .1;
    assert_eq!(authenticate["params"]["methodId"], json!("login"));
    assert_eq!(request_count(&fake, "session/new"), 2);
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty(),
        "resolved auth surface leaves the list"
    );
}

trait OptionExt {
    fn expect_none(self, message: &str);
}

impl OptionExt for Option<crate::backend::types::AuthRequest> {
    fn expect_none(self, message: &str) {
        assert!(self.is_none(), "{message}: {self:?}");
    }
}

#[tokio::test]
async fn auth_required_on_prompt_continues_the_turn_after_authenticate() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/prompt".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--prompt-update".to_string(),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "已认证回答"}})
            .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    client
        .prompt(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_auth_prompt"),
        )
        .await
        .expect("prompt accepted");

    let pending = wait_auth(&client, &project_text, 1).await;
    let request = &pending[0];
    assert_eq!(request.session_id, session);
    client
        .select_auth_method(&session, &request.id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
    wait_until("prompt retried and completed", || async {
        let status = client.session_status(&session, None).await.ok()??;
        if status != SessionStatus::Idle {
            return None;
        }
        let transcript = client.transcript(&session).await.ok()?;
        transcript
            .messages
            .iter()
            .any(|message| message.text().contains("已认证回答"))
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/prompt"), 2);
    assert_eq!(request_count(&fake, "authenticate"), 1);
}

#[tokio::test]
async fn unauthenticated_auth_status_raises_auth_card_and_continues() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-status-state".to_string(),
        "unauthenticated".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(request_count(&fake, "auth/status"), 1);
    client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
    create.await.expect("create task").expect("session created");
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert_eq!(request_count(&fake, "session/new"), 1);
}

#[tokio::test]
async fn authenticate_failure_renders_reason_and_retry_succeeds() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--fail-method".to_string(),
        "authenticate".to_string(),
        "--fail-method-times".to_string(),
        "1".to_string(),
        "--fail-message".to_string(),
        "bad credentials".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate attempt")
        .expect("failure keeps the auth surface");
    assert_eq!(updated.failure.as_deref(), Some("bad credentials"));
    assert!(updated.retryable);
    assert!(updated.fallback.is_none());
    assert_eq!(
        request_count(&fake, "session/new"),
        1,
        "failure does not retry the operation"
    );

    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("retry"),
        AuthRetryOutcome::Resolved
    );
    create
        .await
        .expect("create task")
        .expect("session created after retry");
    assert_eq!(request_count(&fake, "authenticate"), 2);
    assert_eq!(request_count(&fake, "session/new"), 2);
}

#[tokio::test]
async fn loopback_auth_url_shows_fallback_and_never_reports_success() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "loop-1",
        "url": "http://127.0.0.1:1455/callback",
        "message": "请在主机完成登录"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
        "--authenticate-wait-for-client-request".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect("loopback never resolves as success");
    assert_eq!(updated.fallback, Some(AuthFallback::Loopback));
    assert!(updated.failure.is_none());
    assert!(updated.retryable);
    assert!(
        updated
            .url
            .as_deref()
            .is_some_and(|url| url.contains("127.0.0.1"))
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "{responses:?}"
    );
    assert_eq!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .len(),
        1,
        "fallback keeps the auth card live for retry"
    );
    assert!(
        !create.is_finished(),
        "pending session/new is not reported successful"
    );

    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("retry after external login"),
        AuthRetryOutcome::Resolved
    );
    create
        .await
        .expect("create task")
        .expect("session created after retry");
    assert_eq!(request_count(&fake, "session/new"), 2);
}

#[test]
fn loopback_auth_elicitation_is_recorded_synchronously_at_arrival() {
    use crate::acp::host::AcpHost;
    use crate::acp::session::AcpSessionStore;
    use crate::acp::transport::{OriginInfo, RequestOrigins};
    let auth = Arc::new(crate::acp::auth::AcpAuth::new("nonce", 1));
    let sessions = Arc::new(AcpSessionStore::new());
    let origins: RequestOrigins = Default::default();
    let host = AcpHost::with_nonce_and_origins_and_auth(
        sessions,
        1,
        "nonce",
        Arc::clone(&origins),
        Arc::clone(&auth),
    );
    let epoch = auth.epoch();
    let _pending = auth
        .register_at("", "/work", None, epoch)
        .expect("not aborted")
        .expect("pending auth request");
    let auth_request_id = auth.list(None)[0].id.clone();
    let _origin = origins.register_origin(
        7,
        OriginInfo {
            session_id: None,
            directory: Some("/work".into()),
            auth_request_id: Some(auth_request_id.clone()),
        },
    );
    let params = json!({
        "requestId": "7",
        "mode": "url",
        "elicitationId": "loop-sync-1",
        "url": "http://127.0.0.1:1455/callback",
        "message": "请在主机完成登录"
    });
    let arrival = host.request_arrival_epoch("elicitation/create", &params);
    assert_eq!(
        arrival.origin_auth_request_id.as_deref(),
        Some(auth_request_id.as_str())
    );
    assert!(arrival.loopback_recorded);
    assert!(
        auth.loopback_detected(&auth_request_id),
        "the read-loop arrival hook must record loopback before any spawned handler can run"
    );
    let snapshot = auth.snapshot(&auth_request_id).expect("pending auth preserved");
    assert_eq!(snapshot.fallback, Some(AuthFallback::Loopback));
    assert!(snapshot.retryable);
    assert!(snapshot.failure.is_none());
    assert_eq!(auth.list(None).len(), 1);

    let epoch = auth.epoch();
    let _pending_non_loopback = auth
        .register_at("", "/work", None, epoch)
        .expect("not aborted")
        .expect("second pending auth request");
    let non_loopback_id = auth
        .list(None)
        .into_iter()
        .find(|request| request.id != auth_request_id)
        .expect("second request id")
        .id;
    let _origin_non_loopback = origins.register_origin(
        8,
        OriginInfo {
            session_id: None,
            directory: Some("/work".into()),
            auth_request_id: Some(non_loopback_id.clone()),
        },
    );
    let non_loopback = json!({
        "requestId": "8",
        "mode": "url",
        "elicitationId": "ordinary-1",
        "url": "https://auth.example.test/connect",
        "message": "请授权"
    });
    let arrival = host.request_arrival_epoch("elicitation/create", &non_loopback);
    assert!(!arrival.loopback_recorded);
    let snapshot = auth.snapshot(&non_loopback_id).expect("pending auth preserved");
    assert!(snapshot.fallback.is_none());
    assert!(!auth.loopback_detected(&non_loopback_id));

    let malformed = json!({
        "requestId": "8",
        "mode": "url",
        "elicitationId": "malformed-1",
        "url": "not-a-url",
        "message": "坏链接"
    });
    let arrival = host.request_arrival_epoch("elicitation/create", &malformed);
    assert!(!arrival.loopback_recorded);
    let snapshot = auth.snapshot(&non_loopback_id).expect("pending auth preserved");
    assert!(snapshot.fallback.is_none());
}

#[tokio::test]
async fn loopback_arrival_is_recorded_before_authenticate_success_can_resolve() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "loop-race-1",
        "url": "http://127.0.0.1:1455/callback",
        "message": "请在主机完成登录"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = tokio::time::timeout(
        Duration::from_secs(5),
        client.select_auth_method("", &pending[0].id, "login", Some(&project_text)),
    )
    .await
    .expect("authenticate completes")
    .expect("authenticate result")
    .expect("loopback fallback keeps the auth surface instead of resolving success");
    assert_eq!(updated.fallback, Some(AuthFallback::Loopback));
    assert!(updated.failure.is_none());
    assert!(updated.retryable);
    assert!(
        updated
            .url
            .as_deref()
            .is_some_and(|url| url.contains("127.0.0.1"))
    );
    let card = crate::feishu::card::auth::build_auth_card(&updated, &project_text);
    let card = card_text(&card);
    assert!(card.contains("本机回环地址"), "{card}");
    assert!(card.contains("🔄 重试"), "{card}");
    assert!(!card.contains("认证已完成"), "{card}");
    assert_eq!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .len(),
        1,
        "the pending auth request is preserved for retry"
    );
    assert!(
        !create.is_finished(),
        "pending session/new is not reported success"
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "the loopback elicitation is still answered cancel: {responses:?}"
    );
    assert!(
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions")
            .is_empty(),
        "no ordinary URL consent card is created"
    );
    assert_eq!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("retry"),
        AuthRetryOutcome::Resolved
    );
    let session = create
        .await
        .expect("create task")
        .expect("session created after retry");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "authenticate"), 2);
}

#[tokio::test]
async fn loopback_absolute_dns_url_shows_fallback_and_never_ordinary_consent() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "loop-abs-1",
        "url": "http://localhost.:1455/callback",
        "message": "请在主机完成登录"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
        "--authenticate-wait-for-client-request".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect("loopback absolute-DNS URL never resolves as success");
    assert_eq!(updated.fallback, Some(AuthFallback::Loopback));
    assert!(updated.failure.is_none());
    assert!(updated.retryable);
    assert!(
        updated
            .url
            .as_deref()
            .is_some_and(|url| url.contains("localhost."))
    );
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "{responses:?}"
    );
    assert!(
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions")
            .is_empty(),
        "a loopback URL must not reach the ordinary URL consent flow"
    );
    assert_eq!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .len(),
        1,
        "fallback keeps the auth card live for retry"
    );
    assert!(
        !create.is_finished(),
        "pending session/new is not reported successful"
    );
    create.abort();
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn authenticate_timeout_shows_timeout_fallback_and_never_reports_success() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--hang-on-method".to_string(),
        "authenticate".to_string(),
    ];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            auth: Duration::from_millis(120),
            ..AcpTimeouts::default()
        }),
    );
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate attempt")
        .expect("timeout never resolves as success");
    assert_eq!(updated.fallback, Some(AuthFallback::Timeout));
    assert!(updated.failure.is_none());
    assert!(updated.retryable);
    assert!(!create.is_finished(), "pending session/new waits for retry");
    create.abort();
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn url_elicitation_during_authenticate_renders_consent_and_completes() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "oauth-1",
        "url": "https://auth.example.test:8443/connect?elicitationId=oauth-1",
        "message": "请授权仓库访问"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
        "--authenticate-wait-for-client-request".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let select_client = Arc::clone(&client);
    let req_id = pending[0].id.clone();
    let dir_for_select = project_text.clone();
    let select = tokio::spawn(async move {
        select_client
            .select_auth_method("", &req_id, "login", Some(&dir_for_select))
            .await
    });
    let questions = wait_until("auth URL elicitation", || async {
        let questions = client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions");
        (questions.len() == 1).then_some(questions)
    })
    .await;
    let question = &questions[0];
    assert!(
        question.is_directory(),
        "session/new auth has no Session; routes by directory"
    );
    assert_eq!(question.title, "请授权仓库访问");
    assert_eq!(
        question.url.as_deref(),
        Some("https://auth.example.test:8443/connect?elicitationId=oauth-1")
    );
    let pending_auth = client
        .list_auth_requests(Some(&project_text))
        .await
        .expect("list auth requests");
    assert_eq!(
        pending_auth[0].url.as_deref(),
        Some("https://auth.example.test:8443/connect?elicitationId=oauth-1"),
        "non-loopback URL is recorded on the auth surface as instructions"
    );
    assert_eq!(pending_auth[0].instructions.as_deref(), Some("请授权仓库访问"));
    client
        .reply_question("", &question.id, &[], Some(&project_text))
        .await
        .expect("accept consent");
    select
        .await
        .expect("select task")
        .expect("authenticate")
        .expect_none("accepted URL completes auth");
    create.await.expect("create task").expect("session created");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "accept"}),
        "{responses:?}"
    );
}

#[tokio::test]
async fn unauthenticated_auth_status_on_prompt_waits_before_sending_and_continues() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-status-state".to_string(),
        "authenticated".to_string(),
        "--auth-status-state".to_string(),
        "unauthenticated".to_string(),
        "--prompt-update".to_string(),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "认证后回答"}})
            .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    client
        .prompt(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_spawn_after_auth"),
        )
        .await
        .expect("prompt accepted");
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(pending[0].session_id, session);
    assert_eq!(request_count(&fake, "auth/status"), 2);
    assert_eq!(
        request_count(&fake, "session/prompt"),
        0,
        "the prompt waits for authentication before reaching the agent"
    );
    client
        .select_auth_method(&session, &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
    wait_until("prompt sent after auth and completed", || async {
        let transcript = client.transcript(&session).await.ok()?;
        transcript
            .messages
            .iter()
            .any(|message| message.text().contains("认证后回答"))
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/prompt"), 1);
    assert_eq!(request_count(&fake, "authenticate"), 1);
}

#[tokio::test]
async fn prompt_with_model_footer_returns_no_snapshot_while_auth_is_pending() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let model = json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": "model-a",
        "options": [{ "value": "model-a", "name": "Model A" }]
    })
    .to_string();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-status-state".to_string(),
        "authenticated".to_string(),
        "--auth-status-state".to_string(),
        "unauthenticated".to_string(),
        "--config-option".to_string(),
        model,
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    let footer = client
        .prompt_with_model_footer(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_auth_footer"),
        )
        .await
        .expect("prompt accepted");
    assert!(
        footer.is_none(),
        "a deferred auth prompt must not return a pre-auth footer snapshot"
    );
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(request_count(&fake, "session/prompt"), 0);
    client
        .select_auth_method(&session, &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
}

#[tokio::test]
async fn cancel_during_auth_wait_removes_request_and_stale_click_cannot_authenticate() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/prompt".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    client
        .prompt(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_cancel_auth_wait"),
        )
        .await
        .expect("prompt accepted");
    let pending = wait_auth(&client, &project_text, 1).await;
    let snapshot = client
        .cancel_snapshot(&session)
        .expect("turn is active while waiting for auth");
    client
        .cancel_if_current(&session, snapshot)
        .await
        .expect("cancel while waiting for auth");
    wait_until("cancelled auth request is removed", || async {
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list auth requests")
            .is_empty()
            .then_some(())
    })
    .await;
    let stale = client
        .select_auth_method(&session, &pending[0].id, "login", Some(&project_text))
        .await;
    assert!(
        stale.is_err(),
        "a stale click after cancellation must not authenticate: {stale:?}"
    );
    assert_eq!(
        request_count(&fake, "authenticate"),
        0,
        "no authenticate call is made for the cancelled request"
    );
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn authenticate_timeout_cancels_pending_url_elicitation() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "oauth-timeout",
        "url": "https://auth.example.test:8443/connect",
        "message": "请授权仓库访问"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
        "--authenticate-wait-for-client-request".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            auth: Duration::from_millis(150),
            ..AcpTimeouts::default()
        }),
    );
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let updated = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate attempt")
        .expect("timeout keeps the auth surface");
    assert_eq!(updated.fallback, Some(AuthFallback::Timeout));
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "a timed-out authenticate cancels its pending URL elicitation: {responses:?}"
    );
    assert!(
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions")
            .is_empty(),
        "the cancelled elicitation is removed from the question surface"
    );
    create.abort();
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn process_death_aborts_pending_auth_and_clears_request() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--die-on-method".to_string(),
        "authenticate".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let select = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await;
    assert!(
        select.is_err(),
        "agent death during authenticate fails the click: {select:?}"
    );
    let create_result = create.await.expect("create task");
    assert!(
        create_result.is_err(),
        "the pending session/new aborts instead of waiting forever: {create_result:?}"
    );
    wait_until("aborted auth request is cleared", || async {
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list auth requests")
            .is_empty()
            .then_some(())
    })
    .await;
}

async fn bridge_app(
    fake: &FakeAcpAgent,
    client: Arc<AcpClient>,
    entries: &[(&str, &str, &str)],
) -> (Arc<App>, Arc<RecordingPlatform>) {
    bridge_app_in(fake, client, entries, None).await
}

async fn bridge_app_in(
    fake: &FakeAcpAgent,
    client: Arc<AcpClient>,
    entries: &[(&str, &str, &str)],
    work_dir: Option<&str>,
) -> (Arc<App>, Arc<RecordingPlatform>) {
    let mut cfg = test_config(&fake.dir().join("sessions.json"));
    cfg.bridge.work_dir = work_dir.map(std::path::PathBuf::from);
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
        .expect("ACP auth bridge app"),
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

#[tokio::test]
async fn auth_card_routes_to_originating_chat_and_click_authenticates() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-method".to_string(),
        terminal_auth_method("setup", "主机登录"),
        "--auth-required-method".to_string(),
        "session/prompt".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--prompt-update".to_string(),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "认证后回答"}})
            .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    let (app, platform) = bridge_app(
        &fake,
        Arc::clone(&client),
        &[
            ("chat_other", "ses_other", &project_text),
            ("chat_auth", &session, &project_text),
        ],
    )
    .await;
    client
        .prompt(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_auth_card"),
        )
        .await
        .expect("prompt accepted");
    let pending = wait_auth(&client, &project_text, 1).await;
    let mut seen = std::collections::HashSet::new();
    app.auth.sweep(&app.flow_handles(), &mut seen).await;

    let send = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard { receive_id, card, .. } if receive_id == "chat_auth" => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("auth card sent to originating chat");
    let text = card_text(&send);
    assert!(text.contains("浏览器登录"), "{text}");
    assert!(text.contains("主机登录"), "{text}");
    assert!(text.contains("不能在卡片中交互"), "{text}");
    let buttons = card_buttons(&send);
    assert_eq!(buttons.len(), 1, "only the agent method gets a button: {send}");
    let value = buttons[0]["value"].clone();
    assert_eq!(value["action"], json!("auth"));
    assert_eq!(value["reply"], json!("select"));
    assert_eq!(value["session_id"], json!(session));

    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("auth standalone record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(value, &message_id)
        .await
        .expect("auth click");
    let ack = result.card.expect("completion card");
    assert!(card_text(&ack).contains("认证已完成"), "{}", card_text(&ack));
    assert_eq!(request_count(&fake, "authenticate"), 1);
    wait_until("prompt continued after auth", || async {
        let transcript = client.transcript(&session).await.ok()?;
        transcript
            .messages
            .iter()
            .any(|message| message.text().contains("认证后回答"))
            .then_some(())
    })
    .await;
    assert!(
        app.auth.sent_cards.lock().await.get(&pending[0].id).is_none(),
        "successful auth clears the standalone record"
    );
}

#[tokio::test]
async fn directory_scoped_session_new_auth_card_click_authenticates_and_creates_session() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let (app, platform) = bridge_app(&fake, Arc::clone(&client), &[]).await;
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let mut input = session_input(&directory);
    input.origin_thread = Some(ThreadKey::new("chat_new".into(), "chat_new".into()));
    let create = tokio::spawn(async move { task_client.create_session(&input).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    assert!(pending[0].session_id.is_empty());
    let mut seen = std::collections::HashSet::new();
    app.auth.sweep(&app.flow_handles(), &mut seen).await;
    let send = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard {
                receive_id,
                receive_id_type,
                card,
            } if receive_id == "chat_new" => Some((receive_id_type.clone(), card.clone())),
            _ => None,
        })
        .expect("directory-scoped auth card sent to the originating chat");
    assert_eq!(send.0, "chat_id");
    let buttons = card_buttons(&send.1);
    assert_eq!(buttons.len(), 1, "one agent method button: {}", send.1);
    let value = buttons[0]["value"].clone();
    assert_eq!(value["directory"], json!(project_text));
    assert_eq!(value["chat_id"], json!("chat_new"));
    assert_eq!(value["thread_id"], json!("chat_new"));
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("auth standalone record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(value, &message_id)
        .await
        .expect("auth click");
    let ack = result.card.expect("completion card");
    assert!(card_text(&ack).contains("认证已完成"), "{}", card_text(&ack));
    let session = create
        .await
        .expect("create task")
        .expect("session/new succeeds after auth click");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert_eq!(request_count(&fake, "session/new"), 2);
}

#[tokio::test]
async fn fresh_chat_message_auth_card_routes_to_chat_without_persisted_pending() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let (app, platform) = bridge_app_in(&fake, Arc::clone(&client), &[], Some(&project_text)).await;
    let chat = ThreadKey::new("chat_fresh".into(), "chat_fresh".into());
    let directory = project_text.clone();
    let first = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_fresh_auth".into(),
                "chat_fresh".into(),
                "p2p".into(),
                None,
                "第一条".into(),
                None,
            ))
            .await;
        })
    };
    let pending = wait_auth(&client, &directory, 1).await;
    assert!(pending[0].session_id.is_empty());
    assert_eq!(pending[0].origin_thread, Some(chat.clone()));
    {
        let store = app.sessions.lock().await;
        assert!(
            store.pending_for(&chat).is_none(),
            "fresh chat auth wait must not create a durable Pending Session"
        );
        assert!(store.pending_directories().contains(&directory));
        assert_eq!(store.newest_thread_for_directory(&directory), Some(chat.clone()));
    }
    let sessions_path = fake.dir().join("sessions.json");
    let reloaded =
        crate::bridge::session::SessionStore::for_client(sessions_path, crate::config::DEFAULT_CLIENT_ID)
            .expect("reload sessions");
    assert!(reloaded.pending_for(&chat).is_none());
    let mut seen = std::collections::HashSet::new();
    app.auth.sweep(&app.flow_handles(), &mut seen).await;
    let card = platform
        .calls
        .lock()
        .await
        .iter()
        .find_map(|call| match call {
            PlatformCall::SendCard { receive_id, card, .. } if receive_id == "chat_fresh" => {
                Some(card.clone())
            }
            _ => None,
        })
        .expect("auth card sent to the originating fresh chat");
    let message_id = app
        .auth
        .sent_cards
        .lock()
        .await
        .get(&pending[0].id)
        .expect("auth standalone record")
        .message_id
        .clone();
    let result = app
        .host_action_on_message(card_buttons(&card)[0]["value"].clone(), &message_id)
        .await
        .expect("auth click");
    assert!(card_text(&result.card.expect("completion card")).contains("认证已完成"));
    first.await.expect("first message task");
    wait_for("fresh chat session mapped", || async {
        app.sessions
            .lock()
            .await
            .get_active(&chat)
            .is_some()
            .then_some(())
    })
    .await;
    {
        let store = app.sessions.lock().await;
        assert!(store.pending_for(&chat).is_none());
        assert!(!store.pending_directories().contains(&directory));
    }
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert_eq!(request_count(&fake, "session/new"), 2);
}

#[tokio::test]
async fn pending_in_same_directory_does_not_steal_fresh_chat_auth_or_consent_cards() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let request = json!({
        "requestId": "{{requestId}}",
        "mode": "url",
        "elicitationId": "oauth-fresh",
        "url": "https://auth.example.test:8443/connect?elicitationId=oauth-fresh",
        "message": "请授权仓库访问"
    });
    let mut args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--client-request-trigger".to_string(),
        "authenticate".to_string(),
        "--client-request-times".to_string(),
        "1".to_string(),
        "--authenticate-wait-for-client-request".to_string(),
    ];
    args.extend(script_args(&[("elicitation/create", request)]));
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let (app, platform) = bridge_app_in(&fake, Arc::clone(&client), &[], Some(&project_text)).await;
    let chat_a = ThreadKey::new("chat_a".into(), "chat_a".into());
    let chat_b = ThreadKey::new("chat_b".into(), "chat_b".into());
    seed_pending(
        &app,
        crate::bridge::session::PendingEntry::new(chat_b.clone(), project_text.clone()),
    )
    .await;
    let first = {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            app.handle_message(incoming(
                "msg_fresh_a".into(),
                "chat_a".into(),
                "p2p".into(),
                None,
                "第一条".into(),
                None,
            ))
            .await;
        })
    };
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(pending[0].origin_thread, Some(chat_a.clone()));
    let mut seen = std::collections::HashSet::new();
    app.auth.sweep(&app.flow_handles(), &mut seen).await;
    let auth_targets: Vec<String> = platform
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
        auth_targets.iter().any(|target| target == "chat_a"),
        "the auth card goes to the originating fresh Chat: {auth_targets:?}"
    );
    assert!(
        !auth_targets.iter().any(|target| target == "chat_b"),
        "the unrelated pending Chat must not receive the auth card: {auth_targets:?}"
    );
    let select_client = Arc::clone(&client);
    let req_id = pending[0].id.clone();
    let dir_for_select = project_text.clone();
    let select = tokio::spawn(async move {
        select_client
            .select_auth_method("", &req_id, "login", Some(&dir_for_select))
            .await
    });
    let questions = wait_until("auth URL elicitation", || async {
        let questions = client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions");
        (questions.len() == 1).then_some(questions)
    })
    .await;
    let question = &questions[0];
    assert!(question.is_directory());
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    let calls = platform.calls.lock().await;
    let consent_targets: Vec<(String, String)> = calls
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { receive_id, card, .. } => Some((receive_id.clone(), card_text(card))),
            _ => None,
        })
        .collect();
    assert!(
        consent_targets
            .iter()
            .any(|(target, text)| target == "chat_a" && text.contains("请授权仓库访问")),
        "the directory-scoped consent card goes to the fresh Chat A: {consent_targets:?}"
    );
    assert!(
        !consent_targets.iter().any(|(target, _)| target == "chat_b"),
        "pending Chat B must not steal the fresh creation's consent card: {consent_targets:?}"
    );
    drop(calls);
    client
        .reply_question("", &question.id, &[], Some(&project_text))
        .await
        .expect("accept consent");
    select
        .await
        .expect("select task")
        .expect("authenticate")
        .expect_none("accepted URL completes auth");
    first.await.expect("first message task");
    wait_for("fresh chat session mapped", || async {
        app.sessions
            .lock()
            .await
            .get_active(&chat_a)
            .is_some()
            .then_some(())
    })
    .await;
    let store = app.sessions.lock().await;
    assert!(store.pending_for(&chat_a).is_none());
    assert!(
        store.pending_for(&chat_b).is_some(),
        "the unrelated pending Chat B remains intact"
    );
}

#[tokio::test]
async fn auth_status_race_with_concurrent_authenticate_continues_session_new() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--auth-status-state".to_string(),
        "authenticated".to_string(),
        "--auth-status-state".to_string(),
        "unauthenticated".to_string(),
        "--hold-unauthenticated-status-until-session-new".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let dir_a = project_text.clone();
    let client_a = Arc::clone(&client);
    let a = tokio::spawn(async move { client_a.create_session(&session_input(&dir_a)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let dir_b = project_text.clone();
    let client_b = Arc::clone(&client);
    let b = tokio::spawn(async move { client_b.create_session(&session_input(&dir_b)).await });
    fake.wait_for_requests("auth/status", 2).await;
    client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
    let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
        let a = a.await.expect("create A task").expect("session A created");
        let b = b.await.expect("create B task").expect("session B created");
        (a, b)
    })
    .await
    .expect("both session/new operations continue after concurrent authenticate");
    assert!(!a.id.is_empty());
    assert!(!b.id.is_empty());
    assert_ne!(a.id, b.id);
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list auth requests")
            .is_empty(),
        "B must not leave a ghost auth request or stuck waiter"
    );
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert_eq!(request_count(&fake, "session/new"), 3);
}

#[tokio::test]
async fn prompt_auth_required_race_with_concurrent_authenticate_continues_prompt() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/prompt".to_string(),
        "--auth-required-times".to_string(),
        "2".to_string(),
        "--hold-auth-required-at".to_string(),
        "2".to_string(),
        "--prompt-update".to_string(),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "认证后回答"}})
            .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session_a = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session A")
        .id;
    let session_b = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session B")
        .id;
    client
        .prompt(
            &session_a,
            "问题 A",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_prompt_a"),
        )
        .await
        .expect("prompt A accepted");
    let pending = wait_auth(&client, &project_text, 1).await;
    client
        .prompt(
            &session_b,
            "问题 B",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_prompt_b"),
        )
        .await
        .expect("prompt B accepted");
    fake.wait_for_requests("session/prompt", 2).await;
    client
        .select_auth_method(&session_a, &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate")
        .expect_none("success resolves");
    tokio::time::timeout(Duration::from_secs(5), async {
        for (label, session) in [("A", &session_a), ("B", &session_b)] {
            wait_until(&format!("prompt {label} continues after auth"), || async {
                let status = client.session_status(session, None).await.ok()??;
                if status != SessionStatus::Idle {
                    return None;
                }
                let transcript = client.transcript(session).await.ok()?;
                transcript
                    .messages
                    .iter()
                    .any(|message| message.text().contains("认证后回答"))
                    .then_some(())
            })
            .await;
        }
    })
    .await
    .expect("both prompts complete after concurrent authenticate");
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list auth requests")
            .is_empty(),
        "B must not leave a ghost auth request or stuck waiter"
    );
    assert_eq!(request_count(&fake, "authenticate"), 1);
    assert_eq!(request_count(&fake, "session/prompt"), 4);
}

#[test]
fn retained_auth_origins_are_kept_while_live_and_cleaned_on_lifecycle_end() {
    use crate::acp::transport::{OriginInfo, RequestOrigins};
    let origins: RequestOrigins = Default::default();
    let auth = Arc::new(crate::acp::auth::AcpAuth::new("nonce", 1));
    let epoch = auth.epoch();
    let pending = auth
        .register_at("", "/work", None, epoch)
        .expect("not aborted")
        .expect("pending auth request");
    let auth_id = auth.list(None)[0].id.clone();
    for request_id in 100..109u64 {
        let origin = origins.register_origin(
            request_id,
            OriginInfo {
                session_id: None,
                directory: Some("/work".into()),
                auth_request_id: Some(auth_id.clone()),
            },
        );
        auth.retain_request_origin(&auth_id, origin);
    }
    for request_id in 100..109u64 {
        assert!(
            origins.lookup_origin(&request_id.to_string()).is_some(),
            "no live retained origin is evicted ({request_id})"
        );
    }
    auth.resolve_all();
    for request_id in 100..109u64 {
        assert!(
            origins.lookup_origin(&request_id.to_string()).is_none(),
            "resolve_all drops every retained origin ({request_id})"
        );
    }
    drop(pending);

    let epoch = auth.epoch();
    let _pending = auth
        .register_at("", "/work", None, epoch)
        .expect("not aborted")
        .expect("second pending auth request");
    let second_id = auth.list(None)[0].id.clone();
    for request_id in [201u64, 202u64] {
        let origin = origins.register_origin(
            request_id,
            OriginInfo {
                session_id: None,
                directory: Some("/work".into()),
                auth_request_id: Some(second_id.clone()),
            },
        );
        auth.retain_request_origin(&second_id, origin);
    }
    assert!(origins.lookup_origin("201").is_some());
    assert!(origins.lookup_origin("202").is_some());
    auth.remove(&second_id);
    assert!(
        origins.lookup_origin("201").is_none(),
        "removing an auth request drops its retained origins"
    );
    assert!(origins.lookup_origin("202").is_none());

    let epoch = auth.epoch();
    let _pending = auth
        .register_at("", "/work", None, epoch)
        .expect("not aborted")
        .expect("third pending auth request");
    let third_id = auth.list(None)[0].id.clone();
    for request_id in [301u64, 302u64] {
        let origin = origins.register_origin(
            request_id,
            OriginInfo {
                session_id: None,
                directory: Some("/work".into()),
                auth_request_id: Some(third_id.clone()),
            },
        );
        auth.retain_request_origin(&third_id, origin);
    }
    assert!(origins.lookup_origin("301").is_some());
    assert!(origins.lookup_origin("302").is_some());
    auth.abort("agent exited");
    assert!(
        origins.lookup_origin("301").is_none(),
        "abort/process death drops retained origins"
    );
    assert!(origins.lookup_origin("302").is_none());
}

#[tokio::test]
async fn late_loopback_url_after_authenticate_timeout_stays_auth_scoped() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let late_request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{authenticateId}}",
            "mode": "url",
            "elicitationId": "late-loop-1",
            "url": "http://localhost.:1455/callback",
            "message": "请在主机完成登录"
        }
    });
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--hang-on-method".to_string(),
        "authenticate".to_string(),
        "--hang-method-times".to_string(),
        "1".to_string(),
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-force-on".to_string(),
        "session/list".to_string(),
        "--client-request".to_string(),
        late_request.to_string(),
    ];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            auth: Duration::from_millis(120),
            ..AcpTimeouts::default()
        }),
    );
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let timed_out = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate attempt")
        .expect("timeout keeps the auth surface");
    assert_eq!(timed_out.fallback, Some(AuthFallback::Timeout));
    let authenticate_id = authenticate_request_id(&fake);
    let retained = client
        .request_origins
        .lookup_origin(&authenticate_id)
        .expect("timed-out authenticate origin is retained");
    assert_eq!(retained.auth_request_id.as_deref(), Some(pending[0].id.as_str()));

    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("late elicitation trigger request");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "late loopback URL is answered cancel: {responses:?}"
    );
    assert!(
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions")
            .is_empty(),
        "late loopback URL never creates an ordinary consent question"
    );
    let requests = client
        .list_auth_requests(Some(&project_text))
        .await
        .expect("list auth requests");
    assert_eq!(requests.len(), 1, "pending auth request is preserved");
    assert_eq!(requests[0].fallback, Some(AuthFallback::Loopback));
    assert!(requests[0].retryable);
    assert!(
        requests[0]
            .url
            .as_deref()
            .is_some_and(|url| url.contains("localhost."))
    );
    let card = crate::feishu::card::auth::build_auth_card(&requests[0], &project_text);
    let card = card_text(&card);
    assert!(card.contains("本机回环地址"), "{card}");
    assert!(card.contains("🔄 重试"), "{card}");
    assert!(!card.contains("认证已完成"), "{card}");
    assert!(
        !create.is_finished(),
        "pending session/new is not reported success"
    );
    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("retry after host login"),
        AuthRetryOutcome::Resolved
    );
    let session = create
        .await
        .expect("create task")
        .expect("session created after retry");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "authenticate"), 2);
    assert!(
        client.request_origins.lookup_origin(&authenticate_id).is_none(),
        "resolution drops the retained origin"
    );
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn first_timed_out_authenticate_origin_survives_nine_retries_for_late_loopback() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let late_request = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{firstAuthenticateId}}",
            "mode": "url",
            "elicitationId": "late-first-loop-1",
            "url": "http://localhost.:1455/callback",
            "message": "请在主机完成登录"
        }
    });
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--hang-on-method".to_string(),
        "authenticate".to_string(),
        "--hang-method-times".to_string(),
        "9".to_string(),
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-force-on".to_string(),
        "session/list".to_string(),
        "--client-request".to_string(),
        late_request.to_string(),
    ];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            auth: Duration::from_millis(60),
            ..AcpTimeouts::default()
        }),
    );
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let timed_out = client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("first authenticate attempt")
        .expect("timeout keeps the auth surface");
    assert_eq!(timed_out.fallback, Some(AuthFallback::Timeout));
    for attempt in 2..=9 {
        let outcome = client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .unwrap_or_else(|error| panic!("retry attempt {attempt} failed: {error}"));
        let AuthRetryOutcome::Updated(updated) = outcome else {
            panic!("retry attempt {attempt} must keep the timed-out auth surface: {outcome:?}");
        };
        assert_eq!(updated.fallback, Some(AuthFallback::Timeout));
    }
    let authenticate_ids: Vec<String> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "authenticate")
        .map(|(_, request)| request["id"].to_string())
        .collect();
    assert_eq!(authenticate_ids.len(), 9);
    let first_id = &authenticate_ids[0];
    assert!(
        client.request_origins.lookup_origin(first_id).is_some(),
        "the first timed-out attempt stays retained after nine timeouts"
    );

    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("late elicitation trigger request");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({"action": "cancel"}),
        "late loopback URL from the first timed-out attempt is cancelled: {responses:?}"
    );
    assert!(
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list questions")
            .is_empty(),
        "no ordinary consent question is created"
    );
    let requests = client
        .list_auth_requests(Some(&project_text))
        .await
        .expect("list auth requests");
    assert_eq!(requests.len(), 1, "pending auth request is preserved");
    assert_eq!(requests[0].fallback, Some(AuthFallback::Loopback));
    assert!(requests[0].retryable);
    assert!(
        requests[0]
            .url
            .as_deref()
            .is_some_and(|url| url.contains("localhost."))
    );
    let card = crate::feishu::card::auth::build_auth_card(&requests[0], &project_text);
    let card = card_text(&card);
    assert!(card.contains("本机回环地址"), "{card}");
    assert!(card.contains("🔄 重试"), "{card}");
    assert!(!card.contains("认证已完成"), "{card}");
    assert!(
        !create.is_finished(),
        "pending session/new is not reported success"
    );
    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("retry after host login"),
        AuthRetryOutcome::Resolved
    );
    let session = create
        .await
        .expect("create task")
        .expect("session created after retry");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "authenticate"), 10);
    for id in &authenticate_ids {
        assert!(
            client.request_origins.lookup_origin(id).is_none(),
            "resolution drops every retained origin ({id})"
        );
    }
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn late_auth_scoped_url_and_form_after_timeout_stay_routed_and_cleanup() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let late_url = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{authenticateId}}",
            "mode": "url",
            "elicitationId": "late-url-1",
            "url": "https://auth.example.test/connect",
            "message": "请授权仓库访问"
        }
    });
    let late_form = json!({
        "method": "elicitation/create",
        "params": {
            "requestId": "{{authenticateId}}",
            "mode": "form",
            "message": "请填写仓库",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "title": "仓库"}
                },
                "required": ["repo"]
            }
        }
    });
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--hang-on-method".to_string(),
        "authenticate".to_string(),
        "--hang-method-times".to_string(),
        "1".to_string(),
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-force-on".to_string(),
        "session/list".to_string(),
        "--client-request".to_string(),
        late_url.to_string(),
        "--client-request".to_string(),
        late_form.to_string(),
    ];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            auth: Duration::from_millis(120),
            ..AcpTimeouts::default()
        }),
    );
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("authenticate attempt")
        .expect("timeout keeps the auth surface");
    let authenticate_id = authenticate_request_id(&fake);
    assert!(client.request_origins.lookup_origin(&authenticate_id).is_some());

    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("first late elicitation trigger");
    let url_questions = wait_until("late auth-scoped URL question", || async {
        let questions = client.list_questions(Some(&project_text)).await.ok()?;
        (questions.len() == 1).then_some(questions)
    })
    .await;
    assert!(url_questions[0].is_directory());
    assert_eq!(
        url_questions[0].url.as_deref(),
        Some("https://auth.example.test/connect")
    );
    assert!(
        client
            .list_questions(Some("/definitely/foreign/dir"))
            .await
            .expect("foreign list")
            .is_empty(),
        "the late elicitation stays on its originating directory, not foreign routing"
    );
    let requests = client
        .list_auth_requests(Some(&project_text))
        .await
        .expect("list auth requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].fallback, Some(AuthFallback::Timeout));
    assert_eq!(requests[0].instructions.as_deref(), Some("请授权仓库访问"));
    assert_eq!(
        requests[0].url.as_deref(),
        Some("https://auth.example.test/connect")
    );
    client
        .reject_question("", &url_questions[0].id, Some(&project_text))
        .await
        .expect("reject late URL question");
    wait_until("late URL question removed", || async {
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
            .then_some(())
    })
    .await;

    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("second late elicitation trigger");
    let form_questions = wait_until("late auth-scoped form question", || async {
        let questions = client.list_questions(Some(&project_text)).await.ok()?;
        (questions.len() == 1).then_some(questions)
    })
    .await;
    assert!(form_questions[0].is_directory());
    assert_eq!(form_questions[0].title, "请填写仓库");
    assert!(!form_questions[0].questions.is_empty());
    client
        .reject_question("", &form_questions[0].id, Some(&project_text))
        .await
        .expect("reject late form question");
    wait_until("late form question removed", || async {
        client
            .list_questions(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
            .then_some(())
    })
    .await;

    client.detach(Duration::from_secs(2)).await;
    let create_result = create.await.expect("create task");
    assert!(
        create_result.is_err(),
        "process detach aborts the pending auth wait"
    );
    assert!(
        client.request_origins.lookup_origin(&authenticate_id).is_none(),
        "process death/abort drops the retained auth origin"
    );
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[test]
fn register_at_observed_epoch_resolves_immediately_when_epoch_advanced() {
    let auth = Arc::new(crate::acp::auth::AcpAuth::new("nonce", 1));
    let observed = auth.epoch();
    let pending = auth
        .register_at("ses_1", "/work", None, observed)
        .expect("not aborted")
        .expect("unchanged epoch registers a pending surface");
    assert_eq!(auth.list(None).len(), 1);
    drop(pending);
    assert!(auth.list(None).is_empty());

    let observed = auth.epoch();
    auth.resolve_all();
    let pending = auth
        .register_at("ses_1", "/work", None, observed)
        .expect("not aborted");
    assert!(
        pending.is_none(),
        "an epoch advance after the observed check resolves immediately"
    );
    assert!(
        auth.list(None).is_empty(),
        "no ghost auth request is inserted after authentication already succeeded"
    );

    let observed = auth.epoch();
    auth.abort("agent exited");
    assert!(
        auth.register_at("ses_1", "/work", None, observed).is_err(),
        "process abort still fails the operation"
    );
    assert!(auth.list(None).is_empty());
}

#[tokio::test]
async fn await_authentication_with_observed_epoch_does_not_wait_after_advance() {
    let auth = Arc::new(crate::acp::auth::AcpAuth::new("nonce", 1));
    let observed = auth.epoch();
    auth.resolve_all();
    tokio::time::timeout(
        Duration::from_millis(100),
        crate::acp::auth::await_authentication(&auth, None, "/work", None, observed),
    )
    .await
    .expect("a stale observed epoch resolves immediately instead of waiting forever")
    .expect("resolved");
    assert!(auth.list(None).is_empty());
}

#[tokio::test]
async fn terminal_only_retry_resumes_pending_session_new_after_host_login() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        terminal_auth_method("setup", "主机登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    assert!(
        pending[0]
            .methods
            .iter()
            .all(|method| method.kind == AuthMethodKind::Terminal),
        "{:?}",
        pending[0].methods
    );
    let outcome = client
        .retry_auth("", &pending[0].id, Some(&project_text))
        .await
        .expect("terminal retry");
    assert_eq!(outcome, AuthRetryOutcome::Resumed);
    assert_eq!(
        request_count(&fake, "authenticate"),
        0,
        "terminal methods are never passed to authenticate"
    );
    let session = tokio::time::timeout(Duration::from_secs(5), create)
        .await
        .expect("pending session/new resumes")
        .expect("create task")
        .expect("session created after host login");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "session/new"), 2);
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn terminal_only_retry_resumes_pending_prompt_after_host_login() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        terminal_auth_method("setup", "主机登录"),
        "--auth-required-method".to_string(),
        "session/prompt".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
        "--prompt-update".to_string(),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "认证后回答"}})
            .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let session = client
        .create_session(&session_input(&project_text))
        .await
        .expect("create session")
        .id;
    client
        .prompt(
            &session,
            "问题",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_terminal_prompt"),
        )
        .await
        .expect("prompt accepted");
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(pending[0].session_id, session);
    let outcome = client
        .retry_auth(&session, &pending[0].id, Some(&project_text))
        .await
        .expect("terminal retry");
    assert_eq!(outcome, AuthRetryOutcome::Resumed);
    assert_eq!(request_count(&fake, "authenticate"), 0);
    wait_until("prompt resumes and completes after host login", || async {
        let status = client.session_status(&session, None).await.ok()??;
        if status != SessionStatus::Idle {
            return None;
        }
        let transcript = client.transcript(&session).await.ok()?;
        transcript
            .messages
            .iter()
            .any(|message| message.text().contains("认证后回答"))
            .then_some(())
    })
    .await;
    assert_eq!(request_count(&fake, "session/prompt"), 2);
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn terminal_only_retry_while_unauthenticated_registers_a_fresh_auth_request() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        terminal_auth_method("setup", "主机登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "2".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    assert_eq!(
        client
            .retry_auth("", &pending[0].id, Some(&project_text))
            .await
            .expect("terminal retry"),
        AuthRetryOutcome::Resumed
    );
    let fresh = wait_until("pending operation registers a fresh auth request", || async {
        let requests = client.list_auth_requests(Some(&project_text)).await.ok()?;
        (requests.len() == 1 && requests[0].id != pending[0].id).then_some(requests)
    })
    .await;
    assert!(
        fresh[0]
            .methods
            .iter()
            .all(|method| method.kind == AuthMethodKind::Terminal)
    );
    assert!(!create.is_finished(), "still unauthenticated operation waits");
    assert_eq!(request_count(&fake, "authenticate"), 0);
    assert_eq!(
        client
            .retry_auth("", &fresh[0].id, Some(&project_text))
            .await
            .expect("second terminal retry"),
        AuthRetryOutcome::Resumed
    );
    let session = tokio::time::timeout(Duration::from_secs(5), create)
        .await
        .expect("second retry resumes the pending operation")
        .expect("create task")
        .expect("session created after host login");
    assert!(!session.id.is_empty());
    assert_eq!(request_count(&fake, "session/new"), 3);
    assert_eq!(request_count(&fake, "authenticate"), 0);
    assert!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn agent_method_retry_without_a_selection_keeps_the_auth_surface() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project_text = project.to_string_lossy().into_owned();
    let args = vec![
        "--auth-method".to_string(),
        auth_method("login", "浏览器登录"),
        "--auth-required-method".to_string(),
        "session/new".to_string(),
        "--auth-required-times".to_string(),
        "1".to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let task_client = Arc::clone(&client);
    let directory = project_text.clone();
    let create = tokio::spawn(async move { task_client.create_session(&session_input(&directory)).await });
    let pending = wait_auth(&client, &project_text, 1).await;
    let outcome = client
        .retry_auth("", &pending[0].id, Some(&project_text))
        .await
        .expect("retry without selection");
    let AuthRetryOutcome::Updated(updated) = outcome else {
        panic!("agent-method retry without selection must stay on the auth surface: {outcome:?}");
    };
    assert!(updated.failure.is_none());
    assert!(updated.fallback.is_none());
    assert!(
        updated
            .methods
            .iter()
            .any(|method| method.kind == AuthMethodKind::Agent)
    );
    assert!(!create.is_finished());
    assert_eq!(
        client
            .list_auth_requests(Some(&project_text))
            .await
            .expect("list")
            .len(),
        1
    );
    assert_eq!(request_count(&fake, "authenticate"), 0);
    client
        .select_auth_method("", &pending[0].id, "login", Some(&project_text))
        .await
        .expect("select")
        .expect_none("agent method resolves");
    create.await.expect("create task").expect("session created");
}

#[test]
fn begin_attempt_clears_stale_url_instructions_and_failure() {
    let auth = Arc::new(crate::acp::auth::AcpAuth::new("nonce", 1));
    let epoch = auth.epoch();
    let _pending = auth
        .register_at("ses_1", "/work", None, epoch)
        .expect("not aborted")
        .expect("unchanged epoch registers");
    let request_id = auth.list(None)[0].id.clone();
    auth.record_url_instructions(
        &request_id,
        Some("旧说明".into()),
        Some("https://stale.example.test/auth".into()),
    );
    auth.set_failure(&request_id, "旧失败".into());
    auth.begin_attempt(&request_id, Some("login"));
    let snapshot = auth.snapshot(&request_id).expect("snapshot");
    assert!(snapshot.url.is_none(), "{snapshot:?}");
    assert!(snapshot.instructions.is_none(), "{snapshot:?}");
    assert!(snapshot.failure.is_none(), "{snapshot:?}");
    assert!(snapshot.fallback.is_none(), "{snapshot:?}");
}

#[test]
fn loopback_urls_are_classified_without_proxying() {
    for url in [
        "http://localhost:1455/callback",
        "http://localhost.:1455/callback",
        "http://LOCALHOST.:1455/callback",
        "http://127.0.0.1:8080/auth",
        "http://127.0.0.1.:1455/callback",
        "http://[::1]:3000/cb",
        "https://app.localhost/cb",
        "https://APP.LOCALHOST./cb",
    ] {
        assert!(crate::acp::auth::is_loopback_url(url), "{url}");
    }
    for url in [
        "https://auth.example.test/cb",
        "https://localhost.example.test/cb",
        "https://localhost.evil.test/cb",
        "https://127.0.0.1.example.test/cb",
        "http://127.0.0.1.evil:1455/cb",
        "not-a-url",
    ] {
        assert!(!crate::acp::auth::is_loopback_url(url), "{url}");
    }
}

#[test]
fn auth_required_requires_the_authentication_message() {
    let auth = crate::acp::error::AcpError::Rpc {
        command: "agent".into(),
        method: "session/new".into(),
        code: Some(-32000),
        detail: "Authentication required".into(),
    };
    let generic = crate::acp::error::AcpError::Rpc {
        command: "agent".into(),
        method: "session/prompt".into(),
        code: Some(-32000),
        detail: "upstream model unavailable".into(),
    };
    assert!(crate::acp::auth::is_auth_required_error(&auth));
    assert!(!crate::acp::auth::is_auth_required_error(&generic));
}

#[test]
fn auth_methods_parse_agent_and_terminal_types() {
    let methods = crate::acp::auth::parse_auth_methods(&[
        json!({"id": "login", "name": "Login", "description": "browser"}),
        json!({"type": "terminal", "id": "setup", "name": "Setup"}),
    ]);
    assert_eq!(methods.len(), 2);
    assert_eq!(methods[0].kind, AuthMethodKind::Agent);
    assert_eq!(methods[1].kind, AuthMethodKind::Terminal);
}
