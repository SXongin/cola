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
                let platform = Arc::clone(&core.feishu);
                let slow_thread_key = thread_key.clone();
                let slow_page_context = page_context.clone();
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
                                let refresh = prepare_model_pages(
                                    &core,
                                    &slow_thread_key,
                                    &slow_page_context,
                                    Some(&message_id),
                                    None,
                                )
                                .await;
                                let clicked = refresh.clicked_card.clone();
                                apply_model_refresh(Arc::clone(&core), slow_thread_key.clone(), refresh)
                                    .await;
                                Some(clicked)
                            } else {
                                result.card.take().or_else(|| {
                                    result.toast.map(|text| {
                                        crate::feishu::card::picker::build_model_error_card(&text)
                                    })
                                })
                            }
                        }
                        None => Some(crate::feishu::card::picker::build_model_error_card(
                            "当前 Agent Client 不提供模型选择，`/model` 不可用。",
                        )),
                    };
                    if let Some(card) = card {
                        let _ = platform.update_message(&message_id, &card).await;
                    }
                });
                Some(CardActionResult {
                    card: Some(crate::feishu::card::picker::build_model_progress_card()),
                    toast: Some("正在更新模型…".to_string()),
                })
            }
        }
    })
}

struct ModelPageRefresh {
    clicked_card: Value,
    sibling_patches: Vec<(String, Value)>,
    growth_pages: Vec<(usize, Value)>,
    open_message_id: Option<String>,
    new_page_token: Option<String>,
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
                apply_model_refresh(core_for_patch, thread_for_patch, refresh).await;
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
                let clicked = refresh.clicked_card.clone();
                apply_model_refresh(Arc::clone(&core_for_patch), thread_for_patch, refresh).await;
                if let Some(message_id) = open {
                    let _ = core_for_patch.feishu.update_message(&message_id, &clicked).await;
                }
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
                    clicked_card: crate::feishu::card::picker::build_model_error_card(&format!("⚠️ {error}")),
                    sibling_patches: Vec::new(),
                    growth_pages: Vec::new(),
                    open_message_id: open_message_id.map(str::to_string),
                    new_page_token: None,
                };
            }
        };
    let built =
        crate::feishu::card::picker::build_model_surface_cards_with_choices(thread_key, &surface, false);
    let crate::feishu::card::picker::PickerCards {
        cards,
        choices,
        page_token,
    } = built;
    core.picker_choices.register(thread_key, choices);

    let old_slots = page
        .page_token
        .as_deref()
        .and_then(|token| core.picker_choices.page_slots(thread_key, token));
    let old_page_count = old_slots
        .as_ref()
        .map(Vec::len)
        .or_else(|| page.page_token.is_none().then_some(1));
    let mut targets = std::collections::HashMap::<String, usize>::new();
    if let Some(slots) = &old_slots {
        for (index, slot) in slots.iter().enumerate() {
            if let Some(id) = slot {
                let page_index = if open_message_id == Some(id.as_str()) {
                    page.clicked_page
                } else {
                    index
                };
                targets.insert(id.clone(), page_index);
            }
        }
    }
    if let Some(id) = open_message_id {
        targets.insert(id.to_string(), page.clicked_page);
    }

    let mut sibling_patches = Vec::new();
    for (message_id, index) in &targets {
        if open_message_id == Some(message_id.as_str())
            || (open_message_id.is_none() && *index == page.clicked_page)
        {
            continue;
        }
        let card = cards.get(*index).cloned().unwrap_or_else(|| {
            crate::feishu::card::picker::build_model_error_card("⚠️ 此模型页已合并，请重新发送 `/model`。")
        });
        sibling_patches.push((message_id.clone(), card));
    }

    let growth_pages = old_page_count
        .map(|old_count| {
            cards
                .iter()
                .enumerate()
                .skip(old_count)
                .map(|(index, card)| (index, card.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if cards.len() > 1
        && let Some(token) = page_token.as_deref()
    {
        let mut slots = vec![None; cards.len()];
        for (message_id, index) in &targets {
            if *index < cards.len() {
                slots[*index] = Some(message_id.clone());
            }
        }
        core.picker_choices.register_page_slots(thread_key, token, slots);
    }

    let clicked_card = cards.get(page.clicked_page).cloned().unwrap_or_else(|| {
        crate::feishu::card::picker::build_model_error_card("⚠️ 此模型页已合并，请重新发送 `/model`。")
    });
    ModelPageRefresh {
        clicked_card,
        sibling_patches,
        growth_pages,
        open_message_id: open_message_id.map(str::to_string),
        new_page_token: page_token,
    }
}

async fn apply_model_refresh(core: Arc<SharedCore>, thread_key: ThreadKey, refresh: ModelPageRefresh) {
    for (message_id, card) in refresh.sibling_patches {
        if let Err(error) = core.feishu.update_message(&message_id, &card).await {
            tracing::warn!("model sibling page update failed: {error}");
        }
    }
    for (index, card) in refresh.growth_pages {
        let sent = match refresh.open_message_id.as_deref() {
            Some(reply_to) => core.feishu.reply_card(reply_to, &card).await,
            None => core.feishu.send_card("chat_id", &thread_key.chat_id, &card).await,
        };
        match sent {
            Ok(message_id) => {
                if let Some(token) = refresh.new_page_token.as_deref() {
                    core.picker_choices
                        .complete_page(&thread_key, token, index, message_id);
                }
            }
            Err(error) => tracing::warn!("model growth page send failed: {error}"),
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
    if let Some(token) = value.get("picker_page_token").and_then(Value::as_str)
        && core.picker_choices.page_slots(&thread_key, token).is_none()
    {
        let text = "此模型卡片已过期，请重新发送 `/model`。";
        return Some(CardActionResult {
            card: Some(crate::feishu::card::picker::build_model_error_card(text)),
            toast: Some(text.to_string()),
        });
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
    if let (Some(token), Some(message_id)) = (page_token.as_deref(), open_message_id) {
        core.picker_choices
            .complete_page(thread_key, token, 0, message_id.to_string());
    }
    for (offset, card) in cards.enumerate() {
        if let Ok(message_id) = core.feishu.send_card("chat_id", &thread_key.chat_id, &card).await
            && let Some(token) = page_token.as_deref()
        {
            core.picker_choices
                .complete_page(thread_key, token, offset + 1, message_id);
        }
    }
    CardActionResult {
        card: Some(first),
        toast: None,
    }
}
