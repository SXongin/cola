//! `/settings` Session Config Option selection clicks (ADR-0147).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::SessionConfigOptionValue;
use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::feishu::card::settings::{
    SETTINGS_OP_SELECT, build_settings_cards, build_settings_error_card, build_settings_progress_card,
    build_settings_stale_page_card,
};

fn toast(text: impl Into<String>) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: None,
        toast: Some(text.into()),
    })
}

#[derive(Clone)]
struct SettingsClick {
    thread_key: crate::config::ThreadKey,
    session_id: String,
    option_id: String,
    option_value: SessionConfigOptionValue,
    page: usize,
    page_messages: Vec<String>,
}

enum SettingsWork {
    Updated { cards: Vec<Value>, clicked_page: usize },
    ActionResult(Option<CardActionResult>),
}

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { handle_click(app, value, deadline).await })
}

fn parse_click(value: &Value) -> Result<SettingsClick, String> {
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    if op != SETTINGS_OP_SELECT {
        return Err("⚠️ 未知的会话设置操作。".into());
    }
    let session_id = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "⚠️ 无法定位会话，请重新打开 `/settings`。".to_string())?
        .to_string();
    let option_id = value
        .get("option_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "⚠️ 缺少会话设置项，请重新打开 `/settings`。".to_string())?
        .to_string();
    let option_value = match value.get("value") {
        Some(Value::Bool(flag)) => SessionConfigOptionValue::Bool(*flag),
        Some(Value::String(text)) => SessionConfigOptionValue::Select(text.clone()),
        _ => return Err("⚠️ 缺少会话设置值，请重新打开 `/settings`。".into()),
    };
    let page = value
        .get("page")
        .and_then(Value::as_u64)
        .map(|page| page as usize)
        .unwrap_or(0);
    let page_messages = value
        .get("page_messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok(SettingsClick {
        thread_key: thread_key_from_value(value),
        session_id,
        option_id,
        option_value,
        page,
        page_messages,
    })
}

async fn perform_select(core: Arc<SharedCore>, click: SettingsClick) -> SettingsWork {
    let handles = core.command_handles();
    let Some(current) = handles.flow.sessions.session_settings(&click.thread_key).await else {
        return SettingsWork::ActionResult(toast(format!(
            "⚠️ {}还没有会话，先用 `/new` 或 `/dir` 创建。",
            crate::bridge::display::feishu_side_label(&click.thread_key)
        )));
    };
    if current.session_id.as_deref() != Some(click.session_id.as_str()) {
        return SettingsWork::ActionResult(toast("⚠️ 当前会话已切换，请重新打开 `/settings`。"));
    }
    match handles
        .flow
        .backend
        .session_supports_settings(Some(&click.session_id), Some(&current.directory))
        .await
    {
        Ok(true) => {}
        Ok(false) => return SettingsWork::ActionResult(None),
        Err(error) => return SettingsWork::ActionResult(toast(format!("⚠️ {error}"))),
    }
    match handles
        .flow
        .backend
        .set_session_config_option(
            &click.session_id,
            &click.option_id,
            &click.option_value,
            Some(&current.directory),
        )
        .await
    {
        Ok(Some(options)) => {
            let cards = build_settings_cards(
                &click.thread_key,
                &click.session_id,
                &options,
                &click.page_messages,
            );
            let clicked_page = click.page.min(cards.len().saturating_sub(1));
            SettingsWork::Updated { cards, clicked_page }
        }
        Ok(None) => SettingsWork::ActionResult(toast(crate::bridge::command::capability_unavailable(
            &handles,
            "不提供会话设置",
            "/settings",
        ))),
        Err(error) => SettingsWork::ActionResult(toast(format!("⚠️ 修改会话设置失败：{error}"))),
    }
}

async fn handle_click(app: &Arc<App>, value: &Value, deadline: Instant) -> Option<CardActionResult> {
    let click = match parse_click(value) {
        Ok(click) => click,
        Err(text) => return toast(text),
    };
    let open_message_id = value
        .get("open_message_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let page_messages = click.page_messages.clone();
    let thread_key = click.thread_key.clone();
    let mut work = tokio::spawn(perform_select(Arc::clone(&app.core), click.clone()));
    match tokio::time::timeout_at(deadline, &mut work).await {
        Ok(Ok(SettingsWork::Updated { cards, clicked_page })) => {
            let platform = Arc::clone(&app.core.feishu);
            let cards_for_patch = cards.clone();
            let open = open_message_id.clone();
            tokio::spawn(async move {
                patch_settings_pages(
                    platform,
                    &thread_key,
                    &page_messages,
                    &cards_for_patch,
                    clicked_page,
                    open.as_deref(),
                    false,
                )
                .await;
            });
            Some(CardActionResult {
                card: cards.get(clicked_page).cloned(),
                toast: Some("已更新会话设置".to_string()),
            })
        }
        Ok(Ok(SettingsWork::ActionResult(result))) => result,
        Ok(Err(_)) => toast("⚠️ 更新会话设置失败，请重试。"),
        Err(_) => {
            let platform = Arc::clone(&app.core.feishu);
            tokio::spawn(async move {
                let Ok(outcome) = work.await else {
                    return;
                };
                match outcome {
                    SettingsWork::Updated { cards, clicked_page } => {
                        patch_settings_pages(
                            platform,
                            &thread_key,
                            &page_messages,
                            &cards,
                            clicked_page,
                            open_message_id.as_deref(),
                            true,
                        )
                        .await;
                    }
                    SettingsWork::ActionResult(Some(result)) => {
                        let card = result
                            .card
                            .or_else(|| result.toast.as_deref().map(build_settings_error_card));
                        if let (Some(card), Some(message_id)) = (card, open_message_id.as_deref()) {
                            let _ = platform.update_message(message_id, &card).await;
                        }
                    }
                    SettingsWork::ActionResult(None) => {
                        if let Some(message_id) = open_message_id.as_deref() {
                            let card = build_settings_error_card(
                                "当前 Agent Client 不提供会话设置，`/settings` 不可用。",
                            );
                            let _ = platform.update_message(message_id, &card).await;
                        }
                    }
                }
            });
            Some(CardActionResult {
                card: Some(build_settings_progress_card()),
                toast: Some("正在更新会话设置…".to_string()),
            })
        }
    }
}

async fn patch_settings_pages(
    platform: Arc<dyn crate::feishu::Platform>,
    thread_key: &crate::config::ThreadKey,
    page_messages: &[String],
    cards: &[Value],
    clicked_page: usize,
    open_message_id: Option<&str>,
    include_clicked: bool,
) {
    for (index, message_id) in page_messages.iter().enumerate() {
        if !include_clicked && open_message_id == Some(message_id.as_str()) {
            continue;
        }
        let card = cards
            .get(index)
            .cloned()
            .unwrap_or_else(build_settings_stale_page_card);
        if let Err(error) = platform.update_message(message_id, &card).await {
            tracing::warn!("settings page update failed: {error}");
        }
    }
    if include_clicked
        && let Some(message_id) = open_message_id
        && !page_messages.iter().any(|id| id == message_id)
        && let Some(card) = cards.get(clicked_page)
        && let Err(error) = platform.update_message(message_id, card).await
    {
        tracing::warn!("settings clicked card update failed: {error}");
    }
    if !page_messages.is_empty() && cards.len() > page_messages.len() {
        for card in cards.iter().skip(page_messages.len()) {
            let _ = platform.send_card("chat_id", &thread_key.chat_id, card).await;
        }
    }
}
