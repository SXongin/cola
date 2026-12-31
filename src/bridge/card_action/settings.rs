//! `/settings` Session Config Option selection clicks (ADR-0147).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::SessionConfigOptionValue;
use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::feishu::card::settings::{SETTINGS_OP_SELECT, build_settings_cards};

fn toast(text: impl Into<String>) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: None,
        toast: Some(text.into()),
    })
}

fn timeout_toast() -> Option<CardActionResult> {
    toast("⚠️ 修改会话设置超时，请稍后重新打开 `/settings`。")
}

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        match tokio::time::timeout_at(deadline, handle_select(app, value)).await {
            Ok(result) => result,
            Err(_) => timeout_toast(),
        }
    })
}

async fn handle_select(app: &Arc<App>, value: &Value) -> Option<CardActionResult> {
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    if op != SETTINGS_OP_SELECT {
        return toast("⚠️ 未知的会话设置操作。");
    }
    let Some(session_id) = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return toast("⚠️ 无法定位会话，请重新打开 `/settings`。");
    };
    let Some(option_id) = value
        .get("option_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return toast("⚠️ 缺少会话设置项，请重新打开 `/settings`。");
    };
    let option_value = match value.get("value") {
        Some(Value::Bool(flag)) => SessionConfigOptionValue::Bool(*flag),
        Some(Value::String(text)) => SessionConfigOptionValue::Select(text.clone()),
        _ => return toast("⚠️ 缺少会话设置值，请重新打开 `/settings`。"),
    };
    let thread_key = thread_key_from_value(value);
    let handles = app.core.command_handles();
    let Some(current) = handles.flow.sessions.session_settings(&thread_key).await else {
        return toast(format!(
            "⚠️ {}还没有会话，先用 `/new` 或 `/dir` 创建。",
            crate::bridge::display::feishu_side_label(&thread_key)
        ));
    };
    if current.session_id.as_deref() != Some(session_id) {
        return toast("⚠️ 当前会话已切换，请重新打开 `/settings`。");
    }
    if !handles
        .flow
        .backend
        .session_supports_settings(Some(session_id), Some(&current.directory))
        .await
    {
        return None;
    }
    match handles
        .flow
        .backend
        .set_session_config_option(session_id, option_id, &option_value, Some(&current.directory))
        .await
    {
        Ok(Some(options)) => {
            let mut cards = build_settings_cards(&thread_key, session_id, &options);
            let first = cards.first().cloned();
            for card in cards.drain(1..) {
                let _ = handles
                    .flow
                    .platform
                    .send_card("chat_id", &thread_key.chat_id, &card)
                    .await;
            }
            Some(CardActionResult {
                card: first,
                toast: Some("已更新会话设置".to_string()),
            })
        }
        Ok(None) => toast(crate::bridge::command::capability_unavailable(
            &handles,
            "不提供会话设置",
            "/settings",
        )),
        Err(error) => toast(format!("⚠️ 修改会话设置失败：{error}")),
    }
}
