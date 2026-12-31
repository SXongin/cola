//! The `/agent` picker's pick and clear clicks (ADR-0020).

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::{PickReply, classify_pick};

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { pick(app, value, false, deadline).await })
}

pub(crate) fn run_clear<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { pick(app, value, true, deadline).await })
}

fn toast(text: impl Into<String>) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: None,
        toast: Some(text.into()),
    })
}

fn resolve_agent_choice(
    app: &Arc<App>,
    thread_key: &crate::config::ThreadKey,
    value: &serde_json::Value,
) -> Result<String, CardActionResult> {
    if let (Some(token), Some(choice)) = (
        value.get("picker_token").and_then(Value::as_str),
        value.get("picker_choice").and_then(Value::as_str),
    ) {
        return match app.core.picker_choices.resolve(token, thread_key, choice) {
            Some(target) => Ok(target.value),
            None => {
                let text = "此 Agent 选择已过期，请重新发送 `/agent`。";
                Err(CardActionResult {
                    card: Some(crate::feishu::card::picker::build_agent_error_card(text)),
                    toast: Some(text.to_string()),
                })
            }
        };
    }
    Ok(value
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

async fn pick(
    app: &Arc<App>,
    value: &serde_json::Value,
    clear: bool,
    deadline: Instant,
) -> Option<CardActionResult> {
    let thread_key = thread_key_from_value(value);
    let picked = match resolve_agent_choice(app, &thread_key, value) {
        Ok(picked) => picked,
        Err(result) => return Some(result),
    };
    let open_message_id = value
        .get("open_message_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let mut work = tokio::spawn(pick_inner(Arc::clone(app), thread_key, picked.clone(), clear));
    match tokio::time::timeout_at(deadline, &mut work).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => toast("⚠️ 切换 Agent 失败，请重试。"),
        Err(_) => {
            let platform = Arc::clone(&app.core.feishu);
            tokio::spawn(async move {
                let Ok(result) = work.await else {
                    return;
                };
                let Some(message_id) = open_message_id else {
                    return;
                };
                let card = match result {
                    Some(mut result) => result.card.take().or_else(|| {
                        result
                            .toast
                            .map(|text| crate::feishu::card::picker::build_agent_error_card(&text))
                    }),
                    None => Some(crate::feishu::card::picker::build_agent_error_card(
                        "当前 Agent Client 不提供 Agent 选择，`/agent` 不可用。",
                    )),
                };
                if let Some(card) = card {
                    let _ = platform.update_message(&message_id, &card).await;
                }
            });
            Some(CardActionResult {
                card: Some(crate::feishu::card::picker::build_agent_progress_card()),
                toast: Some("正在切换 Agent…".to_string()),
            })
        }
    }
}

use serde_json::Value;

async fn pick_inner(
    app: Arc<App>,
    thread_key: crate::config::ThreadKey,
    picked: String,
    clear: bool,
) -> Option<CardActionResult> {
    let core = &app.core;
    let settings = core.session_settings(&thread_key).await;
    let session_id = settings
        .as_ref()
        .and_then(|settings| settings.session_id.as_deref());
    let directory = settings
        .as_ref()
        .map(|settings| settings.directory.as_str())
        .filter(|directory| !directory.is_empty());
    match core.client.session_supports_agent(session_id, directory).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => return toast(format!("⚠️ {error}")),
    }
    let agent = if clear { None } else { Some(picked.clone()) };
    let outcome = core.pick_agent(&thread_key, agent).await;
    match classify_pick(
        outcome,
        "Agent",
        crate::bridge::display::feishu_side_label(&thread_key),
    ) {
        PickReply::Applied { .. } => {}
        PickReply::Failed(text) => return toast(text),
    }
    let (card, error) = crate::feishu::card::command::agent_card(&core.command_handles(), &thread_key).await;
    if card.is_none()
        && let Some(error) = error
    {
        return Some(CardActionResult {
            card: Some(crate::feishu::card::picker::build_agent_error_card(&error)),
            toast: Some(error),
        });
    }
    Some(CardActionResult {
        card,
        toast: Some(if clear {
            "已清除 Agent（回到服务器默认）".to_string()
        } else {
            format!("Agent: {picked}（下一条消息开始生效）")
        }),
    })
}
