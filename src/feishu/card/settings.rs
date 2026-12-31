//! Generic Session Config Option cards (`/settings`, ADR-0147).
//!
//! One card page renders select, grouped-select and boolean options outside
//! the `model`/`mode` categories in agent order, with the agent's own labels
//! and descriptions. Pages are chunked under the project's card byte/component
//! ceilings and picker button budget so a large option set cannot produce a
//! card Feishu rejects.

use serde_json::{Value, json};

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionKind, SessionConfigOptionValue,
};
use crate::config::ThreadKey;

use super::budget::SurfaceBudget;
use super::clip;
use super::element::{CardElement, ElementTag, is};
use super::sanitize::{CardMarkdown, sanitize_markdown};
use super::shell::card_shell;

pub(crate) const SETTINGS_ACTION: &str = "settings";
pub(crate) const SETTINGS_OP_SELECT: &str = "select";
// Stays safely under the picker's max button count and the card component cap.
const SETTINGS_PAGE_BUTTONS: usize = 60;
const SETTINGS_BLOCK_CHARS: usize = 1_200;
const SETTINGS_LABEL_CHARS: usize = 80;
const SETTINGS_SUMMARY_CHARS: usize = 400;
const PAGE_HINT_RESERVE: &str = "（第 999999 / 999999 页）";

fn clipped_markdown(content: &str) -> Value {
    let clipped = clip::clip(content).cut(SurfaceBudget::chars(SETTINGS_BLOCK_CHARS));
    CardElement::markdown(sanitize_markdown(&clipped)).into_value()
}

fn button_label(raw: &str) -> String {
    clip::clip(raw).cut(SurfaceBudget::chars(SETTINGS_LABEL_CHARS))
}

pub(crate) fn settings_options(options: &[SessionConfigOption]) -> Vec<&SessionConfigOption> {
    options
        .iter()
        .filter(|option| option.belongs_to_settings())
        .collect()
}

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
        "page": 0,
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

struct SettingsBlock {
    prefix: Vec<Value>,
    buttons: Vec<Value>,
}

fn settings_blocks(
    thread_key: &ThreadKey,
    session_id: &str,
    options: &[SessionConfigOption],
) -> Vec<SettingsBlock> {
    let mut blocks = Vec::new();
    for option in options {
        let buttons = match option.kind {
            SessionConfigOptionKind::Boolean => boolean_buttons(thread_key, session_id, option),
            SessionConfigOptionKind::Select => option
                .options
                .iter()
                .map(|choice| choice_button(thread_key, session_id, &option.id, choice))
                .collect(),
            SessionConfigOptionKind::GroupedSelect => Vec::new(),
        };
        match option.kind {
            SessionConfigOptionKind::GroupedSelect => {
                if option.groups.is_empty() {
                    blocks.push(SettingsBlock {
                        prefix: vec![clipped_markdown(&option_heading(option))],
                        buttons: Vec::new(),
                    });
                }
                for (index, group) in option.groups.iter().enumerate() {
                    let mut heading = String::new();
                    if index == 0 {
                        heading.push_str(&option_heading(option));
                        heading.push('\n');
                    }
                    heading.push_str(&format!("**{}**", group.name));
                    if let Some(description) = group
                        .description
                        .as_deref()
                        .filter(|text| !text.trim().is_empty())
                    {
                        heading.push('\n');
                        heading.push_str(description);
                    }
                    blocks.push(SettingsBlock {
                        prefix: vec![clipped_markdown(&heading)],
                        buttons: group
                            .options
                            .iter()
                            .map(|choice| choice_button(thread_key, session_id, &option.id, choice))
                            .collect(),
                    });
                }
            }
            _ => blocks.push(SettingsBlock {
                prefix: vec![clipped_markdown(&option_heading(option))],
                buttons,
            }),
        }
    }
    blocks
}

fn boolean_buttons(thread_key: &ThreadKey, session_id: &str, option: &SessionConfigOption) -> Vec<Value> {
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

fn settings_intro(session_id: &str, total_pages: usize, page: usize) -> String {
    let hint = if total_pages > 1 {
        format!("（第 {} / {} 页）", page + 1, total_pages)
    } else {
        String::new()
    };
    format!("**会话**：`{session_id}`\n点击选项立即生效：{hint}")
}

fn page_fits(session_id: &str, elements: &[Value]) -> bool {
    let intro = settings_intro(session_id, 2, 0);
    let intro = format!("{intro}{PAGE_HINT_RESERVE}");
    let mut all = Vec::with_capacity(elements.len() + 1);
    all.push(clipped_markdown(&intro));
    all.extend_from_slice(elements);
    let card = card_shell("⚙️ 会话设置", "blue", all);
    super::session::fits_card(&card)
}

fn button_count(elements: &[Value]) -> usize {
    elements
        .iter()
        .filter(|element| is(element, ElementTag::Button))
        .count()
}

fn append_block(
    pages: &mut Vec<Vec<Value>>,
    current: &mut Vec<Value>,
    session_id: &str,
    block: SettingsBlock,
) {
    if block.buttons.is_empty() {
        let mut combined = current.clone();
        combined.extend(block.prefix.iter().cloned());
        if !current.is_empty() && !page_fits(session_id, &combined) {
            pages.push(std::mem::take(current));
        }
        current.extend(block.prefix);
        return;
    }
    let whole: Vec<Value> = block
        .prefix
        .iter()
        .cloned()
        .chain(block.buttons.iter().cloned())
        .collect();
    let mut combined = current.clone();
    combined.extend(whole.iter().cloned());
    if button_count(current) + block.buttons.len() <= SETTINGS_PAGE_BUTTONS
        && page_fits(session_id, &combined)
    {
        current.extend(whole);
        return;
    }
    if !current.is_empty() {
        pages.push(std::mem::take(current));
    }
    if block.buttons.len() <= SETTINGS_PAGE_BUTTONS && page_fits(session_id, &whole) {
        current.extend(whole);
        return;
    }
    split_block_buttons(pages, current, session_id, block);
}

fn split_block_buttons(
    pages: &mut Vec<Vec<Value>>,
    current: &mut Vec<Value>,
    session_id: &str,
    block: SettingsBlock,
) {
    let mut index = 0usize;
    while index < block.buttons.len() {
        if current.is_empty() {
            current.extend(block.prefix.iter().cloned());
        }
        let mut added = 0usize;
        while index + added < block.buttons.len() && button_count(current) + added < SETTINGS_PAGE_BUTTONS {
            let mut candidate = current.clone();
            candidate.push(block.buttons[index + added].clone());
            if !page_fits(session_id, &candidate) {
                break;
            }
            added += 1;
        }
        if added == 0 {
            current.push(block.buttons[index].clone());
            index += 1;
        } else {
            current.extend(block.buttons[index..index + added].iter().cloned());
            index += added;
        }
        if index < block.buttons.len() {
            pages.push(std::mem::take(current));
        }
    }
}

fn settings_pages(
    thread_key: &ThreadKey,
    session_id: &str,
    options: &[SessionConfigOption],
) -> Vec<Vec<Value>> {
    let mut pages = Vec::new();
    let mut current = Vec::new();
    for block in settings_blocks(thread_key, session_id, options) {
        append_block(&mut pages, &mut current, session_id, block);
    }
    if !current.is_empty() || pages.is_empty() {
        pages.push(current);
    }
    pages
}

/// Build the `/settings` card pages for one active Session. Every returned
/// card fits the project's byte/component ceilings and button budget.
pub(crate) fn build_settings_cards(
    thread_key: &ThreadKey,
    session_id: &str,
    options: &[SessionConfigOption],
    page_messages: &[String],
) -> Vec<Value> {
    let options = settings_options(options).into_iter().cloned().collect::<Vec<_>>();
    let pages = settings_pages(thread_key, session_id, &options);
    let total = pages.len();
    pages
        .into_iter()
        .enumerate()
        .map(|(index, mut elements)| {
            if options.is_empty() && index == 0 {
                elements.push(clipped_markdown("_(没有可修改的会话设置)_"));
            }
            annotate_buttons(&mut elements, index, page_messages);
            let mut all = Vec::with_capacity(elements.len() + 1);
            all.push(clipped_markdown(&settings_intro(session_id, total, index)));
            all.extend(elements);
            card_shell("⚙️ 会话设置", "blue", all)
        })
        .collect()
}

fn annotate_buttons(elements: &mut [Value], page: usize, page_messages: &[String]) {
    for element in elements {
        if !is(element, ElementTag::Button) {
            continue;
        }
        let Some(value) = element.get_mut("value") else {
            continue;
        };
        value["page"] = json!(page);
        if !page_messages.is_empty() {
            value["page_messages"] = json!(page_messages);
        }
    }
}

/// Add the tracked page message ids to already-built cards (the initial send
/// learns the created message ids after the cards go out).
pub(crate) fn attach_page_messages(cards: &mut [Value], page_messages: &[String]) {
    for (page, card) in cards.iter_mut().enumerate() {
        let Some(elements) = card
            .get_mut("body")
            .and_then(|body| body.get_mut("elements"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        annotate_buttons(elements, page, page_messages);
    }
}

pub(crate) fn build_settings_progress_card() -> Value {
    card_shell("⚙️ 会话设置", "blue", vec![clipped_markdown("正在更新会话设置…")])
}

pub(crate) fn build_settings_error_card(text: &str) -> Value {
    card_shell("⚙️ 会话设置", "orange", vec![clipped_markdown(text)])
}

pub(crate) fn build_settings_stale_page_card() -> Value {
    card_shell(
        "⚙️ 会话设置",
        "grey",
        vec![clipped_markdown("此页已合并，请使用当前设置页。")],
    )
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
