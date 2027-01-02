//! The `/think` picker's pick and clear clicks (ADR-0020).

use std::sync::Arc;

use tokio::time::Instant;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::{PickReply, classify_pick};
use crate::feishu::ws::CARD_ACK_BUDGET;

/// A `/think` option pick: record the chosen variant and refresh the card so
/// the current selection updates. Best-effort validation: a pick is rejected
/// only when the effective model is resolvable AND positively lacks the variant
/// (ADR-0020); unknown models fall through to the server's
/// `VariantUnavailableError`.
pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        run_bounded(
            Arc::clone(&app.core),
            value.clone(),
            false,
            deadline,
            callback_started,
        )
        .await
    })
}

/// The dedicated `think_clear` control. Clearing is carried by the ACTION tag,
/// never a value word — a variant literally named like a clear verb stays
/// selectable (ADR-0020), so `clear` is a dispatch flag, not a value predicate.
pub(crate) fn run_clear<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        run_bounded(
            Arc::clone(&app.core),
            value.clone(),
            true,
            deadline,
            callback_started,
        )
        .await
    })
}

fn resolve_picked(
    core: &SharedCore,
    thread_key: &crate::config::ThreadKey,
    value: &serde_json::Value,
) -> Result<String, CardActionResult> {
    if let (Some(token), Some(choice)) = (
        value.get("picker_token").and_then(serde_json::Value::as_str),
        value.get("picker_choice").and_then(serde_json::Value::as_str),
    ) {
        return match core.picker_choices.resolve(token, thread_key, choice) {
            Some(target) => Ok(target.value),
            None => Err(CardActionResult {
                card: None,
                toast: Some("此思考等级选择已过期，请重新发送 `/think`。".to_string()),
            }),
        };
    }
    Ok(value
        .get("value")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string())
}

async fn run_bounded(
    core: Arc<SharedCore>,
    value: serde_json::Value,
    clear: bool,
    deadline: Instant,
    callback_started: Instant,
) -> Option<CardActionResult> {
    let thread_key = thread_key_from_value(&value);
    let picked = match resolve_picked(&core, &thread_key, &value) {
        Ok(picked) => picked,
        Err(result) => return Some(result),
    };
    let open_message_id = value
        .get("open_message_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let mut work = tokio::spawn(pick(Arc::clone(&core), thread_key, picked, clear));
    match tokio::time::timeout_at(deadline, &mut work).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Some(CardActionResult {
            card: None,
            toast: Some("⚠️ 思考等级操作失败，请重试。".to_string()),
        }),
        Err(_) => {
            let patch_after = callback_started + CARD_ACK_BUDGET;
            spawn_slow_completion(core, open_message_id, work, patch_after);
            Some(CardActionResult {
                card: Some(crate::feishu::card::picker::build_think_progress_card()),
                toast: Some("正在更新思考等级…".to_string()),
            })
        }
    }
}

fn spawn_slow_completion(
    core: Arc<SharedCore>,
    open_message_id: Option<String>,
    work: tokio::task::JoinHandle<Option<CardActionResult>>,
    patch_after: Instant,
) {
    tokio::spawn(async move {
        let Ok(result) = work.await else {
            return;
        };
        let Some(message_id) = open_message_id else {
            return;
        };
        let card = match result {
            Some(mut result) => result.card.take().unwrap_or_else(|| {
                crate::feishu::card::picker::build_think_error_card(
                    result.toast.as_deref().unwrap_or("⚠️ 思考等级更新失败。"),
                )
            }),
            None => crate::feishu::card::picker::build_think_error_card(
                "⚠️ 思考等级操作未完成，请重新打开 `/think`。",
            ),
        };
        if patch_after > Instant::now() {
            tokio::time::sleep_until(patch_after).await;
        }
        if let Err(error) = core.feishu.update_message(&message_id, &card).await {
            tracing::warn!("think result card update failed: {error}");
        }
    });
}

async fn pick_config_option(
    core: &std::sync::Arc<SharedCore>,
    thread_key: &crate::config::ThreadKey,
    settings: &crate::bridge::session::SessionSettings,
    option: crate::backend::types::SessionConfigOption,
    picked: String,
    clear: bool,
    directory: Option<&str>,
) -> Option<CardActionResult> {
    let toast = |text: String| {
        Some(CardActionResult {
            card: None,
            toast: Some(text),
        })
    };
    if clear || picked.is_empty() {
        return toast(
            "当前 Agent 通过会话配置提供思考等级，没有可清除的默认值；请直接选择等级。".to_string(),
        );
    }
    let choice = match crate::bridge::config_option_pick::resolve_choice(&option, &picked, "思考等级") {
        Ok(choice) => choice,
        Err(text) => return toast(text),
    };
    let session_id = settings
        .session_id
        .as_deref()
        .expect("a thought-level option belongs to a live session");
    if option.current_value.as_select() != Some(choice.value.as_str()) {
        let selected = crate::backend::types::SessionConfigOptionValue::Select(choice.value.clone());
        match core
            .client
            .set_session_config_option(session_id, &option.id, &selected, directory)
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                return toast(format!(
                    "当前 Agent Client（{}）不提供思考等级，`/think` 不可用。",
                    core.client.client_name()
                ));
            }
            Err(error) => return toast(format!("⚠️ 设置思考等级失败：{error}")),
        }
    }
    let label = crate::bridge::config_option_pick::choice_label(&choice);
    let (card, _error) = crate::feishu::card::command::think_card(&core.command_handles(), thread_key).await;
    Some(CardActionResult {
        card,
        toast: Some(format!("Thinking: {label}（已更新）")),
    })
}

async fn pick(
    core: Arc<SharedCore>,
    thread_key: crate::config::ThreadKey,
    picked: String,
    clear: bool,
) -> Option<CardActionResult> {
    let Some(settings) = core.session_settings(&thread_key).await else {
        return Some(CardActionResult {
            card: None,
            toast: Some(format!(
                "{}还没有会话",
                crate::bridge::display::feishu_side_label(&thread_key)
            )),
        });
    };
    let directory = (!settings.directory.is_empty()).then_some(settings.directory.as_str());
    let thought_option = match settings.session_id.as_deref() {
        Some(session_id) => {
            match core
                .client
                .session_thought_level_option(session_id, directory)
                .await
            {
                Ok(option) => option,
                Err(error) => {
                    return Some(CardActionResult {
                        card: None,
                        toast: Some(format!("⚠️ 读取思考等级失败：{error}")),
                    });
                }
            }
        }
        None => None,
    };
    if let Some(option) = thought_option {
        return pick_config_option(&core, &thread_key, &settings, option, picked, clear, directory).await;
    }
    if !clear
        && let Some((provider, model)) = core.effective_model(&settings).await
        && let Some(variants) = core.model_variants(&provider, &model).await
        && !variants.iter().any(|v| v == &picked)
    {
        return Some(CardActionResult {
            card: None,
            toast: Some(format!("当前模型 `{provider}/{model}` 不支持思考等级 `{picked}`")),
        });
    }
    match classify_pick(
        core.pick_think(&thread_key, if clear { None } else { Some(picked.clone()) })
            .await,
        "思考等级",
        crate::bridge::display::feishu_side_label(&thread_key),
    ) {
        PickReply::Applied { .. } => {}
        PickReply::Failed(text) => {
            return Some(CardActionResult {
                card: None,
                toast: Some(text),
            });
        }
    }
    let (card, _error) = crate::feishu::card::command::think_card(&core.command_handles(), &thread_key).await;
    Some(CardActionResult {
        card,
        toast: Some(if clear {
            "已清除思考等级（回到模型默认）".to_string()
        } else {
            format!("Thinking: {}（下一条消息开始生效）", picked)
        }),
    })
}
