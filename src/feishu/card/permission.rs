//! Permission request cards: the standalone, fallback and confirmation
//! surfaces plus the shared inline-block controls and split estimate (#1263).
//!
//! Every permission surface leads with a one-line target summary above its
//! decision controls and keeps the complete target body below them, so a tall
//! PC card that Feishu folds still shows what is being approved and its
//! buttons.

use serde_json::json;

use crate::backend::types::{
    PermissionDecision, PermissionOption, PermissionOptionKind, is_legacy_permission_options,
    options_offer_allow_once, options_offer_always, permission_options_digest,
};

use super::budget::PERMISSION_OPTION_NAME;
use super::clip;
use super::element::CardElement;
use super::sanitize::CardMarkdown;
use super::shell::{card_shell, markdown_text_chunks};
use super::tool_render::json_escaped_len;
use super::vocab::PERMISSION_ASK;

/// The copy that explains what the Always button means. Pinned here, beside
/// the button, so the card cannot describe a scope it does not offer — and an
/// adapter never writes UI copy. The scope is the request's own (`session` or
/// `always`); the card says "按服务端提供的范围" rather than claiming session
/// for a permanent offer.
pub(crate) const ALWAYS_SCOPE_NOTE: &str = "🔁 始终允许：按服务端提供的范围记住该选择";

/// The most Permission Options one page renders as buttons. Feishu's hard
/// card ceiling is 200 components; a 12-option page plus pager, Auto-Accept
/// and the summary/body stays well below `MAX_CARD_COMPONENTS` and the JSON
/// budget even with long agent-supplied names.
const PERMISSION_OPTIONS_PER_PAGE: usize = 12;

/// Option ids at most this many characters may ride a callback directly so
/// short/legacy ids keep their normal callback shape. Longer ids are referenced
/// only by `option_index` and resolved from the authoritative pending request at
/// click time, keeping the card JSON bounded regardless of id length.
const INLINE_OPTION_ID_MAX_CHARS: usize = 64;

fn inline_option_id(option_id: &str) -> Option<&str> {
    (!option_id.is_empty() && option_id.chars().count() <= INLINE_OPTION_ID_MAX_CHARS).then_some(option_id)
}

/// One option-list page slice: clamped to the last valid page so a stale
/// callback never leaves the list empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PermissionOptionPage {
    page: usize,
    start: usize,
    end: usize,
    total_pages: usize,
}

/// How many option pages a request with `options_len` options needs.
pub(crate) fn permission_option_page_count(options_len: usize) -> usize {
    options_len.div_ceil(PERMISSION_OPTIONS_PER_PAGE).max(1)
}

fn permission_option_page(options_len: usize, requested: usize) -> PermissionOptionPage {
    let total_pages = permission_option_page_count(options_len);
    let page = requested.min(total_pages - 1);
    let start = page * PERMISSION_OPTIONS_PER_PAGE;
    let end = (start + PERMISSION_OPTIONS_PER_PAGE).min(options_len);
    PermissionOptionPage {
        page,
        start,
        end,
        total_pages,
    }
}

/// The permission controls, as body elements: every agent-offered Permission
/// Option in request order, then the cola-side Auto-Accept toggle when the
/// request is ordinary and carries an allow-once option. Shared by the
/// standalone permission card and the inline section on the streaming card.
/// The permission controls for one option page; production passes the block's
/// remembered `option_page`.
#[allow(clippy::too_many_arguments)] // routing triple, options and page — #1589
pub(crate) fn permission_buttons_at_page(
    session_id: &str,
    request_id: &str,
    directory: &str,
    options: &[PermissionOption],
    decision: PermissionDecision,
    target_digest: Option<u64>,
    option_page: usize,
) -> Vec<serde_json::Value> {
    // The callback carries routing plus the decision and its display labels —
    // never the body. The body is the largest part of the block, and echoing it
    // into every button multiplied the card's JSON by the button count; a click
    // rebuilds the result body from what it already has (the verified pending
    // request, or the block's recorded target).
    let summary_digest = target_digest.map(target_digest_hex);
    let options_digest = permission_options_digest(options);
    permission_control_elements(
        options,
        decision,
        option_page,
        |reply, option, label, color| {
            let mut value = json!({
                "action": "perm",
                "reply": reply,
                "session_id": session_id,
                "request_id": request_id,
                "directory": directory,
                "perm_label": label,
                "perm_color": color,
                "options_digest": options_digest,
            });
            if let Some((option, index)) = option {
                value["option_kind"] = json!(option.kind.callback_key());
                value["option_index"] = json!(index);
                if let Some(id) = inline_option_id(&option.option_id) {
                    value["option_id"] = json!(id);
                }
            } else {
                value["perm_control"] = json!("autoaccept");
            }
            if let Some(digest) = &summary_digest {
                // A summary surface proves itself again at the click: the marker
                // and the digest let the guard reject a request whose target
                // changed after the companion was delivered.
                value["summary"] = json!(true);
                value["target_digest"] = json!(digest);
            }
            value
        },
        |target| {
            json!({
                "action": "perm",
                "reply": "option_page",
                "perm_control": "option_page",
                "option_page": target,
                "session_id": session_id,
                "request_id": request_id,
                "directory": directory,
                "options_digest": options_digest,
            })
        },
    )
}

/// The button type a Permission Option kind styles to. Allow once is the
/// primary action, allow always the quieter persistent choice, and both reject
/// kinds are dangerous.
fn option_button_type(kind: PermissionOptionKind) -> &'static str {
    match kind {
        PermissionOptionKind::AllowOnce => "primary",
        PermissionOptionKind::AllowAlways => "default",
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => "danger",
    }
}

fn option_color(kind: PermissionOptionKind) -> &'static str {
    if kind.is_allow() { "green" } else { "red" }
}

/// The clipped display form of an agent-supplied option name. The exact
/// option id stays untouched for replies; only display text is budgeted.
fn option_display_name(option: &PermissionOption) -> String {
    clip::clip(&option.name).cut(PERMISSION_OPTION_NAME)
}

/// The completed label a clicked option shows on its result card. Legacy
/// fixed option ids keep the established copy; a new client's option keeps the
/// clipped agent-supplied name, styled by kind.
fn option_result_label(option: &PermissionOption) -> String {
    match (option.option_id.as_str(), option.kind) {
        ("once", PermissionOptionKind::AllowOnce) => "✅ 已允许一次".to_string(),
        ("always", PermissionOptionKind::AllowAlways) => "✅ 已始终允许".to_string(),
        ("reject", PermissionOptionKind::RejectOnce) => "🚫 已拒绝".to_string(),
        _ if option.kind.is_allow() => format!("✅ {}", option_display_name(option)),
        _ => format!("🚫 {}", option_display_name(option)),
    }
}

/// The permission controls in the request's option order, followed by the
/// cola-side Auto-Accept toggle when this request is ordinary **and** carries
/// an allow-once option, and the scope note when an allow-always option is
/// offered. `value` supplies each button's callback payload, so the ordinary
/// and fallback cards share every label, type and ordering decision and differ
/// only in what a click means.
fn permission_control_elements(
    options: &[PermissionOption],
    decision: PermissionDecision,
    option_page: usize,
    mut value: impl FnMut(&str, Option<(&PermissionOption, usize)>, &str, &str) -> serde_json::Value,
    mut page_value: impl FnMut(usize) -> serde_json::Value,
) -> Vec<serde_json::Value> {
    let allow_always = options_offer_always(options);
    let page = permission_option_page(options.len(), option_page);
    let mut elements = Vec::new();
    for (offset, option) in options
        .get(page.start..page.end)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let kind = option.kind;
        let index = page.start + offset;
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": option_display_name(option) },
            "type": option_button_type(kind),
            "value": value(
                inline_option_id(&option.option_id).unwrap_or(""),
                Some((option, index)),
                &option_result_label(option),
                option_color(kind),
            ),
        }));
    }
    if page.total_pages > 1 {
        let page_button =
            |label: &str, target: Option<usize>, page_value: &mut dyn FnMut(usize) -> serde_json::Value| {
                match target {
                    Some(target) => json!({
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": label },
                        "type": "default",
                        "value": page_value(target),
                    }),
                    None => json!({
                        "tag": "button",
                        "text": { "tag": "plain_text", "content": label },
                        "type": "default",
                        "disabled": true,
                    }),
                }
            };
        elements.push(page_button(
            "◀ 上一页",
            (page.page > 0).then(|| page.page - 1),
            &mut page_value,
        ));
        elements.push(json!({
            "tag": "markdown",
            "content": format!("选项 {}–{} / {}", page.start + 1, page.end, options.len()),
        }));
        elements.push(page_button(
            "下一页 ▶",
            (page.page + 1 < page.total_pages).then(|| page.page + 1),
            &mut page_value,
        ));
    }
    // A privileged approval is never `/autoaccept`'s decision, and a request
    // with no allow-once option has nothing for the flag to answer through.
    if auto_accept_offered(options, decision) {
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "⚡ 开启自动授权" },
            "type": "primary",
            "value": value("autoaccept", None, "✅ 已开启自动授权", "blue"),
        }));
    }
    // The scope note stays with the controls, AFTER the buttons: a PC card
    // folds below the summary, so the markdown above the button row is the
    // one-line target summary only.
    if allow_always {
        elements.push(json!({ "tag": "markdown", "content": ALWAYS_SCOPE_NOTE }));
    }
    elements
}

/// The one-line target summary and the complete permission body: the summary
/// sits above the decision controls so a folded PC card still shows what is
/// being approved; the full target body follows the controls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PermissionCardBody<'a> {
    pub summary: &'a str,
    pub body: &'a str,
}

/// The inline permission block's summary markdown: the section label, the
/// one-line target, and the decision prompt in one markdown element above the
/// controls.
pub(crate) fn inline_permission_summary(summary: &str) -> String {
    format!("🔐 **权限请求** · {summary}\n{PERMISSION_ASK}")
}

/// Drop a leading line that restates the card summary already rendered above
/// the controls, so a companion-delivered body does not show it twice.
pub(crate) fn strip_summary_head<'a>(summary: &str, body: &'a str) -> &'a str {
    body.strip_prefix(summary)
        .and_then(|rest| rest.strip_prefix('\n'))
        .unwrap_or(body)
}

/// Split a fallback/confirmation summary body into its one-line target (first
/// line, from [`crate::bridge::request::kind::permission_target`]) and the
/// complete target detail below it.
fn permission_summary_and_detail(summary: &str) -> (&str, &str) {
    let summary = summary.trim_start();
    match summary.split_once('\n') {
        Some((head, detail)) => (head.trim_end(), detail.trim_start_matches('\n')),
        None => (summary, ""),
    }
}

/// Sanitize a fallback/confirmation summary and put its prompt above the
/// controls with the summary line, leaving the rest of the summary as the
/// detail below them. One chooser, so the two builders cannot drift.
fn permission_card_prompt_parts(summary: &str, prompt: &str) -> (String, String) {
    let summary = CardMarkdown::new().clean(summary);
    let (summary_line, detail) = permission_summary_and_detail(&summary);
    (format!("{summary_line}\n{prompt}"), detail.to_string())
}

/// Build the interactive permission card (JSON 2.0). Buttons sit directly in
/// `body.elements` — the v1 `action` container is gone in schema 2.0. Each
/// button carries the request id, session id and owning directory so the card
/// callback (`action: "perm"`) can route the reply back to the right instance;
/// the summary and decision prompt lead the controls and the full body follows
/// them.
pub(crate) fn build_permission_card(
    session_id: &str,
    request_id: &str,
    content: PermissionCardBody<'_>,
    directory: &str,
    options: &[PermissionOption],
    decision: PermissionDecision,
    target_digest: Option<u64>,
) -> serde_json::Value {
    build_permission_card_at_page(
        session_id,
        request_id,
        content,
        directory,
        options,
        decision,
        target_digest,
        0,
    )
}

/// [`build_permission_card`] for one option page.
#[allow(clippy::too_many_arguments)] // routing, body, options and page — #1094
pub(crate) fn build_permission_card_at_page(
    session_id: &str,
    request_id: &str,
    content: PermissionCardBody<'_>,
    directory: &str,
    options: &[PermissionOption],
    decision: PermissionDecision,
    target_digest: Option<u64>,
    option_page: usize,
) -> serde_json::Value {
    let summary = CardMarkdown::new().clean(content.summary);
    let body = CardMarkdown::new().clean(strip_summary_head(content.summary, content.body));
    let mut elements = vec![CardElement::markdown(format!("{summary}\n{PERMISSION_ASK}")).into_value()];
    elements.extend(permission_buttons_at_page(
        session_id,
        request_id,
        directory,
        options,
        decision,
        target_digest,
        option_page,
    ));
    if !body.is_empty() {
        elements.push(CardElement::markdown(body).into_value());
    }
    card_shell("🔐 权限请求", "orange", elements)
}

/// The risk paragraph the fallback card and its confirmation step share when
/// the companion definitely failed (ADR-0102 / #1013). It is deliberately
/// explicit that approval approves the command the card could not show, and
/// points at the original client where the full request can be read.
pub(crate) fn fallback_permission_risk_note() -> &'static str {
    "完整目标未能送达；批准即批准未能在卡片上完整显示的完整命令。\
     建议先在原始客户端查看详情。"
}

/// The risk paragraph for the cause at hand: the definite wording above, or a
/// neutral wording when the send may have landed. The unknown case must not
/// claim a failure the companion cannot prove.
fn fallback_permission_risk_note_for(loss: FallbackLoss) -> &'static str {
    match loss {
        FallbackLoss::NotDelivered => fallback_permission_risk_note(),
        FallbackLoss::OutcomeUnknown => {
            "完整目标未能确认送达；批准即批准未能在卡片上完整显示的完整命令。\
             建议先在原始客户端查看详情。"
        }
        FallbackLoss::PreviousDelivered => {
            "完整目标已变化；批准即批准未能在卡片上完整显示的完整命令。\
             建议先在原始客户端查看详情。"
        }
    }
}

/// The header of the standalone card shown when neither companion lane could
/// deliver a permission's full target.
pub(crate) const FALLBACK_PERMISSION_HEADER: &str = "🔐 权限请求（目标未完整展示）";

/// The header of the second-step confirmation card. The risk is named in the
/// body by [`fallback_permission_risk_note_for`].
pub(crate) const FALLBACK_PERMISSION_CONFIRM_HEADER: &str = "⚠️ 确认批准（目标未完整展示）";

/// Why the full target is absent from the fallback card. The distinction is
/// the companion outcome's own: a definite failure is not the same claim as an
/// unknown send, and the fallback copy must not turn one into the other
/// (ADR-0102).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FallbackLoss {
    /// No lane delivered; the complete target definitely did not land.
    #[default]
    NotDelivered,
    /// A send may have landed; there is no delivery proof.
    OutcomeUnknown,
    /// A confirmed companion carried the *previous* target; the target has
    /// since changed, so the current one is not on the card.
    PreviousDelivered,
}

impl FallbackLoss {
    /// The callback key the fallback card carries so the confirmation and the
    /// result card keep the same claim.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::NotDelivered => "not_delivered",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::PreviousDelivered => "previous_delivered",
        }
    }

    /// Parse a callback key. Only the explicit `not_delivered` key may claim a
    /// definite failure; a missing or malformed key is treated as unknown, so a
    /// legacy or malformed card cannot turn an ambiguous send into a false
    /// claim that nothing arrived.
    pub(crate) fn from_key(key: Option<&str>) -> Self {
        match key {
            Some("not_delivered") => Self::NotDelivered,
            Some("previous_delivered") => Self::PreviousDelivered,
            _ => Self::OutcomeUnknown,
        }
    }

    /// The content line under the target head. The risk paragraph follows both.
    fn content_line(self) -> &'static str {
        match self {
            Self::NotDelivered => "未能送达。",
            Self::OutcomeUnknown => "发送结果未知，可能已送达。",
            Self::PreviousDelivered => "之前的目标已完整送达；当前目标已变化，未能完整展示。",
        }
    }
}

/// The fallback body WITHOUT the ask/final confirmation line, so the card
/// builders own the one place that appends their prompt. The target head comes
/// from the bridge ([`crate::bridge::request::companion::describe_permission_target_summary`]);
/// this copy table adds the content claim, the risk and — when the user comes
/// back after a digest mismatch — the changed-target note.
pub(crate) fn fallback_permission_summary(target_summary: &str, loss: FallbackLoss, changed: bool) -> String {
    let mut summary = format!(
        "{target_summary}\n**完整内容**: {}\n\n**风险**: {}",
        loss.content_line(),
        fallback_permission_risk_note_for(loss)
    );
    if changed {
        summary.push_str(concat!(
            "\n\n**目标已变化**: 在你确认之后目标发生了变化，原来的确认不再有效；",
            "请重新查看并再次确认。"
        ));
    }
    summary
}

/// The fallback card's controls: allow-once / allow-always are FIRST-STEP
/// buttons that only open [`build_fallback_permission_confirm_card`]; deny and
/// Auto-Accept stay one click. Each button carries the routing triple, the
/// loss cause, the risk digest of the request's patterns (as a hex string, so
/// a 64-bit value survives Feishu's JSON round-trip), and `fallback: true` so
/// the click handler never treats the ack as a streaming-card update.
#[allow(clippy::too_many_arguments)] // routing, options, surface and page — #1589
fn fallback_permission_buttons(
    session_id: &str,
    request_id: &str,
    directory: &str,
    options: &[PermissionOption],
    surface: PermissionDecision,
    target_digest: u64,
    loss: FallbackLoss,
    option_page: usize,
) -> Vec<serde_json::Value> {
    let digest = target_digest_hex(target_digest);
    let always_supported = options_offer_always(options);
    let custom_options = !is_legacy_permission_options(options, always_supported);
    let options_digest = permission_options_digest(options);
    permission_control_elements(
        options,
        surface,
        option_page,
        |reply, option, label, color| {
            let kind = option.map(|(option, _)| option.kind);
            let first_step = kind.is_some_and(|kind| kind.is_allow());
            // The allow options are a first step, not a decision: the click opens
            // the confirmation card and never reaches the backend.
            let callback_reply = if first_step { "confirm" } else { reply };
            // Deny and Auto-Accept keep their ordinary wording; decisions that
            // touch the unseen target name it.
            let label = if first_step || kind.is_some_and(|kind| !kind.is_allow()) {
                format!("{label}（目标未完整展示）")
            } else {
                label.to_string()
            };
            let mut value = json!({
                "action": "perm",
                "reply": callback_reply,
                "session_id": session_id,
                "request_id": request_id,
                "directory": directory,
                "perm_label": label,
                "perm_color": color,
                "fallback": true,
                "always_supported": always_supported,
                "target_digest": digest,
                "loss": loss.key(),
                "permission_decision": surface.callback_key(),
                "options_digest": options_digest,
            });
            if let Some((option, index)) = option {
                value["option_kind"] = json!(option.kind.callback_key());
                value["option_index"] = json!(index);
                if first_step {
                    value["perm_control"] = json!("confirm");
                    value["decision"] = json!(inline_option_id(&option.option_id).unwrap_or(""));
                    value["option_name"] = json!(option_display_name(option));
                    if custom_options {
                        value["custom_options"] = json!(true);
                    }
                } else if let Some(id) = inline_option_id(&option.option_id) {
                    value["option_id"] = json!(id);
                }
            } else {
                value["perm_control"] = json!("autoaccept");
            }
            value
        },
        |target| {
            let mut value = json!({
                "action": "perm",
                "reply": "option_page",
                "perm_control": "option_page",
                "option_page": target,
                "session_id": session_id,
                "request_id": request_id,
                "directory": directory,
                "fallback": true,
                "always_supported": always_supported,
                "target_digest": digest,
                "loss": loss.key(),
                "permission_decision": surface.callback_key(),
                "options_digest": options_digest,
            });
            if custom_options {
                value["custom_options"] = json!(true);
            }
            value
        },
    )
}

/// A digest's callback spelling: lowercase hex, fixed width. `value` is only
/// guaranteed to be a JSON object, and a `u64` above 2^53 does not survive a
/// double/string round-trip; the guard parses this back, and a parse failure is
/// a mismatch, never a panic.
pub(crate) fn target_digest_hex(digest: u64) -> String {
    format!("{digest:016x}")
}

/// Build the standalone fallback card for a permission whose complete target
/// no companion lane delivered. `summary` is
/// [`fallback_permission_summary`], so the risk and the target summary cannot
/// drift from the confirmation or result.
///
/// It is standalone by construction: the click ack replaces *this* card, never
/// a streaming card that happens to be live for the same session.
#[allow(clippy::too_many_arguments)] // routing triple, target, scope and loss — #1094
pub(crate) fn build_fallback_permission_card(
    session_id: &str,
    request_id: &str,
    directory: &str,
    summary: &str,
    options: &[PermissionOption],
    decision: PermissionDecision,
    target_digest: u64,
    loss: FallbackLoss,
) -> serde_json::Value {
    build_fallback_permission_card_at_page(
        session_id,
        request_id,
        directory,
        summary,
        options,
        decision,
        target_digest,
        loss,
        0,
    )
}

/// [`build_fallback_permission_card`] for one option page.
#[allow(clippy::too_many_arguments)] // routing, summary, options and page — #1589
pub(crate) fn build_fallback_permission_card_at_page(
    session_id: &str,
    request_id: &str,
    directory: &str,
    summary: &str,
    options: &[PermissionOption],
    decision: PermissionDecision,
    target_digest: u64,
    loss: FallbackLoss,
    option_page: usize,
) -> serde_json::Value {
    let (summary_line, detail) = permission_card_prompt_parts(summary, PERMISSION_ASK);
    let mut elements = vec![CardElement::markdown(summary_line).into_value()];
    elements.extend(fallback_permission_buttons(
        session_id,
        request_id,
        directory,
        options,
        decision,
        target_digest,
        loss,
        option_page,
    ));
    if !detail.is_empty() {
        elements.push(CardElement::markdown(detail).into_value());
    }
    card_shell(FALLBACK_PERMISSION_HEADER, "orange", elements)
}

/// Build the second-step confirmation card: the same summary and risk, then
/// 确认批准 (which carries the original decision, `risk_confirmed`, and the
/// target digest) and 取消 (which returns to the fallback card without a reply).
#[allow(clippy::too_many_arguments)] // routing, summary, selected option and page — #1094
pub(crate) fn build_fallback_permission_confirm_card(
    session_id: &str,
    request_id: &str,
    directory: &str,
    summary: &str,
    target_digest: u64,
    selected: &PermissionOption,
    option_index: Option<usize>,
    options_digest: Option<&str>,
    surface: PermissionDecision,
    always_supported: bool,
    custom_options: bool,
    loss: FallbackLoss,
) -> serde_json::Value {
    let (summary_line, detail) =
        permission_card_prompt_parts(summary, "确认批准将执行上面这个未能在卡片上完整显示的目标。");
    let digest = target_digest_hex(target_digest);
    let perm_label = format!("{}（目标未完整展示）", option_result_label(selected));
    let mut confirm = json!({
        "action": "perm",
        "reply": "",
        "session_id": session_id,
        "request_id": request_id,
        "directory": directory,
        "perm_label": perm_label,
        "perm_color": option_color(selected.kind),
        "fallback": true,
        "risk_confirmed": true,
        "target_digest": digest,
        "always_supported": always_supported,
        "loss": loss.key(),
        "permission_decision": surface.callback_key(),
        "option_kind": selected.kind.callback_key(),
    });
    if let Some(id) = inline_option_id(&selected.option_id) {
        confirm["reply"] = json!(id);
        confirm["option_id"] = json!(id);
    }
    if let Some(index) = option_index {
        confirm["option_index"] = json!(index);
    }
    if let Some(digest) = options_digest {
        confirm["options_digest"] = json!(digest);
    }
    let mut cancel = json!({
        "action": "perm",
        "reply": "cancel_confirm",
        "session_id": session_id,
        "request_id": request_id,
        "directory": directory,
        "perm_label": "已取消",
        "perm_color": "grey",
        "fallback": true,
        "target_digest": digest,
        "always_supported": always_supported,
        "loss": loss.key(),
        "permission_decision": surface.callback_key(),
        "perm_control": "cancel_confirm",
    });
    if custom_options {
        cancel["custom_options"] = json!(true);
    }
    if let Some(digest) = options_digest {
        cancel["options_digest"] = json!(digest);
    }
    card_shell(FALLBACK_PERMISSION_CONFIRM_HEADER, "red", {
        let mut elements = vec![
            CardElement::markdown(summary_line).into_value(),
            json!({
                "tag": "button",
                "text": { "tag": "plain_text", "content": "✅ 确认批准" },
                "type": "danger",
                "value": confirm,
            }),
            json!({
                "tag": "button",
                "text": { "tag": "plain_text", "content": "取消" },
                "type": "default",
                "value": cancel,
            }),
        ];
        if !detail.is_empty() {
            elements.push(CardElement::markdown(detail).into_value());
        }
        elements
    })
}

/// The receipt an inline block collapses to when its request moves to the
/// standalone fallback card. The request is still pending; this line only
/// stops the old block's controls from lingering on the streaming card.
pub(crate) const FALLBACK_PERMISSION_MOVED_RECEIPT: &str = "🔄 已改为单独的风险确认卡片";

fn markdown_element_json_len(content: &str) -> usize {
    CardElement::markdown(content).into_value().to_string().len()
}

/// Serialized bytes of the markdown elements [`CardBuilder::with_text`] would
/// push for `text`.
fn markdown_elements_bytes(text: &str, fenced: bool) -> usize {
    let mut markdown = if fenced {
        CardMarkdown::fenced()
    } else {
        CardMarkdown::new()
    };
    markdown_text_chunks(&mut markdown, text)
        .iter()
        .map(|content| markdown_element_json_len(content))
        .sum()
}

/// How many markdown elements [`CardBuilder::with_text`] would push for one
/// permission block's summary and body; the larger of the normal and fenced
/// render paths, so the split estimate cannot lag a card that splits either
/// way.
fn permission_block_markdown_components(content: PermissionCardBody<'_>) -> usize {
    let summary_text = inline_permission_summary(content.summary);
    let mut cleaned = CardMarkdown::new();
    let normal = markdown_text_chunks(&mut cleaned, &summary_text).len()
        + markdown_text_chunks(&mut cleaned, content.body).len();
    let mut fenced = CardMarkdown::fenced();
    let folded = markdown_text_chunks(&mut fenced, &summary_text).len()
        + markdown_text_chunks(&mut fenced, content.body).len();
    normal.max(folded)
}

/// Whether the card offers its cola-side Auto-Accept toggle: only an ordinary
/// request with an allow-once option can be answered through the flag.
fn auto_accept_offered(options: &[PermissionOption], decision: PermissionDecision) -> bool {
    decision.auto_acceptable() && options_offer_allow_once(options)
}

/// How many elements [`permission_buttons`] renders: the rendered page's
/// Permission Options, the pager controls when there is more than one page,
/// `autoaccept` (only when the toggle is offered), plus the scope note when an
/// allow-always option is present.
pub(crate) fn permission_button_count(options: &[PermissionOption], decision: PermissionDecision) -> usize {
    permission_button_count_at_page(options, decision, 0)
}

/// [`permission_button_count`] for one option page.
pub(crate) fn permission_button_count_at_page(
    options: &[PermissionOption],
    decision: PermissionDecision,
    option_page: usize,
) -> usize {
    let page = permission_option_page(options.len(), option_page);
    let shown = page.end.saturating_sub(page.start);
    shown
        + usize::from(page.total_pages > 1) * 3
        + usize::from(auto_accept_offered(options, decision))
        + usize::from(options_offer_always(options))
}

/// How many body elements one permission block adds: its one-line summary
/// markdown, the target body markdown after the controls, plus every element
/// [`permission_buttons`] renders (the buttons, pager and scope note). A long
/// body that the card builder splits at the element budget charges each
/// resulting markdown element, so the component estimate cannot lag the render.
///
/// The streaming card's split estimate charges this beside the build, so a
/// near-budget card reserves room for the block instead of appending it past
/// Feishu's limit.
pub(crate) fn permission_block_components(
    content: PermissionCardBody<'_>,
    options: &[PermissionOption],
    decision: PermissionDecision,
) -> usize {
    permission_block_markdown_components(content) + permission_button_count(options, decision)
}

/// [`permission_block_components`] for one option page.
pub(crate) fn permission_block_components_at_page(
    content: PermissionCardBody<'_>,
    options: &[PermissionOption],
    decision: PermissionDecision,
    option_page: usize,
) -> usize {
    permission_block_markdown_components(content)
        + permission_button_count_at_page(options, decision, option_page)
}

/// The serialized-JSON size estimate of one permission block.
///
/// The inline block renders **two** markdown elements around the controls: the
/// one-line summary above them, and the complete body below. Both are charged
/// at the serialized size of the markdown elements the card builder actually
/// pushes — cleaned and split at the element budget, or fenced per chunk in
/// the content-rejection fallback — plus the scope note when advertised. The
/// buttons do not echo the body, but every button still carries the whole
/// routing triple (`session_id`, `request_id`, `directory`) in its callback
/// value, so each of those appears once as the block's element and once per
/// button. The routing values come from the caller — a long directory is the
/// common case, and a fixed overhead would let the streaming card's split
/// underestimate itself past Feishu's limit.
pub(crate) fn permission_block_estimate(
    content: PermissionCardBody<'_>,
    options: &[PermissionOption],
    decision: PermissionDecision,
    summary: bool,
    request_id: &str,
    session_id: &str,
    directory: &str,
) -> usize {
    permission_block_estimate_at_page(
        content, options, decision, summary, request_id, session_id, directory, 0,
    )
}

/// [`permission_block_estimate`] for one option page.
#[allow(clippy::too_many_arguments)] // block content, options, page and routing — #1589
pub(crate) fn permission_block_estimate_at_page(
    content: PermissionCardBody<'_>,
    options: &[PermissionOption],
    decision: PermissionDecision,
    summary: bool,
    request_id: &str,
    session_id: &str,
    directory: &str,
    option_page: usize,
) -> usize {
    // A button's own labels, action, reply, colour and JSON punctuation. CJK
    // labels cost three bytes a character, which is why this is generous.
    const BUTTON_OVERHEAD: usize = 420;
    // A summary block's buttons also carry the surface marker and the
    // hex digest. Charge them explicitly so a split estimate cannot drift
    // behind the rendered callback.
    let summary_keys = if summary {
        json_escaped_len("\"summary\":true,\"target_digest\":\"0123456789abcdef\",")
    } else {
        0
    };
    let summary_text = inline_permission_summary(content.summary);
    let cleaned =
        markdown_elements_bytes(&summary_text, false) + markdown_elements_bytes(content.body, false);
    let fenced = markdown_elements_bytes(&summary_text, true) + markdown_elements_bytes(content.body, true);
    let markdown = cleaned.max(fenced);
    let routing = json_escaped_len(request_id) + json_escaped_len(session_id) + json_escaped_len(directory);
    let buttons = permission_button_count_at_page(options, decision, option_page);
    let page = permission_option_page(options.len(), option_page);
    let option_slots: usize = options
        .get(page.start..page.end)
        .unwrap_or(&[])
        .iter()
        .map(|option| {
            // The clipped display name appears in the button text, the result
            // label, and (on a first-step allow control) option_name; charge
            // three copies so the estimate stays conservative. Long option ids
            // ride only option_index and are charged no raw id bytes.
            3 * json_escaped_len(&option_display_name(option))
                + inline_option_id(&option.option_id).map_or(0, json_escaped_len)
                + std::mem::size_of::<PermissionOptionKind>()
                + 96
        })
        .sum::<usize>();
    let note = if options_offer_always(options) {
        let note = CardMarkdown::new().element(ALWAYS_SCOPE_NOTE);
        markdown_element_json_len(&note) + 60
    } else {
        0
    };
    markdown + buttons * (routing + BUTTON_OVERHEAD + summary_keys) + option_slots + note
}
