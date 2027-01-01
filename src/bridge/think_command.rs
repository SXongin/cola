//! `/think <value>` for a Session Config Option backed thought level
//! (ADR-0147). The model-variant `/think` route stays in `command.rs`.

use crate::backend::types::SessionConfigOptionValue;
use crate::bridge::command::capability_unavailable;
use crate::bridge::config_option_pick::{choice_label, resolve_choice};
use crate::bridge::handles::CommandHandles;
use crate::bridge::session::SessionSettings;

/// Try the ACP `thought_level` Session Config Option route. Returns `true`
/// when the option exists and the command already answered (success, refusal
/// or read/write error); `false` lets the caller use the model-variant route.
pub(crate) async fn try_handle_config_option(
    handles: &CommandHandles,
    message_id: &str,
    settings: &SessionSettings,
    name: &str,
    cleared: bool,
) -> crate::error::Result<bool> {
    let directory = (!settings.directory.is_empty()).then_some(settings.directory.as_str());
    let option = match settings.session_id.as_deref() {
        Some(session_id) => match handles
            .flow
            .backend
            .session_thought_level_option(session_id, directory)
            .await
        {
            Ok(option) => option,
            Err(error) => {
                handles
                    .flow
                    .platform
                    .reply_text(message_id, &format!("⚠️ 读取思考等级失败：{error}"))
                    .await?;
                return Ok(true);
            }
        },
        None => None,
    };
    let Some(option) = option else {
        return Ok(false);
    };
    if cleared {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                "⚠️ 当前 Agent 通过会话配置提供思考等级，没有可清除的默认值；请用 `/think` 查看并选择一个等级。",
            )
            .await?;
        return Ok(true);
    }
    let choice = match resolve_choice(&option, name, "思考等级") {
        Ok(choice) => choice,
        Err(text) => {
            handles.flow.platform.reply_text(message_id, &text).await?;
            return Ok(true);
        }
    };
    if option.current_value.as_select() == Some(choice.value.as_str()) {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &format!(
                    "当前已是该思考等级：{}（`{}`），未发送修改。",
                    choice_label(&choice),
                    choice.value
                ),
            )
            .await?;
        return Ok(true);
    }
    let session_id = settings
        .session_id
        .as_deref()
        .expect("a thought-level option belongs to a live session");
    let selected = SessionConfigOptionValue::Select(choice.value.clone());
    match handles
        .flow
        .backend
        .set_session_config_option(session_id, &option.id, &selected, directory)
        .await
    {
        Ok(Some(_)) => {
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &format!("Thinking: {}（已更新）。", choice_label(&choice)),
                )
                .await?;
        }
        Ok(None) => {
            handles
                .flow
                .platform
                .reply_text(
                    message_id,
                    &capability_unavailable(handles, "不提供思考等级", "/think"),
                )
                .await?;
        }
        Err(error) => {
            handles
                .flow
                .platform
                .reply_text(message_id, &format!("⚠️ 设置思考等级失败：{error}"))
                .await?;
        }
    }
    Ok(true)
}
