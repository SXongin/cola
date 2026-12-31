//! The authentication request kind (ADR-0147, ticket #1598): polls the
//! adapter's pending auth surface, renders the auth card, and routes a click
//! back through `authenticate(methodId)` / retry while keeping the card's
//! routing in the originating Chat.

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::{AuthMethodKind, AuthRequest, AuthRetryOutcome};
use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::{CardsHandle, FlowHandles};
use crate::bridge::pollers::result_card;
use crate::bridge::request::delivery::already_handled_result;
use crate::bridge::request::flow::RequestFlow;
use crate::bridge::request::kind::{InteractionKind, PendingRequest, Prepared, RequestKind};

impl PendingRequest {
    /// Whether this request is directory-scoped (an auth surface raised by
    /// `session/new`, or an ACP directory-scoped elicitation) rather than
    /// Session-scoped.
    pub fn is_directory_scoped(&self) -> bool {
        match self {
            PendingRequest::Auth(a) => a.session_id.is_empty(),
            PendingRequest::Question(q) => q.is_directory() && q.session_id.is_empty(),
            PendingRequest::Permission(_) => false,
        }
    }

    /// Whether this request is an authentication surface.
    pub fn is_auth(&self) -> bool {
        matches!(self, PendingRequest::Auth(_))
    }
}

/// The authentication kind: pending auth surfaces are standalone cards (never
/// inline blocks) routed to the originating Chat.
pub struct AuthKind;

#[async_trait::async_trait]
impl RequestKind for AuthKind {
    fn label(&self) -> &'static str {
        "认证"
    }

    async fn list(
        &self,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
    ) -> crate::error::Result<Vec<PendingRequest>> {
        backend
            .list_auth_requests()
            .await
            .map(|requests| requests.into_iter().map(PendingRequest::Auth).collect())
    }

    async fn reject(
        &self,
        _flow: &RequestFlow,
        _backend: &Arc<dyn crate::backend::DirectoryBackend>,
        _req: &PendingRequest,
    ) -> crate::error::Result<()> {
        Ok(())
    }

    async fn prepare(
        &self,
        _flow: &RequestFlow,
        _handles: &FlowHandles,
        _req: &PendingRequest,
        _dir: &str,
    ) -> Prepared {
        Prepared::NotHandled
    }

    async fn add_inline(
        &self,
        _flow: &RequestFlow,
        _cards: &CardsHandle,
        _host: &str,
        _req: &PendingRequest,
        _dir: &str,
        _asked_at: Option<i64>,
    ) -> bool {
        false
    }

    async fn add_inline_locked(
        &self,
        _flow: &RequestFlow,
        _cards: &CardsHandle,
        _host: &str,
        _req: &PendingRequest,
        _dir: &str,
        _asked_at: Option<i64>,
    ) -> bool {
        false
    }

    async fn add_initial_inline_locked(
        &self,
        _flow: &RequestFlow,
        _cards: &CardsHandle,
        _host: &str,
        _req: &PendingRequest,
        _dir: &str,
        _asked_at: Option<i64>,
    ) -> bool {
        false
    }

    async fn build_card(&self, flow: &RequestFlow, req: &PendingRequest, dir: &str) -> Value {
        let PendingRequest::Auth(auth) = req else {
            return serde_json::json!({});
        };
        auth_card(flow, auth, dir)
    }

    fn summary(&self, _flow: &RequestFlow, req: &PendingRequest) -> String {
        match req {
            PendingRequest::Auth(auth) => crate::feishu::card::auth::auth_summary(auth),
            PendingRequest::Permission(_) | PendingRequest::Question(_) => String::new(),
        }
    }

    async fn resolve_vanished_inline(
        &self,
        _cards: &CardsHandle,
        _pending: &std::collections::HashSet<String>,
        _failed_dirs: &std::collections::HashSet<String>,
        _cola_claimed: &std::collections::HashSet<String>,
        _dead: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        Vec::new()
    }

    fn interaction_kind(&self) -> InteractionKind {
        InteractionKind::Auth
    }

    async fn handle_action(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        session_id: &str,
        req_id: &str,
        reply: &str,
        value: &Value,
        directory: Option<&str>,
        _inline: bool,
        _host: &Option<String>,
        clicked: Option<&str>,
        _scope: crate::backend::types::RequestScope,
        deadline: Instant,
    ) -> Option<CardActionResult> {
        handle_auth_click(
            flow,
            handles,
            AuthClickContext {
                session_id,
                req_id,
                reply,
                value,
                directory,
                clicked,
                deadline,
            },
        )
        .await
    }
}

fn auth_card(flow: &RequestFlow, auth: &AuthRequest, dir: &str) -> Value {
    let directory = if auth.directory.is_empty() {
        dir
    } else {
        auth.directory.as_str()
    };
    let mut card = crate::feishu::card::auth::build_auth_card(auth, directory);
    let title = flow.standalone_session_title(&auth.id);
    crate::feishu::card::question::name_session(
        &mut card,
        &auth.session_id,
        directory,
        Some(title.as_str()).filter(|title| !title.is_empty()),
    );
    card
}

struct AuthClickContext<'a> {
    session_id: &'a str,
    req_id: &'a str,
    reply: &'a str,
    value: &'a Value,
    directory: Option<&'a str>,
    clicked: Option<&'a str>,
    deadline: Instant,
}

enum AuthWork {
    Resolved,
    Resumed,
    Updated(Box<AuthRequest>),
    AlreadyHandled,
    Failed(String),
}

impl RequestFlow {
    /// The auth card click entry, called by the `auth` card-action verb with
    /// its ack deadline so a slow `authenticate` (for example one waiting on a
    /// URL elicitation) returns a progress card and patches the clicked card
    /// when the result lands.
    pub(crate) async fn handle_auth_action(
        &self,
        handles: &FlowHandles,
        value: &Value,
        deadline: Instant,
    ) -> Option<CardActionResult> {
        let session_id = value.get("session_id").and_then(Value::as_str).unwrap_or("");
        let req_id = value.get("request_id").and_then(Value::as_str)?;
        let reply = value.get("reply").and_then(Value::as_str).unwrap_or("retry");
        let directory = value
            .get("directory")
            .and_then(Value::as_str)
            .filter(|dir| !dir.is_empty());
        let clicked = value
            .get("open_message_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        handle_auth_click(
            self,
            handles,
            AuthClickContext {
                session_id,
                req_id,
                reply,
                value,
                directory,
                clicked,
                deadline,
            },
        )
        .await
    }
}

enum MethodPick {
    Picked(Option<String>),
    Refused(CardActionResult),
}

fn pick_auth_method(click: &AuthClickContext<'_>, snapshot: &AuthRequest) -> MethodPick {
    if click.reply != "select" {
        return MethodPick::Picked(None);
    }
    let index = click
        .value
        .get("method_index")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX) as usize;
    let Some(method) = snapshot.methods.get(index) else {
        return MethodPick::Refused(result_card(
            "⚠️ 认证卡片已过期",
            "orange",
            "该登录方式已不存在，请查看最新卡片。",
        ));
    };
    if method.kind != AuthMethodKind::Agent {
        return MethodPick::Refused(result_card(
            "🖥️ 仅可在主机完成",
            "orange",
            "终端登录方式只提供说明，不能在卡片中调用；请在运行 cola 的主机上完成登录后重试。",
        ));
    }
    MethodPick::Picked(Some(method.id.clone()))
}

async fn load_auth_snapshot(
    handles: &FlowHandles,
    directory: Option<&str>,
    request_id: &str,
) -> Result<Option<AuthRequest>, crate::error::BridgeError> {
    let requests = match directory.filter(|dir| !dir.is_empty()) {
        Some(directory) => {
            handles
                .backend
                .clone()
                .for_directory(directory)
                .list_auth_requests()
                .await?
        }
        None => handles.backend.list_auth_requests(None).await?,
    };
    Ok(requests.into_iter().find(|req| req.id == request_id))
}

fn spawn_auth_work(
    backend: Arc<dyn crate::backend::Backend>,
    directory: String,
    session_id: String,
    req_id: String,
    reply: String,
    method_id: Option<String>,
) -> tokio::task::JoinHandle<AuthWork> {
    tokio::spawn(async move {
        let dir_backend = backend.for_directory(&directory);
        if reply == "retry" {
            return match dir_backend.retry_auth(&session_id, &req_id).await {
                Ok(AuthRetryOutcome::Resolved) => AuthWork::Resolved,
                Ok(AuthRetryOutcome::Resumed) => AuthWork::Resumed,
                Ok(AuthRetryOutcome::Updated(updated)) => AuthWork::Updated(updated),
                Err(error) if error.is_not_found() => AuthWork::AlreadyHandled,
                Err(error) => AuthWork::Failed(error.to_string()),
            };
        }
        let Some(method_id) = method_id else {
            return AuthWork::Failed("缺少登录方式".to_string());
        };
        match dir_backend
            .select_auth_method(&session_id, &req_id, &method_id)
            .await
        {
            Ok(None) => AuthWork::Resolved,
            Ok(Some(updated)) => AuthWork::Updated(Box::new(updated)),
            Err(error) if error.is_not_found() => AuthWork::AlreadyHandled,
            Err(error) => AuthWork::Failed(error.to_string()),
        }
    })
}

async fn handle_auth_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: AuthClickContext<'_>,
) -> Option<CardActionResult> {
    let snapshot = match tokio::time::timeout_at(
        click.deadline,
        load_auth_snapshot(handles, click.directory, click.req_id),
    )
    .await
    {
        Ok(Ok(Some(snapshot))) => snapshot,
        Ok(Ok(None)) => {
            let directory = click.directory.unwrap_or("");
            return Some(
                finish_auth_work(flow, handles, &click, directory, None, AuthWork::AlreadyHandled).await,
            );
        }
        Ok(Err(error)) => {
            tracing::warn!("auth snapshot read {} failed: {error}", click.req_id);
            return Some(CardActionResult {
                card: None,
                toast: Some("读取认证信息失败，请重试".to_string()),
            });
        }
        Err(_) => {
            return Some(CardActionResult {
                card: None,
                toast: Some("正在读取认证信息，请稍候重试…".to_string()),
            });
        }
    };
    let directory = click
        .directory
        .filter(|dir| !dir.is_empty())
        .map(str::to_string)
        .or_else(|| (!snapshot.directory.is_empty()).then(|| snapshot.directory.clone()))
        .unwrap_or_default();
    let method_id = match pick_auth_method(&click, &snapshot) {
        MethodPick::Picked(method_id) => method_id,
        MethodPick::Refused(result) => return Some(result),
    };
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        return Some(result_card(
            "⏳ 正在认证",
            "blue",
            "该认证请求正在处理中，请稍候。",
        ));
    }
    let method_name = method_id
        .as_deref()
        .and_then(|id| snapshot.methods.iter().find(|method| method.id == id))
        .map(|method| method.name.clone());
    let mut work = spawn_auth_work(
        handles.backend.clone(),
        directory.clone(),
        click.session_id.to_string(),
        click.req_id.to_string(),
        click.reply.to_string(),
        method_id,
    );
    match tokio::time::timeout_at(click.deadline, &mut work).await {
        Ok(Ok(work_result)) => {
            Some(finish_auth_work(flow, handles, &click, &directory, Some(&snapshot), work_result).await)
        }
        Ok(Err(_)) => {
            flow.unmark_answered(&handles.requests, click.req_id).await;
            Some(auth_failure_result(
                flow,
                &click,
                &snapshot,
                &directory,
                "后台认证任务异常退出，请重试",
            ))
        }
        Err(_) => {
            let clicked = match click.clicked {
                Some(id) => Some(id.to_string()),
                None => flow
                    .sent_cards
                    .lock()
                    .await
                    .get(click.req_id)
                    .map(|sent| sent.message_id.clone()),
            };
            let patchable = clicked.is_some();
            spawn_late_auth_completion(handles, &click, &directory, snapshot.clone(), clicked, work);
            if patchable {
                Some(progress_card(&snapshot, method_name.as_deref(), "正在认证…"))
            } else {
                Some(CardActionResult {
                    card: None,
                    toast: Some("正在认证…".to_string()),
                })
            }
        }
    }
}

fn spawn_late_auth_completion(
    handles: &FlowHandles,
    click: &AuthClickContext<'_>,
    directory: &str,
    snapshot: AuthRequest,
    clicked: Option<String>,
    work: tokio::task::JoinHandle<AuthWork>,
) {
    let handles = handles.clone();
    let flow_arc = Arc::clone(&handles.requests.auth);
    let req_id = click.req_id.to_string();
    let session_id = click.session_id.to_string();
    let directory = directory.to_string();
    let directory_for_task = directory.clone();
    tokio::spawn(async move {
        let Ok(work_result) = work.await else {
            flow_arc.unmark_answered(&handles.requests, &req_id).await;
            return;
        };
        let click = AuthClickContext {
            session_id: &session_id,
            req_id: &req_id,
            reply: "",
            value: &Value::Null,
            directory: Some(&directory_for_task),
            clicked: clicked.as_deref(),
            deadline: Instant::now(),
        };
        let result = finish_auth_work(
            &flow_arc,
            &handles,
            &click,
            &directory_for_task,
            Some(&snapshot),
            work_result,
        )
        .await;
        if let (Some(message_id), Some(card)) = (clicked.as_deref(), result.card) {
            let _ = handles.platform.update_message(message_id, &card).await;
        }
    });
}

fn progress_card(snapshot: &AuthRequest, method_name: Option<&str>, toast: &str) -> CardActionResult {
    CardActionResult {
        card: Some(crate::feishu::card::auth::build_auth_progress_card(
            snapshot,
            method_name,
        )),
        toast: Some(toast.to_string()),
    }
}

fn auth_failure_result(
    flow: &RequestFlow,
    click: &AuthClickContext<'_>,
    snapshot: &AuthRequest,
    directory: &str,
    reason: &str,
) -> CardActionResult {
    let mut failed = snapshot.clone();
    failed.failure = Some(reason.to_string());
    failed.fallback = None;
    failed.retryable = true;
    let effective_directory = if failed.directory.is_empty() {
        directory
    } else {
        failed.directory.as_str()
    };
    let mut card = crate::feishu::card::auth::build_auth_card(&failed, effective_directory);
    let title = flow.standalone_session_title(click.req_id);
    crate::feishu::card::question::name_session(
        &mut card,
        &failed.session_id,
        effective_directory,
        Some(title.as_str()).filter(|title| !title.is_empty()),
    );
    CardActionResult {
        card: Some(card),
        toast: Some("认证失败，请重试".to_string()),
    }
}

async fn finish_auth_work(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &AuthClickContext<'_>,
    directory: &str,
    snapshot: Option<&AuthRequest>,
    work: AuthWork,
) -> CardActionResult {
    match work {
        AuthWork::Resolved => {
            flow.sent_cards.lock().await.remove(click.req_id);
            flow.surfaces.remove_standalone(click.req_id);
            flow.unmark_answered(&handles.requests, click.req_id).await;
            CardActionResult {
                card: Some(crate::feishu::card::auth::build_auth_success_card()),
                toast: Some("认证已完成".to_string()),
            }
        }
        AuthWork::Resumed => {
            flow.sent_cards.lock().await.remove(click.req_id);
            flow.surfaces.remove_standalone(click.req_id);
            flow.unmark_answered(&handles.requests, click.req_id).await;
            CardActionResult {
                card: Some(crate::feishu::card::auth::build_auth_retry_card()),
                toast: Some("正在确认登录状态".to_string()),
            }
        }
        AuthWork::Updated(updated) => {
            let updated = *updated;
            let effective_directory = if updated.directory.is_empty() {
                directory
            } else {
                updated.directory.as_str()
            };
            let mut card = crate::feishu::card::auth::build_auth_card(&updated, effective_directory);
            let title = flow.standalone_session_title(click.req_id);
            crate::feishu::card::question::name_session(
                &mut card,
                &updated.session_id,
                effective_directory,
                Some(title.as_str()).filter(|title| !title.is_empty()),
            );
            flow.unmark_answered(&handles.requests, click.req_id).await;
            let has_agent_method = updated
                .methods
                .iter()
                .any(|method| method.kind == AuthMethodKind::Agent);
            let toast = if updated.failure.is_some() {
                "认证失败，请重试"
            } else if updated.fallback.is_some() {
                "需要在本机完成登录"
            } else if has_agent_method {
                "请选择登录方式"
            } else {
                "请在主机完成登录"
            };
            CardActionResult {
                card: Some(card),
                toast: Some(toast.to_string()),
            }
        }
        AuthWork::AlreadyHandled => {
            flow.sent_cards.lock().await.remove(click.req_id);
            flow.surfaces.remove_standalone(click.req_id);
            flow.unmark_answered(&handles.requests, click.req_id).await;
            already_handled_result("认证", false, "该认证请求已处理")
        }
        AuthWork::Failed(reason) => {
            flow.unmark_answered(&handles.requests, click.req_id).await;
            tracing::warn!("auth click {} failed: {reason}", click.req_id);
            match snapshot {
                Some(snapshot) => auth_failure_result(flow, click, snapshot, directory, &reason),
                None => CardActionResult {
                    card: None,
                    toast: Some(format!("认证操作失败：{reason}")),
                },
            }
        }
    }
}
