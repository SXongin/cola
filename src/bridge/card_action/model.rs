//! The `/model` picker card's navigation and pick clicks (spec #930).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::{ModelPickDecision, PickReply, PickTarget, classify_pick};
use crate::config::ThreadKey;

#[derive(Clone)]
struct ModelPageContext {
    page_token: Option<String>,
    clicked_page: usize,
}

impl ModelPageContext {
    fn from_value(value: &Value) -> Self {
        Self {
            page_token: value
                .get("picker_page_token")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            clicked_page: value.get("picker_page").and_then(Value::as_u64).unwrap_or(0) as usize,
        }
    }
}

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        let core = Arc::clone(&app.core);
        let surface_deadline = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
        let thread_key = thread_key_from_value(value);
        let page_context = ModelPageContext::from_value(value);
        let level = value.get("level").and_then(Value::as_str).unwrap_or("");
        let has_registered_choice = value.get("picker_token").is_some();
        let is_config_option = has_registered_choice
            || level.starts_with(crate::feishu::card::picker::PICKER_LEVEL_CONFIG_OPTION_PREFIX);
        let open_message_id = value
            .get("open_message_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let use_spawn = is_config_option
            || has_registered_choice
            || core.client.client_kind() == crate::config::ClientKind::Acp;
        if !use_spawn {
            return run_action(core, value.clone(), deadline, surface_deadline).await;
        }
        let value_owned = value.clone();
        let mut work = tokio::spawn(run_action(
            Arc::clone(&core),
            value_owned,
            deadline,
            surface_deadline,
        ));
        match tokio::time::timeout_at(deadline, &mut work).await {
            Ok(Ok(result)) => {
                if is_config_option {
                    finish_fast_model_pick(
                        &core,
                        &thread_key,
                        &page_context,
                        open_message_id.as_deref(),
                        deadline,
                        result,
                    )
                    .await
                } else {
                    result
                }
            }
            Ok(Err(_)) => Some(CardActionResult {
                card: None,
                toast: Some("⚠️ 模型操作失败，请重试。".to_string()),
            }),
            Err(_) => {
                spawn_slow_model_completion(
                    &core,
                    thread_key.clone(),
                    page_context.clone(),
                    open_message_id,
                    is_config_option,
                    work,
                );
                Some(CardActionResult {
                    card: Some(crate::feishu::card::picker::build_model_progress_card()),
                    toast: Some("正在更新模型…".to_string()),
                })
            }
        }
    })
}

fn spawn_slow_model_completion(
    core: &Arc<SharedCore>,
    thread_key: ThreadKey,
    page_context: ModelPageContext,
    open_message_id: Option<String>,
    is_config_option: bool,
    work: tokio::task::JoinHandle<Option<CardActionResult>>,
) {
    let core = Arc::clone(core);
    tokio::spawn(async move {
        let Ok(result) = work.await else {
            return;
        };
        let Some(message_id) = open_message_id else {
            return;
        };
        let card = match result {
            Some(mut result) => {
                let success = result
                    .toast
                    .as_deref()
                    .is_some_and(|text| text.starts_with("Model:"));
                if is_config_option && success {
                    let refresh =
                        prepare_model_pages(&core, &thread_key, &page_context, Some(&message_id), None).await;
                    apply_model_refresh(Arc::clone(&core), thread_key, refresh, Some(message_id.clone()))
                        .await;
                    None
                } else {
                    result.card.take().or_else(|| {
                        result
                            .toast
                            .map(|text| crate::feishu::card::picker::build_model_error_card(&text))
                    })
                }
            }
            None => Some(crate::feishu::card::picker::build_model_error_card(
                "当前 Agent Client 不提供模型选择，`/model` 不可用。",
            )),
        };
        if let Some(card) = card {
            let _ = core.feishu.update_message(&message_id, &card).await;
        }
    });
}

struct ModelPageRefresh {
    cards: Vec<Value>,
    clicked_card: Value,
    open_message_id: Option<String>,
    clicked_page: usize,
    token: Option<String>,
    action_seq: u64,
    growth_pages: Vec<usize>,
}

async fn finish_fast_model_pick(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    page: &ModelPageContext,
    open_message_id: Option<&str>,
    deadline: Instant,
    result: Option<CardActionResult>,
) -> Option<CardActionResult> {
    let mut result = result?;
    if !result
        .toast
        .as_deref()
        .is_some_and(|text| text.starts_with("Model:"))
    {
        return Some(result);
    }
    match tokio::time::timeout_at(
        deadline,
        prepare_model_pages(core, thread_key, page, open_message_id, Some(deadline)),
    )
    .await
    {
        Ok(refresh) => {
            result.card = Some(refresh.clicked_card.clone());
            let core_for_patch = Arc::clone(core);
            let thread_for_patch = thread_key.clone();
            tokio::spawn(async move {
                apply_model_refresh(core_for_patch, thread_for_patch, refresh, None).await;
            });
        }
        Err(_) => {
            let core_for_patch = Arc::clone(core);
            let thread_for_patch = thread_key.clone();
            let page = page.clone();
            let open = open_message_id.map(str::to_string);
            tokio::spawn(async move {
                let refresh =
                    prepare_model_pages(&core_for_patch, &thread_for_patch, &page, open.as_deref(), None)
                        .await;
                apply_model_refresh(core_for_patch, thread_for_patch, refresh, open).await;
            });
        }
    }
    Some(result)
}

async fn prepare_model_pages(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    page: &ModelPageContext,
    open_message_id: Option<&str>,
    deadline: Option<Instant>,
) -> ModelPageRefresh {
    let handles = core.command_handles();
    let surface =
        match crate::feishu::card::command::model_surface(&handles, thread_key, None, None, deadline).await {
            Ok(surface) => surface,
            Err(error) => {
                return ModelPageRefresh {
                    cards: Vec::new(),
                    clicked_card: crate::feishu::card::picker::build_model_error_card(&format!("⚠️ {error}")),
                    open_message_id: open_message_id.map(str::to_string),
                    clicked_page: page.clicked_page,
                    token: None,
                    action_seq: 0,
                    growth_pages: Vec::new(),
                };
            }
        };
    let built =
        crate::feishu::card::picker::build_model_surface_cards_with_choices(thread_key, &surface, false);
    let crate::feishu::card::picker::PickerCards {
        mut cards,
        choices,
        page_token: built_token,
    } = built;
    core.picker_choices.register(thread_key, choices);
    let claim = core.picker_choices.claim_model_refresh(
        thread_key,
        built_token.as_deref(),
        page.page_token.as_deref(),
        open_message_id,
        page.clicked_page,
        cards.len(),
    );
    if cards.len() > 1
        && let Some(token) = claim.token.as_deref()
    {
        crate::feishu::card::picker::annotate_model_pages(&mut cards, token);
    }
    if let Some(token) = claim.token.as_deref() {
        core.picker_choices
            .set_latest_model_cards(thread_key, token, claim.action_seq, cards.clone());
    }
    let clicked_card = cards.get(page.clicked_page).cloned().unwrap_or_else(|| {
        crate::feishu::card::picker::build_model_error_card("⚠️ 此模型页已合并，请重新发送 `/model`。")
    });
    ModelPageRefresh {
        cards,
        clicked_card,
        open_message_id: open_message_id.map(str::to_string),
        clicked_page: page.clicked_page,
        token: claim.token,
        action_seq: claim.action_seq,
        growth_pages: claim.growth_pages,
    }
}

fn model_page_stale_card() -> Value {
    crate::feishu::card::picker::build_model_error_card("⚠️ 此模型页已合并，请重新发送 `/model`。")
}

async fn patch_model_pages(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    token: &str,
    refresh: &ModelPageRefresh,
    patch_clicked: Option<&str>,
) {
    let Some(slots) = core.picker_choices.page_slots(thread_key, token) else {
        return;
    };
    let mut seen = std::collections::HashSet::new();
    let mut patched_clicked = false;
    for (index, slot) in slots.iter().enumerate() {
        let Some(id) = slot.written_id() else {
            continue;
        };
        let id = id.to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let is_open = refresh.open_message_id.as_deref() == Some(id.as_str());
        if is_open && patch_clicked.is_none() {
            continue;
        }
        if !core
            .picker_choices
            .is_latest_action(thread_key, token, refresh.action_seq)
        {
            return;
        }
        let page_index = if is_open { refresh.clicked_page } else { index };
        let card = refresh
            .cards
            .get(page_index)
            .cloned()
            .unwrap_or_else(model_page_stale_card);
        if let Err(error) = core.feishu.update_message(&id, &card).await {
            tracing::warn!("model sibling page update failed: {error}");
        }
        if is_open {
            patched_clicked = true;
        }
    }
    if let Some(message_id) = patch_clicked
        && !patched_clicked
        && !seen.contains(message_id)
        && core
            .picker_choices
            .is_latest_action(thread_key, token, refresh.action_seq)
        && let Err(error) = core
            .feishu
            .update_message(message_id, &refresh.clicked_card)
            .await
    {
        tracing::warn!("model clicked page update failed: {error}");
    }
}

async fn apply_model_refresh(
    core: Arc<SharedCore>,
    thread_key: ThreadKey,
    refresh: ModelPageRefresh,
    patch_clicked: Option<String>,
) {
    let Some(token) = refresh.token.clone() else {
        if let Some(message_id) = patch_clicked
            && let Err(error) = core
                .feishu
                .update_message(&message_id, &refresh.clicked_card)
                .await
        {
            tracing::warn!("model clicked page update failed: {error}");
        }
        return;
    };
    let Some(lock) = core.picker_choices.refresh_lock(&thread_key, &token) else {
        return;
    };
    let _guard = lock.lock().await;
    if core
        .picker_choices
        .is_latest_action(&thread_key, &token, refresh.action_seq)
    {
        patch_model_pages(&core, &thread_key, &token, &refresh, patch_clicked.as_deref()).await;
    }
    for index in &refresh.growth_pages {
        let Some(slots) = core.picker_choices.page_slots(&thread_key, &token) else {
            break;
        };
        let Some(slot) = slots.get(*index) else {
            continue;
        };
        if !matches!(slot, crate::bridge::picker_choices::PickerPageSlot::InFlight) {
            continue;
        }
        if let Some(count) = core.picker_choices.latest_model_page_count(&thread_key, &token)
            && *index >= count
        {
            core.picker_choices.mark_page_missing(&thread_key, &token, *index);
            continue;
        }
        let card = core
            .picker_choices
            .latest_model_page(&thread_key, &token, *index)
            .or_else(|| refresh.cards.get(*index).cloned());
        let Some(card) = card else {
            core.picker_choices.mark_page_missing(&thread_key, &token, *index);
            continue;
        };
        let sent = match refresh.open_message_id.as_deref() {
            Some(reply_to) => core.feishu.reply_card(reply_to, &card).await,
            None => core.feishu.send_card("chat_id", &thread_key.chat_id, &card).await,
        };
        match sent {
            Ok(message_id) => {
                core.picker_choices
                    .complete_page(&thread_key, &token, *index, message_id);
            }
            Err(error) => {
                tracing::warn!("model growth page send failed: {error}");
                if error.is_definite_non_delivery() || error.is_rate_limited() {
                    core.picker_choices.mark_page_missing(&thread_key, &token, *index);
                } else {
                    core.picker_choices
                        .mark_page_ambiguous(&thread_key, &token, *index);
                }
            }
        }
    }
}

fn resolve_model_choice(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    value: &Value,
) -> Result<(String, String), CardActionResult> {
    if let (Some(token), Some(choice)) = (
        value.get("picker_token").and_then(Value::as_str),
        value.get("picker_choice").and_then(Value::as_str),
    ) {
        return match core.picker_choices.resolve(token, thread_key, choice) {
            Some(target) => Ok((target.level.unwrap_or_default(), target.value)),
            None => {
                let text = "此模型选择已过期，请重新发送 `/model`。";
                Err(CardActionResult {
                    card: Some(crate::feishu::card::picker::build_model_error_card(text)),
                    toast: Some(text.to_string()),
                })
            }
        };
    }
    Ok((
        value
            .get("level")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        value
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    ))
}

async fn run_action(
    core: Arc<SharedCore>,
    value: Value,
    deadline: Instant,
    surface_deadline: Instant,
) -> Option<CardActionResult> {
    let thread_key = thread_key_from_value(&value);
    if let Some(token) = value.get("picker_page_token").and_then(Value::as_str) {
        let valid = core
            .picker_choices
            .page_slots(&thread_key, token)
            .is_some_and(|slots| {
                value
                    .get("open_message_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .is_none_or(|id| slots.iter().any(|slot| slot.written_id() == Some(id)))
            });
        if !valid {
            let text = "此模型卡片已过期，请重新发送 `/model`。";
            return Some(CardActionResult {
                card: Some(crate::feishu::card::picker::build_model_error_card(text)),
                toast: Some(text.to_string()),
            });
        }
    }
    let (level, picked) = match resolve_model_choice(&core, &thread_key, &value) {
        Ok(resolved) => resolved,
        Err(result) => return Some(result),
    };
    let settings = core.session_settings(&thread_key).await;
    let session_id = settings
        .as_ref()
        .and_then(|settings| settings.session_id.as_deref());
    let directory = settings
        .as_ref()
        .map(|settings| settings.directory.as_str())
        .filter(|directory| !directory.is_empty());
    match core.client.session_supports_model(session_id, directory).await {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            return Some(CardActionResult {
                card: None,
                toast: Some(format!("⚠️ {error}")),
            });
        }
    }
    if let Some(option_id) =
        level.strip_prefix(crate::feishu::card::picker::PICKER_LEVEL_CONFIG_OPTION_PREFIX)
    {
        return Some(pick_config_option(&core, &thread_key, option_id, &picked).await);
    }
    if level == crate::feishu::card::picker::PICKER_LEVEL_PROVIDER {
        let back = core.client.has_provider_navigation()
            && picked != crate::feishu::card::picker::PICKER_BACK_TO_PROVIDERS;
        let (scope, selected) = if back {
            (Some("provider"), Some(picked.as_str()))
        } else {
            (None, None)
        };
        let handles = core.command_handles();
        let surface = match crate::feishu::card::command::model_surface(
            &handles,
            &thread_key,
            scope,
            selected,
            Some(surface_deadline),
        )
        .await
        {
            Ok(surface) => surface,
            Err(error) => {
                let text = format!("⚠️ {error}");
                return Some(CardActionResult {
                    card: Some(crate::feishu::card::picker::build_model_error_card(&text)),
                    toast: Some(text),
                });
            }
        };
        let built =
            crate::feishu::card::picker::build_model_surface_cards_with_choices(&thread_key, &surface, back);
        let open_message_id = value
            .get("open_message_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        return Some(picker_pages_result(&core, &thread_key, built, open_message_id).await);
    }
    Some(pick_model_ref(&core, &thread_key, &picked, deadline).await)
}

async fn pick_config_option(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    option_id: &str,
    picked: &str,
) -> CardActionResult {
    let Some(settings) = core.session_settings(thread_key).await else {
        return CardActionResult {
            card: None,
            toast: Some(format!(
                "⚠️ {}还没有会话，先用 `/new` 或 `/dir` 创建。",
                crate::bridge::display::feishu_side_label(thread_key)
            )),
        };
    };
    let Some(session_id) = settings.session_id.as_deref() else {
        return CardActionResult {
            card: None,
            toast: Some("⚠️ 模型选择仅适用于当前活动的会话。".to_string()),
        };
    };
    let value = crate::backend::types::SessionConfigOptionValue::Select(picked.to_string());
    match core
        .client
        .set_session_config_option(session_id, option_id, &value, Some(&settings.directory))
        .await
    {
        Ok(Some(_)) => CardActionResult {
            card: None,
            toast: Some(format!("Model: {picked}（已更新）")),
        },
        Ok(None) => CardActionResult {
            card: None,
            toast: Some(crate::bridge::command::capability_unavailable(
                &core.command_handles(),
                "不提供模型选择",
                "/model",
            )),
        },
        Err(error) => CardActionResult {
            card: None,
            toast: Some(format!("⚠️ 切换模型失败：{error}")),
        },
    }
}

async fn pick_model_ref(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    picked: &str,
    deadline: Instant,
) -> CardActionResult {
    let Some(parsed) = crate::backend::parsing::parse_model(picked) else {
        return CardActionResult {
            card: None,
            toast: Some("模型格式应为 <provider>/<model>".to_string()),
        };
    };
    let (target, pending_target, provider_fact) = match core
        .sessions_handle()
        .model_pick_decision(&core.client, thread_key, &parsed.provider_id)
        .await
    {
        ModelPickDecision::Refuse(text) => {
            return CardActionResult {
                card: None,
                toast: Some(text),
            };
        }
        ModelPickDecision::Record {
            target,
            provider_fact,
        } => {
            let pending = matches!(target, PickTarget::Pending(_));
            (target, pending, provider_fact)
        }
    };
    let outcome = match target {
        PickTarget::Live(session_id) => {
            core.pick_model_expecting(
                thread_key,
                Some(&session_id),
                provider_fact,
                picked,
                Some(deadline),
            )
            .await
        }
        PickTarget::Pending(epoch) => {
            core.sessions_handle()
                .pick_pending_model(
                    &core.client,
                    thread_key,
                    epoch,
                    provider_fact,
                    picked,
                    Some(deadline),
                )
                .await
        }
    };
    let cleared_variant = match classify_pick(
        outcome,
        "模型",
        crate::bridge::display::feishu_side_label(thread_key),
    ) {
        PickReply::Applied { cleared_variant } => cleared_variant,
        PickReply::Failed(text) => {
            return CardActionResult {
                card: None,
                toast: Some(text),
            };
        }
    };
    let extra = cleared_variant
        .map(|v| format!("（已清除思考等级 `{v}`：新模型不支持）"))
        .unwrap_or_default();
    let toast = if pending_target {
        format!("Model: {picked}（将在会话创建时生效）{extra}")
    } else if core.client.owns_next_turn_pending() {
        format!("Model: {picked}（已记录：将在下一条新消息生效）{extra}")
    } else {
        format!("Model: {picked}（下一条消息开始生效）{extra}")
    };
    CardActionResult {
        card: None,
        toast: Some(toast),
    }
}

async fn picker_pages_result(
    core: &Arc<SharedCore>,
    thread_key: &ThreadKey,
    built: crate::feishu::card::picker::PickerCards,
    open_message_id: Option<&str>,
) -> CardActionResult {
    let crate::feishu::card::picker::PickerCards {
        cards,
        choices,
        page_token,
    } = built;
    core.picker_choices.register(thread_key, choices);
    if let Some(token) = page_token.as_deref() {
        core.picker_choices.register_pages(thread_key, token, cards.len());
    }
    let mut cards = cards.into_iter();
    let Some(first) = cards.next() else {
        return CardActionResult {
            card: None,
            toast: None,
        };
    };
    if let Some(token) = page_token.as_deref() {
        if let Some(message_id) = open_message_id {
            core.picker_choices
                .complete_page(thread_key, token, 0, message_id.to_string());
        } else {
            core.picker_choices.mark_page_ambiguous(thread_key, token, 0);
        }
    }
    let mut failure = None;
    for (offset, card) in cards.enumerate() {
        let index = offset + 1;
        match core.feishu.send_card("chat_id", &thread_key.chat_id, &card).await {
            Ok(message_id) => {
                if let Some(token) = page_token.as_deref() {
                    core.picker_choices
                        .complete_page(thread_key, token, index, message_id);
                }
            }
            Err(error) => {
                if let Some(token) = page_token.as_deref() {
                    core.picker_choices
                        .fail_page_send(thread_key, token, index, &error);
                    core.picker_choices
                        .abort_unsent_pages(thread_key, token, index + 1);
                }
                failure = Some(error);
                break;
            }
        }
    }
    CardActionResult {
        card: Some(first),
        toast: failure.map(|error| format!("⚠️ 部分模型页发送失败：{error}")),
    }
}
