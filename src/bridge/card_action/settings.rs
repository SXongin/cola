//! `/settings` Session Config Option selection clicks (ADR-0147 ticket #1597).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::SessionConfigOptionValue;
use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::feishu::card::settings::{SETTINGS_OP_SELECT, build_settings_card};

fn toast(text: impl Into<String>) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: None,
        toast: Some(text.into()),
    })
}

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a Value,
    _deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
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
        match handles
            .flow
            .backend
            .set_session_config_option(session_id, option_id, &option_value, Some(&current.directory))
            .await
        {
            Ok(Some(options)) => Some(CardActionResult {
                card: Some(build_settings_card(&thread_key, session_id, &options)),
                toast: Some("已更新会话设置".to_string()),
            }),
            Ok(None) => toast(crate::bridge::command::capability_unavailable(
                &handles,
                "不提供会话设置",
                "/settings",
            )),
            Err(error) => toast(format!("⚠️ 修改会话设置失败：{error}")),
        }
    })
}
