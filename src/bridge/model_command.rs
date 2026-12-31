//! The `/model <name>` text command: the legacy provider/model override and
//! the ACP Session Config Option model pick (ADR-0147, ticket #1597).

use crate::bridge::command::capability_unavailable;
use crate::bridge::handles::{CommandHandles, PickReply, classify_pick};

/// How the config-option model route handled a `/model <name>` text command:
/// `Handled` owns the reply (success, refusal, or read error) and must never
/// fall through to the legacy provider/model override; `NotApplicable` means
/// the client exposes no config-option read (`Ok(None)`), so the legacy path
/// still applies.
enum ConfigOptionModelRoute {
    Handled,
    NotApplicable,
}

enum ConfigModelMatch<'a> {
    One(
        &'a crate::backend::types::SessionConfigOption,
        crate::backend::types::SessionConfigOptionChoice,
    ),
    Ambiguous(String),
    None,
}

fn match_config_model_option<'a>(
    options: &'a [crate::backend::types::SessionConfigOption],
    name: &str,
) -> ConfigModelMatch<'a> {
    let mut exact = Vec::new();
    let mut by_name = Vec::new();
    for option in options {
        for choice in option.choices() {
            if choice.value == name {
                exact.push((option, choice.clone()));
            }
            if choice.name == name {
                by_name.push((option, choice.clone()));
            }
        }
    }
    let matches = if exact.is_empty() { by_name } else { exact };
    if matches.len() > 1 {
        let choices = matches
            .iter()
            .map(|(option, choice)| format!("{} (`{}`) / `{}`", option.name, option.id, choice.value))
            .collect::<Vec<_>>()
            .join("、");
        return ConfigModelMatch::Ambiguous(format!(
            "⚠️ 模型 `{name}` 有多个匹配项（{choices}）；请改用唯一的模型值。"
        ));
    }
    match matches.into_iter().next() {
        Some((option, choice)) => ConfigModelMatch::One(option, choice),
        None => ConfigModelMatch::None,
    }
}

fn available_model_values(options: &[crate::backend::types::SessionConfigOption]) -> String {
    options
        .iter()
        .flat_map(|option| {
            option
                .choices()
                .into_iter()
                .map(move |choice| format!("{} / `{}`", option.name, choice.value))
        })
        .collect::<Vec<_>>()
        .join("、")
}

pub(crate) async fn handle_model_command(
    handles: &CommandHandles,
    name: String,
    thread_key: crate::config::ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    let settings = handles.flow.sessions.session_settings(&thread_key).await;
    let session_id = settings
        .as_ref()
        .and_then(|settings| settings.session_id.as_deref());
    let directory = settings
        .as_ref()
        .map(|settings| settings.directory.as_str())
        .filter(|directory| !directory.is_empty());
    match handles
        .flow
        .backend
        .session_supports_model(session_id, directory)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &capability_unavailable(handles, "不提供模型选择", "/model"),
                )
                .await?;
            return Ok(());
        }
        Err(error) => {
            handles
                .flow
                .platform
                .reply_text(message_id, &format!("⚠️ {error}"))
                .await?;
            return Ok(());
        }
    }
    if matches!(
        try_config_option_model(handles, &name, &thread_key, message_id).await?,
        ConfigOptionModelRoute::Handled
    ) {
        return Ok(());
    }
    let Some(parsed) = crate::backend::parsing::parse_model(&name) else {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!(
                    "⚠️ 模型格式应为 `<provider>/<model>`，例如 `/model opencode-go/deepseek-v4-flash`。\n收到：`{name}`"
                ),
            )
            .await?;
        return Ok(());
    };
    if handles
        .flow
        .sessions
        .session_settings(&thread_key)
        .await
        .is_none()
    {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!(
                    "⚠️ {}还没有会话，先用 `/new` 或 `/dir` 创建。",
                    crate::bridge::display::feishu_side_label(&thread_key)
                ),
            )
            .await?;
        return Ok(());
    }
    apply_legacy_model_pick(handles, name, thread_key, message_id, &parsed).await
}

async fn apply_legacy_model_pick(
    handles: &CommandHandles,
    name: String,
    thread_key: crate::config::ThreadKey,
    message_id: &str,
    parsed: &crate::backend::types::ModelInfo,
) -> crate::error::Result<()> {
    match handles
        .flow
        .sessions
        .model_pick_decision(&handles.flow.backend, &thread_key, &parsed.provider_id)
        .await
    {
        crate::bridge::handles::ModelPickDecision::Refuse(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
        }
        crate::bridge::handles::ModelPickDecision::Record {
            target,
            provider_fact,
        } => {
            let pending = matches!(target, crate::bridge::handles::PickTarget::Pending(_));
            let outcome = match target {
                crate::bridge::handles::PickTarget::Live(session_id) => {
                    handles
                        .flow
                        .sessions
                        .pick_model_expecting(
                            &handles.flow.backend,
                            &thread_key,
                            Some(&session_id),
                            provider_fact,
                            &name,
                            None,
                        )
                        .await
                }
                crate::bridge::handles::PickTarget::Pending(epoch) => {
                    handles
                        .flow
                        .sessions
                        .pick_pending_model(
                            &handles.flow.backend,
                            &thread_key,
                            epoch,
                            provider_fact,
                            &name,
                            None,
                        )
                        .await
                }
            };
            let reply = classify_pick(
                outcome,
                "模型",
                crate::bridge::display::feishu_side_label(&thread_key),
            );
            match reply {
                PickReply::Applied { cleared_variant } => {
                    let text = model_pick_text(
                        &name,
                        pending,
                        cleared_variant.as_deref(),
                        handles.flow.backend.owns_next_turn_pending(),
                    );
                    handles.flow.platform.reply_text(message_id, &text).await?;
                }
                PickReply::Failed(text) => {
                    handles.flow.platform.reply_text(message_id, &text).await?;
                }
            }
        }
    }
    Ok(())
}

fn model_pick_text(
    name: &str,
    pending: bool,
    cleared_variant: Option<&str>,
    owns_next_turn_pending: bool,
) -> String {
    if pending {
        let extra = cleared_variant
            .map(|v| format!("（已清除思考等级 `{v}`）"))
            .unwrap_or_default();
        return format!("Model: {name}（将在会话创建时生效）{extra}");
    }
    let extra = cleared_variant
        .map(|v| format!("（已清除思考等级 `{v}`：新模型不支持）"))
        .unwrap_or_default();
    if owns_next_turn_pending {
        format!("Model: {name}（已记录：将在下一条新消息生效）{extra}")
    } else {
        format!("Model: {name}（下一条消息开始生效）{extra}")
    }
}

async fn try_config_option_model(
    handles: &CommandHandles,
    name: &str,
    thread_key: &crate::config::ThreadKey,
    message_id: &str,
) -> crate::error::Result<ConfigOptionModelRoute> {
    let Some(settings) = handles.flow.sessions.session_settings(thread_key).await else {
        return Ok(ConfigOptionModelRoute::NotApplicable);
    };
    let Some(session_id) = settings.session_id.as_deref() else {
        return Ok(ConfigOptionModelRoute::NotApplicable);
    };
    let options = match handles
        .flow
        .backend
        .session_config_options(session_id, Some(&settings.directory))
        .await
    {
        Ok(Some(options)) => options,
        Ok(None) => return Ok(ConfigOptionModelRoute::NotApplicable),
        Err(error) => {
            handles
                .flow
                .platform
                .reply_text(message_id, &format!("⚠️ 读取模型配置失败：{error}"))
                .await?;
            return Ok(ConfigOptionModelRoute::Handled);
        }
    };
    let model_options = options
        .into_iter()
        .filter(|option| option.is_model())
        .collect::<Vec<_>>();
    if model_options.is_empty() {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &capability_unavailable(handles, "不提供模型选择", "/model"),
            )
            .await?;
        return Ok(ConfigOptionModelRoute::Handled);
    }
    match match_config_model_option(&model_options, name) {
        ConfigModelMatch::Ambiguous(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
        }
        ConfigModelMatch::None => {
            let available = available_model_values(&model_options);
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &format!("⚠️ 无效的模型 `{name}`；可用值：{available}。"),
                )
                .await?;
        }
        ConfigModelMatch::One(option, choice) => {
            let value = crate::backend::types::SessionConfigOptionValue::Select(choice.value);
            match handles
                .flow
                .backend
                .set_session_config_option(session_id, &option.id, &value, Some(&settings.directory))
                .await
            {
                Ok(Some(_)) => {
                    handles
                        .flow
                        .platform
                        .reply_text(message_id, &format!("Model: {}（已更新）。", choice.name))
                        .await?;
                }
                Ok(None) => {
                    handles
                        .flow
                        .platform
                        .reply_text(
                            message_id,
                            &capability_unavailable(handles, "不提供模型选择", "/model"),
                        )
                        .await?;
                }
                Err(error) => {
                    handles
                        .flow
                        .platform
                        .reply_text(message_id, &format!("⚠️ 切换模型失败：{error}"))
                        .await?;
                }
            }
        }
    }
    Ok(ConfigOptionModelRoute::Handled)
}
