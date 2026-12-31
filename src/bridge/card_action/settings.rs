//! `/settings` Session Config Option selection clicks (ADR-0147).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::SessionConfigOptionValue;
use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::settings_pages::{PageSlot, PageTokenError, SettingsPageOwner, SettingsPageStore};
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

fn stale_result(text: &str) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: Some(build_settings_error_card(text)),
        toast: Some(text.to_string()),
    })
}

#[derive(Clone)]
struct ParsedClick {
    thread_key: crate::config::ThreadKey,
    choice_key: String,
    page: usize,
    page_token: String,
}

#[derive(Clone)]
struct SettingsClick {
    thread_key: crate::config::ThreadKey,
    session_id: String,
    option_id: String,
    option_value: SessionConfigOptionValue,
    page: usize,
    page_token: String,
}

enum SettingsWork {
    Updated { cards: Vec<Value>, clicked_page: usize },
    Superseded,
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

fn parse_click(value: &Value) -> Result<ParsedClick, String> {
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    if op != SETTINGS_OP_SELECT {
        return Err("⚠️ 未知的会话设置操作。".into());
    }
    let choice_key = value
        .get("choice")
        .and_then(Value::as_str)
        .filter(|choice| !choice.is_empty())
        .ok_or_else(|| "⚠️ 此设置卡片已过期，请重新发送 `/settings`。".to_string())?
        .to_string();
    let page = value
        .get("page")
        .and_then(Value::as_u64)
        .map(|page| page as usize)
        .unwrap_or(0);
    let page_token = value
        .get("page_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "⚠️ 此设置卡片已过期，请重新发送 `/settings`。".to_string())?
        .to_string();
    Ok(ParsedClick {
        thread_key: thread_key_from_value(value),
        choice_key,
        page,
        page_token,
    })
}

async fn perform_select(core: Arc<SharedCore>, click: SettingsClick, action_seq: u64) -> SettingsWork {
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
    if !handles
        .settings_pages
        .is_latest_action(&click.page_token, action_seq)
    {
        return SettingsWork::Superseded;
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
    // Serialize the support-check-to-write window per Session: a newer click
    // may have started while this one awaited support. Once the write lock is
    // held, a superseded older click skips its write entirely; if it was
    // already writing, serialization makes the newer click write and reconcile
    // last. Either way a stale value never lands after the latest one.
    let write_lock = handles.settings_pages.session_write_lock(&click.session_id);
    let _write = write_lock.lock().await;
    if !handles
        .settings_pages
        .is_latest_action(&click.page_token, action_seq)
    {
        return SettingsWork::Superseded;
    }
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
        .set_session_config_option(
            &click.session_id,
            &click.option_id,
            &click.option_value,
            Some(&current.directory),
        )
        .await
    {
        Ok(Some(options)) => {
            let built =
                build_settings_cards(&click.thread_key, &click.session_id, &options, &click.page_token);
            let cards = built.cards;
            if !handles
                .settings_pages
                .set_choices_if_latest(&click.page_token, action_seq, built.choices)
            {
                return SettingsWork::Superseded;
            }
            if !handles
                .settings_pages
                .set_render_if_latest(&click.page_token, action_seq, cards.clone())
            {
                return SettingsWork::Superseded;
            }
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
    let parsed = match parse_click(value) {
        Ok(click) => click,
        Err(text) => return stale_result(&text),
    };
    let (action_seq, owner, option_id, option_value) = match app.core.settings_pages.begin_action_click(
        &parsed.page_token,
        &parsed.thread_key,
        &parsed.choice_key,
    ) {
        Ok((seq, owner, option_id, option_value)) => (seq, owner, option_id, option_value),
        Err(PageTokenError::Unknown) => {
            return stale_result("⚠️ 此设置卡片已过期，请重新发送 `/settings`。");
        }
        Err(PageTokenError::WrongOwner) => {
            return stale_result("⚠️ 此设置卡片属于其他会话，请重新发送 `/settings`。");
        }
        Err(PageTokenError::StaleChoice) => {
            return stale_result("⚠️ 此设置卡片已过期，请重新发送 `/settings`。");
        }
    };
    let click = SettingsClick {
        thread_key: parsed.thread_key,
        session_id: owner.session_id.clone(),
        option_id,
        option_value,
        page: parsed.page,
        page_token: parsed.page_token,
    };
    let open_message_id = value
        .get("open_message_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let token = click.page_token.clone();
    let thread_key = click.thread_key.clone();
    let mut work = tokio::spawn(perform_select(Arc::clone(&app.core), click, action_seq));
    match tokio::time::timeout_at(deadline, &mut work).await {
        Ok(Ok(SettingsWork::Updated { cards, clicked_page })) => {
            if !app.core.settings_pages.is_latest_action(&token, action_seq) {
                return Some(CardActionResult {
                    card: None,
                    toast: Some("⚠️ 设置已由最新操作更新，请查看最新卡片。".to_string()),
                });
            }
            let platform = Arc::clone(&app.core.feishu);
            let store = Arc::clone(&app.core.settings_pages);
            let cards_for_patch = cards.clone();
            let open = open_message_id.clone();
            let owner_for_patch = owner.clone();
            tokio::spawn(async move {
                patch_settings_pages(SettingsPagePatch {
                    platform,
                    store,
                    token,
                    action_seq,
                    owner: owner_for_patch,
                    thread_key,
                    cards: cards_for_patch,
                    clicked_page,
                    open_message_id: open,
                    include_clicked: false,
                })
                .await;
            });
            Some(CardActionResult {
                card: cards.get(clicked_page).cloned(),
                toast: Some("已更新会话设置".to_string()),
            })
        }
        Ok(Ok(SettingsWork::Superseded)) => Some(CardActionResult {
            card: None,
            toast: Some("⚠️ 设置已由最新操作更新，请查看最新卡片。".to_string()),
        }),
        Ok(Ok(SettingsWork::ActionResult(result))) => result,
        Ok(Err(_)) => toast("⚠️ 更新会话设置失败，请重试。"),
        Err(_) => {
            spawn_slow_completion(
                SettingsSlowCompletion {
                    platform: Arc::clone(&app.core.feishu),
                    store: Arc::clone(&app.core.settings_pages),
                    token,
                    action_seq,
                    owner,
                    thread_key,
                    open_message_id,
                },
                work,
            );
            Some(CardActionResult {
                card: Some(build_settings_progress_card()),
                toast: Some("正在更新会话设置…".to_string()),
            })
        }
    }
}

struct SettingsSlowCompletion {
    platform: Arc<dyn crate::feishu::Platform>,
    store: Arc<SettingsPageStore>,
    token: String,
    action_seq: u64,
    owner: SettingsPageOwner,
    thread_key: crate::config::ThreadKey,
    open_message_id: Option<String>,
}

fn spawn_slow_completion(slow: SettingsSlowCompletion, work: tokio::task::JoinHandle<SettingsWork>) {
    tokio::spawn(async move {
        let Ok(outcome) = work.await else {
            return;
        };
        if !slow.store.is_latest_action(&slow.token, slow.action_seq) {
            return;
        }
        match outcome {
            SettingsWork::Updated { cards, clicked_page } => {
                patch_settings_pages(SettingsPagePatch {
                    platform: slow.platform,
                    store: slow.store,
                    token: slow.token,
                    action_seq: slow.action_seq,
                    owner: slow.owner,
                    thread_key: slow.thread_key,
                    cards,
                    clicked_page,
                    open_message_id: slow.open_message_id,
                    include_clicked: true,
                })
                .await;
            }
            SettingsWork::Superseded => {}
            SettingsWork::ActionResult(Some(result)) => {
                let card = result
                    .card
                    .or_else(|| result.toast.as_deref().map(build_settings_error_card));
                if let (Some(card), Some(message_id)) = (card, slow.open_message_id.as_deref()) {
                    let _ = slow.platform.update_message(message_id, &card).await;
                }
            }
            SettingsWork::ActionResult(None) => {
                if let Some(message_id) = slow.open_message_id.as_deref() {
                    let card =
                        build_settings_error_card("当前 Agent Client 不提供会话设置，`/settings` 不可用。");
                    let _ = slow.platform.update_message(message_id, &card).await;
                }
            }
        }
    });
}

struct SettingsPagePatch {
    platform: Arc<dyn crate::feishu::Platform>,
    store: Arc<SettingsPageStore>,
    token: String,
    action_seq: u64,
    owner: SettingsPageOwner,
    thread_key: crate::config::ThreadKey,
    cards: Vec<Value>,
    clicked_page: usize,
    open_message_id: Option<String>,
    include_clicked: bool,
}

async fn patch_settings_pages(patch: SettingsPagePatch) {
    let SettingsPagePatch {
        platform,
        store,
        token,
        action_seq,
        owner,
        thread_key,
        cards,
        clicked_page,
        open_message_id,
        include_clicked,
    } = patch;
    let Some(lock) = store.action_lock(&token) else {
        return;
    };
    let _guard = lock.lock().await;
    let token = token.as_str();
    let open_message_id = open_message_id.as_deref();
    if !store.is_latest_action(token, action_seq) {
        return;
    }
    let Ok(mut slots) = store.lookup(token, &owner) else {
        return;
    };
    let mut patched_clicked = false;
    for (index, slot) in slots.iter().enumerate() {
        if !store.is_latest_action(token, action_seq) {
            return;
        }
        let PageSlot::Written(message_id) = slot else {
            continue;
        };
        if !include_clicked && open_message_id == Some(message_id.as_str()) {
            continue;
        }
        let card = cards
            .get(index)
            .cloned()
            .or_else(|| {
                (include_clicked && open_message_id == Some(message_id.as_str()))
                    .then(|| cards.get(clicked_page).cloned())
                    .flatten()
            })
            .unwrap_or_else(build_settings_stale_page_card);
        if let Err(error) = platform.update_message(message_id, &card).await {
            tracing::warn!("settings page update failed: {error}");
        }
        if open_message_id == Some(message_id.as_str()) {
            patched_clicked = true;
        }
    }
    if include_clicked
        && !patched_clicked
        && let Some(message_id) = open_message_id
        && let Some(card) = cards.get(clicked_page)
        && let Err(error) = platform.update_message(message_id, card).await
    {
        tracing::warn!("settings clicked card update failed: {error}");
    }
    for (index, card) in cards.iter().enumerate() {
        if !store.is_latest_action(token, action_seq) {
            break;
        }
        if slots.len() <= index {
            slots.resize(index + 1, PageSlot::Missing);
        }
        if !matches!(slots[index], PageSlot::Missing) {
            continue;
        }
        if !store.reserve_page_slot(token, index) {
            continue;
        }
        let sent = match open_message_id {
            Some(reply_to) => platform.reply_card(reply_to, card).await,
            None => platform.send_card("chat_id", &thread_key.chat_id, card).await,
        };
        match sent {
            Ok(id) => {
                slots[index] = PageSlot::Written(id.clone());
                store.complete_page_slot(token, index, PageSlot::Written(id));
            }
            Err(error) => {
                let slot = if error.is_definite_non_delivery() || error.is_rate_limited() {
                    PageSlot::Missing
                } else {
                    PageSlot::Ambiguous
                };
                tracing::warn!("settings extra page send failed: {error}");
                slots[index] = slot.clone();
                store.complete_page_slot(token, index, slot);
                break;
            }
        }
    }
}
