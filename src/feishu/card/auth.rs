//! ACP authentication card (ADR-0147, ticket #1598): agent-type methods as
//! buttons, terminal-type methods as instructions only, and clear loopback or
//! timeout fallback guidance with a retry control.

use serde_json::{Value, json};

use crate::backend::types::{AuthFallback, AuthMethodKind, AuthRequest};

use super::budget::SurfaceBudget;
use super::clip;
use super::element::CardElement;
use super::sanitize::{inline_code_literal, sanitize_markdown};
use super::shell::card_shell;

pub(crate) const AUTH_ACTION: &str = "auth";

const AUTH_AGENT_CHARS: usize = 120;
const AUTH_METHOD_NAME_CHARS: usize = 80;
const AUTH_METHOD_DESC_CHARS: usize = 240;
const AUTH_MESSAGE_CHARS: usize = 800;
const AUTH_URL_CHUNK_CHARS: usize = 600;
const AUTH_MAX_METHODS: usize = 20;

fn clipped(text: &str, max: usize) -> String {
    clip::clip(text).cut(SurfaceBudget::chars(max))
}

fn method_instructions(method: &crate::backend::types::AuthMethod) -> String {
    let mut text = format!("🖥️ **{}**：", clipped(&method.name, AUTH_METHOD_NAME_CHARS));
    match method
        .description
        .as_deref()
        .filter(|description| !description.trim().is_empty())
    {
        Some(description) => text.push_str(&clipped(description, AUTH_METHOD_DESC_CHARS)),
        None => text.push_str("请在运行 cola 的主机上运行该 Agent 的登录命令完成认证。"),
    }
    text.push_str("（仅可在主机完成，不能在卡片中交互）");
    text
}

fn url_markdown(url: &str) -> String {
    let chunks = clip::clip(url).split(SurfaceBudget::plain(AUTH_URL_CHUNK_CHARS));
    chunks
        .into_iter()
        .map(|chunk| inline_code_literal(&chunk))
        .collect::<Vec<_>>()
        .join("\n")
}

fn button_value(req: &AuthRequest, directory: &str, reply: &str, method_index: Option<usize>) -> Value {
    let mut value = json!({
        "action": AUTH_ACTION,
        "reply": reply,
        "request_id": req.id,
        "session_id": req.session_id,
        "directory": directory,
    });
    if let Some(index) = method_index {
        value["method_index"] = json!(index);
    }
    value
}

fn intro_markdown(req: &AuthRequest) -> String {
    let agent = clipped(&req.agent, AUTH_AGENT_CHARS);
    let mut intro = if agent.is_empty() {
        "该 Agent 需要先完成认证。".to_string()
    } else {
        format!("**Agent**：{}", clipped(&agent, AUTH_AGENT_CHARS))
    };
    if let Some(instructions) = req
        .instructions
        .as_deref()
        .filter(|instructions| !instructions.trim().is_empty())
    {
        intro.push_str("\n\n**说明**：");
        intro.push_str(&clipped(instructions, AUTH_MESSAGE_CHARS));
    }
    if let Some(url) = req.url.as_deref().filter(|url| !url.trim().is_empty()) {
        intro.push_str("\n\n**链接**：\n");
        intro.push_str(&url_markdown(url));
    }
    intro
}

fn status_elements(req: &AuthRequest) -> Vec<Value> {
    let mut elements = Vec::new();
    if let Some(failure) = req
        .failure
        .as_deref()
        .filter(|failure| !failure.trim().is_empty())
    {
        let body = format!("**失败原因**：{}", clipped(failure, AUTH_MESSAGE_CHARS));
        elements.push(CardElement::markdown(sanitize_markdown(&body)).into_value());
    }
    if let Some(fallback) = req.fallback {
        let body = match fallback {
            AuthFallback::Loopback => {
                "认证链接指向本机回环地址（localhost / 127.0.0.1 / ::1），只能在运行 cola 的主机上打开。\
                 cola 不会代理或隧道该地址；请在主机上完成登录，或在该主机运行此 Agent 的登录命令，然后点击重试。"
                    .to_string()
            }
            AuthFallback::Timeout => {
                "认证超时，未在限定时间内完成。请在运行 cola 的主机上完成登录，或在该主机运行此 Agent 的登录命令，然后点击重试。"
                    .to_string()
            }
        };
        elements.push(CardElement::markdown(sanitize_markdown(&body)).into_value());
    }
    elements
}

fn method_elements(req: &AuthRequest, directory: &str) -> Vec<Value> {
    let mut elements = Vec::new();
    let mut agent_methods = Vec::new();
    let mut terminal_methods = Vec::new();
    for (index, method) in req.methods.iter().enumerate() {
        match method.kind {
            AuthMethodKind::Agent => agent_methods.push((index, method)),
            AuthMethodKind::Terminal => terminal_methods.push(method),
        }
    }
    if agent_methods.len() > AUTH_MAX_METHODS {
        let body = format!(
            "该 Agent 提供了 {} 个登录方式，卡片仅显示前 {} 个；其余请在主机完成。",
            agent_methods.len(),
            AUTH_MAX_METHODS
        );
        elements.push(CardElement::markdown(sanitize_markdown(&body)).into_value());
        agent_methods.truncate(AUTH_MAX_METHODS);
    }
    for (index, method) in agent_methods {
        let label = clipped(&method.name, AUTH_METHOD_NAME_CHARS);
        let value = button_value(req, directory, "select", Some(index));
        elements.push(
            CardElement::button(
                if label.is_empty() {
                    "登录".to_string()
                } else {
                    label
                },
                "primary",
                value,
            )
            .into_value(),
        );
    }
    if !terminal_methods.is_empty() {
        let mut text = String::from("**终端登录方式（仅说明）**");
        for method in terminal_methods {
            text.push('\n');
            text.push_str(&method_instructions(method));
        }
        elements.push(CardElement::markdown(sanitize_markdown(&text)).into_value());
    }
    if req.methods.is_empty() {
        let body = "该 Agent 未提供可在卡片完成的认证方式；请在运行 cola 的主机上完成登录后重试。";
        elements.push(CardElement::markdown(sanitize_markdown(body)).into_value());
    }
    elements
}

/// Build the standalone auth card for one pending request.
pub fn build_auth_card(req: &AuthRequest, directory: &str) -> Value {
    let header = match (&req.fallback, &req.failure) {
        (Some(_), _) => "🔐 需要在本机完成登录",
        (None, Some(_)) => "🔐 认证失败",
        (None, None) => "🔐 需要认证",
    };
    let template = if req.failure.is_some() { "red" } else { "orange" };
    let mut elements = vec![CardElement::markdown(sanitize_markdown(&intro_markdown(req))).into_value()];
    elements.extend(status_elements(req));
    elements.extend(method_elements(req, directory));
    let show_retry = req.retryable
        || req.failure.is_some()
        || req.fallback.is_some()
        || req
            .methods
            .iter()
            .all(|method| method.kind != AuthMethodKind::Agent);
    if show_retry {
        elements.push(
            CardElement::button("🔄 重试", "default", button_value(req, directory, "retry", None))
                .into_value(),
        );
    }
    card_shell(header, template, elements)
}

/// A short progress card returned while `authenticate` is still running.
pub fn build_auth_progress_card(req: &AuthRequest, directory: &str, method_name: Option<&str>) -> Value {
    let mut body = format!("正在为 {} 完成认证…", clipped(&req.agent, AUTH_AGENT_CHARS));
    if let Some(name) = method_name.filter(|name| !name.trim().is_empty()) {
        body.push_str(&format!(
            "\n\n登录方式：{}",
            clipped(name, AUTH_METHOD_NAME_CHARS)
        ));
    }
    let _ = directory;
    card_shell(
        "⏳ 正在认证",
        "blue",
        vec![CardElement::markdown(sanitize_markdown(&body)).into_value()],
    )
}

/// The completion card after an auth method succeeded and the pending operation
/// resumed.
pub fn build_auth_success_card() -> Value {
    card_shell(
        "✅ 认证已完成",
        "green",
        vec![CardElement::markdown("认证已完成，正在继续之前的操作。").into_value()],
    )
}

/// A stale-card summary for an auth request.
pub fn auth_summary(req: &AuthRequest) -> String {
    let mut text = format!("🔐 需要认证：{}", clipped(&req.agent, AUTH_AGENT_CHARS));
    if let Some(failure) = req
        .failure
        .as_deref()
        .filter(|failure| !failure.trim().is_empty())
    {
        text.push_str(&format!(" · {}", clipped(failure, AUTH_METHOD_DESC_CHARS)));
    } else if let Some(fallback) = req.fallback {
        text.push_str(match fallback {
            AuthFallback::Loopback => " · 需在主机完成登录",
            AuthFallback::Timeout => " · 认证超时",
        });
    }
    text
}
