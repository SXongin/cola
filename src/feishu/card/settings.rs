//! Generic Session Config Option cards (`/settings`, ADR-0147 ticket #1597).
//!
//! One card renders every select, grouped-select and boolean option outside
//! the `model`/`mode` categories in agent order, with the agent's own option
//! and choice labels/descriptions. A click carries `{action, op, chat_id,
//! thread_id, session_id, option_id, value}` and writes through
//! `Backend::set_session_config_option`.

use serde_json::{Value, json};

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionKind, SessionConfigOptionValue,
};
use crate::config::ThreadKey;

use super::budget::SurfaceBudget;
use super::clip;
use super::element::CardElement;
use super::sanitize::{CardMarkdown, sanitize_markdown};
use super::shell::card_shell;

pub(crate) const SETTINGS_ACTION: &str = "settings";
pub(crate) const SETTINGS_OP_SELECT: &str = "select";

const SETTINGS_BLOCK_CHARS: usize = 1_200;
const SETTINGS_LABEL_CHARS: usize = 80;
const SETTINGS_SUMMARY_CHARS: usize = 400;

fn clipped_markdown(content: &str) -> Value {
    let clipped = clip::clip(content).cut(SurfaceBudget::chars(SETTINGS_BLOCK_CHARS));
    CardElement::markdown(sanitize_markdown(&clipped)).into_value()
}

fn button_label(raw: &str) -> String {
    clip::clip(raw).cut(SurfaceBudget::chars(SETTINGS_LABEL_CHARS))
}

/// The options `/settings` owns: every Session Config Option outside the
/// `model` and `mode` categories, in agent order.
pub(crate) fn settings_options(options: &[SessionConfigOption]) -> Vec<&SessionConfigOption> {
    options
        .iter()
        .filter(|option| option.belongs_to_settings())
        .collect()
}

/// The displayed current value of one option, using the agent's own choice
/// label when it matches.
pub(crate) fn current_value_label(option: &SessionConfigOption) -> String {
    match &option.current_value {
        SessionConfigOptionValue::Bool(value) => {
            if *value {
                "开启".to_string()
            } else {
                "关闭".to_string()
            }
        }
        SessionConfigOptionValue::Select(value) => option
            .choice(value)
            .map(|choice| choice.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| value.clone()),
    }
}

fn option_heading(option: &SessionConfigOption) -> String {
    let mut heading = format!("**{}** · 当前：{}", option.name, current_value_label(option));
    if let Some(description) = option
        .description
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        heading.push('\n');
        heading.push_str(description);
    }
    heading
}

fn select_payload(thread_key: &ThreadKey, session_id: &str, option_id: &str, value: Value) -> Value {
    json!({
        "action": SETTINGS_ACTION,
        "op": SETTINGS_OP_SELECT,
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
        "session_id": session_id,
        "option_id": option_id,
        "value": value,
    })
}

fn choice_button(
    thread_key: &ThreadKey,
    session_id: &str,
    option_id: &str,
    choice: &SessionConfigOptionChoice,
) -> Value {
    let raw_label = match choice
        .description
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        Some(description) => format!("{} — {}", choice.name, description),
        None => choice.name.clone(),
    };
    CardElement::button(
        button_label(&raw_label),
        "default",
        select_payload(thread_key, session_id, option_id, json!(choice.value)),
    )
    .into_value()
}

fn select_elements(thread_key: &ThreadKey, session_id: &str, option: &SessionConfigOption) -> Vec<Value> {
    let mut elements = Vec::new();
    match option.kind {
        SessionConfigOptionKind::GroupedSelect => {
            for group in &option.groups {
                let mut heading = format!("**{}**", group.name);
                if let Some(description) = group
                    .description
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                {
                    heading.push('\n');
                    heading.push_str(description);
                }
                elements.push(clipped_markdown(&heading));
                for choice in &group.options {
                    elements.push(choice_button(thread_key, session_id, &option.id, choice));
                }
            }
        }
        SessionConfigOptionKind::Select => {
            for choice in &option.options {
                elements.push(choice_button(thread_key, session_id, &option.id, choice));
            }
        }
        SessionConfigOptionKind::Boolean => {}
    }
    elements
}

fn boolean_elements(thread_key: &ThreadKey, session_id: &str, option: &SessionConfigOption) -> Vec<Value> {
    [("开启", true), ("关闭", false)]
        .into_iter()
        .map(|(label, value)| {
            CardElement::button(
                label,
                "default",
                select_payload(thread_key, session_id, &option.id, json!(value)),
            )
            .into_value()
        })
        .collect()
}

/// Build the `/settings` card for one active Session.
pub(crate) fn build_settings_card(
    thread_key: &ThreadKey,
    session_id: &str,
    options: &[SessionConfigOption],
) -> Value {
    let options = settings_options(options);
    let mut elements = vec![clipped_markdown(&format!(
        "**会话**：`{session_id}`\n点击选项立即生效："
    ))];
    if options.is_empty() {
        elements.push(clipped_markdown("_(没有可修改的会话设置)_"));
    }
    for option in options {
        elements.push(clipped_markdown(&option_heading(option)));
        match option.kind {
            SessionConfigOptionKind::Boolean => {
                elements.extend(boolean_elements(thread_key, session_id, option));
            }
            SessionConfigOptionKind::Select | SessionConfigOptionKind::GroupedSelect => {
                elements.extend(select_elements(thread_key, session_id, option));
            }
        }
    }
    card_shell("⚙️ 会话设置", "blue", elements)
}

/// The Session Card's read-only config summary entry. `None` when the read
/// carries no `/settings` options, so an absent surface renders no line.
pub(crate) fn config_summary_line(options: Option<&[SessionConfigOption]>) -> Option<String> {
    let options = settings_options(options?);
    if options.is_empty() {
        return None;
    }
    let joined = options
        .iter()
        .map(|option| format!("{}：{}", option.name, current_value_label(option)))
        .collect::<Vec<_>>()
        .join(" · ");
    let raw = format!("**会话设置**：{joined}（用 `/settings` 修改）");
    let clipped = clip::clip(&raw).cut(SurfaceBudget::chars(SETTINGS_SUMMARY_CHARS));
    Some(CardMarkdown::new().clean(&clipped))
}
