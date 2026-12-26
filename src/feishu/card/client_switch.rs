//! `/client`'s busy-switch confirmation and the surfaces its click produces
//! (ADR-0145): a confirmation naming the target Agent Client with the shared
//! interruption sentence, then a buttonless progress/result/cancelled body on
//! the same message. No body carries a form, so the typed-answer freeze rules
//! do not apply.

use serde_json::json;

use super::picker::MAX_PICKER_BUTTONS_PER_CARD;
use super::sanitize::serialized_len;
use super::session::card_components;
use super::{MAX_CARD_COMPONENTS, MAX_CARD_JSON_CHARS};
use crate::config::{ClientKind, ThreadKey};
use crate::feishu::card::budget::SurfaceBudget;
use crate::feishu::card::clip;
use crate::feishu::card::element::CardElement;
use crate::feishu::card::sanitize::sanitize_markdown;
use crate::feishu::card::shell::card_shell;

/// The action tag the click carries; the verb is registered in
/// `src/bridge/card_action/`.
pub(crate) const CLIENT_SWITCH_ACTION: &str = "client_switch";
pub(crate) const CLIENT_SWITCH_CONFIRM_OP: &str = "confirm";
pub(crate) const CLIENT_SWITCH_CANCEL_OP: &str = "cancel";
/// The selector row's own action tag and ops; the callback carries the target
/// id whole even when the visible label is clipped.
pub(crate) const CLIENT_SELECT_ACTION: &str = "client_select";
pub(crate) const CLIENT_SELECT_OP: &str = "switch";
pub(crate) const CLIENT_SELECT_PAGE_OP: &str = "page";

/// One selector row/button label keeps before clipping; the callback still
/// carries the exact target id.
const SELECTOR_LABEL_CHARS: usize = 60;
/// Conservative per-row and per-button JSON overhead beyond the measured text.
const SELECTOR_ROW_OVERHEAD: usize = 80;
const SELECTOR_BUTTON_OVERHEAD: usize = 80;
/// Bytes reserved for the card shell, intro, pager and row framing so rows
/// never push a page over [`MAX_CARD_JSON_CHARS`]; the rendered card is also
/// verified against the actual ceiling before returning.
const SELECTOR_CARD_RESERVE_BYTES: usize = 1_000;
/// Keep the switch buttons plus at most two pager buttons inside the picker
/// family's measured button-per-card budget.
const SELECTOR_MAX_SWITCH_BUTTONS: usize = MAX_PICKER_BUTTONS_PER_CARD - 2;

fn display_target(target_id: &str) -> &str {
    if target_id.is_empty() { "?" } else { target_id }
}

fn selector_label(text: &str) -> String {
    clip::clip(text).cut(SurfaceBudget::chars(SELECTOR_LABEL_CHARS))
}

struct SelectorEntry {
    row: String,
    button: Option<serde_json::Value>,
    cost: usize,
    is_button: bool,
}

fn selector_switch_button(id: &str, kind: ClientKind, thread_key: &ThreadKey) -> serde_json::Value {
    let label = selector_label(id);
    let mut button = CardElement::button(
        format!("切换到 `{label}`（{kind}）"),
        "default",
        json!({
            "action": CLIENT_SELECT_ACTION,
            "op": CLIENT_SELECT_OP,
            "target_client": id,
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
        }),
    )
    .into_value();
    button["width"] = json!("fill");
    button
}

fn selector_page_button(
    label: &str,
    thread_key: &ThreadKey,
    page: usize,
    disabled: bool,
) -> serde_json::Value {
    let mut button = CardElement::button(
        label,
        "default",
        json!({
            "action": CLIENT_SELECT_ACTION,
            "op": CLIENT_SELECT_PAGE_OP,
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
            "page": page,
        }),
    )
    .into_value();
    if disabled {
        button["disabled"] = json!(true);
    }
    button
}

fn prepare_selector_entries(
    clients: &[(String, ClientKind)],
    active_id: &str,
    thread_key: &ThreadKey,
) -> Vec<SelectorEntry> {
    clients
        .iter()
        .map(|(id, kind)| {
            let label = selector_label(id);
            let marker = if id == active_id {
                " · ✅ 当前活动（不可切换）"
            } else {
                ""
            };
            let row = format!("- `{label}`（{kind}）{marker}\n");
            let button = (id != active_id).then(|| selector_switch_button(id, *kind, thread_key));
            let row_bytes = serialized_len(&sanitize_markdown(&row)) + SELECTOR_ROW_OVERHEAD;
            let button_bytes = button
                .as_ref()
                .map_or(0, |button| button.to_string().len() + SELECTOR_BUTTON_OVERHEAD);
            SelectorEntry {
                row,
                is_button: button.is_some(),
                cost: row_bytes + button_bytes,
                button,
            }
        })
        .collect()
}

fn chunk_selector_pages(entries: &[SelectorEntry], byte_budget: usize) -> Vec<Vec<usize>> {
    let mut pages = Vec::new();
    let mut start = 0usize;
    while start < entries.len() {
        let mut end = start;
        let mut bytes = 0usize;
        let mut buttons = 0usize;
        while end < entries.len() {
            let entry = &entries[end];
            let next_buttons = buttons + usize::from(entry.is_button);
            let exceeds = end > start
                && (bytes + entry.cost > byte_budget || next_buttons > SELECTOR_MAX_SWITCH_BUTTONS);
            if exceeds {
                break;
            }
            bytes += entry.cost;
            buttons = next_buttons;
            end += 1;
        }
        if end == start {
            end = start + 1;
        }
        pages.push((start..end).collect());
        start = end;
    }
    if pages.is_empty() {
        pages.push(Vec::new());
    }
    pages
}

fn render_selector_page(
    entries: &[SelectorEntry],
    page_indices: &[usize],
    page: usize,
    total_pages: usize,
    active_id: &str,
    active_kind: ClientKind,
    thread_key: &ThreadKey,
) -> serde_json::Value {
    let active_label = selector_label(active_id);
    let mut intro = format!(
        "当前进程活动的 Agent Client：`{active_label}`（{active_kind}）。\n\
         选择要切换到的 Agent Client：切换只改写 `bridge.default_client`、清除所有 Pending Session 并重启 cola。"
    );
    if total_pages > 1 {
        intro.push_str(&format!(
            "\n第 {page}/{total_pages} 页 · 共 {} 个 Agent Client",
            entries.len()
        ));
    }
    let mut elements = vec![CardElement::markdown(sanitize_markdown(&intro)).into_value()];
    let mut rows = String::new();
    for &index in page_indices {
        rows.push_str(&entries[index].row);
    }
    let rows = sanitize_markdown(&rows);
    for chunk in clip::clip(&rows).split(crate::feishu::card::budget::CARD_ELEMENT) {
        elements.push(CardElement::markdown(chunk).into_value());
    }
    for &index in page_indices {
        if let Some(button) = &entries[index].button {
            elements.push(button.clone());
        }
    }
    if total_pages > 1 {
        elements.push(selector_page_button("上一页", thread_key, page - 1, page == 1));
        elements.push(selector_page_button(
            "下一页",
            thread_key,
            page + 1,
            page == total_pages,
        ));
    }
    card_shell("🌐 选择 Agent Client", "blue", elements)
}

fn selector_card_fits(card: &serde_json::Value) -> bool {
    card.to_string().len() <= MAX_CARD_JSON_CHARS && card_components(card) <= MAX_CARD_COMPONENTS
}

/// The bare `/client` selector pages: every configured Agent Client in display
/// order, each row naming id and kind and marking the running process's active
/// client, with only non-current rows carrying a switch button. Pages are
/// chunked by the card byte/component budget; form-free throughout.
pub(crate) fn build_selector_cards(
    clients: &[(String, ClientKind)],
    active_id: &str,
    active_kind: ClientKind,
    thread_key: &ThreadKey,
) -> Result<Vec<serde_json::Value>, String> {
    let entries = prepare_selector_entries(clients, active_id, thread_key);
    let initial_budget = MAX_CARD_JSON_CHARS.saturating_sub(SELECTOR_CARD_RESERVE_BYTES);
    let mut byte_budget = initial_budget;
    loop {
        let windows = chunk_selector_pages(&entries, byte_budget);
        let total_pages = windows.len();
        let cards: Vec<serde_json::Value> = windows
            .iter()
            .enumerate()
            .map(|(index, page_indices)| {
                render_selector_page(
                    &entries,
                    page_indices,
                    index + 1,
                    total_pages,
                    active_id,
                    active_kind,
                    thread_key,
                )
            })
            .collect();
        if cards.iter().all(selector_card_fits) {
            return Ok(cards);
        }
        if windows.iter().all(|page| page.len() <= 1) || byte_budget <= 1_500 {
            return Err(
                "⚠️ 无法显示 Agent Client 选择卡片：配置中的 Agent Client id 超出卡片容量，请缩短配置中的 Agent Client id。"
                    .to_string(),
            );
        }
        byte_budget = byte_budget.saturating_sub(1_000);
    }
}

/// A buttonless selector refusal/notice body for a pager click whose config
/// can no longer be rendered.
pub(crate) fn build_selector_notice_card(text: &str) -> serde_json::Value {
    card_shell(
        "🌐 选择 Agent Client",
        "grey",
        vec![CardElement::markdown(sanitize_markdown(text)).into_value()],
    )
}

fn title(target_id: &str) -> String {
    format!("♻️ 切换 Agent Client `{}`", display_target(target_id))
}

/// The confirmation card a busy `/client <id>` posts. `interruption` is the
/// already-rendered [`crate::bridge::restart::Interruption::sentence`] shared
/// with `/restart-runtime`; both controls carry the target id and the
/// Chat/Topic routing.
pub(crate) fn build_confirm_card(
    target_id: &str,
    kind: ClientKind,
    interruption: &str,
    thread_key: &ThreadKey,
) -> serde_json::Value {
    let target = display_target(target_id);
    let elements = vec![
        CardElement::markdown(format!("将切换到 Agent Client `{target}`（{kind}）并重启 cola。"))
            .into_value(),
        CardElement::markdown(interruption).into_value(),
        CardElement::markdown("以上是发起时的状态；点击确认时 cola 会重新核对配置与目标 Agent Client。")
            .into_value(),
        button(
            "确认切换",
            "danger",
            thread_key,
            target_id,
            CLIENT_SWITCH_CONFIRM_OP,
        ),
        button("取消", "default", thread_key, target_id, CLIENT_SWITCH_CANCEL_OP),
    ];
    card_shell(
        &format!("♻️ 切换到 Agent Client `{target}`？"),
        "orange",
        elements,
    )
}

/// The click's ack: what is happening now. Buttonless, because the click is
/// already spent.
pub(crate) fn build_progress_card(target_id: &str, lead: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "orange",
        vec![CardElement::markdown(lead).into_value()],
    )
}

/// The switch's outcome, PATCHed onto the same message after the ack budget.
pub(crate) fn build_result_card(target_id: &str, text: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "orange",
        vec![CardElement::markdown(text).into_value()],
    )
}

/// The cancel ack.
pub(crate) fn build_cancelled_card(target_id: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "grey",
        vec![CardElement::markdown("已取消切换 Agent Client；配置未改写，cola 未重启。").into_value()],
    )
}

fn button(label: &str, kind: &str, thread_key: &ThreadKey, target_id: &str, op: &str) -> serde_json::Value {
    let mut button = CardElement::button(
        label,
        kind,
        json!({
            "action": CLIENT_SWITCH_ACTION,
            "op": op,
            "target_client": target_id,
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
        }),
    )
    .into_value();
    button["width"] = json!("fill");
    button
}
