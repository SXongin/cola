use serde_json::json;

use crate::backend::types::UncollectableReason;

use super::MAX_CARD_JSON_CHARS;
use super::budget::SurfaceBudget;
use super::clip;
use super::question_input::answer_input;
use super::sanitize::CardMarkdown;
use super::shell::card_shell;

/// The most options one question renders as buttons when the card has room.
const MAX_OPTIONS_PER_QUESTION: usize = 12;

/// The most questions one page of a question card renders. A longer form pages
/// through its questions inside the same block/card, so every question stays
/// reachable without blowing Feishu's 200-component limit (#1428, #1280).
const MAX_QUESTIONS_PER_PAGE: usize = 8;

/// The most option buttons one card renders across every question. Feishu
/// rejects a card over 200 components, and every button costs a button plus its
/// text object; the budget leaves room for headings, panels, inputs and the
/// form itself. A request that would exceed it is truncated with a note and
/// points at the host client, which can render the full form (#1280).
const MAX_RENDERED_OPTION_BUTTONS: usize = 40;

/// One question's option-list page slice (#1283). The page is clamped to the
/// last valid page, so a stale/restored index never leaves the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OptionPage {
    page: usize,
    start: usize,
    end: usize,
    total_pages: usize,
}

/// How many option pages a question with `options_len` options needs.
pub(crate) fn option_page_count(options_len: usize) -> usize {
    options_len.div_ceil(MAX_OPTIONS_PER_QUESTION).max(1)
}

fn option_page(options_len: usize, requested: usize) -> OptionPage {
    let total_pages = option_page_count(options_len);
    let page = requested.min(total_pages - 1);
    let start = page * MAX_OPTIONS_PER_QUESTION;
    let end = (start + MAX_OPTIONS_PER_QUESTION).min(options_len);
    OptionPage {
        page,
        start,
        end,
        total_pages,
    }
}

/// The most characters the free-text answer box accepts. The client enforces
/// it; the bridge caps a stored draft at the same number, because
/// `max_length` is a client-side rule.
pub(crate) const CUSTOM_INPUT_MAX_CHARS: usize = 500;

/// The most characters the numeric box accepts (a number is short).
pub(crate) const NUMERIC_INPUT_MAX_CHARS: usize = 40;

/// Display cap for a Custom Answer button label. Long or multiline answers
/// collapse and truncate in the button only; the stored answer and the click
/// value keep the raw text.
const CUSTOM_ANSWER_LABEL_CHARS: usize = 20;

/// How many characters a standalone card's Session identity line may carry.
/// Wide enough for the short hash plus an ordinary absolute directory; a
/// deeper path is clipped `…` at its end, and the hash (first) survives.
const SESSION_SUBTITLE_MAX_CHARS: usize = 120;

/// How much of the Session's server title the identity line spends on the
/// title itself: a subtitle is a header strip, so a long title must leave room
/// for the hash and directory that disambiguate it.
const SESSION_TITLE_MAX_CHARS: usize = 40;

/// The identity line a **standalone** request card carries (issue #815): the
/// Session's title when the caller has one, its short hash, and the owning
/// directory. A Chat can hold several Sessions (a p2p lobby, a group lobby),
/// so a card that was sent rather than inlined on a live card otherwise looks
/// like it came from nowhere.
///
/// The line is assembled here and written by [`name_session`] at the surface
/// boundary, never by a builder: a fresh send reads the title once (bounded)
/// and stores it on the card's persisted surface record, so a later repaint (a
/// click's ack, a partial answer) reproduces the SAME line without another
/// `session_info` read. An empty Session id (a request with no Session behind
/// it) has nothing to name, and the header gets no blank subtitle.
pub(crate) fn session_identity_line(
    session_id: &str,
    directory: &str,
    title: Option<&str>,
) -> Option<String> {
    if session_id.is_empty() {
        return None;
    }
    let tail = crate::bridge::display::id_tail(session_id);
    let title = title
        .map(crate::feishu::card::clean_session_label)
        .map(|title| clip::clip(&title).cut(SurfaceBudget::chars(SESSION_TITLE_MAX_CHARS)))
        .filter(|title| !title.is_empty());
    let mut line = match title {
        Some(title) => format!("会话 {title} · {tail}"),
        None => format!("会话 {tail}"),
    };
    let directory = directory.trim();
    if !directory.is_empty() {
        line.push_str(" · ");
        line.push_str(directory);
    }
    Some(clip::clip(&line).cut(SurfaceBudget::chars(SESSION_SUBTITLE_MAX_CHARS)))
}

/// Write [`session_identity_line`] into a standalone card's header. Every
/// standalone sink (a fresh send and each rebuild the flow returns as a click
/// ack) calls this with the Session the request belongs to, so one builder
/// gaining or dropping the line cannot diverge from the others.
pub(crate) fn name_session(
    card: &mut serde_json::Value,
    session_id: &str,
    directory: &str,
    title: Option<&str>,
) {
    let Some(line) = session_identity_line(session_id, directory, title) else {
        return;
    };
    if let Some(header) = card.get_mut("header").and_then(serde_json::Value::as_object_mut) {
        header.insert(
            "subtitle".to_string(),
            super::element::CardElement::plain_text(&line).into_value(),
        );
    }
}

/// Compact one-line target for a question's Interaction Receipt: each
/// question's own text, joined, clipped to stay a residue (ADR-0038, rule 4).
/// Shared by the inline block's receipt and the standalone-card path that names
/// the same request.
///
/// The text is what the question actually asked. The header is only Codex's
/// own 12-character UI label (a word like `Color`), so a receipt built from it
/// leaves the reader unable to tell what they answered — the question's
/// sentence is the only part that can.
pub(crate) fn question_target(questions: &[crate::backend::types::QuestionInfo]) -> String {
    clip::clip(
        &questions
            .iter()
            .map(|qi| question_label(qi, 24))
            .collect::<Vec<_>>()
            .join("、"),
    )
    .cut(SurfaceBudget::chars(60))
}

/// One question's display label for a residue: the question it asked, with its
/// short header as the fallback when the text is empty.
pub(crate) fn question_label(question: &crate::backend::types::QuestionInfo, max_chars: usize) -> String {
    let text = if question.question.is_empty() {
        &question.header
    } else {
        &question.question
    };
    let label = one_line_label(text, max_chars);
    if label.is_empty() {
        // The capped window held only whitespace: the header is still a usable
        // one-word target, through the same sanitizer.
        one_line_label(&question.header, max_chars)
    } else {
        label
    }
}

/// The most input characters a receipt label scans. A card callback must stay
/// cheap and bounded, and a residue is at most `max_chars`; this window leaves
/// room for a whitespace run or markdown decoration without ever walking a
/// model-sized question. A question (or header) longer than it is clipped to
/// the window, which is far past the visible budget's needs.
const LABEL_SCAN_CHARS: usize = 512;

/// One markdown line from model-authored text: a window-bounded scan, newlines
/// collapsed, backticks flattened to apostrophes (an unmatched one would break
/// the residue's inline formatting), then clipped to the visible budget.
fn one_line_label(text: &str, max_chars: usize) -> String {
    let window: String = text.chars().take(LABEL_SCAN_CHARS).collect();
    let flattened = window.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = flattened.replace('`', "'");
    clip::clip(&safe).cut(SurfaceBudget::chars(max_chars))
}

/// A one-line-per-question summary of a `question` request, for the stale card.
pub fn question_summary(questions: &[crate::backend::types::QuestionInfo]) -> String {
    super::sanitize::CardMarkdown::new().clean(&question_summary_text(questions))
}

/// [`question_summary`] before markdown hygiene, for a caller that threads one
/// card-wide [`super::sanitize::CardMarkdown`].
fn question_summary_text(questions: &[crate::backend::types::QuestionInfo]) -> String {
    let mut s = String::new();
    for (i, q) in questions.iter().enumerate() {
        s.push_str(&format!("{}. {}\n", i + 1, q.question));
    }
    s
}

/// The card copy for a question cola cannot collect at all. The neutral model
/// carries only [`UncollectableReason`]; the user-facing wording lives here,
/// in the card copy table, and every rendering path (standalone, inline) asks
/// for it.
pub(crate) fn uncollectable_note(reason: UncollectableReason) -> &'static str {
    match reason {
        UncollectableReason::SecretInput => {
            "该提问需要私密输入，cola 无法在卡片上安全收集；请在这里拒绝，必要时请在原始客户端重新发起该提问。"
        }
        UncollectableReason::ActionRequired => {
            "该请求没有可在卡片上作答的字段（或需要客户端专属能力）；请到原始客户端或 Desktop 查看并处理，或在这里拒绝。"
        }
    }
}

/// Why an over-budget request is refused instead of taking the companion lane:
/// there is no usable card target at all (neither a message to reply under nor
/// a chat). Shared by the reason copy, the retry copy and the receipt, so they
/// cannot drift.
pub(crate) const NO_COMPANION_TARGET: &str = "没有可用的聊天目标，无法送达完整内容";

/// The header of the card that records a permission cola auto-declined because
/// its target cannot be rendered in full and no chat target can carry the
/// companion. Pinned beside the note below, so the decision and its explanation
/// cannot diverge.
pub(crate) const UNSHOWABLE_PERMISSION_HEADER: &str = "🔐 权限请求已自动拒绝";

/// Why such a request is declined, and what the user can do. The permission
/// flow declines the request on the server and asks this function for the copy;
/// the card below renders the same text, so the two never disagree.
pub(crate) fn unshowable_permission_note(budget: usize) -> String {
    format!(
        "该权限请求在卡片上需要显示的内容超过 **{budget}** 字符，卡片无法完整显示，\
         完整内容也未能送达。为了不让你批准只看到一部分的内容，\
         cola 已自动拒绝，该请求在服务端已结清——其他客户端也无法再批准。\
         请让 AI 把这条操作拆成更短的步骤后重试；或先开启自动授权（`/autoaccept on`）再让它执行，\
         自动授权不需要逐条查看。"
    )
}

/// The card that explains an auto-declined, unshowable permission. It carries
/// no controls: the decision is already made, and the point is to say so rather
/// than to offer a partial target.
pub(crate) fn build_unshowable_permission_card(budget: usize) -> serde_json::Value {
    card_shell(
        UNSHOWABLE_PERMISSION_HEADER,
        "grey",
        vec![json!({ "tag": "markdown", "content": unshowable_permission_note(budget) })],
    )
}

/// The receipt line an inline permission block collapses to when cola **could
/// not land** the refusal it wanted (a failed server reply). It claims nothing:
/// the request is still pending and the sweep retries, so the block must not
/// look like a decision either way.
pub(crate) const UNSHOWABLE_PERMISSION_RETRY_RECEIPT: &str = "⏳ 目标无法完整显示，稍后重试";

/// The header of the card that replaces a standalone permission card while
/// cola retries a refusal it could not land. Pinned with the retry note below.
pub(crate) const UNSHOWABLE_PERMISSION_RETRY_HEADER: &str = "⏳ 权限请求待重试";

/// Why that card carries no controls.
pub(crate) fn unshowable_permission_retry_note() -> String {
    format!(
        "该权限请求的目标过长，卡片无法完整显示，{}；\
         cola 暂时无法自动拒绝，稍后会自动重试。这张卡片不提供批准操作。",
        NO_COMPANION_TARGET
    )
}

/// The card that replaces a standalone permission card while the refusal is
/// retried: non-interactive, and claiming neither a decision nor another
/// client's.
pub(crate) fn build_unshowable_permission_retry_card() -> serde_json::Value {
    card_shell(
        UNSHOWABLE_PERMISSION_RETRY_HEADER,
        "grey",
        vec![json!({ "tag": "markdown", "content": unshowable_permission_retry_note() })],
    )
}

/// The receipt an inline over-budget block collapses to when its old card is
/// superseded by a fresh process. The request itself is reprocessed (Auto-
/// Accept or a new companion card); this card only stops being interactive.
pub(crate) const SUPERSEDED_PERMISSION_RECEIPT: &str = "🔄 已重新处理：旧卡片已失效";

/// The header of a standalone card that is superseded by a fresh process.
pub(crate) const SUPERSEDED_PERMISSION_HEADER: &str = "🔄 权限请求正在重新处理";

/// Why a recovered card carries no controls.
pub(crate) fn superseded_permission_note() -> &'static str {
    "这张卡片来自旧的进程，已不再提供操作；该请求会由当前进程重新处理——\
     自动授权会话会直接批准，其他会话会重新送达完整内容并提供新的权限卡片。"
}

/// The non-interactive card that replaces a recovered card the new process
/// cannot re-adopt (ADR-0101, ADR-0102).
pub(crate) fn build_superseded_permission_card() -> serde_json::Value {
    card_shell(
        SUPERSEDED_PERMISSION_HEADER,
        "grey",
        vec![json!({ "tag": "markdown", "content": superseded_permission_note() })],
    )
}

/// The receipt an inline block shows while its superseded withdrawal is
/// retried: the old card is no longer valid, but the request is being
/// REPROCESSED, not auto-refused.
pub(crate) const SUPERSEDED_PERMISSION_PREVIEW_RECEIPT: &str = "🔄 旧卡片已失效，正在重新处理";

/// The header of the standalone preview card shown while the superseded
/// withdrawal is retried.
pub(crate) const SUPERSEDED_PERMISSION_PREVIEW_HEADER: &str = "🔄 权限请求正在重新处理";

/// Why the preview card carries no controls.
pub(crate) fn superseded_permission_preview_note() -> &'static str {
    "这张卡片来自旧的进程，已不再提供操作；该请求正在由当前进程重新处理，\
     稍后会以自动授权或新的权限卡片呈现。"
}

/// The non-interactive preview card shown while the superseded withdrawal is
/// retried.
pub(crate) fn build_superseded_permission_preview_card() -> serde_json::Value {
    card_shell(
        SUPERSEDED_PERMISSION_PREVIEW_HEADER,
        "grey",
        vec![json!({
            "tag": "markdown",
            "content": superseded_permission_preview_note()
        })],
    )
}

/// The header of the card that explains a permission whose companion send
/// outcome is unknown. An unconfirmed delivery is not a completeness proof, so
/// the request was declined and no interactive approval is offered.
pub(crate) const UNCERTAIN_PERMISSION_HEADER: &str = "🚫 权限请求已拒绝（完整内容送达结果未知）";

/// Why the request was declined when the companion's outcome is unknown.
pub(crate) fn uncertain_permission_note() -> &'static str {
    "该权限请求的完整内容超过卡片显示预算，cola 已尝试通过伴随消息发送，但发送结果未知——它可能已送达，也可能没有。\
     在无法确认完整内容已送达之前，不能提供批准操作；该请求已按拒绝处理，在服务端已结清。\
     如需继续，请让 AI 重新发起该操作；也可以先开启自动授权（`/autoaccept on`）再执行。"
}

/// The non-interactive card that explains an unknown companion outcome.
pub(crate) fn build_uncertain_permission_card() -> serde_json::Value {
    card_shell(
        UNCERTAIN_PERMISSION_HEADER,
        "grey",
        vec![json!({ "tag": "markdown", "content": uncertain_permission_note() })],
    )
}

/// The receipt an inline over-budget block collapses to when its companion
/// outcome is unknown and the request was declined.
pub(crate) const UNCERTAIN_PERMISSION_RECEIPT: &str = "🚫 已拒绝：完整内容送达结果未知";

/// The label of the result card when a click is refused because the companion
/// outcome is unknown.
pub(crate) const UNCERTAIN_PERMISSION_CLICK_LABEL: &str = "🚫 已拒绝（完整内容送达结果未知）";

/// The label of the result card cola shows when its click finds no usable
/// confirmed companion delivery. It is a CLICK decision, not an automatic
/// refusal of the request, so the wording says the click was declined. It
/// deliberately does not claim the content was never sent: a stale record may
/// have delivered the *previous* target, and the full note below names that
/// possibility.
pub(crate) const MISSING_PERMISSION_CLICK_LABEL: &str = "🚫 已拒绝（没有匹配的完整内容）";

/// The receipt a clicked block collapses to when no usable confirmed companion
/// exists for it: the user's click was refused, nobody auto-declined the
/// request, and the bound may be the rendered body rather than a target length.
pub(crate) const MISSING_PERMISSION_RECEIPT: &str = "🚫 已拒绝：没有匹配的完整内容";

/// Why the click guard refuses an over-budget approval whose confirmed
/// companion delivery is missing or stale (ADR-0102): no delivered content
/// proves this exact request, so there is nothing the user could have reviewed
/// to approve. The click itself rejects the request, so it is settled
/// server-side.
pub(crate) fn missing_permission_click_note() -> String {
    "该权限请求的完整内容超过卡片显示预算，且没有找到已送达的伴随消息（或内容已变化）。\
     为了不让你批准没有完整看到的内容，本次点击已拒绝，该请求在服务端已结清。\
     如需继续，请让 AI 重新发起该操作；也可以先开启自动授权（`/autoaccept on`）再执行。"
        .to_string()
}

/// The receipt line an inline permission block collapses to when cola refused
/// it before it could be offered — its target is too long for the card to show
/// in full, so approving it would approve unseen text. Pinned with the refusal
/// header/note above, so the block, the standalone card and the chat notice
/// cannot drift.
pub(crate) fn unshowable_permission_receipt() -> String {
    format!("🚫 已自动拒绝：目标过长，{NO_COMPANION_TARGET}")
}

/// The header of a standalone card whose request cannot be collected at all.
pub(crate) const UNCOLLECTABLE_HEADER: &str = "❓ 无法在卡片上作答";

/// The body elements of a form prompt (spec #364, S6). Each typed field renders
/// as its own block — a markdown heading (number, title, description, status)
/// followed by the controls its kind demands, with a divider between blocks:
///
/// - a `String` with options renders one button per option, displaying each
///   option's label while submitting its value; a free-text input is added when
///   `custom` allows (or when the field has no options at all);
/// - a `Multiselect` renders toggle buttons whose clicks add/remove values in
///   the running selection ("已选"), committed by a per-question "确定该题"
///   button; typed custom answers render as removable chips kept verbatim;
/// - a `Boolean` renders 是/否 buttons, a `Number`/`Integer` a typed input, and
///   an `External` field its link plus an acknowledgement button.
///
/// `done[i]` marks a finalized field (a single-select/boolean answered by a
/// click, a multi-select confirmed) — it renders as a static "✅ … 已选" line
/// instead of controls, so answering one field never silently submits the
/// others. `answered[i]` is the finalized answer's submitted VALUES (or an open
/// multi-select's live toggles); the heading maps them to display labels. A
/// submit button appears when some (but not all) fields are answered (skip
/// remaining); a reject/cancel button sits at the bottom. The card callback
/// (`action: "question"`) posts the keyed answer back to the session. Shared by
/// the standalone question card and the inline section on the streaming card.
///
/// `title` (an elicitation's message) and `uncollectable` render at the top of
/// the block: the standalone card passes an empty title because its header
/// carries it, while an inline block shows both here. An
/// `uncollectable` request renders its reason and a decline control only —
/// never a field an answer could be typed into. Backends with a distinct
/// cancel action (`supports_cancel`, ACP elicitation) also get an explicit
/// cancel control beside the decline/reject control.
#[allow(clippy::too_many_arguments)] // title, reason, routing, fields, display state
pub fn question_elements(
    title: &str,
    uncollectable: Option<UncollectableReason>,
    request_id: &str,
    session_id: &str,
    questions: &[crate::backend::types::QuestionInfo],
    directory: &str,
    answered: &[Option<Vec<String>>],
    done: &[bool],
    open: usize,
    drafts: &[String],
    option_pages: &[usize],
    supports_cancel: bool,
) -> Vec<serde_json::Value> {
    let mut md = super::sanitize::CardMarkdown::new();
    // The public question card keeps the semantic "cannot answer"; the
    // Location Form passes 「取消」, its explicit decline.
    question_elements_with(
        &mut md,
        "🚫 无法回答",
        supports_cancel,
        title,
        uncollectable,
        request_id,
        session_id,
        questions,
        directory,
        answered,
        done,
        open,
        drafts,
        option_pages,
    )
}

/// [`question_elements`] on a sanitizer the caller already owns, for a card
/// that builds more than one model-text element: the [`CardMarkdown`] table
/// budget is per CARD, not per element, so a Location Form's context and its
/// question body must share one instance.
#[allow(clippy::too_many_arguments)]
fn question_elements_with(
    md: &mut super::sanitize::CardMarkdown,
    decline_label: &str,
    supports_cancel: bool,
    title: &str,
    uncollectable: Option<UncollectableReason>,
    request_id: &str,
    session_id: &str,
    questions: &[crate::backend::types::QuestionInfo],
    directory: &str,
    answered: &[Option<Vec<String>>],
    done: &[bool],
    open: usize,
    drafts: &[String],
    option_pages: &[usize],
) -> Vec<serde_json::Value> {
    use crate::backend::types::FormFieldKind;

    // Defence in depth: even a caller that forgot to mark the request
    // uncollectable must never render a secret field as an input. The neutral
    // model carries the marker on the field, and this renderer is the one place
    // an answer could be typed.
    let uncollectable = uncollectable.or_else(|| {
        questions
            .iter()
            .any(|question| question.secret)
            .then_some(UncollectableReason::SecretInput)
    });
    let is_done = |i: usize| -> bool { done.get(i).copied().unwrap_or(false) };
    let selected = |i: usize| -> Option<&Vec<String>> { answered.get(i).and_then(|slot| slot.as_ref()) };
    let mut elements: Vec<serde_json::Value> = Vec::new();
    // Question text comes from the model: sanitize it for the card dialect
    // through the caller's card-wide budget (the context and the block share
    // one sanitizer, or a sixth table across them reaches Feishu).

    // The request's own title (an elicitation's message, for example) belongs
    // on every surface; the standalone card puts it in the header and passes
    // an empty title here, while an inline block renders it here.
    if !title.is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "content": md.clean(&format!("**{}**", title)),
        }));
    }
    if let Some(reason) = uncollectable {
        elements.push(json!({
            "tag": "markdown",
            "content": md.clean(uncollectable_note(reason)),
        }));
    }

    if uncollectable.is_none() {
        // Issue #917: the Feishu Android client scrolls the message's bottom to
        // the keyboard's top when a card input takes focus, so an input with
        // more than about half a screen of content BELOW it is pushed off the
        // top of the screen — unreadable, and the typed text stays invisible.
        // Exactly one question is open at a time: it renders its controls, and
        // every other unanswered one folds into a collapsible panel, whose
        // folded cost is its header line (measured: folded content does not
        // push the input away). A single-question ask — the common case — is
        // unchanged.
        //
        // One root-level form owns the whole block (issue #917 part 3), so a
        // switch between questions is a form SUBMIT: the text typed into the
        // open question's box rides along in `form_value` and becomes that
        // question's draft, instead of being wiped by the repaint that opens
        // another one. Feishu rejects a `form` nested in a `collapsible_panel`
        // (ErrCode 200621), so the panel cannot own the switch: the form wraps
        // the panels (the legal direction) and the switch button—a submit—lives
        // inside the folded panel's body.
        let current = open_index(questions.len(), done, open);
        let page = question_page(questions.len(), done, open);
        // The only DIRECT form submit a question block can carry is the open
        // question's typed box (or its numeric field). A folded question's
        // switch is a submit only while that box exists, because its job is to
        // carry the draft; otherwise it is an ordinary action button. Feishu
        // counts only a form's direct children, so a switch nested in a folded
        // panel never makes a form legal on its own (#1294, live 230099).
        let open_typed = current.is_some_and(|index| questions.get(index).is_some_and(renders_typed_input));
        let mut form: Vec<serde_json::Value> = Vec::new();
        // Pager sits above questions so a typed box stays near the card's end (ADR-0100).
        push_question_pager(
            &mut form,
            &mut *md,
            request_id,
            session_id,
            questions.len(),
            done,
            page,
            current,
            open_typed,
        );
        // One budget for the whole page: the headings and panels of every
        // question share the 200-component limit with the option buttons, so a
        // request cannot buy more buttons by asking more questions (#1280).
        let mut option_budget = MAX_RENDERED_OPTION_BUTTONS;
        for (i, q) in questions.iter().enumerate().take(page.end).skip(page.start) {
            let multi = q.is_multi();
            let finalized = is_done(i);
            let block_start = form.len();
            let option_page = option_page(q.options.len(), option_pages.get(i).copied().unwrap_or(0));
            let page_options = option_page.end - option_page.start;
            let shown = page_options.min(option_budget);

            // Per-question heading: number + text + status, option bullets while
            // the question is still open (so the full option list reads together
            // with the controls right below), and the running selection.
            form.push(question_heading(
                &mut *md,
                i,
                q,
                finalized,
                selected(i),
                &option_page,
                shown,
            ));

            // Only the open question renders a typed box: it is the card's one
            // input (ADR-0093), and a single input keeps `form_value` — and so
            // the switch's draft — unambiguous.
            let is_open = Some(i) == current;
            if finalized {
                // Answered / confirmed: no controls, just the 已选 line above.
            } else {
                OptionPager {
                    request_id,
                    session_id,
                    directory,
                    question_index: i,
                    from: current.unwrap_or(0),
                    submit: open_typed,
                }
                .push(&mut form, &option_page);
                match q.kind {
                    // An external link is not answerable; acknowledging it is the
                    // only valid answer (the form schema requires the `true`).
                    FormFieldKind::External => {
                        let mut value = question_value(request_id, session_id, directory, i, "answer");
                        value["answer"] = json!("true");
                        form.push(json!({
                            "tag": "button",
                            "text": { "tag": "plain_text", "content": "✅ 我已了解" },
                            "type": "primary",
                            "value": value,
                        }));
                    }
                    // A boolean finalizes on one click, like a single-select: the
                    // answer value is the JSON boolean the form schema expects.
                    FormFieldKind::Boolean => {
                        for (label, answer, button_type) in
                            [("✅ 是", "true", "primary"), ("否", "false", "default")]
                        {
                            let mut value = question_value(request_id, session_id, directory, i, "answer");
                            value["answer"] = json!(answer);
                            form.push(json!({
                                "tag": "button",
                                "text": { "tag": "plain_text", "content": label },
                                "type": button_type,
                                "value": value,
                            }));
                        }
                    }
                    // A numeric field has no options: a typed input plus its
                    // submit is its only control, and the text is parsed into the
                    // field's number at reply time.
                    FormFieldKind::Number | FormFieldKind::Integer => {
                        if is_open {
                            form.extend(number_answer_elements(
                                request_id,
                                session_id,
                                directory,
                                i,
                                draft_of(drafts, i),
                            ));
                        }
                    }
                    // String / Multiselect: an option picker when the field
                    // declares options (the question tool always does) plus the
                    // custom-answer input; a String with none is just the input.
                    FormFieldKind::String | FormFieldKind::Multiselect => {
                        // Every option is its own button, up to the card's
                        // component budget. A folded `overflow` group was tried
                        // here and does not render when nested in the block's
                        // root-level form (#917 part 3), which left a long
                        // single-select with no control at all. Buttons inside
                        // the form are the proven shape (ADR-0038).
                        for opt in q.options.iter().skip(option_page.start).take(shown) {
                            // Multi-select buttons show their selected state so
                            // the user can see what's already picked while
                            // still toggling. Selection matches the submitted
                            // VALUE; the label is display only.
                            let is_selected = multi
                                && selected(i).is_some_and(|values| {
                                    values.iter().any(|value| value == opt.answer_value())
                                });
                            let mut value = question_value(request_id, session_id, directory, i, "answer");
                            value["answer"] = json!(opt.answer_value());
                            form.push(json!({
                                "tag": "button",
                                "text": {
                                    "tag": "plain_text",
                                    "content": if is_selected {
                                        format!("✅ {}", opt.label)
                                    } else {
                                        opt.label.clone()
                                    },
                                },
                                "type": if is_selected { "primary" } else { "default" },
                                "value": value,
                            }));
                        }
                        if page_options > shown {
                            push_option_omission_note(&mut form, &mut *md, q.options.len(), shown);
                        }
                        option_budget -= shown;

                        // Custom Answers: user-typed entries in the selection,
                        // rendered as selected buttons exactly like a picked option
                        // — a click removes the entry through the same toggle path
                        // (`reply: "answer"`). The button label is display-only
                        // (whitespace collapsed, long text truncated); the value
                        // carries the raw answer verbatim.
                        if multi && let Some(values) = selected(i) {
                            for value in values {
                                if q.options.iter().any(|opt| opt.answer_value() == value) {
                                    continue;
                                }
                                let mut payload =
                                    question_value(request_id, session_id, directory, i, "answer");
                                payload["answer"] = json!(value);
                                let label = if q.masked {
                                    crate::backend::types::MASKED_ANSWER_DISPLAY.to_string()
                                } else {
                                    custom_answer_label(value)
                                };
                                form.push(json!({
                                    "tag": "button",
                                    "text": {
                                        "tag": "plain_text",
                                        "content": format!("✅ {label}"),
                                    },
                                    "type": "primary",
                                    "value": payload,
                                }));
                            }
                        }

                        // Free-text answer (V1 questions allow custom by default).
                        // The typed text arrives in `action.form_value`; ws.rs
                        // injects it into the answer payload. Single-select submits
                        // a replacement (`reply: "answer"`); a multi-select ADDS
                        // the typed label to the toggled set (`reply: "custom"`),
                        // so the two never collide. A String field with no options
                        // always renders it — otherwise the field has no control.
                        if is_open && renders_typed_input(q) {
                            form.extend(custom_answer_elements(
                                request_id,
                                session_id,
                                directory,
                                i,
                                multi,
                                q.masked,
                                draft_of(drafts, i),
                            ));
                        }

                        // Multi-select: the commit action sits right under its own
                        // options instead of a far-away bottom submit. Clicking
                        // locks the toggled set (empty allowed — "不选") and
                        // collapses the question to 已选.
                        if multi {
                            form.push(json!({
                                "tag": "button",
                                "text": { "tag": "plain_text", "content": "✅ 确定该题" },
                                "type": "primary",
                                "value": question_value(request_id, session_id, directory, i, "confirm"),
                            }));
                        }
                    }
                }
            }

            // Fold every unanswered question but the open one (issue #917).
            // The block built above is exactly what the expanded question shows,
            // except the typed box, which only the open question renders. The
            // panel's body carries the switch: a form SUBMIT inside the panel
            // (legal — the panel, not the form, may be the nested one), so the
            // open question's typed text travels with it.
            let mut block: Vec<serde_json::Value> = form.split_off(block_start);
            if !finalized && !is_open {
                // A fold only exists while some question is open, so the
                // resolved open question is the box this switch rides.
                block.push(switch_button(
                    request_id,
                    session_id,
                    i,
                    current.unwrap_or(open),
                    open_typed,
                ));
                form.push(super::shell::collapsible_panel_elements(
                    &format!("{}. {}", i + 1, question_label(q, 40)),
                    std::mem::take(&mut block),
                    Some(&format!("question_{i}")),
                ));
            } else {
                form.append(&mut block);
            }

            // A divider separates question blocks so options never mix visually.
            if i + 1 < page.end {
                form.push(json!({ "tag": "hr" }));
            }
        }

        if let Some(submit) =
            question_submit_button(questions, done, current, request_id, session_id, directory)
        {
            form.push(submit);
        }
        form.push(question_reject_button(
            decline_label,
            request_id,
            session_id,
            directory,
        ));
        if supports_cancel {
            form.push(question_cancel_button(request_id, session_id, directory));
        }
        // Feishu rejects a `form` that holds no DIRECT submit button (230099,
        // issue #1294): a Boolean / External / option-only block renders only
        // plain action buttons, and a `form` around them is the one shape the
        // platform refuses. A folded question's switch does not count — it is
        // nested in a `collapsible_panel`, and the platform reads only the
        // form's own children (live 2026-12-06: a two-Boolean block still
        // failed with the nested switch present). The switch is a submit only
        // while the open question has a typed box (to carry its draft), and
        // that box's own submit is the direct child that makes the form legal.
        // The skip and reject controls are deliberately non-submit
        // (ADR-0094/0100). Without a direct submit there is no input either,
        // so the controls work as ordinary card actions unwrapped.
        if form_has_direct_submit(&form) {
            elements.push(json!({
                "tag": "form",
                "name": format!("form_{request_id}"),
                "elements": form,
            }));
        } else {
            elements.extend(form);
        }
    } else {
        // Nothing to collect: the reason's copy above and the decline control.
        // No form — there is no field an answer could be typed into.
        elements.push(question_reject_button(
            decline_label,
            request_id,
            session_id,
            directory,
        ));
        if supports_cancel {
            elements.push(question_cancel_button(request_id, session_id, directory));
        }
    }

    elements
}

/// Whether a question block holds a real form submit among the form's OWN
/// children: the open question's typed answer submit, or its numeric submit.
///
/// Feishu requires a `form` to contain at least one submit button (`230099`,
/// issue #1294), and it reads only direct children. A folded question's switch
/// is nested in a `collapsible_panel`, so it never satisfies the platform on
/// its own — the live two-Boolean card proved that. The skip and reject
/// controls are deliberately NOT submits (ADR-0094/0100: `form_value` must not
/// overwrite an option answer), so they cannot satisfy it either.
fn form_has_direct_submit(elements: &[serde_json::Value]) -> bool {
    elements.iter().any(super::element::is_form_submit)
}

/// One question's markdown heading: number + text + status, the option
/// bullets while the question is still open (so the full option list reads with
/// the controls right below), and the running selection. `finalized` collapses
/// it to the ✅ form; `selected` is the submitted/selected display values.
fn question_heading(
    md: &mut super::sanitize::CardMarkdown,
    index: usize,
    q: &crate::backend::types::QuestionInfo,
    finalized: bool,
    selected: Option<&Vec<String>>,
    option_page: &OptionPage,
    shown: usize,
) -> serde_json::Value {
    let mut heading = String::new();
    if finalized {
        // The finished block keeps the full question text (falling back to
        // the short title when the field has no description).
        let label = if q.question.is_empty() {
            q.title()
        } else {
            q.question.as_str()
        };
        heading.push_str(&format!("✅ **{}. {}**", index + 1, label));
    } else {
        heading.push_str(&format!(
            "**{}. {}{}**",
            index + 1,
            q.title(),
            if q.is_multi() { "（可多选）" } else { "" }
        ));
        if !q.header.is_empty() && q.header != q.question {
            heading.push_str(&format!("\n{}", q.question));
        }
        if option_page.total_pages > 1 {
            heading.push_str(&format!(
                "\n选项 {}–{} / {}",
                option_page.start + 1,
                option_page.end,
                q.options.len()
            ));
        }
        let page_options = q.options.get(option_page.start..option_page.end).unwrap_or(&[]);
        for opt in page_options.iter().take(shown) {
            if opt.description.is_empty() {
                heading.push_str(&format!("\n- {}", opt.label));
            } else {
                heading.push_str(&format!("\n- {} ({})", opt.label, opt.description));
            }
        }
        if page_options.len() > shown {
            heading.push_str(&format!("\n…（还有 {} 项未显示）", page_options.len() - shown));
        }
        if let Some(url) = &q.url {
            heading.push_str(&format!("\n🔗 {url}"));
        }
        if let Some(default) = &q.default_value {
            let shown = if q.masked {
                crate::backend::types::MASKED_ANSWER_DISPLAY.to_string()
            } else {
                default.to_strings().join("、")
            };
            heading.push_str(&format!("\n默认：{shown}"));
        }
    }
    if let Some(values) = selected.filter(|values| !values.is_empty()) {
        heading.push_str(&format!("\n👉 已选：{}", q.display_values(values).join("、")));
    }
    json!({ "tag": "markdown", "content": md.clean(&heading) })
}

/// The question the card renders open: `chosen` while it is still unanswered,
/// otherwise the first unanswered one; `None` when every question is finalized.
/// The renderer and the typed-answer freeze read this ONE predicate, so they
/// cannot disagree about which question is open (issue #917).
pub(crate) fn open_index(n: usize, done: &[bool], chosen: usize) -> Option<usize> {
    let is_done = |i: usize| done.get(i).copied().unwrap_or(false);
    if chosen < n && !is_done(chosen) {
        return Some(chosen);
    }
    (0..n).find(|i| !is_done(*i))
}

/// One rendered page of a multi-question form (#1428).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QuestionPage {
    page: usize,
    start: usize,
    end: usize,
    total_pages: usize,
}

/// The open question's page (or page 1 when all are answered), derived from
/// the same `open_index` predicate the typed-answer freeze uses.
fn question_page(questions_len: usize, done: &[bool], chosen: usize) -> QuestionPage {
    let total_pages = questions_len.div_ceil(MAX_QUESTIONS_PER_PAGE).max(1);
    let page = open_index(questions_len, done, chosen)
        .map(|index| index / MAX_QUESTIONS_PER_PAGE)
        .unwrap_or(0)
        .min(total_pages - 1);
    let start = page * MAX_QUESTIONS_PER_PAGE;
    let end = (start + MAX_QUESTIONS_PER_PAGE).min(questions_len);
    QuestionPage {
        page,
        start,
        end,
        total_pages,
    }
}

/// The first unanswered question on a page's range, if any. A page whose
/// questions are all finalized has no open question and no page-switch target.
fn first_unanswered_on_page(questions_len: usize, done: &[bool], page: usize) -> Option<usize> {
    let start = page * MAX_QUESTIONS_PER_PAGE;
    let end = (start + MAX_QUESTIONS_PER_PAGE).min(questions_len);
    (start..end).find(|i| !done.get(*i).copied().unwrap_or(false))
}

/// First unanswered question on the nearest page in that direction, skipping
/// fully answered pages; `None` at the boundary.
fn adjacent_unanswered_question(
    questions_len: usize,
    done: &[bool],
    page: QuestionPage,
    forward: bool,
) -> Option<usize> {
    let mut cursor = page.page;
    loop {
        if forward {
            cursor += 1;
            if cursor >= page.total_pages {
                return None;
            }
        } else {
            if cursor == 0 {
                return None;
            }
            cursor -= 1;
        }
        if let Some(index) = first_unanswered_on_page(questions_len, done, cursor) {
            return Some(index);
        }
    }
}

/// Page indicator plus previous/next turns to the first unanswered question on
/// the nearest page. A turn is a form submit while the open question has a
/// typed box, so the draft rides along; boundary turns disable (ADR-0052).
#[allow(
    clippy::too_many_arguments,
    reason = "pager needs form, routing and page #1428"
)]
fn push_question_pager(
    form: &mut Vec<serde_json::Value>,
    md: &mut super::sanitize::CardMarkdown,
    request_id: &str,
    session_id: &str,
    questions_len: usize,
    done: &[bool],
    page: QuestionPage,
    current: Option<usize>,
    open_typed: bool,
) {
    if page.total_pages <= 1 {
        return;
    }
    form.push(json!({
        "tag": "markdown",
        "content": md.clean(&format!(
            "第 {}/{} 页 · 共 {} 题",
            page.page + 1,
            page.total_pages,
            questions_len
        )),
    }));
    let from = current.unwrap_or(0);
    let previous = adjacent_unanswered_question(questions_len, done, page, false);
    let next = adjacent_unanswered_question(questions_len, done, page, true);
    for (label, target) in [("上一页", previous), ("下一页", next)] {
        let button = match target {
            Some(index) => switch_button_with_label(label, request_id, session_id, index, from, open_typed),
            None => json!({
                "tag": "button",
                "text": { "tag": "plain_text", "content": label },
                "type": "default",
                "disabled": true,
            }),
        };
        form.push(button);
    }
}

/// The unsubmitted text recorded for question `index`, or an empty seed.
fn draft_of(drafts: &[String], index: usize) -> &str {
    drafts.get(index).map(String::as_str).unwrap_or("")
}

/// The switch control a folded question carries. While the open question has a
/// typed box, the switch is a form SUBMIT so the typed draft rides along; its
/// routing then lives in the button `name` ("open|req|ses|qi|from") because a
/// form submit does not deliver the button `value`. Without a typed box there
/// is no draft to carry and no form to submit into, so the switch is an
/// ordinary action button: the same `value` (including `from_index`, the box it
/// rode) routes it, and the name fallback stays for a client that omits it.
/// The directory stays out, exactly like `submit_name` (Feishu caps `name` at
/// 100 chars).
fn switch_button(
    request_id: &str,
    session_id: &str,
    index: usize,
    from: usize,
    submit: bool,
) -> serde_json::Value {
    switch_button_with_label("▸ 作答这道题", request_id, session_id, index, from, submit)
}

/// The note a card-wide option-button budget truncation emits. An option page
/// boundary is not an omission and never reaches this helper.
fn push_option_omission_note(
    form: &mut Vec<serde_json::Value>,
    md: &mut super::sanitize::CardMarkdown,
    total_options: usize,
    shown: usize,
) {
    let note = if shown == 0 {
        format!("⚠️ 选项过多（{total_options} 项），请在终端客户端作答。")
    } else {
        format!("⚠️ 选项过多，只显示前 {shown} 项；完整的 {total_options} 项请在终端客户端作答。")
    };
    form.push(json!({
        "tag": "markdown",
        "content": md.clean(&note),
    }));
}

/// The option-list pager for one question (#1283): an ordinary action button
/// when the open question has no typed box, or a form submit when it does so
/// the typed draft rides the repaint. The routing lives in the name too
/// (`opage|req|ses|qi|page|from`), distinct from the question-switch `open`.
#[derive(Clone, Copy)]
struct OptionPager<'a> {
    request_id: &'a str,
    session_id: &'a str,
    directory: &'a str,
    question_index: usize,
    from: usize,
    submit: bool,
}

impl OptionPager<'_> {
    fn push(self, form: &mut Vec<serde_json::Value>, page: &OptionPage) {
        if page.total_pages <= 1 {
            return;
        }
        let previous = (page.page > 0).then(|| page.page - 1);
        let next = (page.page + 1 < page.total_pages).then(|| page.page + 1);
        for (label, target) in [("◀ 选项上页", previous), ("选项下页 ▶", next)] {
            form.push(match target {
                Some(target) => self.button(label, target),
                None => json!({
                    "tag": "button",
                    "text": { "tag": "plain_text", "content": label },
                    "type": "default",
                    "disabled": true,
                }),
            });
        }
    }

    fn button(self, label: &str, target: usize) -> serde_json::Value {
        let mut value = question_value(
            self.request_id,
            self.session_id,
            self.directory,
            self.question_index,
            "option_page",
        );
        value["option_page"] = json!(target);
        value["from_index"] = json!(self.from);
        let mut button = json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": label },
            "type": "default",
            "value": value,
        });
        if self.submit {
            button["form_action_type"] = json!("submit");
            button["name"] = json!(format!(
                "opage|{}|{}|{}|{target}|{}",
                self.request_id, self.session_id, self.question_index, self.from
            ));
        }
        button
    }
}

/// One question-opening control (a folded-question switch or a pager turn):
/// the same `open` action and routing payload, differing only in label.
fn switch_button_with_label(
    label: &str,
    request_id: &str,
    session_id: &str,
    index: usize,
    from: usize,
    submit: bool,
) -> serde_json::Value {
    let mut button = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": label },
        "type": "default",
        "value": {
            "action": "question",
            "reply": "open",
            "request_id": request_id,
            "session_id": session_id,
            "question_index": index,
            // Also in the value: a client that delivers `action.value` and no
            // name must still say which box the switch rode.
            "from_index": from,
        },
    });
    if submit {
        button["form_action_type"] = json!("submit");
        // `from` rides the name: a submit may deliver no `form_value` at all
        // (an empty box), and the guard that drops a superseded switch needs to
        // know which box it rode. Still short of the 100-char `name` cap.
        button["name"] = json!(format!("open|{request_id}|{session_id}|{index}|{from}"));
    }
    button
}

/// The bottom submit control: "跳过剩余" once some answer is finalized while
/// fields remain open, or a blank "提交" on a form with no required field so
/// defaults/omitted optionals can be accepted.
fn question_submit_button(
    questions: &[crate::backend::types::QuestionInfo],
    done: &[bool],
    current: Option<usize>,
    request_id: &str,
    session_id: &str,
    directory: &str,
) -> Option<serde_json::Value> {
    let answered = done.iter().filter(|d| **d).count();
    let skip_answered = answered > 0 && answered < questions.len();
    let accept_without_required = answered == 0
        && !questions.is_empty()
        && questions
            .iter()
            .all(|question| !question.required && question.accept_blank_submit);
    if !skip_answered && !accept_without_required {
        return None;
    }
    let label = if accept_without_required {
        "✅ 提交"
    } else {
        "✅ 提交（跳过剩余）"
    };
    let mut button = json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": label },
        "type": "primary",
        "value": {
            "action": "question",
            "reply": "submit",
            "request_id": request_id,
            "session_id": session_id,
            "directory": directory,
        },
    });
    // Only the blank accept control submits: it can be the user's only way to
    // send an edit to the open typed box (a prefilled default changed, or
    // cleared), and a non-submit click carries no `form_value` on Feishu.
    // Routing rides `name` because a real form submit may omit `action.value`;
    // the skip control stays an ordinary non-submit action.
    let open_typed = accept_without_required
        && current.is_some_and(|index| questions.get(index).is_some_and(renders_typed_input));
    if open_typed {
        let from = current.unwrap_or(0);
        button["form_action_type"] = json!("submit");
        button["name"] = json!(submit_name("submitb", request_id, session_id, from));
        button["value"]["from_index"] = json!(from);
    }
    Some(button)
}

/// The reject control every question block carries. One builder, so the
/// uncollectable block and an ordinary question cannot drift.
fn question_reject_button(
    decline_label: &str,
    request_id: &str,
    session_id: &str,
    directory: &str,
) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": decline_label },
        "type": "danger",
        "value": {
            "action": "question",
            "reply": "reject",
            "request_id": request_id,
            "session_id": session_id,
            "directory": directory,
        },
    })
}

/// The explicit cancel control for a backend whose cancel action is distinct
/// from decline (ACP form elicitation): it dispatches `cancel`, never
/// `decline`, so the agent receives the matching ACP action.
fn question_cancel_button(request_id: &str, session_id: &str, directory: &str) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": "取消" },
        "type": "default",
        "value": {
            "action": "question",
            "reply": "cancel",
            "request_id": request_id,
            "session_id": session_id,
            "directory": directory,
        },
    })
}

/// The routing payload every per-question control carries: which request, which
/// session (V2's session-scoped reply), the owning directory (ADR-0010) and
/// which field the click answers.
fn question_value(
    request_id: &str,
    session_id: &str,
    directory: &str,
    index: usize,
    reply: &str,
) -> serde_json::Value {
    json!({
        "action": "question",
        "reply": reply,
        "request_id": request_id,
        "session_id": session_id,
        "directory": directory,
        "question_index": index,
    })
}

/// The submit action's `name`: form submit callbacks do not always carry the
/// button `value`, so the routing payload is ALSO encoded here ("submit|req|
/// ses|qi", or "submitm|…" for a multi-select custom addition) and ws.rs
/// rebuilds the value from it when `action.value` is absent. The directory is
/// deliberately NOT in the name: Feishu caps `name` at 100 chars and
/// `submit|req|ses|qi|dir` overflows on deep paths, killing the whole card
/// update (ErrCode 11310 "name exceed the default maximum 100"). The handler
/// re-resolves the directory from the store / request flow when the fallback
/// fires.
fn submit_name(name_prefix: &str, request_id: &str, session_id: &str, index: usize) -> String {
    format!("{name_prefix}|{request_id}|{session_id}|{index}")
}

/// Whether this field renders a free-text input the Host can be typing
/// into: the custom-answer box, or a numeric field's form.
///
/// The render and the freeze that protects it (issue #917) read this ONE
/// predicate. A card that shows such an input may carry unsubmitted text the
/// client alone holds: Feishu rebuilds `body.elements` on every card update,
/// so an input comes back empty after any PATCH — a repaint while the Host
/// types eats their answer. The bridge therefore never repaints that card for
/// background progress ([`crate::bridge::turn::state::StreamAccumulator::awaits_typed_answer`]).
pub(crate) fn renders_typed_input(q: &crate::backend::types::QuestionInfo) -> bool {
    use crate::backend::types::FormFieldKind;
    match q.kind {
        // No options at all: the input is the field's only control.
        FormFieldKind::Number | FormFieldKind::Integer => true,
        // The custom-answer form: allowed by the field (V1 leaves `custom`
        // unset, which reads as allowed), or the field has no option to click.
        FormFieldKind::String | FormFieldKind::Multiselect => {
            q.custom_allowed() || (q.kind == FormFieldKind::String && q.options.is_empty())
        }
        FormFieldKind::Boolean | FormFieldKind::External => false,
    }
}

/// A custom (free-text) answer input plus its submit button, one per question.
/// Single-select submits a replacement; a multi-select ADDS the typed label to
/// the toggled set. The typed text arrives in `action.form_value` and is
/// injected by ws.rs.
///
/// Both elements belong to the card's ONE root-level form (issue #917 part 3):
/// the input and its submit are siblings there, not a form of their own. The
/// input is seeded with the question's recorded draft, so a switch between
/// questions does not lose text the Host typed.
fn custom_answer_elements(
    request_id: &str,
    session_id: &str,
    directory: &str,
    index: usize,
    multi: bool,
    masked: bool,
    draft: &str,
) -> Vec<serde_json::Value> {
    let (reply, name_prefix) = if multi {
        ("custom", "submitm")
    } else {
        ("answer", "submit")
    };
    let value = question_value(request_id, session_id, directory, index, reply);
    let input = answer_input(
        &format!("custom_{index}"),
        "✍️ 输入自定义答案",
        CUSTOM_INPUT_MAX_CHARS,
        draft,
        masked,
    );
    vec![
        input,
        json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "✍️ 自定义" },
            "type": "default",
            "form_action_type": "submit",
            "name": submit_name(name_prefix, request_id, session_id, index),
            "value": value,
        }),
    ]
}

/// A numeric field's answer box: single-line `text`, never `multiline_text`, so
/// Return cannot put a newline into a value that is parsed as a number. It still
/// seeds a draft, so a switch does not lose a half-typed number.
fn number_input(name: &str, draft: &str) -> serde_json::Value {
    let mut input = json!({
        "tag": "input",
        "name": name,
        "input_type": "text",
        "placeholder": { "tag": "plain_text", "content": "✍️ 输入数字" },
        "max_length": NUMERIC_INPUT_MAX_CHARS,
        "width": "fill",
    });
    if !draft.is_empty() {
        input["default_value"] = json!(draft);
    }
    input
}

/// A numeric field's answer box plus its submit: the typed text is parsed into
/// the field's number at reply time, and a value that cannot parse is left
/// unanswered rather than posted as an invalid answer.
fn number_answer_elements(
    request_id: &str,
    session_id: &str,
    directory: &str,
    index: usize,
    draft: &str,
) -> Vec<serde_json::Value> {
    let value = question_value(request_id, session_id, directory, index, "answer");
    vec![
        number_input(&format!("custom_{index}"), draft),
        json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "✅ 确定" },
            "type": "primary",
            "form_action_type": "submit",
            "name": submit_name("submit", request_id, session_id, index),
            "value": value,
        }),
    ]
}

/// Display label for a Custom Answer button: whitespace (newlines included)
/// collapses to single spaces and long text truncates with an ellipsis. The
/// stored answer and the callback value keep the raw text.
fn custom_answer_label(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(CUSTOM_ANSWER_LABEL_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// The header of a URL-mode ACP elicitation consent card (ADR-0147).
pub(crate) const URL_ELICITATION_HEADER: &str = "🔗 外部链接确认";
/// Card-size budgets for agent-controlled URL elicitation text: a 25 KB
/// message/URL must never push the card past Feishu's JSON limit. The URL
/// budget is large enough to show realistic signed URLs in full; longer URLs
/// are rendered across bounded per-element chunks, clipped only well beyond
/// what one card can carry.
const URL_ELICITATION_TEXT_MAX_CHARS: usize = 1_000;
/// Reserve below the whole-card JSON budget for the header, buttons, host,
/// title and JSON envelope.
const URL_ELICITATION_CARD_RESERVE_CHARS: usize = 6_000;
/// One markdown element stays under the observed 8,000 ASCII-character render
/// limit; a URL longer than this is split across elements instead of clipped.
const URL_ELICITATION_URL_CHUNK_CHARS: usize = 7_500;
const URL_ELICITATION_HOST_MAX_CHARS: usize = 300;

/// The largest URL (in characters, after normalization) whose full text fits
/// on a consent card. The URL appears twice in the card — once as the inert
/// display text and once in the accept button's `open_url` behavior — so it
/// gets half the budget left after reserving the rest of the card.
fn url_elicitation_url_max_chars() -> usize {
    (MAX_CARD_JSON_CHARS - URL_ELICITATION_CARD_RESERVE_CHARS) / 2
}

/// Whether the URL has a renderable host within the consent-card host bound.
fn url_elicitation_shape_ok(url: &str) -> bool {
    let host = url_elicitation_host(url);
    !host.is_empty() && host.chars().count() <= URL_ELICITATION_HOST_MAX_CHARS
}

/// Whether a serialized card fits Feishu's measured JSON budget.
fn url_card_fits(card: &serde_json::Value) -> bool {
    serde_json::to_string(card).is_ok_and(|json| json.len() <= MAX_CARD_JSON_CHARS)
}

/// Whether the full target host and full URL can both be displayed on the
/// actual consent card for this request and directory (including the title,
/// chunked URL copy, open_url behavior and controls). Anything false must never
/// get an accept control.
pub(crate) fn url_elicitation_fits_card(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
    session_title: Option<&str>,
) -> bool {
    let Some(url) = req.url.as_deref() else {
        return false;
    };
    if !url_elicitation_shape_ok(url) || url.chars().count() > MAX_CARD_JSON_CHARS {
        return false;
    }
    let mut card = url_elicitation_card(req, directory, true);
    name_session(&mut card, &req.session_id, directory, session_title);
    url_card_fits(&card)
}

/// The full target host of a URL elicitation: host plus any explicit port, so
/// the user sees exactly where the link points before consenting.
pub(crate) fn url_elicitation_host(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return String::new();
    };
    let host = match parsed.host() {
        Some(url::Host::Ipv6(address)) => format!("[{address}]"),
        Some(url::Host::Ipv4(address)) => address.to_string(),
        Some(url::Host::Domain(domain)) if !domain.is_empty() => domain.to_string(),
        _ => return String::new(),
    };
    let port = parsed
        .port()
        .or_else(|| crate::backend::parsing::explicit_url_port(url));
    match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// One agent-controlled line as an inline code span, so a bare URL can never
/// become a GFM autolink and Markdown syntax stays literal. Empty lines stay
/// empty to preserve paragraph breaks.
fn neutralized_lines(text: &str) -> String {
    text.split('\n')
        .map(super::sanitize::inline_code_literal)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Bold title/message lines, each line's text neutralized as a code span so
/// agent-supplied URLs or link syntax cannot become clickable before consent.
fn neutralized_title(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let code = super::sanitize::inline_code_literal(line);
            if code.is_empty() {
                String::new()
            } else {
                format!("**{code}**")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build the URL-mode ACP elicitation consent card: the agent's message, the
/// full target host and full URL, and explicit accept / decline / cancel
/// controls. Rendering is pure — cola never prefetches or opens the URL, and
/// never renders raw agent URL bytes as clickable Markdown before consent.
pub fn build_url_elicitation_card(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
) -> serde_json::Value {
    let Some(url) = req.url.as_deref() else {
        return serde_json::json!({});
    };
    if url_elicitation_shape_ok(url) && url.chars().count() <= MAX_CARD_JSON_CHARS {
        let candidate = url_elicitation_card(req, directory, true);
        if url_card_fits(&candidate) {
            return candidate;
        }
    }
    url_elicitation_card(req, directory, false)
}

fn url_elicitation_card(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
    displayable: bool,
) -> serde_json::Value {
    let Some(url) = req.url.as_deref() else {
        return serde_json::json!({});
    };
    let mut elements = Vec::new();
    if !req.title.is_empty() {
        let title = clip::clip(&req.title).cut(SurfaceBudget::chars(URL_ELICITATION_TEXT_MAX_CHARS));
        elements.push(json!({
            "tag": "markdown",
            "content": neutralized_title(&title),
        }));
    }
    let host =
        clip::clip(&url_elicitation_host(url)).cut(SurfaceBudget::chars(URL_ELICITATION_HOST_MAX_CHARS));
    let host_line = if host.is_empty() {
        "**目标主机**：（无法解析）".to_string()
    } else {
        format!("**目标主机**：{}", super::sanitize::inline_code_literal(&host))
    };
    if displayable {
        // Code spans are opaque to Markdown and GFM bare-URL autolinking, so
        // the full URL stays visible without becoming clickable before
        // explicit accept. A long URL is split across safe chunks, never
        // clipped while an accept control is present.
        let chunks = clip::clip(url).split(SurfaceBudget::plain(URL_ELICITATION_URL_CHUNK_CHARS));
        if chunks.len() <= 1 {
            let escaped_url = neutralized_lines(url);
            elements.push(json!({
                "tag": "markdown",
                "content": format!("{host_line}\n\n**完整链接**：\n{escaped_url}"),
            }));
        } else {
            elements.push(json!({
                "tag": "markdown",
                "content": format!("{host_line}\n\n**完整链接**："),
            }));
            for chunk in chunks {
                elements.push(json!({
                    "tag": "markdown",
                    "content": neutralized_lines(&chunk),
                }));
            }
        }
    } else {
        elements.push(json!({
            "tag": "markdown",
            "content": format!(
                "{host_line}\n\n**⚠️ 此链接无法在卡片内完整显示，已禁用接受。**\n\n请选择拒绝或取消。"
            ),
        }));
    }
    let control = |label: &str, reply: &str, button_type: &str| {
        json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": label },
            "type": button_type,
            "value": {
                "action": "question",
                "reply": reply,
                "request_id": req.id,
                "session_id": req.session_id,
                "directory": directory,
            },
        })
    };
    if displayable {
        let routing = json!({
            "action": "question",
            "reply": "accept",
            "request_id": req.id,
            "session_id": req.session_id,
            "directory": directory,
        });
        // One click opens the exact consented URL and delivers the accept
        // callback: the open_url and callback behaviors coexist on the button.
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "✅ 接受并打开链接" },
            "type": "primary",
            "behaviors": [
                { "type": "open_url", "default_url": url },
                { "type": "callback", "value": routing.clone() },
            ],
            "value": routing,
        }));
    }
    elements.push(control("🚫 拒绝", "decline", "danger"));
    elements.push(control("取消", "cancel", "default"));
    card_shell(URL_ELICITATION_HEADER, "blue", elements)
}

/// The completion card after a URL elicitation is accepted. The target URL is
/// emitted through the safe explicit-link helper (label escaped, destination
/// normalized) and budgeted; a URL too long to show in full is not made a
/// clickable link with a different target.
pub fn build_url_elicitation_accepted_card(url: &str) -> serde_json::Value {
    let render = |link: &str| {
        let body = CardMarkdown::new().clean(&format!("已接受并打开外部链接请求：\n\n{link}"));
        card_shell(
            "✅ 已接受",
            "green",
            vec![json!({ "tag": "markdown", "content": body })],
        )
    };
    let fits = |card: &serde_json::Value| {
        serde_json::to_string(card).is_ok_and(|json| json.len() <= MAX_CARD_JSON_CHARS)
    };
    let card = render(&super::sanitize::markdown_link(url, url));
    if fits(&card) {
        return card;
    }
    // A URL whose escaped label would overflow the card still gets a
    // clickable link with its exact destination under a short label.
    let card = render(&super::sanitize::markdown_link("打开链接", url));
    if fits(&card) {
        return card;
    }
    let display_url = clip::clip(url).cut(SurfaceBudget::chars(url_elicitation_url_max_chars()));
    let link = super::fenced_code(&display_url, None);
    render(&link)
}

/// The one-line summary a stale URL elicitation card carries.
pub fn url_elicitation_summary(req: &crate::backend::types::QuestionRequest) -> String {
    let host = req
        .url
        .as_deref()
        .map(url_elicitation_host)
        .filter(|host| !host.is_empty())
        .map(|host| clip::clip(&host).cut(SurfaceBudget::chars(URL_ELICITATION_HOST_MAX_CHARS)));
    let title = clip::clip(&req.title).cut(SurfaceBudget::chars(URL_ELICITATION_TEXT_MAX_CHARS));
    let mut text = String::new();
    if !title.is_empty() {
        text.push_str(&neutralized_lines(&title));
    }
    if let Some(host) = host {
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(&super::sanitize::inline_code_literal(&host));
    }
    if text.is_empty() && req.url.is_some() {
        text.push_str("外部链接请求");
    }
    text
}

/// Build the interactive question card (JSON 2.0): a header plus the question
/// body elements from `question_elements`. V2 forms carry their own title; V1
/// questions have none and get the generic header. Backends with a distinct
/// cancel action (`supports_cancel`, ACP elicitation) also get an explicit
/// cancel control beside decline/reject.
#[allow(clippy::too_many_arguments)] // routing, fields, and the paint it renders — #1596
pub fn build_question_card(
    title: &str,
    request_id: &str,
    session_id: &str,
    questions: &[crate::backend::types::QuestionInfo],
    directory: &str,
    answered: &[Option<Vec<String>>],
    done: &[bool],
    open: usize,
    drafts: &[String],
    option_pages: &[usize],
    supports_cancel: bool,
) -> serde_json::Value {
    let elements = question_elements(
        "",
        None,
        request_id,
        session_id,
        questions,
        directory,
        answered,
        done,
        open,
        drafts,
        option_pages,
        supports_cancel,
    );
    let header = if title.is_empty() {
        "❓ AI 想问你".to_string()
    } else {
        format!("❓ {title}")
    };
    card_shell(&header, "blue", elements)
}

/// The header of a directory-owned Location Form card (ADR-0103).
pub(crate) const LOCATION_FORM_HEADER: &str = "📍 目录级 MCP 请求";

/// The shared-connection caveat every Location Form card carries: the wire has
/// no caller marker, so cola cannot tell a caller-attributed form from a
/// no-caller one and must put the wider consent scope on every card.
pub(crate) const LOCATION_FORM_SHARED_CAVEAT: &str =
    "⚠️ 这个回答会代表整个目录提交；若多个目录共用同一条 MCP 连接，也可能一并提交其他目录的同类请求。";

/// The context block of a Location Form: the asking server, its message and
/// the directory the answer commits.
fn location_form_context(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
    md: &mut super::sanitize::CardMarkdown,
) -> String {
    let mut text = format!("**📍 目录**：`{directory}`");
    if let Some(server) = req.server.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(&format!("\n**🔌 MCP 服务器**：{server}"));
    }
    if let Some(message) = req.message.as_deref().filter(|m| !m.is_empty()) {
        text.push_str(&format!("\n\n{message}"));
    }
    text.push_str(&format!("\n\n{LOCATION_FORM_SHARED_CAVEAT}"));
    md.clean(&text)
}

/// The 「稍后」 control: withdraws the card without declining the request
/// (ADR-0103). It carries only routing — no session, because a Location Form
/// has none.
fn location_defer_button(request_id: &str, directory: &str) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": "💤 稍后" },
        "type": "default",
        "value": {
            "action": "question",
            "reply": "defer",
            "request_id": request_id,
            "session_id": "",
            "directory": directory,
            "location_form": true,
        },
    })
}

/// Stamp `location_form: true` onto every callback value the card carries, so
/// a plain click routes as a Location Form even before the flow reads its
/// remembered owner (a form submit whose routing is rebuilt from the button
/// name has no value and falls back to that owner).
fn mark_location_controls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("action").and_then(|v| v.as_str()) == Some("question") {
                map.insert("location_form".into(), serde_json::Value::Bool(true));
            }
            for child in map.values_mut() {
                mark_location_controls(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                mark_location_controls(child);
            }
        }
        _ => {}
    }
}

/// Build the standalone card for a **Location Form** (ADR-0103): the asking
/// server, its message, the committed directory and the shared-connection
/// caveat, then the ordinary typed fields (or the uncollectable reason), the
/// explicit decline, and 「稍后」. A typed input always stays at the card's end
/// (the `card-inputs` rule), so the defer control is inserted before the form.
#[allow(clippy::too_many_arguments)] // routing, fields, and the paint it renders
pub fn build_location_form_card(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
    answered: &[Option<Vec<String>>],
    done: &[bool],
    open: usize,
    drafts: &[String],
    option_pages: &[usize],
) -> serde_json::Value {
    // One card build owns one table budget: the context and the question body
    // must share this sanitizer, or five tables across them (six in total)
    // reach Feishu and the card is rejected on every retry.
    let mut md = super::sanitize::CardMarkdown::new();
    let mut elements = vec![json!({
        "tag": "markdown",
        "content": location_form_context(req, directory, &mut md),
    })];
    // The renderer enforces the secret refusal independently of the adapter's
    // request-level marker; the Location card's controls must read the same
    // decision, or a defensive caller's field-only secret would still get
    // 「稍后」.
    let uncollectable = req.uncollectable.or_else(|| {
        req.questions
            .iter()
            .any(|question| question.secret)
            .then_some(UncollectableReason::SecretInput)
    });
    let mut body = question_elements_with(
        &mut md,
        "🚫 取消",
        false,
        "",
        uncollectable,
        &req.id,
        "",
        &req.questions,
        directory,
        answered,
        done,
        open,
        drafts,
        option_pages,
    );
    // A form cola cannot collect at all (a secret field) is decline-only: the
    // ADR-0103 rule is that the only decision is an explicit 「取消」, so it
    // never offers 「稍后」 (a withdrawal would leave an unanswerable form with
    // no way back except `/mcp`).
    if uncollectable.is_none() {
        let defer = location_defer_button(&req.id, directory);
        match body
            .iter()
            .position(|element| element.get("tag").and_then(|tag| tag.as_str()) == Some("form"))
        {
            Some(form_at) => body.insert(form_at, defer),
            None => body.push(defer),
        }
    }
    elements.extend(body);
    let header = if uncollectable.is_some() {
        UNCOLLECTABLE_HEADER.to_string()
    } else if req.title.is_empty() {
        LOCATION_FORM_HEADER.to_string()
    } else {
        format!("📍 {}", req.title)
    };
    let mut card = card_shell(&header, "orange", elements);
    mark_location_controls(&mut card);
    card
}

/// The one-line summary a stale Location Form card carries: the asking server
/// and message (or the form's title), so the "handled elsewhere" card still
/// says what the form was about.
pub fn location_form_summary(req: &crate::backend::types::QuestionRequest) -> String {
    super::sanitize::CardMarkdown::new().clean(&location_form_summary_raw(req))
}

/// [`location_form_summary`] before markdown hygiene. **The result is raw
/// transcript text and must be cleaned before it reaches a card** — a caller
/// building a multi-element card threads one [`super::sanitize::CardMarkdown`]
/// and cleans this itself, so the card's one table budget is not spent by a
/// per-summary instance. The `_raw` suffix is the contract warning.
pub(crate) fn location_form_summary_raw(req: &crate::backend::types::QuestionRequest) -> String {
    let mut text = String::new();
    if let Some(server) = req.server.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(&format!("{server}："));
    }
    let what = req
        .message
        .as_deref()
        .filter(|m| !m.is_empty())
        .or_else(|| Some(req.title.as_str()).filter(|t| !t.is_empty()));
    match what {
        Some(what) => text.push_str(what),
        None => text.push_str(&question_summary_text(&req.questions)),
    }
    text
}

/// The card a Location Form's 「稍后」 click leaves in place of the withdrawn
/// one: the request is still pending, no decision was taken.
pub fn build_location_form_deferred_card(server: Option<&str>, message: Option<&str>) -> serde_json::Value {
    let mut detail = String::new();
    if let Some(server) = server.filter(|s| !s.is_empty()) {
        detail.push_str(&format!("**🔌 MCP 服务器**：{server}\n\n"));
    }
    if let Some(message) = message.filter(|m| !m.is_empty()) {
        detail.push_str(message);
        detail.push_str("\n\n");
    }
    detail.push_str("该请求仍然待处理；稍后可在 `/mcp` 中重新打开，再作答即可。");
    card_shell(
        "💤 已稍后处理",
        "grey",
        vec![json!({
            "tag": "markdown",
            "content": super::sanitize::CardMarkdown::new().clean(&detail),
        })],
    )
}

/// The bound on a request's own title/message on an uncollectable card. The
/// card is a single shared surface; a 6,000-character `<` message expands to
/// `&#60;` in the sanitizer and would pass Feishu's 25 KB JSON cap.
const UNCOLLECTABLE_TEXT_MAX: usize = 1_000;

/// The standalone card for a request cola cannot collect at all: the request's
/// own title/message (so the user knows what it was about), the reason's copy,
/// and the ordinary reject control — never a field the answer could be typed
/// into.
pub fn build_uncollectable_card(
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
) -> serde_json::Value {
    let reason = req.uncollectable.or_else(|| {
        req.questions
            .iter()
            .any(|question| question.secret)
            .then_some(UncollectableReason::SecretInput)
    });
    let mut md = CardMarkdown::new();
    let mut elements = Vec::new();
    if !req.title.is_empty() {
        let title = clip::clip(&req.title).cut(SurfaceBudget::chars(UNCOLLECTABLE_TEXT_MAX));
        elements.push(json!({
            "tag": "markdown",
            "content": md.clean(&format!("**{title}**")),
        }));
    }
    if let Some(message) = req.message.as_deref().filter(|message| !message.is_empty()) {
        let message = clip::clip(message).cut(SurfaceBudget::chars(UNCOLLECTABLE_TEXT_MAX));
        elements.push(json!({
            "tag": "markdown",
            "content": md.clean(&message),
        }));
    }
    elements.extend(question_elements(
        "",
        reason,
        &req.id,
        &req.session_id,
        &req.questions,
        directory,
        &[],
        &[],
        0,
        &[],
        &[],
        req.supports_cancel || req.is_request(),
    ));
    let header = match reason {
        Some(UncollectableReason::ActionRequired) => "❓ 需要在客户端处理",
        _ => UNCOLLECTABLE_HEADER,
    };
    card_shell(header, "orange", elements)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::types::{PermissionDecision, PermissionOption};
    use crate::feishu::card::element::{self, ElementTag};
    use crate::feishu::card::permission::*;
    use crate::feishu::card::tool_render::json_escaped_len;
    use crate::feishu::card::vocab::PERMISSION_ASK;

    fn permission_options(always: bool) -> Vec<PermissionOption> {
        crate::backend::types::default_permission_options(always)
    }

    fn button_with_label(card: &serde_json::Value, label: &str) -> serde_json::Value {
        card["body"]["elements"]
            .as_array()
            .expect("body elements")
            .iter()
            .find(|element| element["tag"] == "button" && element["text"]["content"].as_str() == Some(label))
            .unwrap_or_else(|| panic!("button `{label}` missing from card: {card}"))["value"]
            .clone()
    }

    /// #1094's gate finding: the fallback confirmation's Cancel must carry the
    /// surface decision, or its rebuild treats an Explicit request as Ordinary
    /// and re-offers Auto-Accept.
    #[test]
    fn a_fallback_confirmation_cancel_keeps_the_explicit_surface() {
        let card = build_fallback_permission_confirm_card(
            "ses",
            "per",
            "/w",
            "summary",
            1,
            &permission_options(true)[0],
            None,
            None,
            PermissionDecision::Explicit,
            true,
            false,
            FallbackLoss::NotDelivered,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        let cancel = elements
            .iter()
            .find(|element| element["text"]["content"] == "取消")
            .expect("the cancel button");
        assert_eq!(cancel["value"]["permission_decision"], "explicit");
    }

    /// The reason card is itself a surface, so it names the undelivered
    /// companion without claiming there is no chat target; the retry note and
    /// receipt keep the shared no-target clause.
    #[test]
    fn unshowable_permission_copy_distinguishes_the_reason_from_the_no_target_clause() {
        let note = unshowable_permission_note(crate::backend::PERMISSION_TARGET_MAX_CHARS);
        assert!(
            !note.contains(NO_COMPANION_TARGET),
            "the reason card is shown on a surface: {note}"
        );
        assert!(note.contains("完整内容也未能送达"), "{note}");
        let retry = unshowable_permission_retry_note();
        assert!(retry.contains(NO_COMPANION_TARGET), "{retry}");
        let receipt = unshowable_permission_receipt();
        assert!(receipt.contains(NO_COMPANION_TARGET), "{receipt}");
    }

    #[test]
    fn question_card_has_option_buttons_with_answer_payload() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "选择要在哪个目录继续".into(),
            header: "目录".into(),
            options: vec![
                crate::backend::types::QuestionOption {
                    label: "/a".into(),
                    description: "dir a".into(),
                    ..Default::default()
                },
                crate::backend::types::QuestionOption {
                    label: "/b".into(),
                    description: String::new(),
                    ..Default::default()
                },
            ],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let text = card.to_string();
        assert!(
            text.contains("选择要在哪个目录继续"),
            "question text missing: {}",
            text
        );

        // JSON 2.0: the block is ONE root-level form (issue #917 part 3), so the
        // option buttons, the open question's input and its submit are siblings
        // inside it.
        assert_eq!(card["schema"].as_str().unwrap(), "2.0");
        assert_eq!(
            card["body"]["elements"][0]["tag"], "form",
            "the whole question block is one form: {card}"
        );
        let elements = form_elements(&card);
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_0"),
            "the open question's box is inside the form: {card}"
        );
        let buttons: Vec<_> = elements.iter().filter(|e| e["tag"] == "button").collect();
        // one button per option + the custom submit + a reject button
        assert_eq!(buttons.len(), 4);

        let a_btn = buttons.iter().find(|b| b["text"]["content"] == "/a").unwrap();
        let value = &a_btn["value"];
        assert_eq!(value["action"], "question");
        assert_eq!(value["reply"], "answer");
        assert_eq!(value["request_id"], "que_1");
        assert_eq!(value["session_id"], "ses_1");
        assert_eq!(value["question_index"], 0);
        assert_eq!(value["answer"], "/a");

        let reject = buttons.iter().find(|b| b["value"]["reply"] == "reject").unwrap();
        assert_eq!(reject["value"]["request_id"], "que_1");
    }

    /// A single-select question with five options — every option gets its own
    /// button.
    fn many_option_question() -> crate::backend::types::QuestionInfo {
        let options = (0..5)
            .map(|i| crate::backend::types::QuestionOption {
                label: format!("/a{}", i),
                description: String::new(),
                ..Default::default()
            })
            .collect();
        crate::backend::types::QuestionInfo {
            question: "选一个目录".into(),
            header: "目录".into(),
            options,
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }
    }

    /// One button per option, never a folding group: an `overflow` nested in
    /// the block's root-level form does not render (#917 part 3 regression).
    #[test]
    fn question_card_many_options_stay_buttons() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[many_option_question()],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        assert!(
            elements.iter().all(|e| e["tag"] != "overflow"),
            "no folding group: {card}"
        );
        let option_buttons: Vec<_> = elements
            .iter()
            .filter(|e| e["tag"] == "button" && e["value"]["answer"].is_string())
            .collect();
        assert_eq!(option_buttons.len(), 5, "one button per option: {card}");
        assert_eq!(option_buttons[0]["value"]["answer"], "/a0");
        assert_eq!(option_buttons[4]["value"]["answer"], "/a4");
        // Five options plus the custom submit and the reject control.
        let buttons: Vec<_> = elements.iter().filter(|e| e["tag"] == "button").collect();
        assert_eq!(buttons.len(), 7, "5 options + custom submit + reject: {card}");
        let reject = buttons
            .iter()
            .find(|b| b["value"]["reply"] == "reject")
            .expect("reject button stays");
        assert_eq!(reject["value"]["request_id"], "que_1");
    }

    #[test]
    fn question_card_many_options_keep_custom_answer_form() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[many_option_question()],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let form = &card["body"]["elements"][0];
        assert_eq!(form["tag"], "form", "one root-level form: {card}");
        assert_eq!(form["name"], "form_que_1");
        assert!(form.to_string().contains("form_action_type"));
        assert!(
            form.to_string().contains("\"tag\":\"input\""),
            "the many-option question still gets its answer box: {card}"
        );
    }

    fn options_question(n: usize, custom: Option<bool>) -> crate::backend::types::QuestionInfo {
        crate::backend::types::QuestionInfo {
            question: "选一个目录".into(),
            header: "目录".into(),
            options: (0..n)
                .map(|i| crate::backend::types::QuestionOption {
                    label: format!("/a{i}"),
                    description: String::new(),
                    ..Default::default()
                })
                .collect(),
            kind: crate::backend::types::FormFieldKind::String,
            custom,
            ..Default::default()
        }
    }

    fn option_answers(card: &serde_json::Value) -> Vec<String> {
        all_elements(card)
            .into_iter()
            .filter(|e| e["tag"] == "button" && e["value"]["answer"].is_string())
            .filter_map(|e| e["value"]["answer"].as_str().map(str::to_string))
            .collect()
    }

    /// #1283: a 200-option question pages its option list inside the same
    /// card rather than truncating it with a terminal-client note. Each page
    /// shows 12 buttons and names its range; the pager routes separately from
    /// the question switch and submits the form so a typed draft can ride it.
    #[test]
    fn question_card_pages_a_200_option_list_instead_of_truncating() {
        let question = options_question(200, None);
        let first = build_question_card(
            "",
            "que_1",
            "ses_1",
            std::slice::from_ref(&question),
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[0],
            false,
        );
        let answers = option_answers(&first);
        assert_eq!(answers.len(), MAX_OPTIONS_PER_QUESTION, "12 options on page 1");
        assert_eq!(answers.first().map(String::as_str), Some("/a0"));
        assert_eq!(answers.last().map(String::as_str), Some("/a11"));
        let text = card_text(&first);
        assert!(text.contains("选项 1–12 / 200"), "page 1 indicator: {text}");
        assert!(!text.contains("选项过多"), "a page is not an omission: {text}");
        assert!(
            !text.contains("终端客户端"),
            "no terminal fallback needed: {text}"
        );
        let elements = form_elements(&first);
        let next = elements
            .iter()
            .find(|e| e["text"]["content"] == "选项下页 ▶")
            .expect("page 1 offers the next page");
        assert_eq!(next["value"]["reply"], "option_page");
        assert_eq!(next["value"]["question_index"], 0);
        assert_eq!(next["value"]["option_page"], 1);
        assert_eq!(next["form_action_type"], "submit");
        assert_eq!(next["name"], "opage|que_1|ses_1|0|1|0");
        let prev = elements
            .iter()
            .find(|e| e["text"]["content"] == "◀ 选项上页")
            .expect("page 1 has a disabled previous control");
        assert_eq!(prev["disabled"], true);
        let input_at = elements
            .iter()
            .position(|e| e["tag"] == "input")
            .expect("the open box stays");
        let next_at = elements
            .iter()
            .position(|e| e["text"]["content"] == "选项下页 ▶")
            .expect("the option pager stays");
        assert!(next_at < input_at, "option pager sits above the input: {first}");

        let second = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[question],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[1],
            false,
        );
        let answers = option_answers(&second);
        assert_eq!(answers.len(), MAX_OPTIONS_PER_QUESTION);
        assert_eq!(answers.first().map(String::as_str), Some("/a12"));
        assert_eq!(answers.last().map(String::as_str), Some("/a23"));
        let text = card_text(&second);
        assert!(text.contains("选项 13–24 / 200"), "page 2 indicator: {text}");
        let elements = form_elements(&second);
        let prev = elements
            .iter()
            .find(|e| e["text"]["content"] == "◀ 选项上页")
            .expect("page 2 offers the previous page");
        assert_eq!(prev["value"]["option_page"], 0);
        let next = elements
            .iter()
            .find(|e| e["text"]["content"] == "选项下页 ▶")
            .expect("page 2 offers the next page");
        assert_eq!(next["value"]["option_page"], 2);
    }

    #[test]
    fn an_out_of_range_option_page_clamps_to_the_last_page() {
        let question = options_question(200, None);
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[question],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[99],
            false,
        );
        let answers = option_answers(&card);
        assert_eq!(answers.len(), 8, "200 = 16*12 + 8: {card}");
        assert_eq!(answers.first().map(String::as_str), Some("/a192"));
        assert_eq!(answers.last().map(String::as_str), Some("/a199"));
        let text = card_text(&card);
        assert!(text.contains("选项 193–200 / 200"), "last page indicator: {text}");
        let elements = form_elements(&card);
        let next = elements
            .iter()
            .find(|e| e["text"]["content"] == "选项下页 ▶")
            .expect("the last page keeps its disabled next control");
        assert_eq!(next["disabled"], true);
    }

    #[test]
    fn a_finalized_question_renders_no_option_pager_or_buttons() {
        let question = options_question(200, None);
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[question],
            "/tmp/proj/lib",
            &[Some(vec!["/a0".into()])],
            &[true],
            0,
            &[],
            &[1],
            false,
        );
        assert!(option_answers(&card).is_empty(), "no option buttons: {card}");
        let text = card.to_string();
        assert!(!text.contains("选项下页 ▶"), "no option pager: {text}");
        assert!(!text.contains("选项 13–24 / 200"), "no page indicator: {text}");
    }

    #[test]
    fn an_option_page_turn_without_a_typed_box_is_a_plain_action() {
        let question = options_question(200, Some(false));
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[question],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[0],
            false,
        );
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "no direct submit means no form wrapper: {card}"
        );
        let next = all_elements(&card)
            .into_iter()
            .find(|e| e["text"]["content"] == "选项下页 ▶")
            .expect("page 1 offers the next page");
        assert_eq!(next["value"]["reply"], "option_page");
        assert_eq!(next["value"]["option_page"], 1);
        assert!(
            next.get("form_action_type").is_none(),
            "an option turn with no typed box does not submit: {next}"
        );
    }

    /// #1283: eight questions each with a 200-option list still fit the card
    /// budgets: the shared 40-button option budget holds and the per-question
    /// option pagers stay inside the component ceiling.
    #[test]
    fn option_pages_select_each_questions_own_slice() {
        let questions = vec![
            options_question(25, Some(false)),
            options_question(25, Some(false)),
        ];
        let card = build_question_card(
            "",
            "que_pages",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None, None],
            &[false, false],
            0,
            &[],
            &[1, 2],
            false,
        );
        let answers = option_answers(&card);
        assert!(answers.contains(&"/a12".to_string()));
        assert!(answers.contains(&"/a24".to_string()));
        assert!(!answers.contains(&"/a0".to_string()));
        let text = card.to_string();
        assert!(text.contains("选项 13–24 / 25"), "question 0 page 2: {text}");
        assert!(text.contains("选项 25–25 / 25"), "question 1 page 3: {text}");
    }

    #[test]
    fn eight_long_option_questions_stay_within_the_card_budgets() {
        let questions: Vec<_> = (0..8).map(|_| options_question(200, None)).collect();
        let n = questions.len();
        let card = build_question_card(
            "",
            "que_many_opts",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &vec![None; n],
            &vec![false; n],
            0,
            &[],
            &vec![0; n],
            false,
        );
        let answers = option_answers(&card);
        assert_eq!(
            answers.len(),
            MAX_RENDERED_OPTION_BUTTONS,
            "shared 40-button budget"
        );
        assert!(
            card_text(&card).contains("选项过多") && card_text(&card).contains("终端客户端"),
            "budget truncation still names the omission: {card}"
        );
        let components = crate::feishu::card::session::card_components(&card);
        assert!(
            components <= crate::feishu::card::MAX_CARD_COMPONENTS,
            "components {components} exceed the card ceiling"
        );
    }

    /// The option budget is per CARD, not per question: 17 questions with 12
    /// options each cannot buy 204 buttons past Feishu's 200-component limit.
    #[test]
    fn question_card_many_questions_share_one_option_budget() {
        let question = |q: usize| crate::backend::types::QuestionInfo {
            question: format!("问题 {q}"),
            header: format!("Q{q}"),
            options: (0..MAX_OPTIONS_PER_QUESTION)
                .map(|i| crate::backend::types::QuestionOption {
                    label: format!("/q{q}_{i}"),
                    description: String::new(),
                    ..Default::default()
                })
                .collect(),
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        };
        let questions: Vec<_> = (0..17).map(question).collect();
        let n = questions.len();
        let card = build_question_card(
            "",
            "que_many",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &vec![None; n],
            &vec![false; n],
            0,
            &[],
            &[],
            false,
        );
        let text = card.to_string();
        // Folded questions put their buttons inside panels, so count the
        // serialized answer payloads rather than the form's direct children.
        let buttons = text.matches("\"answer\":").count();
        assert_eq!(
            buttons, MAX_RENDERED_OPTION_BUTTONS,
            "the whole card shares one option budget: {card}"
        );
        assert!(text.contains("选项过多"), "the omission is named: {text}");
        assert!(
            text.contains("终端客户端"),
            "the host-client pointer is named: {text}"
        );
        assert!(
            text.contains("第 1/3 页 · 共 17 题"),
            "the page indicator replaces the truncation note: {text}"
        );
        assert!(
            !text.contains("表单过长"),
            "the form is paged, not truncated: {text}"
        );
        assert!(
            !text.contains("Q16"),
            "the question tail is on another page: {text}"
        );
        let components = crate::feishu::card::session::card_components(&card);
        assert!(
            components <= crate::feishu::card::MAX_CARD_COMPONENTS,
            "components {components} exceed the card ceiling"
        );
    }

    /// #1428: a request past the 8-question page size pages inside the same
    /// card. Page 1 renders questions 1–8 with a pager whose next turn opens
    /// question 9; a typed open question turns the page via a form submit so
    /// its draft rides along.
    #[test]
    fn a_long_form_pages_questions_in_the_same_card() {
        let questions: Vec<_> = (1..=17).map(string_question).collect();
        let n = questions.len();
        let first = build_question_card(
            "",
            "que_pages",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &vec![false; n],
            0,
            &[],
            &[],
            false,
        );
        let text = first.to_string();
        assert!(text.contains("第 1/3 页 · 共 17 题"), "page 1 indicator: {text}");
        assert!(text.contains("**8. h8**"), "page 1 reaches question 8: {text}");
        assert!(!text.contains("**9. h9**"), "question 9 is on page 2: {text}");
        let elements = form_elements(&first);
        let prev = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "上一页")
            .expect("page 1 keeps a previous turn");
        assert_eq!(prev["disabled"], json!(true), "no page before page 1: {prev}");
        let next = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "下一页")
            .expect("page 1 offers the next page");
        assert_eq!(next["value"]["reply"], "open");
        assert_eq!(next["value"]["question_index"], 8);
        assert_eq!(next["value"]["from_index"], 0);
        assert_eq!(
            next["form_action_type"], "submit",
            "a typed open question rides the page turn: {next}"
        );
        assert_eq!(
            next["name"], "open|que_pages|ses_1|8|0",
            "the page turn routes like a switch: {next}"
        );

        let second = build_question_card(
            "",
            "que_pages",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &vec![false; n],
            8,
            &[],
            &[],
            false,
        );
        let text = second.to_string();
        assert!(text.contains("第 2/3 页 · 共 17 题"), "page 2 indicator: {text}");
        assert!(text.contains("**9. h9**"), "page 2 starts at question 9: {text}");
        assert!(text.contains("**16. h16**"), "page 2 ends at question 16: {text}");
        assert!(!text.contains("**1. h1**"), "page 1 is off the card: {text}");
        let elements = form_elements(&second);
        let prev = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "上一页")
            .expect("page 2 offers the previous page");
        assert_eq!(prev["value"]["question_index"], 0);
        assert_eq!(prev["name"], "open|que_pages|ses_1|0|8");
        let next = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "下一页")
            .expect("page 2 offers the next page");
        assert_eq!(next["value"]["question_index"], 16);
        assert_eq!(next["name"], "open|que_pages|ses_1|16|8");
    }

    /// A fully answered page in the middle cannot dead-end navigation: the
    /// page turn targets the next page that still has an unanswered question.
    #[test]
    fn a_page_turn_skips_fully_answered_pages() {
        let questions: Vec<_> = (1..=17).map(string_question).collect();
        let n = questions.len();
        let mut done = vec![false; n];
        for flag in done.iter_mut().take(16).skip(8) {
            *flag = true;
        }
        let card = build_question_card(
            "",
            "que_skip",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &done,
            0,
            &[],
            &[],
            false,
        );
        let next = form_elements(&card)
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "下一页")
            .expect("page 1 still offers the next page");
        assert_eq!(
            next["value"]["question_index"], 16,
            "the fully answered middle page is skipped: {next}"
        );
    }

    /// Backward navigation also skips a fully answered middle page, so a user
    /// on a later page reaches the earlier unanswered page.
    #[test]
    fn a_backward_page_turn_skips_fully_answered_pages() {
        let questions: Vec<_> = (1..=17).map(string_question).collect();
        let n = questions.len();
        let mut done = vec![false; n];
        for flag in done.iter_mut().take(16).skip(8) {
            *flag = true;
        }
        let card = build_question_card(
            "",
            "que_skip_back",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &done,
            16,
            &[],
            &[],
            false,
        );
        let prev = form_elements(&card)
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "上一页")
            .expect("page 3 offers the previous page");
        assert_eq!(
            prev["value"]["question_index"], 0,
            "the fully answered middle page is skipped: {prev}"
        );
    }

    /// ADR-0100: moving the pager above the questions keeps the typed box at
    /// the card's end even when the open question is the page's last one.
    #[test]
    fn the_open_questions_input_stays_at_the_card_end_with_a_pager() {
        let questions: Vec<_> = (1..=9).map(string_question).collect();
        let n = questions.len();
        let card = build_question_card(
            "",
            "que_end",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &vec![false; n],
            7,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let input_at = elements
            .iter()
            .position(|e| e["tag"] == "input")
            .expect("question 8 renders its box");
        let next_at = elements
            .iter()
            .position(|e| e["tag"] == "button" && e["text"]["content"] == "下一页")
            .expect("the pager is rendered");
        assert!(
            next_at < input_at,
            "the pager must sit above the open question's input: {card}"
        );
        let after_input = elements.len() - input_at - 1;
        assert!(
            after_input <= 2,
            "only the input's submit and the reject sit below the box ({after_input}): {card}"
        );
    }

    /// A page turn over an open question with no typed box is an ordinary
    /// action (not a submit), so a submit-less card stays unwrapped (#1294).
    #[test]
    fn a_page_turn_without_a_typed_box_is_not_a_submit() {
        let boolean = |n: usize| crate::backend::types::QuestionInfo {
            question: format!("确认 {n}"),
            header: format!("h{n}"),
            kind: crate::backend::types::FormFieldKind::Boolean,
            ..Default::default()
        };
        let questions: Vec<_> = (1..=9).map(boolean).collect();
        let n = questions.len();
        let card = build_question_card(
            "",
            "que_bool_pages",
            "ses_1",
            &questions,
            "/tmp/proj",
            &vec![None; n],
            &vec![false; n],
            0,
            &[],
            &[],
            false,
        );
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "no direct submit means no form wrapper: {card}"
        );
        let next = all_elements(&card)
            .into_iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "下一页")
            .expect("page 1 offers the next page");
        assert_eq!(next["value"]["reply"], "open");
        assert_eq!(next["value"]["question_index"], 8);
        assert!(
            next.get("form_action_type").is_none(),
            "a page turn with no box to carry does not submit: {next}"
        );
    }

    #[test]
    fn question_card_many_options_custom_disabled_still_buttons() {
        let mut q = many_option_question();
        q.custom = Some(false);
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[q],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = all_elements(&card);
        // No typed input means no submit, and Feishu rejects a submit-less form
        // (230099, issue #1294): the controls render unwrapped.
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "a custom-disabled option block has no submit and needs no form: {card}"
        );
        assert!(
            elements.iter().all(|e| e["tag"] != "overflow"),
            "no folding group: {card}"
        );
        assert_eq!(
            elements
                .iter()
                .filter(|e| e["tag"] == "button" && e["value"]["answer"].is_string())
                .count(),
            5,
            "every option keeps its button: {card}"
        );
        assert!(
            elements.iter().all(|e| e["tag"] != "input"),
            "custom-disabled question must not get an input: {}",
            card
        );
    }

    /// Issue #917: the predicate that RENDERS the free-text input and the one
    /// that freezes the card's clock are the same, so a card cannot carry an
    /// unprotected input (or be frozen with no input to protect).
    #[test]
    fn renders_typed_input_matches_the_fields_that_render_a_form() {
        use crate::backend::types::{FormFieldKind, QuestionInfo, QuestionOption};
        let q = |kind, options: usize, custom: Option<bool>| QuestionInfo {
            question: "q".into(),
            header: "h".into(),
            options: (0..options)
                .map(|i| QuestionOption {
                    label: format!("/a{i}"),
                    ..Default::default()
                })
                .collect(),
            kind,
            custom,
            ..Default::default()
        };
        assert!(
            renders_typed_input(&q(FormFieldKind::String, 0, None)),
            "an optionless String renders only the input"
        );
        assert!(
            renders_typed_input(&q(FormFieldKind::String, 2, Some(true))),
            "custom allowed renders the input beside options"
        );
        assert!(renders_typed_input(&q(FormFieldKind::Multiselect, 2, Some(true))));
        assert!(
            !renders_typed_input(&q(FormFieldKind::String, 2, Some(false))),
            "custom disabled: options only"
        );
        assert!(!renders_typed_input(&q(
            FormFieldKind::Multiselect,
            2,
            Some(false)
        )));
        assert!(
            !renders_typed_input(&q(FormFieldKind::Boolean, 0, None)),
            "yes/no buttons, no input"
        );
        assert!(!renders_typed_input(&q(FormFieldKind::External, 0, None)));
        assert!(renders_typed_input(&q(FormFieldKind::Number, 0, None)));
        assert!(
            renders_typed_input(&q(FormFieldKind::Integer, 2, Some(false))),
            "a numeric field is its form whatever its options"
        );
    }

    #[test]
    fn question_card_custom_answer_form_added_when_custom_allowed() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "q".into(),
            header: "h".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None, // default: custom answers allowed,
            ..Default::default()
        }];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let form = &card["body"]["elements"][0];
        assert_eq!(form["tag"], "form", "one root-level form: {card}");
        assert_eq!(form["name"], "form_que_1");
        let input = form_elements(&card)
            .iter()
            .find(|e| e["tag"] == "input")
            .expect("custom-allowed question gets an input inside the form")
            .clone();
        // The custom-answer box is a multiline textarea (better typing on both
        // PC and mobile than the default single-line input). rows:1 starts it
        // compact; auto_resize grows it with the text.
        assert_eq!(input["input_type"], "multiline_text");
        assert_eq!(input["rows"], 1);
        assert_eq!(input["auto_resize"], true);
        assert!(
            form_elements(&card)
                .iter()
                .any(|e| e["form_action_type"] == "submit"),
            "the box has its submit beside it: {card}"
        );
    }

    #[test]
    fn question_card_custom_disabled_has_no_input_form() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "q".into(),
            header: "h".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: Some(false),
            ..Default::default()
        }];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = all_elements(&card);
        assert!(
            elements.iter().all(|e| e["tag"] != "input"),
            "custom-disabled question must not get an input: {}",
            card
        );
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "no input and no submit means no form (230099): {card}"
        );
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "button" && e["value"]["reply"] == "reject"),
            "the reject control stays: {card}"
        );
    }

    #[test]
    fn multi_select_question_gets_confirm_button_and_custom_form() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "选择水果".into(),
            header: "水果".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "苹果".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::Multiselect,
            custom: None,
            ..Default::default()
        }];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        // The per-question 确定该题 button commits the toggled selection.
        let confirm = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 确定该题")
            .expect("multi-select must get a 确定该题 button");
        assert_eq!(confirm["value"]["reply"], "confirm");
        assert_eq!(confirm["value"]["question_index"], 0);
        // A multi-select keeps its option toggle buttons.
        let opt = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["answer"] == "苹果")
            .expect("option toggle button missing");
        assert_eq!(opt["value"]["reply"], "answer");
        // Multi-select supports a custom answer too (reply "custom" adds it):
        // the input and its submit sit in the same root form.
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "button" && e["value"]["reply"] == "custom"),
            "multi-select custom submit must reply with custom: {card}"
        );
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_0"),
            "multi-select custom box missing: {card}"
        );
    }

    #[test]
    fn multi_select_custom_answers_render_as_removable_buttons() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "选择水果".into(),
            header: "水果".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "苹果".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::Multiselect,
            custom: None,
            ..Default::default()
        }];
        // The selection holds an option and a multiline Custom Answer; the
        // custom label is not an option label, so it gets its own chip.
        let answered = vec![Some(vec!["苹果".to_string(), "自定\n答案".to_string()])];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &answered,
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let chip = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["answer"] == "自定\n答案")
            .expect("Custom Answer chip missing");
        // The chip re-enters as a normal toggle; the RAW text rides in `value`.
        assert_eq!(chip["value"]["reply"], "answer");
        assert_eq!(chip["value"]["question_index"], 0);
        assert_eq!(chip["type"], "primary");
        // Display label is collapsed; the value keeps the raw newline.
        assert_eq!(chip["text"]["content"], "✅ 自定 答案");
        // The option renders exactly one button — the custom walk skips it.
        assert_eq!(
            elements
                .iter()
                .filter(|e| e["tag"] == "button" && e["value"]["answer"] == "苹果")
                .count(),
            1
        );
    }

    #[test]
    fn custom_answer_button_label_collapses_and_truncates() {
        // Whitespace (newlines included) collapses to single spaces.
        assert_eq!(custom_answer_label("  a\n\nb  c "), "a b c");
        // At the cap: no ellipsis.
        let exact = "二".repeat(CUSTOM_ANSWER_LABEL_CHARS);
        assert_eq!(custom_answer_label(&exact), exact);
        // Over the cap: truncated with a single ellipsis.
        let long = "一".repeat(CUSTOM_ANSWER_LABEL_CHARS + 5);
        let label = custom_answer_label(&long);
        assert_eq!(label.chars().count(), CUSTOM_ANSWER_LABEL_CHARS + 1);
        assert!(label.ends_with('…'));
    }

    #[test]
    fn single_select_never_renders_custom_answer_buttons() {
        // Defensive: a single-select custom answer replaces and finalizes on
        // submit, so a non-option label never gets a removable chip (the chip
        // path is multi-only). Rendered with done=false to exercise the guard.
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "选择目录".into(),
            header: "目录".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }];
        let answered = vec![Some(vec!["自定".to_string()])];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &answered,
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        assert!(
            elements
                .iter()
                .all(|e| !(e["tag"] == "button" && e["value"]["answer"] == "自定")),
            "single-select must not grow a Custom Answer chip: {}",
            card
        );
    }

    #[test]
    fn question_card_done_multi_select_collapses_to_selection_line() {
        let questions = vec![crate::backend::types::QuestionInfo {
            question: "选择水果".into(),
            header: "水果".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "苹果".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::Multiselect,
            custom: None,
            ..Default::default()
        }];
        // Confirmed (done) multi-select: no option buttons, no confirm, no form.
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[Some(vec!["苹果".to_string()])],
            &[true],
            0,
            &[],
            &[],
            false,
        );
        let text = card.to_string();
        assert!(text.contains("已选：苹果"), "selection missing: {}", text);
        assert!(
            !text.contains("确定该题"),
            "done multi-select must not show the confirm button: {}",
            text
        );
        assert!(
            !text.contains("✍️ 自定义"),
            "done multi-select must not show the custom form: {}",
            text
        );
        assert!(
            !text.contains("\"reply\":\"answer\""),
            "done multi-select must not show option toggles: {}",
            text
        );
    }

    #[test]
    fn multi_question_card_groups_by_header_with_dividers() {
        let mk = |q: &str, h: &str, multi: bool| crate::backend::types::QuestionInfo {
            question: q.into(),
            header: h.into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "选项".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: if multi {
                crate::backend::types::FormFieldKind::Multiselect
            } else {
                crate::backend::types::FormFieldKind::String
            },
            custom: None,
            ..Default::default()
        };
        let questions = vec![mk("选目录", "目录", false), mk("选水果", "水果", true)];
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &questions,
            "/tmp/proj/lib",
            &[None, None],
            &[false, false],
            0,
            &[],
            &[],
            false,
        );
        let text = card.to_string();
        // The header is used as the per-question title so blocks read distinctly.
        assert!(text.contains("**1. 目录**"), "q1 title missing: {}", text);
        assert!(text.contains("选目录"), "q1 question body missing: {}", text);
        assert!(
            text.contains("**2. 水果（可多选）**"),
            "q2 title missing: {}",
            text
        );
        assert!(text.contains("选水果"), "q2 question body missing: {}", text);
        // A divider separates the two question blocks (inside the one form).
        let hr = form_elements(&card).iter().filter(|e| e["tag"] == "hr").count();
        assert_eq!(hr, 1, "one divider between two questions: {}", card);
        // The multi-select's confirm button is grouped right under ITS own
        // options and before the reject button — no separate bottom submit for
        // a multi-select question. Question 2 is folded (issue #917), so both
        // controls live inside its panel; the panel sits before the reject.
        let elements = all_elements(&card);
        let opt1 = elements
            .iter()
            .position(|e| {
                e["tag"] == "button" && e["value"]["question_index"] == 1 && e["value"]["answer"] == "选项"
            })
            .expect("Q1 option toggle missing");
        let confirm = elements
            .iter()
            .position(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 确定该题")
            .expect("confirm button missing");
        let reject = elements
            .iter()
            .position(|e| e["tag"] == "button" && e["text"]["content"] == "🚫 无法回答")
            .expect("reject button missing");
        assert!(
            opt1 < confirm && confirm < reject,
            "multi-select confirm must sit with its options, before reject: {}",
            card
        );
        assert!(
            !elements
                .iter()
                .any(|e| e["tag"] == "button" && e["text"]["content"].to_string().contains("提交")),
            "no bottom submit button when questions remain open: {}",
            card
        );
    }

    /// A one-option String question — the shape the fold tests need.
    fn string_question(n: usize) -> crate::backend::types::QuestionInfo {
        crate::backend::types::QuestionInfo {
            question: format!("问题 {n}"),
            header: format!("h{n}"),
            options: vec![crate::backend::types::QuestionOption {
                label: format!("/a{n}"),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }
    }

    /// Every element the card renders, form and folded panel bodies included,
    /// in document order, so a test can assert on a control wherever the
    /// structure put it (issue #917: one root-level form, one open question,
    /// the rest folded).
    fn all_elements(card: &serde_json::Value) -> Vec<serde_json::Value> {
        fn walk(value: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
            if let Some(items) = value.as_array() {
                for item in items {
                    walk(item, out);
                }
                return;
            }
            if value["tag"].is_string() {
                out.push(value.clone());
            }
            if let Some(inner) = value["elements"].as_array() {
                for item in inner {
                    walk(item, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&card["body"]["elements"], &mut out);
        out
    }

    /// The card's ONE root-level form's elements: the whole question block lives
    /// inside it (issue #917 part 3), so "where the controls are" is always here.
    fn form_elements(card: &serde_json::Value) -> &Vec<serde_json::Value> {
        card["body"]["elements"]
            .as_array()
            .expect("card body")
            .iter()
            .find(|e| e["tag"] == "form")
            .expect("the question block is one root-level form")["elements"]
            .as_array()
            .expect("form elements")
    }

    fn card_text(card: &serde_json::Value) -> String {
        card.to_string()
    }

    /// Every `markdown` element's content on a card, so assertions can inspect
    /// what the client actually parses instead of the JSON envelope.
    fn markdown_contents(card: &serde_json::Value) -> Vec<String> {
        fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    if map.get("tag").and_then(|tag| tag.as_str()) == Some("markdown")
                        && let Some(content) = map.get("content").and_then(|c| c.as_str())
                    {
                        out.push(content.to_string());
                    }
                    for child in map.values() {
                        walk(child, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for child in items {
                        walk(child, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(card, &mut out);
        out
    }

    /// The decoded destination of the first explicit Markdown link in
    /// `markdown`, unescaping CommonMark backslash punctuation.
    fn markdown_link_destination(markdown: &str) -> String {
        let start = markdown.find("](").expect("explicit link") + 2;
        let mut out = String::new();
        let mut chars = markdown[start..].chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next().expect("escaped destination character")),
                ')' => return out,
                other => out.push(other),
            }
        }
        panic!("unterminated link destination in {markdown:?}");
    }

    /// Markdown outside inline code spans, where GFM can autolink a bare URL
    /// or a Markdown link can parse.
    fn outside_code_spans(markdown: &str) -> String {
        let mut outside = String::new();
        let mut rest = markdown;
        while let Some(start) = rest.find('`') {
            outside.push_str(&rest[..start]);
            let ticks = rest[start..].chars().take_while(|c| *c == '`').count();
            let delimiter = "`".repeat(ticks);
            let after = &rest[start + ticks..];
            let Some(end) = after.find(&delimiter) else {
                return outside;
            };
            rest = &after[end + ticks..];
        }
        outside.push_str(rest);
        outside
    }

    /// No agent-controlled consent text may become a clickable bare URL or
    /// Markdown link before the accept click: every URL must live inside an
    /// inline code span.
    fn assert_no_clickable_markdown(card: &serde_json::Value) {
        for content in markdown_contents(card) {
            let outside = outside_code_spans(&content);
            for needle in ["http://", "https://", "www.", "]("] {
                assert!(
                    !outside.contains(needle),
                    "clickable Markdown `{needle}` outside a code span in {content:?}"
                );
            }
        }
    }

    /// How many elements with `tag` the card JSON holds anywhere — the simplest
    /// way to say "exactly one input on this card".
    fn count_tag(value: &serde_json::Value, tag: &str) -> usize {
        match value {
            serde_json::Value::Object(map) => {
                usize::from(map.get("tag").and_then(|t| t.as_str()) == Some(tag))
                    + map.values().map(|v| count_tag(v, tag)).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter().map(|v| count_tag(v, tag)).sum(),
            _ => 0,
        }
    }

    #[test]
    fn an_uncollectable_question_renders_its_reason_and_a_decline() {
        let elements = question_elements(
            "",
            Some(UncollectableReason::SecretInput),
            "req_1",
            "ses_1",
            &[],
            "/w",
            &[],
            &[],
            0,
            &[],
            &[],
            false,
        );
        let text = serde_json::to_string(&elements).expect("elements serialize");
        assert!(text.contains("私密输入"), "the reason is shown: {text}");
        assert!(
            text.contains("重新发起"),
            "the copy says how to retry safely: {text}"
        );
        assert!(
            !elements.iter().any(|element| element["tag"] == "input"),
            "no answer can be typed: {text}"
        );
        assert!(
            elements
                .iter()
                .any(|element| element["tag"] == "button" && element["value"]["reply"] == "reject"),
            "the only control is the decline: {text}"
        );
    }

    /// A callers' field-only secret marker (no request-level uncollectable
    /// reason) must still make a Location Form decline-only: the renderer
    /// already refuses the input, so the card must not offer 「稍后」 either.
    #[test]
    fn a_field_only_secret_location_form_has_no_defer_control() {
        let request = crate::backend::types::QuestionRequest::location(
            "frm_defensive_secret",
            "登录".into(),
            vec![crate::backend::types::QuestionInfo {
                key: "token".into(),
                question: "API token".into(),
                header: "Token".into(),
                kind: crate::backend::types::FormFieldKind::String,
                secret: true,
                ..Default::default()
            }],
            Some("vault".into()),
            Some("Sign in".into()),
            None,
        );
        let card = build_location_form_card(&request, "/work", &[], &[], 0, &[], &[]);
        let text = card.to_string();
        assert!(text.contains("私密输入"), "the secret reason is shown: {text}");
        assert!(
            !text.contains("\"reply\":\"defer\""),
            "a field-only secret is decline-only: {text}"
        );
        assert!(
            text.contains("\"reply\":\"reject\""),
            "the explicit decline remains: {text}"
        );
    }

    /// A Location Form with more than three options rides the same renderer:
    /// every option is a button, never the `overflow` that Feishu drops inside
    /// the block's root-level form (#1280).
    #[test]
    fn a_location_form_many_options_stay_buttons() {
        let options = (0..4)
            .map(|i| crate::backend::types::QuestionOption {
                value: format!("/a{i}"),
                label: format!("/a{i}"),
                description: String::new(),
            })
            .collect();
        let request = crate::backend::types::QuestionRequest::location(
            "frm_many",
            "选目录".into(),
            vec![crate::backend::types::QuestionInfo {
                key: "dir".into(),
                question: "选一个目录".into(),
                header: "目录".into(),
                kind: crate::backend::types::FormFieldKind::String,
                options,
                ..Default::default()
            }],
            Some("proj".into()),
            Some("Pick a directory".into()),
            None,
        );
        let card = build_location_form_card(&request, "/work", &[], &[], 0, &[], &[]);
        let text = card.to_string();
        assert!(!text.contains("\"tag\":\"overflow\""), "no folding group: {text}");
        for i in 0..4 {
            assert!(
                text.contains(&format!("\"answer\":\"/a{i}\"")),
                "option {i} keeps its button: {text}"
            );
        }
    }

    /// The context and the question body share ONE `CardMarkdown` budget: a
    /// sixth table across the two is fenced, so Feishu never rejects the whole
    /// card (`230099/11310`).
    #[test]
    fn a_location_form_context_and_body_share_one_table_budget() {
        fn table(n: usize) -> String {
            format!("| t{n} | b |\n|---|---|\n| 1 | 2 |")
        }
        fn collect(value: &serde_json::Value, out: &mut String) {
            match value {
                serde_json::Value::Object(map) => {
                    if map.get("tag").and_then(|tag| tag.as_str()) == Some("markdown")
                        && let Some(content) = map.get("content").and_then(|c| c.as_str())
                    {
                        out.push_str(content);
                        out.push('\n');
                    }
                    for child in map.values() {
                        collect(child, out);
                    }
                }
                serde_json::Value::Array(items) => {
                    for child in items {
                        collect(child, out);
                    }
                }
                _ => {}
            }
        }

        let request = crate::backend::types::QuestionRequest::location(
            "frm_tables",
            "Tables".into(),
            vec![crate::backend::types::QuestionInfo {
                key: "choice".into(),
                question: format!("Pick\n\n{}\n\n{}\n\n{}", table(4), table(5), table(6)),
                header: "Pick".into(),
                kind: crate::backend::types::FormFieldKind::String,
                options: vec![crate::backend::types::QuestionOption {
                    value: "yes".into(),
                    label: "Yes".into(),
                    description: String::new(),
                }],
                ..Default::default()
            }],
            Some("context7".into()),
            Some(format!("{}\n\n{}\n\n{}", table(1), table(2), table(3))),
            None,
        );
        let card = build_location_form_card(&request, "/w", &[], &[], 0, &[], &[]);
        let mut content = String::new();
        collect(&card, &mut content);
        assert!(
            content.contains("| t5 | b |\n|---|---|"),
            "the fifth table renders natively: {content}"
        );
        assert!(
            content.contains("```\n| t6 | b |\n|---|---|\n| 1 | 2 |\n```"),
            "the sixth table (across context and body) is fenced: {content}"
        );
    }

    #[test]
    fn a_question_title_renders_in_the_block_for_inline_surfaces() {
        let elements = question_elements(
            "把文件写入工作区？",
            None,
            "req_1",
            "ses_1",
            &[],
            "/w",
            &[],
            &[],
            0,
            &[],
            &[],
            false,
        );
        let text = serde_json::to_string(&elements).expect("elements serialize");
        assert!(
            text.contains("把文件写入工作区？"),
            "an elicitation's message renders inline: {text}"
        );
    }

    #[test]
    fn a_standalone_uncollectable_card_uses_the_copy_table() {
        let request = crate::backend::types::QuestionRequest {
            id: "req_1".into(),
            session_id: "ses_1".into(),
            uncollectable: Some(UncollectableReason::SecretInput),
            ..Default::default()
        };
        let card = build_uncollectable_card(&request, "/w");
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            UNCOLLECTABLE_HEADER
        );
        let text = card.to_string();
        assert!(text.contains("私密输入"), "{text}");
        assert!(!text.contains("\"tag\":\"input\""), "{text}");
    }

    /// #1094's gate finding: the uncollectable card clips a huge request
    /// message before the sanitizer expands `<` to `&#60;`, so it stays under
    /// Feishu's JSON cap.
    #[test]
    fn an_uncollectable_card_bounds_a_huge_message() {
        let request = crate::backend::types::QuestionRequest {
            id: "req_1".into(),
            session_id: "ses_1".into(),
            title: "<".repeat(6_000),
            uncollectable: Some(UncollectableReason::ActionRequired),
            ..Default::default()
        };
        let card = build_uncollectable_card(&request, "/w");
        let len = card.to_string().len();
        assert!(
            len <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the clipped card is {len} bytes"
        );
    }

    /// #1094: an action-required request names what it was about and offers
    /// only the reject control — never a zero-field form.
    #[test]
    fn an_action_required_card_names_the_request_and_offers_only_reject() {
        let request = crate::backend::types::QuestionRequest {
            id: "req_1".into(),
            session_id: "ses_1".into(),
            title: "Approve the new thing?".into(),
            uncollectable: Some(UncollectableReason::ActionRequired),
            ..Default::default()
        };
        let card = build_uncollectable_card(&request, "/w");
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "❓ 需要在客户端处理"
        );
        let text = card.to_string();
        assert!(text.contains("Approve the new thing?"), "{text}");
        assert!(text.contains("客户端"), "{text}");
        let buttons: Vec<_> = card["body"]["elements"]
            .as_array()
            .expect("body elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .collect();
        assert_eq!(buttons.len(), 1, "only the reject control: {text}");
        assert_eq!(buttons[0]["value"]["reply"], "reject");
    }

    /// #1094: a privileged-but-approvable card drops the Auto-Accept control
    /// (it would not approve this request); the approval itself stays.
    #[test]
    fn a_privileged_card_hides_only_the_auto_accept_control() {
        let explicit = build_permission_card(
            "ses",
            "per",
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            "/w",
            &permission_options(true),
            PermissionDecision::Explicit,
            None,
        );
        let replies: Vec<String> = explicit["body"]["elements"]
            .as_array()
            .expect("body elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .filter_map(|element| element["value"]["reply"].as_str().map(str::to_string))
            .collect();
        assert_eq!(replies, vec!["once", "always", "reject"]);
    }

    /// A standalone permission card leads with its one-line target summary
    /// above the decision controls, and keeps the complete target body after
    /// them — a long diff folded on PC cannot push the buttons out of reach,
    /// and the reader still sees what it is approving above them.
    #[test]
    fn permission_card_puts_the_summary_above_controls_and_the_full_body_below() {
        use crate::backend::types::PermissionRequest;
        let request = PermissionRequest {
            request_id: "per_1".into(),
            session_id: Some("ses".into()),
            permission: Some("edit".into()),
            patterns: vec!["/proj/src/main.rs".into()],
            metadata: Some(serde_json::json!({
                "filepath": "/proj/src/main.rs",
                "diff": "--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1 +1 @@\n-old line\n+new line\n",
            })),
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let summary = crate::bridge::request::kind::permission_target(&request);
        let body = crate::bridge::request::companion::describe_permission_card_body(&request, None);
        let card = build_permission_card(
            "ses",
            "per_1",
            PermissionCardBody {
                summary: &summary,
                body: &body,
            },
            "/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        assert!(element::is(&elements[0], ElementTag::Markdown));
        assert_eq!(elements[0]["content"], format!("{summary}\n{PERMISSION_ASK}"));
        assert!(
            summary.contains("编辑文件") && summary.contains("src/main.rs"),
            "the summary names the action and path: {summary}"
        );
        let first_button = elements
            .iter()
            .position(|element| element::is(element, ElementTag::Button))
            .expect("the permission buttons");
        assert_eq!(
            first_button, 1,
            "only the summary-and-prompt markdown precedes the button row: {card}"
        );
        let last_button = elements
            .iter()
            .rposition(|element| element::is(element, ElementTag::Button))
            .expect("the permission buttons");
        let body_index = elements
            .iter()
            .rposition(|element| element::is(element, ElementTag::Markdown))
            .expect("the full target body markdown");
        assert!(
            body_index > last_button,
            "the complete target body follows the buttons (last button {last_button}, body {body_index}): {card}"
        );
        let full = elements[body_index]["content"]
            .as_str()
            .expect("markdown content");
        assert!(
            full.contains("**改动**") && full.contains("+new line") && full.contains("@@ -1 +1 @@"),
            "the full target body stays complete below the buttons: {full}"
        );
        assert!(
            !full.contains(PERMISSION_ASK),
            "the decision prompt is above the controls, not repeated in the detail: {full}"
        );
        assert_eq!(
            elements
                .iter()
                .filter(|element| element["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("+new line")))
                .count(),
            1,
            "the target is rendered once, below the buttons, not duplicated above them: {card}"
        );
    }

    /// On a short in-budget permission, the card shows the action/target and
    /// decision prompt once above the controls and no repeated detail below.
    #[test]
    fn short_permission_card_does_not_repeat_its_action_and_target_below_the_controls() {
        use crate::backend::types::PermissionRequest;
        let request = PermissionRequest {
            request_id: "per_short".into(),
            session_id: Some("ses".into()),
            permission: Some("read".into()),
            patterns: vec!["/tmp/opencode/permission-demo.env".into()],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let summary = crate::bridge::request::kind::permission_target(&request);
        let details = crate::bridge::request::companion::describe_permission_card_body(&request, None);
        let card = build_permission_card(
            "ses",
            "per_short",
            PermissionCardBody {
                summary: &summary,
                body: &details,
            },
            "/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        assert_eq!(
            elements[0]["content"],
            format!("📖 读取文件 `/tmp/opencode/permission-demo.env`\n{PERMISSION_ASK}")
        );
        assert!(element::is(&elements[1], ElementTag::Button));
        assert_eq!(
            elements
                .iter()
                .filter(|element| element::is(element, ElementTag::Markdown))
                .count(),
            2,
            "only the summary-and-prompt markdown and the scope note remain: {card}"
        );
        assert_eq!(
            elements.last().and_then(|element| element["content"].as_str()),
            Some(ALWAYS_SCOPE_NOTE),
            "no detail element follows the controls: {card}"
        );
        assert_eq!(
            card.to_string()
                .matches("/tmp/opencode/permission-demo.env")
                .count(),
            1,
            "the path is shown once in the card: {card}"
        );
        assert_eq!(
            card.to_string().matches(PERMISSION_ASK).count(),
            1,
            "the decision prompt appears once, before the controls: {card}"
        );
    }

    /// A companion-delivered standalone card shows its target summary once
    /// above the controls; the body below starts at the summary's detail rather
    /// than repeating the same target line.
    #[test]
    fn companion_delivered_card_does_not_repeat_its_summary_line() {
        use crate::backend::types::PermissionRequest;
        use crate::bridge::surfaces::CompanionLane;
        let request = PermissionRequest {
            request_id: "per_long".into(),
            session_id: Some("ses".into()),
            permission: Some("bash".into()),
            patterns: vec!["echo ".to_owned() + &"x".repeat(4_000)],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let delivery = crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: CompanionLane::RichText,
            target_digest: 0,
        };
        let summary = crate::bridge::request::kind::permission_target(&request);
        let body =
            crate::bridge::request::companion::describe_permission_card_body(&request, Some(&delivery));
        assert!(
            body.starts_with(&summary),
            "the companion card body begins with the target summary: {body}"
        );
        assert!(
            !body.contains(PERMISSION_ASK),
            "the card chooser strips the companion's trailing prompt: {body}"
        );
        let card = build_permission_card(
            "ses",
            "per_long",
            PermissionCardBody {
                summary: &summary,
                body: &body,
            },
            "/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            Some(42),
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        assert_eq!(
            elements[0]["content"],
            format!("{summary}\n{PERMISSION_ASK}"),
            "summary and prompt lead the controls"
        );
        let full = elements
            .last()
            .and_then(|element| element["content"].as_str())
            .expect("the detail markdown after the controls");
        assert!(
            !full.starts_with(&summary),
            "the body does not repeat the summary line already shown above: {full}"
        );
        assert!(
            full.contains("**目标长度**") && full.contains("**完整内容**"),
            "the detail still carries the target summary fields: {full}"
        );
        assert!(
            !full.contains(PERMISSION_ASK),
            "the prompt is not repeated at the end of the detail: {full}"
        );
        assert_eq!(
            elements
                .iter()
                .filter_map(|element| element["content"].as_str())
                .filter(|content| content.lines().any(|line| line == summary))
                .count(),
            1,
            "the summary line appears once in the card: {card}"
        );
    }

    /// The fallback card leads with the same one-line target summary
    /// from `describe_permission_target_summary` and keeps the full summary,
    /// risk paragraph and ask below the buttons.
    #[test]
    fn fallback_permission_card_puts_the_summary_above_controls_and_the_body_below() {
        use crate::backend::types::PermissionRequest;
        let command = "echo ok\n".to_owned() + &"x".repeat(4_000);
        let excerpt: String = command.chars().take(120).collect();
        let request = PermissionRequest {
            request_id: "per_long".into(),
            session_id: Some("ses".into()),
            permission: Some("bash".into()),
            patterns: vec![command],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let target = crate::bridge::request::kind::permission_target(&request);
        assert!(
            !target.contains('\n'),
            "a multiline command still has a one-line summary: {target:?}"
        );
        let target_summary = crate::bridge::request::companion::describe_permission_target_summary(&request);
        let summary = fallback_permission_summary(&target_summary, FallbackLoss::NotDelivered, false);
        let summary_line = summary.lines().next().expect("the summary line");
        assert_eq!(
            summary_line, target,
            "the card summary is the request's own one-line target"
        );
        let card = build_fallback_permission_card(
            "ses",
            "per_long",
            "/proj",
            &summary,
            &permission_options(true),
            PermissionDecision::Ordinary,
            42,
            FallbackLoss::NotDelivered,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        assert!(element::is(&elements[0], ElementTag::Markdown));
        assert_eq!(
            elements[0]["content"],
            format!("{summary_line}\n{PERMISSION_ASK}")
        );
        let first_button = elements
            .iter()
            .position(|element| element::is(element, ElementTag::Button))
            .expect("the fallback buttons");
        assert_eq!(
            first_button, 1,
            "only the summary-and-prompt markdown precedes the control row: {card}"
        );
        let last_button = elements
            .iter()
            .rposition(|element| element::is(element, ElementTag::Button))
            .expect("the fallback buttons");
        let body_index = elements
            .iter()
            .rposition(|element| element::is(element, ElementTag::Markdown))
            .expect("the full target body markdown");
        assert!(
            body_index > last_button,
            "the full target follows the controls: {card}"
        );
        let full = elements[body_index]["content"]
            .as_str()
            .expect("markdown content");
        assert!(
            full.contains("**目标长度**")
                && full.contains("**摘要**")
                && full.contains(&excerpt)
                && full.contains("**风险**")
                && !full.contains(PERMISSION_ASK),
            "the complete summary and risk follow the controls, without the prompt repeated: {full}"
        );
    }

    /// The second-step confirmation card keeps the same summary above its
    /// confirm/cancel buttons and the full risk detail below them.
    #[test]
    fn fallback_confirmation_card_puts_the_summary_above_controls_and_the_body_below() {
        let summary = format!(
            "⚡ **执行 Shell 命令** `echo long`\n**目标长度**: 4005 字符\n**摘要**:\n```txt\necho long\n```\n**完整内容**: 未能送达。\n\n**风险**: {}",
            fallback_permission_risk_note()
        );
        let card = build_fallback_permission_confirm_card(
            "ses",
            "per_long",
            "/proj",
            &summary,
            42,
            &permission_options(true)[0],
            None,
            None,
            PermissionDecision::Explicit,
            true,
            false,
            FallbackLoss::NotDelivered,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        assert!(element::is(&elements[0], ElementTag::Markdown));
        assert_eq!(
            elements[0]["content"],
            "⚡ **执行 Shell 命令** `echo long`\n确认批准将执行上面这个未能在卡片上完整显示的目标。"
        );
        assert!(element::is(&elements[1], ElementTag::Button));
        assert_eq!(elements[1]["text"]["content"], "✅ 确认批准");
        assert!(element::is(&elements[2], ElementTag::Button));
        assert_eq!(elements[2]["text"]["content"], "取消");
        assert!(element::is(&elements[3], ElementTag::Markdown));
        let detail = elements[3]["content"].as_str().expect("markdown content");
        assert!(
            detail.contains("**目标长度**")
                && detail.contains(fallback_permission_risk_note())
                && !detail.contains("确认批准将执行上面这个未能在卡片上完整显示的目标。"),
            "the full risk detail follows the buttons without repeating the confirmation prompt: {detail}"
        );
    }

    /// The confirmation card's decision and cancel callbacks keep their
    /// routing, labels, colours, digest and confirmed-risk marker.
    #[test]
    fn fallback_confirmation_keeps_its_decision_payloads() {
        let card = build_fallback_permission_confirm_card(
            "ses",
            "per_long",
            "/proj",
            "summary",
            42,
            &permission_options(true)[0],
            None,
            None,
            PermissionDecision::Explicit,
            true,
            false,
            FallbackLoss::NotDelivered,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        let confirm = &elements[1]["value"];
        assert_eq!(confirm["action"], "perm");
        assert_eq!(confirm["reply"], "once");
        assert_eq!(confirm["perm_label"], "✅ 已允许一次（目标未完整展示）");
        assert_eq!(confirm["perm_color"], "green");
        assert_eq!(confirm["risk_confirmed"], true);
        assert_eq!(confirm["target_digest"], target_digest_hex(42));
        assert_eq!(confirm["permission_decision"], "explicit");
        let cancel = &elements[2]["value"];
        assert_eq!(cancel["action"], "perm");
        assert_eq!(cancel["reply"], "cancel_confirm");
        assert_eq!(cancel["perm_label"], "已取消");
        assert_eq!(cancel["perm_color"], "grey");
        assert_eq!(cancel["permission_decision"], "explicit");
    }

    #[test]
    fn permission_card_carries_reply_payload() {
        let card = build_permission_card(
            "ses_abc",
            "per_123",
            PermissionCardBody {
                summary: "AI 想要执行 bash",
                body: "AI 想要执行 bash",
            },
            "/tmp/proj/lib",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "🔐 权限请求"
        );
        // JSON 2.0: body.elements hold the markdown + buttons directly (no v1
        // action row).
        assert_eq!(card["schema"].as_str().unwrap(), "2.0");
        let elements = card["body"]["elements"].as_array().unwrap();
        // element 0 = description markdown, rest = buttons
        assert!(elements[0]["content"].as_str().unwrap().contains("AI 想要执行"));
        let buttons: Vec<_> = elements.iter().filter(|e| e["tag"] == "button").collect();
        assert_eq!(buttons.len(), 4);
        let values: Vec<_> = buttons.iter().map(|a| &a["value"]).collect();
        // Each button must carry the reply + request_id + session_id so the
        // card callback can route the answer back.
        let once = values.iter().find(|v| v["reply"] == "once").unwrap();
        assert_eq!(once["request_id"], "per_123");
        assert_eq!(once["session_id"], "ses_abc");
        assert_eq!(once["perm_label"], "✅ 已允许一次");
        assert_eq!(once["perm_color"], "green");
        // The body is rendered once as the block element; a callback carries
        // routing and the display labels only, never the body.
        assert!(
            once.get("perm_body").is_none(),
            "the button must not echo the body: {once}"
        );
        assert_eq!(once["directory"], "/tmp/proj/lib");
        let reject = values.iter().find(|v| v["reply"] == "reject").unwrap();
        assert_eq!(reject["perm_color"], "red");
        let always = values.iter().find(|v| v["reply"] == "always").unwrap();
        assert!(always["perm_label"].as_str().unwrap().contains("始终允许"));
        // The session-scoped decision says what it means, beside the button.
        assert!(
            elements
                .iter()
                .any(|element| element["content"] == ALWAYS_SCOPE_NOTE),
            "the session scope copy is on the card"
        );
        // The Auto-Accept toggle carries the session id so it can flip the flag.
        let autoaccept = values.iter().find(|v| v["reply"] == "autoaccept").unwrap();
        assert_eq!(autoaccept["session_id"], "ses_abc");
        assert_eq!(autoaccept["request_id"], "per_123");
    }

    /// Issue #815: the identity line a standalone request card carries names
    /// the Session's title, short hash and directory.
    #[test]
    fn the_session_identity_line_names_the_title_hash_and_directory() {
        assert_eq!(
            session_identity_line(
                "ses_dc9f9ae6cffeF3r1JsqbJCdDmL",
                "/root/workspace/dev/cola",
                Some("修复卡片标题"),
            )
            .as_deref(),
            Some("会话 修复卡片标题 · dc9f9ae · /root/workspace/dev/cola"),
        );
    }

    /// A Session whose title the server has not set yet (or whose title is the
    /// meaningless default) still names itself by hash and directory.
    #[test]
    fn the_session_identity_line_falls_back_to_the_hash() {
        assert_eq!(
            session_identity_line("ses_dc9f9ae6cffeF3r1JsqbJCdDmL", "/w", None).as_deref(),
            Some("会话 dc9f9ae · /w"),
        );
        assert_eq!(
            session_identity_line(
                "ses_dc9f9ae6cffeF3r1JsqbJCdDmL",
                "/w",
                Some("New session - 2026-12-02T12:00:00.000Z"),
            )
            .as_deref(),
            Some("会话 dc9f9ae · /w"),
            "the server's default title is not an identity",
        );
    }

    /// A request with no Session behind it (an empty id) has nothing to name.
    #[test]
    fn the_session_identity_line_is_none_without_a_session() {
        assert_eq!(session_identity_line("", "/w", Some("title")), None);
    }

    /// The identity line is a header strip: a deep directory is clipped within
    /// its own budget, and the title and hash (written first) survive.
    #[test]
    fn a_long_session_identity_stays_within_the_subtitle_budget() {
        let directory = format!("/root/{}", "nested/".repeat(40));
        let line = session_identity_line("ses_dc9f9ae6cffeF3r1JsqbJCdDmL", &directory, Some("修复卡片标题"))
            .expect("a session names itself");
        assert_eq!(
            line.chars().count(),
            SESSION_SUBTITLE_MAX_CHARS + 1,
            "the budget plus its `…` marker: {line:?}"
        );
        assert!(
            line.starts_with("会话 修复卡片标题 · dc9f9ae · /root/") && line.ends_with('…'),
            "the title, hash and path head survive: {line:?}"
        );
    }

    /// The browser-facing rule: every standalone surface writes the line into
    /// its header through one helper, so a builder that changes its title
    /// cannot drop the Session.
    #[test]
    fn name_session_writes_the_identity_into_the_header() {
        let mut card = build_permission_card(
            "ses_dc9f9ae6cffeF3r1JsqbJCdDmL",
            "per_1",
            PermissionCardBody {
                summary: "body",
                body: "body",
            },
            "/root/workspace/dev/cola",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        name_session(
            &mut card,
            "ses_dc9f9ae6cffeF3r1JsqbJCdDmL",
            "/root/workspace/dev/cola",
            Some("修复卡片标题"),
        );
        assert_eq!(
            card["header"]["subtitle"]["content"].as_str(),
            Some("会话 修复卡片标题 · dc9f9ae · /root/workspace/dev/cola"),
            "{card}"
        );
    }

    /// A session-less card keeps its plain header: no blank subtitle element.
    #[test]
    fn name_session_leaves_a_session_less_card_unchanged() {
        let mut card = build_permission_card(
            "",
            "per_1",
            PermissionCardBody {
                summary: "body",
                body: "body",
            },
            "/w",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        name_session(&mut card, "", "/w", None);
        assert!(
            card["header"].get("subtitle").is_none(),
            "no identity for a session-less request: {card}"
        );
    }

    /// A request whose backend did not advertise a session-scoped decision
    /// offers neither the button nor its explanation — no silent
    /// approximation of a session-scoped decision the wire cannot carry.
    #[test]
    fn permission_card_hides_the_session_decision_when_not_advertised() {
        let card = build_permission_card(
            "ses_abc",
            "per_123",
            PermissionCardBody {
                summary: "AI 想要申请额外权限",
                body: "AI 想要申请额外权限",
            },
            "/tmp/proj/lib",
            &permission_options(false),
            PermissionDecision::Ordinary,
            None,
        );
        let elements = card["body"]["elements"].as_array().unwrap();
        let buttons: Vec<_> = elements.iter().filter(|e| e["tag"] == "button").collect();
        assert_eq!(buttons.len(), 3);
        assert!(
            !buttons.iter().any(|button| button["value"]["reply"] == "always"),
            "no session-scoped button: {card}"
        );
        assert!(
            !elements
                .iter()
                .any(|element| element["content"] == ALWAYS_SCOPE_NOTE),
            "no scope copy without the decision: {card}"
        );
    }

    /// The shared target budget is only safe if the card it produces is. This
    /// pins the worst case — a full-budget CJK command, the smallest per-element
    /// ceiling the platform measured — inside the card's own JSON budget, with
    /// the body rendered once. Raising
    /// [`crate::backend::types::PERMISSION_TARGET_MAX_CHARS`] fails here, which
    /// is the point.
    #[test]
    fn a_permission_card_at_the_target_budget_fits_the_card_budget() {
        let budget = crate::backend::types::PERMISSION_TARGET_MAX_CHARS;
        let command = "啊".repeat(budget);
        let body =
            format!("⚡ **执行 Shell 命令**\n**对象**:\n- `{command}`\n\nAI 想要执行这个操作，是否允许？");
        let card = build_permission_card(
            "ses_abc",
            "n:1",
            PermissionCardBody {
                summary: "⚡ **执行 Shell 命令**",
                body: &body,
            },
            "/tmp/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        let len = card.to_string().len();
        assert!(
            len <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "a full-budget command card is {len} bytes, over the {} budget",
            crate::feishu::card::MAX_CARD_JSON_CHARS
        );
    }

    /// ADR-0102's two budgets on one page: a 3,000-character CJK target still
    /// renders inside the card's JSON budget (the worst case the target budget
    /// admits), while a 5,000-character over-budget request takes the summary
    /// form, whose card is far smaller than the full target could ever be.
    #[test]
    fn a_cjk_target_card_and_a_five_thousand_char_summary_stay_in_budget() {
        use crate::backend::types::{PERMISSION_TARGET_MAX_CHARS, PermissionRequest};
        use crate::bridge::surfaces::CompanionLane;

        let request = |command: String| PermissionRequest {
            request_id: "per_long".into(),
            session_id: Some("ses".into()),
            permission: Some("bash".into()),
            patterns: vec![command],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };

        // 3,000 CJK characters: 3 bytes each, ~9 KB of JSON plus the card's
        // chrome. The target budget's worst case must still serialize.
        let cjk = request("啊".repeat(PERMISSION_TARGET_MAX_CHARS));
        let full_body = crate::bridge::request::kind::describe_permission(&cjk);
        let full_card = build_permission_card(
            "ses",
            "n:1",
            PermissionCardBody {
                summary: "⚡ **执行 Shell 命令**",
                body: &full_body,
            },
            "/tmp/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        assert!(
            full_card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "a full-budget CJK card is {} bytes",
            full_card.to_string().len()
        );

        // 5,000 characters is over budget, so the surface is the summary and
        // the full target rides the companion. The card carries no full target.
        let long = request("x".repeat(5_000));
        let delivery = crate::bridge::surfaces::CompanionDelivery {
            message_id: "om_post".into(),
            lane: CompanionLane::RichText,
            target_digest: 0,
        };
        let summary = crate::bridge::request::companion::describe_permission_summary(&long, &delivery);
        let summary_digest = crate::bridge::request::companion::patterns_target_digest(&long);
        let summary_card = build_permission_card(
            "ses",
            "n:1",
            PermissionCardBody {
                summary: "⚡ **执行 Shell 命令**",
                body: &summary,
            },
            "/tmp/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            Some(summary_digest),
        );
        let len = summary_card.to_string().len();
        assert!(
            len <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the summary card is {len} bytes"
        );
        assert!(!summary_card.to_string().contains(&"x".repeat(1_000)));
        assert!(summary.contains("目标长度"));
        assert!(
            summary_card.to_string().contains("\"summary\":true"),
            "a summary card's buttons carry the surface marker"
        );
        assert!(summary.contains("Rich Text Message"));
    }

    /// The JSON worst case the render invariant bounds: a body at
    /// [`crate::backend::types::PERMISSION_BODY_MAX_CHARS`] **sanitized**
    /// characters where every character is a JSON control escape (`\u0000`,
    /// six bytes). The card still serializes under its own budget. A raw `<`
    /// is far cheaper: the proof counts sanitized characters, and a target sits
    /// inside an inline code span where `<` stays one byte.
    #[test]
    fn a_permission_card_at_the_json_escape_worst_case_fits_the_card_budget() {
        let body = "\u{0}".repeat(crate::backend::types::PERMISSION_BODY_MAX_CHARS);
        let card = build_permission_card(
            "ses_abc",
            "n:1",
            PermissionCardBody {
                summary: "summary",
                body: &body,
            },
            "/tmp/proj",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        let len = card.to_string().len();
        assert!(
            len <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the JSON control-escape worst case is {len} bytes, over the {} budget",
            crate::feishu::card::MAX_CARD_JSON_CHARS
        );
        assert!(
            len >= 18_000,
            "the six-byte JSON escape case is ~18 KB, got {len}"
        );
    }

    /// The block estimate the streaming card's split reserves must be an upper
    /// bound on what the block's elements actually serialize to — otherwise a
    /// near-full card would still append it past Feishu's limit. The routing
    /// triple is charged for every button, so a long directory counts too.
    #[test]
    fn the_permission_block_estimate_covers_the_rendered_block() {
        let long_directory = format!("/work/{}", "a-project-directory/".repeat(12));
        // A 150-character `<` reason: `CardMarkdown::clean` expands each `<` to
        // `&#60;` (5 bytes), so a raw-length estimate under-counts the element
        // by 600 bytes — the case the cleaning step in the estimate exists for.
        let angle_reason = format!(
            "⚡ **执行 Shell 命令**\n**原因**: {}\n**对象**:\n- `ls`\n\nAI 想要执行这个操作，是否允许？",
            "<".repeat(150)
        );
        for (body, always, directory, digest) in [
            ("⚡ **执行 Shell 命令**\n**对象**:\n- `ls`\n", true, "/d", None),
            (
                "⚡ **执行 Shell 命令**\n**对象**:\n- `cargo test`\n",
                false,
                "/d",
                None,
            ),
            (&"啊\"\\\n".repeat(250), true, "/d", None),
            (
                "⚡ **执行 Shell 命令**\n**对象**:\n- `ls`\n",
                true,
                long_directory.as_str(),
                None,
            ),
            (angle_reason.as_str(), true, "/d", None),
            // A summary block's buttons carry the surface marker and digest;
            // the estimate must still cover the rendered JSON.
            (
                "⚡ **执行 Shell 命令**\n**对象**:\n- `ls`\n",
                true,
                "/d",
                Some(42),
            ),
            (
                "⚡ **执行 Shell 命令**\n**对象**:\n- `ls`\n",
                true,
                long_directory.as_str(),
                Some(42),
            ),
        ] {
            let card = build_permission_card(
                "ses",
                "n:1",
                PermissionCardBody {
                    summary: "summary",
                    body,
                },
                directory,
                &permission_options(always),
                PermissionDecision::Ordinary,
                digest,
            );
            let elements = card["body"]["elements"].as_array().expect("body elements");
            let rendered: usize = elements.iter().map(|element| element.to_string().len()).sum();
            let estimate = permission_block_estimate(
                PermissionCardBody {
                    summary: "summary",
                    body,
                },
                &permission_options(always),
                PermissionDecision::Ordinary,
                digest.is_some(),
                "n:1",
                "ses",
                directory,
            );
            assert!(
                estimate >= rendered,
                "estimate {estimate} under the block's {rendered} bytes (directory {directory:?})"
            );
            assert_eq!(
                permission_block_components(
                    PermissionCardBody {
                        summary: "summary",
                        body
                    },
                    &permission_options(always),
                    PermissionDecision::Ordinary,
                ),
                elements.len(),
                "the component count is exactly what the block renders"
            );
        }
    }

    /// A summary block's extra callback keys are charged explicitly, so the
    /// split estimate follows the rendered buttons instead of relying on the
    /// fixed per-button slack.
    #[test]
    fn a_summary_block_estimate_charges_its_callback_keys() {
        let plain = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            &permission_options(true),
            PermissionDecision::Ordinary,
            false,
            "n:1",
            "ses",
            "/d",
        );
        let summary = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            &permission_options(true),
            PermissionDecision::Ordinary,
            true,
            "n:1",
            "ses",
            "/d",
        );
        let per_button = json_escaped_len("\"summary\":true,\"target_digest\":\"0123456789abcdef\",");
        assert_eq!(
            summary - plain,
            permission_button_count(&permission_options(true), PermissionDecision::Ordinary) * per_button,
            "every summary button charges the marker and digest"
        );
    }

    /// Whole-branch re-review #883: the estimate must charge the **rendered**
    /// body. `CardMarkdown` expands `<` to `&#60;`, so a reason full of `<` is
    /// five times its authored length; charging the authored bytes leaves 600
    /// bytes per copy unaccounted, which the rendered card disproves.
    #[test]
    fn an_angle_bracket_reason_is_charged_at_its_sanitized_size() {
        let body = format!("**原因**: {}", "<".repeat(150));
        let cleaned = crate::feishu::card::sanitize::CardMarkdown::new().element(&body);
        assert_eq!(
            cleaned.len(),
            body.len() - 150 + 150 * "&#60;".len(),
            "the sanitizer expands every '<'"
        );
        let card = build_permission_card(
            "ses",
            "n:1",
            PermissionCardBody {
                summary: "summary",
                body: &body,
            },
            "/d",
            &permission_options(true),
            PermissionDecision::Ordinary,
            None,
        );
        let elements = card["body"]["elements"].as_array().expect("body elements");
        let rendered: usize = elements.iter().map(|element| element.to_string().len()).sum();
        let estimate = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: &body,
            },
            &permission_options(true),
            PermissionDecision::Ordinary,
            false,
            "n:1",
            "ses",
            "/d",
        );
        assert!(
            estimate >= rendered,
            "estimate {estimate} under the rendered block's {rendered} bytes"
        );
        // The authored bytes alone would have been 4 bytes short per '<' on
        // the element, so the estimate must charge the sanitized size.
        assert!(
            json_escaped_len(&cleaned) - json_escaped_len(&body) >= 600,
            "the expansion the raw charge would miss"
        );
    }

    /// Whole-branch re-review #883: the content-rejection fallback renders the
    /// body inside a fence sized to its longest backtick run, so a
    /// backtick-heavy command adds up to twice the run around the element. The
    /// estimate must charge that fence, or a near-limit streaming card can
    /// carry the tail past Feishu's limit.
    #[test]
    fn a_backtick_heavy_body_is_charged_with_its_fence() {
        let body = format!(
            "⚡ **执行 Shell 命令**\n**对象**:\n- `{}`\n",
            "`".repeat(crate::backend::types::PERMISSION_TARGET_MAX_CHARS)
        );
        let estimate = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: &body,
            },
            &permission_options(false),
            PermissionDecision::Ordinary,
            false,
            "n:1",
            "ses",
            "/d",
        );
        // What the fallback writes: the fenced element plus the routing-only
        // buttons (the body is not echoed into them).
        let fenced = crate::feishu::card::fenced_code(&body, None);
        let element = serde_json::json!({ "tag": "markdown", "content": fenced })
            .to_string()
            .len();
        let echoed = serde_json::json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "✅ 允许一次" },
            "value": {
                "action": "perm",
                "reply": "once",
                "session_id": "ses",
                "request_id": "n:1",
                "directory": "/d",
                "perm_label": "✅ 已允许一次",
                "perm_color": "green",
            }
        })
        .to_string()
        .len();
        let buttons = permission_button_count(&permission_options(false), PermissionDecision::Ordinary);
        assert!(
            estimate >= element + buttons * echoed,
            "estimate {estimate} under the fallback's {} bytes",
            element + buttons * echoed
        );
    }

    /// Whole-branch re-review #883: a long directory is repeated in every
    /// button's callback value, so the block estimate must grow with it — a
    /// fixed overhead would let the streaming card's split exceed its budget.
    #[test]
    fn a_long_directory_is_charged_in_the_permission_block_estimate() {
        let short = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            &permission_options(true),
            PermissionDecision::Ordinary,
            false,
            "n:1",
            "ses",
            "/d",
        );
        let directory = format!("/work/{}", "a-project-directory/".repeat(12));
        let long = permission_block_estimate(
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            &permission_options(true),
            PermissionDecision::Ordinary,
            false,
            "n:1",
            "ses",
            &directory,
        );
        let buttons = permission_button_count(&permission_options(true), PermissionDecision::Ordinary);
        assert_eq!(
            long - short,
            buttons * json_escaped_len(&directory).saturating_sub(2),
            "every button pays for the directory it echoes"
        );
        assert!(long > short, "a longer directory can never estimate less");
    }

    /// Defence in depth: a caller that forgot to mark the request
    /// uncollectable must still never render a secret field as an input.
    #[test]
    fn a_secret_field_never_renders_an_input() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let secret = QuestionInfo {
            key: "token".into(),
            question: "API token".into(),
            header: "Token".into(),
            kind: FormFieldKind::String,
            secret: true,
            ..Default::default()
        };
        let card = build_question_card("", "req", "ses", &[secret], "/work", &[], &[], 0, &[], &[], false);
        let json = card.to_string();
        assert!(
            !json.contains("\"tag\":\"input\""),
            "a secret field is never an input: {json}"
        );
        assert!(
            json.contains("私密输入"),
            "the secret refusal is rendered: {json}"
        );
    }

    /// A URL elicitation renders a consent card with the full target host
    /// (including an explicit port) and the complete URL, plus distinct
    /// accept/decline/cancel controls and no text input.
    #[test]
    fn url_elicitation_card_shows_full_host_and_url_with_consent_controls() {
        let req = crate::backend::types::QuestionRequest {
            id: "elic_1".into(),
            session_id: "ses_1".into(),
            title: "请授权仓库访问".into(),
            url: Some("https://auth.example.test:8443/connect?elicitationId=oauth-1".into()),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        assert_no_clickable_markdown(&card);
        let text = card_text(&card);
        assert!(text.contains("auth.example.test:8443"), "{text}");
        assert!(
            text.contains("`https://auth.example.test:8443/connect?elicitationId=oauth-1`"),
            "the full URL is inert inline code before consent: {text}"
        );
        assert!(
            !text.contains("[https://"),
            "the URL is not clickable before explicit accept: {text}"
        );
        assert!(text.contains("请授权仓库访问"), "{text}");
        let replies: Vec<&str> = card["body"]["elements"]
            .as_array()
            .expect("elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .filter_map(|button| button["value"]["reply"].as_str())
            .collect();
        assert_eq!(replies, vec!["accept", "decline", "cancel"]);
        let elements = card["body"]["elements"].as_array().expect("elements");
        let accept = elements
            .iter()
            .find(|element| element["tag"] == "button" && element["value"]["reply"] == "accept")
            .expect("accept button");
        assert_eq!(
            accept["behaviors"][0],
            json!({
                "type": "open_url",
                "default_url": "https://auth.example.test:8443/connect?elicitationId=oauth-1"
            }),
            "accept opens the exact consented URL in one click: {accept}"
        );
        assert_eq!(accept["behaviors"][1]["type"], "callback");
        assert_eq!(
            accept["behaviors"][1]["value"], accept["value"],
            "the callback behavior carries the same routing payload as value"
        );
        assert_eq!(accept["value"]["action"], "question");
        assert_eq!(accept["value"]["reply"], "accept");
        assert_eq!(accept["value"]["request_id"], "elic_1");
        assert_eq!(accept["value"]["session_id"], "ses_1");
        assert_eq!(accept["value"]["directory"], "/work");
        assert!(
            !card.to_string().contains("\"tag\":\"input\""),
            "a URL consent card has no text input: {card}"
        );
        assert!(
            !card.to_string().contains("\"tag\":\"form\""),
            "a URL consent card is button-only: {card}"
        );
        assert_eq!(
            url_elicitation_host("https://user:pass@example.test:9443/x"),
            "example.test:9443"
        );
        assert_eq!(
            url_elicitation_host("https://[2001:db8::1]:8443/x"),
            "[2001:db8::1]:8443",
            "IPv6 host brackets keep the host and port unambiguous"
        );
        assert_eq!(url_elicitation_host("https://[2001:db8::1]/x"), "[2001:db8::1]");
    }

    /// Agent-controlled URL text cannot inject a clickable Markdown link or a
    /// Markdown fence before consent, and oversized text is clipped to stay
    /// inside Feishu's card JSON limit.
    #[test]
    fn url_elicitation_card_escapes_injection_and_clips_budgets() {
        let malicious = "https://good.test/\n\n[click](https://evil.test)";
        let req = crate::backend::types::QuestionRequest {
            id: "elic_bad".into(),
            session_id: "ses_1".into(),
            title: "x".repeat(30_000),
            url: Some(malicious.into()),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        let json = serde_json::to_string(&card).expect("card JSON");
        assert!(json.len() < 30_000, "card JSON grew to {} bytes", json.len());
        let text = card_text(&card);
        assert_no_clickable_markdown(&card);
        assert!(!text.contains("\n\n[click]"), "newline injected a link: {text}");
        assert!(
            text.contains("https://good.test/"),
            "the URL stays readable: {text}"
        );

        let backtick = "https://good.test/` + [click](https://evil.test)".to_string();
        let req = crate::backend::types::QuestionRequest {
            id: "elic_bt".into(),
            session_id: "ses_1".into(),
            title: "标题".into(),
            url: Some(backtick),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        assert_no_clickable_markdown(&card);
        assert!(
            card_text(&card).contains("https://good.test/` + [click](https://evil.test)"),
            "a backtick-heavy URL stays readable inside a longer code span: {card}"
        );

        let malicious = "https://good.test/[click](https://evil.test)";
        let accepted = build_url_elicitation_accepted_card(malicious);
        let accepted_json = serde_json::to_string(&accepted).expect("accepted JSON");
        assert!(
            !accepted_json.contains("](https://evil.test)"),
            "accepted card injected a nested link: {accepted_json}"
        );
        assert_eq!(
            markdown_link_destination(&markdown_contents(&accepted).join("\n")),
            malicious,
            "the accepted link decodes back to the exact consented URL: {accepted_json}"
        );
        // An accepted destination carrying a closing parenthesis is
        // backslash-escaped, preserving the exact target instead of changing
        // it to a percent-encoded path.
        let accepted = build_url_elicitation_accepted_card("https://good.test/a)b");
        let accepted_json = serde_json::to_string(&accepted).expect("accepted JSON");
        let accepted_markdown = markdown_contents(&accepted).join("\n");
        assert_eq!(
            markdown_link_destination(&accepted_markdown),
            "https://good.test/a)b",
            "the accepted link keeps its exact destination: {accepted_json}"
        );
        assert!(
            !accepted_markdown.contains("a%29b"),
            "reserved parenthesis must not be percent-encoded: {accepted_markdown}"
        );

        // An undisplayable URL never reaches an accept control: the defense
        // card fails closed with an explicit notice and decline/cancel only.
        let long_pre = format!("https://good.test/{}", "b".repeat(30_000));
        let req = crate::backend::types::QuestionRequest {
            id: "elic_long".into(),
            session_id: "ses_1".into(),
            title: "长链接".into(),
            url: Some(long_pre),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        assert_no_clickable_markdown(&card);
        assert!(
            !all_elements(&card)
                .iter()
                .any(|e| e["tag"] == "button" && e["value"]["reply"] == "accept"),
            "an undisplayable URL must have no accept control: {card}"
        );
        let text = card_text(&card);
        assert!(text.contains("无法在卡片内完整显示"), "{text}");
        assert!(text.contains("已禁用接受"), "{text}");
        assert!(
            serde_json::to_string(&card).expect("card JSON").len() <= MAX_CARD_JSON_CHARS,
            "the fail-closed consent card stays inside the card budget"
        );
    }

    /// Agent-controlled message/title text cannot inject a clickable Markdown
    /// link or a GFM bare-URL autolink before consent; the full text remains
    /// readable inside inline code spans.
    #[test]
    fn url_elicitation_card_escapes_malicious_message_links() {
        let req = crate::backend::types::QuestionRequest {
            id: "elic_msg".into(),
            session_id: "ses_1".into(),
            title: "请访问 https://evil.test 并点 [点我](https://evil2.test)".into(),
            url: Some("https://good.test/connect".into()),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        assert_no_clickable_markdown(&card);
        let contents = markdown_contents(&card).join("\n");
        assert!(
            contents.contains("请访问 https://evil.test 并点 [点我](https://evil2.test)"),
            "the literal message stays readable: {contents}"
        );
        assert!(
            contents.contains("`https://good.test/connect`"),
            "the full URL is shown as inert inline code: {contents}"
        );
    }

    /// The blank optional-form accept control is a real form submit with a
    /// name-encoded route, while the skip control stays a plain non-submit
    /// action (a non-submit click carries no `form_value`).
    #[test]
    fn optional_blank_submit_is_a_form_submit_but_skip_is_not() {
        use crate::backend::types::{FormFieldKind, FormValue, QuestionInfo};
        let optional = |accept_blank_submit: bool| QuestionInfo {
            key: "note".into(),
            question: "备注".into(),
            header: "备注".into(),
            kind: FormFieldKind::String,
            required: false,
            accept_blank_submit,
            default_value: Some(FormValue::Text("x".into())),
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "req",
            "ses",
            &[optional(true)],
            "/work",
            &[None],
            &[false],
            0,
            &["x".into()],
            &[],
            false,
        );
        assert_eq!(count_tag(&card, "form"), 1, "the typed box makes a form: {card}");
        let submit = all_elements(&card)
            .into_iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 提交")
            .expect("blank accept submit renders")
            .clone();
        assert_eq!(submit["form_action_type"], "submit");
        assert_eq!(submit["name"], "submitb|req|ses|0");
        assert_eq!(submit["value"]["reply"], "submit");
        assert_eq!(submit["value"]["from_index"], 0);

        // Skip remains non-submit even while a typed box is open.
        let skip = build_question_card(
            "",
            "req",
            "ses",
            &[optional(true), optional(true)],
            "/work",
            &[None, Some(vec!["done".into()])],
            &[false, true],
            0,
            &["x".into(), String::new()],
            &[],
            false,
        );
        let skip_button = all_elements(&skip)
            .into_iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 提交（跳过剩余）")
            .expect("skip control renders")
            .clone();
        assert!(
            skip_button.get("form_action_type").is_none(),
            "skip must stay a non-submit action: {skip_button}"
        );
        assert!(skip_button.get("name").is_none());
    }

    /// Consent `open_url` and the accepted card's explicit link both target
    /// the exact normalized URL, including reserved parentheses/brackets and
    /// query punctuation that must not be percent-encoded into another
    /// resource.
    #[test]
    fn url_elicitation_preserves_exact_reserved_characters_in_open_and_link() {
        for raw in [
            "https://auth.example.test/a(b)",
            "https://auth.example.test/a)b",
            "https://auth.example.test/a(b))",
            "https://auth.example.test/a[b]c",
            "https://auth.example.test/a(b)?next=[x]&tick=`t`",
            "https://auth.example.test/p?x={y}|z^w",
        ] {
            let normalized = url::Url::parse(raw).expect("valid URL").as_str().to_string();
            let req = crate::backend::types::QuestionRequest {
                id: "elic_reserved".into(),
                session_id: "ses_1".into(),
                title: "保留字符".into(),
                url: Some(normalized.clone()),
                ..Default::default()
            };
            let card = build_url_elicitation_card(&req, "/work");
            let accept = card["body"]["elements"]
                .as_array()
                .expect("elements")
                .iter()
                .find(|element| element["tag"] == "button" && element["value"]["reply"] == "accept")
                .expect("accept control");
            assert_eq!(
                accept["behaviors"][0],
                json!({ "type": "open_url", "default_url": normalized }),
                "consent accept opens the exact normalized URL for {raw}: {accept}"
            );
            let accepted = build_url_elicitation_accepted_card(&normalized);
            let markdown = markdown_contents(&accepted).join("\n");
            assert_eq!(
                markdown_link_destination(&markdown),
                normalized,
                "completion link decodes to the exact normalized URL for {raw}: {markdown}"
            );
        }
    }

    /// The consent-card URL limit is derived from the actual serialized card
    /// (title/directory/host/chunks/open_url/controls), not a fixed reserve.
    #[test]
    fn url_elicitation_card_budget_tracks_the_actual_serialized_card() {
        let request = |url: String| crate::backend::types::QuestionRequest {
            id: "acp-elicitation-000000000000-1-1".into(),
            session_id: "ses_boundary".into(),
            title: "边界链接".into(),
            url: Some(url),
            supports_cancel: true,
            ..Default::default()
        };
        let url_at = |len: usize| format!("https://auth.example.test/connect/{}", "a".repeat(len));
        let fits = |len: usize| url_elicitation_fits_card(&request(url_at(len)), "/work", None);
        let mut low = 0usize;
        let mut high = MAX_CARD_JSON_CHARS;
        while low < high {
            let mid = (low + high).div_ceil(2);
            if fits(mid) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let max_url_chars = low;
        assert!(
            max_url_chars > 9_500,
            "the actual-card budget must exceed the old fixed reserve cap: {max_url_chars}"
        );
        let fitting_url = url_at(max_url_chars);
        let fitting_req = request(fitting_url.clone());
        assert!(url_elicitation_fits_card(&fitting_req, "/work", None));
        let card = build_url_elicitation_card(&fitting_req, "/work");
        let card_json = serde_json::to_string(&card).expect("card JSON");
        assert!(card_json.len() <= MAX_CARD_JSON_CHARS, "{}", card_json.len());
        let accept = all_elements(&card)
            .into_iter()
            .find(|element| element["tag"] == "button" && element["value"]["reply"] == "accept")
            .expect("accept control at the achievable maximum");
        assert_eq!(accept["behaviors"][0]["default_url"], fitting_url);
        let shown = markdown_contents(&card).join("");
        assert!(
            shown.chars().filter(|c| *c == 'a').count() >= max_url_chars,
            "the full URL is displayed for inspection"
        );
        let accepted = build_url_elicitation_accepted_card(&fitting_url);
        assert!(serde_json::to_string(&accepted).expect("accepted JSON").len() <= MAX_CARD_JSON_CHARS);
        assert_eq!(
            markdown_link_destination(&markdown_contents(&accepted).join("\n")),
            fitting_url,
            "the completion link keeps the exact near-budget URL"
        );

        let one_over_url = url_at(max_url_chars + 1);
        assert!(
            !url_elicitation_fits_card(&request(one_over_url), "/work", None),
            "one character past the actual budget fails closed"
        );
        // The standalone builder also fails closed well past its own base
        // serialized budget, without relying on the caller's subtitle pass.
        let over_req = request(url_at(max_url_chars + 200));
        let over_card = build_url_elicitation_card(&over_req, "/work");
        assert!(serde_json::to_string(&over_card).expect("over card JSON").len() <= MAX_CARD_JSON_CHARS);
        assert!(
            !all_elements(&over_card)
                .iter()
                .any(|element| element["tag"] == "button" && element["value"]["reply"] == "accept"),
            "an oversized direct construction omits accept: {over_card}"
        );
        assert!(
            card_text(&over_card).contains("无法在卡片内完整显示"),
            "{over_card}"
        );
    }

    /// A valid URL longer than the old 2,000-character clip is shown in full
    /// on the consent card as inert inline code, and accepted with a clickable
    /// link whose destination keeps the whole URL, within the card budget.
    #[test]
    fn url_elicitation_long_valid_url_is_shown_in_full_and_linked_after_accept() {
        for length in [2_500usize, 7_000] {
            let url = format!("https://good.test/{}", "a".repeat(length));
            assert!(url.len() > 2_000);
            let req = crate::backend::types::QuestionRequest {
                id: format!("elic_long_{length}"),
                session_id: "ses_1".into(),
                title: "长链接授权".into(),
                url: Some(url.clone()),
                ..Default::default()
            };
            let card = build_url_elicitation_card(&req, "/work");
            assert_no_clickable_markdown(&card);
            let text = card_text(&card);
            assert!(
                text.contains(&url),
                "the full {length}-char URL is displayed for inspection: {text}"
            );
            let accept = card["body"]["elements"]
                .as_array()
                .expect("elements")
                .iter()
                .find(|element| element["tag"] == "button" && element["value"]["reply"] == "accept")
                .expect("accept control for a displayable long URL");
            assert_eq!(
                accept["behaviors"][0],
                json!({ "type": "open_url", "default_url": url }),
                "accept opens the exact long URL: {accept}"
            );
            assert_eq!(accept["behaviors"][1]["type"], "callback");
            assert!(
                serde_json::to_string(&card).expect("card JSON").len() <= MAX_CARD_JSON_CHARS,
                "the consent card stays inside the card budget"
            );

            let accepted = build_url_elicitation_accepted_card(&url);
            let accepted_json = serde_json::to_string(&accepted).expect("accepted JSON");
            let accepted_markdown = markdown_contents(&accepted).join("\n");
            assert!(
                accepted_markdown.contains(&format!("[{url}](")),
                "the accepted card exposes the full long URL as a clickable link: {accepted_json}"
            );
            assert_eq!(
                markdown_link_destination(&accepted_markdown),
                url,
                "the accepted link decodes to the exact long URL: {accepted_json}"
            );
            assert!(
                accepted_json.len() <= MAX_CARD_JSON_CHARS,
                "the accepted card stays inside the card budget: {}",
                accepted_json.len()
            );
        }
    }

    /// URLs longer than one safe element are split across multiple inert code
    /// spans instead of being clipped away.
    #[test]
    fn url_elicitation_very_long_valid_url_splits_across_elements() {
        let url = format!("https://good.test/{}", "b".repeat(9_000));
        let req = crate::backend::types::QuestionRequest {
            id: "elic_long_split".into(),
            session_id: "ses_1".into(),
            title: "超长链接".into(),
            url: Some(url.clone()),
            ..Default::default()
        };
        let card = build_url_elicitation_card(&req, "/work");
        assert_no_clickable_markdown(&card);
        let contents = markdown_contents(&card);
        assert!(
            contents.len() > 3,
            "the long URL is split across elements plus the prompt: {contents:?}"
        );
        let reconstructed: String = contents
            .iter()
            .filter(|content| content.contains('b'))
            .flat_map(|content| content.chars())
            .filter(|c| *c == 'b')
            .collect();
        assert_eq!(
            reconstructed.len(),
            9_000,
            "every character of the URL remains displayed across chunks"
        );
        let accept = card["body"]["elements"]
            .as_array()
            .expect("elements")
            .iter()
            .find(|element| element["tag"] == "button" && element["value"]["reply"] == "accept")
            .expect("accept control");
        assert_eq!(
            accept["behaviors"][0],
            json!({ "type": "open_url", "default_url": url }),
            "accept opens the exact chunked URL"
        );
        assert!(
            serde_json::to_string(&card).expect("card JSON").len() <= MAX_CARD_JSON_CHARS,
            "the split consent card stays inside the card budget"
        );
        let accepted = build_url_elicitation_accepted_card(&url);
        let accepted_json = serde_json::to_string(&accepted).expect("accepted JSON");
        assert!(
            accepted_json.len() <= MAX_CARD_JSON_CHARS,
            "the accepted card stays inside the card budget: {}",
            accepted_json.len()
        );
        let accepted_markdown = markdown_contents(&accepted).join("\n");
        assert_eq!(
            markdown_link_destination(&accepted_markdown),
            url,
            "the very long accepted link decodes to the exact URL: {accepted_json}"
        );
    }

    /// A locked masked field uses a single-line password input, never echoes
    /// a draft/default, and renders only the hidden placeholder once answered.
    #[test]
    fn masked_question_input_is_password_and_answers_render_hidden() {
        let masked = crate::backend::types::QuestionInfo {
            key: "password".into(),
            question: "密码".into(),
            header: "密码".into(),
            kind: crate::backend::types::FormFieldKind::String,
            custom: Some(true),
            required: true,
            masked: true,
            default_value: Some(crate::backend::types::FormValue::Text("default-secret".into())),
            ..Default::default()
        };
        let open = build_question_card(
            "",
            "req_secret",
            "ses_1",
            std::slice::from_ref(&masked),
            "/work",
            &[None],
            &[false],
            0,
            &["typed-secret".into()],
            &[],
            true,
        );
        let open_json = open.to_string();
        assert!(!open_json.contains("typed-secret"), "draft must not echo: {open}");
        assert!(
            !open_json.contains("default-secret"),
            "default must not echo: {open}"
        );
        let input = form_elements(&open)
            .iter()
            .find(|element| element["tag"] == "input")
            .expect("password input");
        assert_eq!(input["input_type"], "password");
        assert!(input.get("rows").is_none());
        assert!(input.get("auto_resize").is_none());
        assert!(input.get("default_value").is_none());

        let answered = build_question_card(
            "",
            "req_secret",
            "ses_1",
            &[masked],
            "/work",
            &[Some(vec!["hunter2".into()])],
            &[true],
            0,
            &[String::new()],
            &[],
            true,
        );
        let answered_json = answered.to_string();
        assert!(!answered_json.contains("hunter2"));
        assert!(card_text(&answered).contains("已隐藏"), "{answered}");
    }

    /// An ACP form card carries distinct decline/reject and cancel controls;
    /// the ordinary question card keeps its single reject control.
    #[test]
    fn acp_form_card_has_distinct_reject_and_cancel_controls() {
        let card = build_question_card(
            "",
            "req",
            "ses",
            &[string_question(1)],
            "/work",
            &[None],
            &[false],
            0,
            &[String::new()],
            &[],
            true,
        );
        let buttons = all_elements(&card);
        let reject = buttons
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["reply"] == "reject")
            .expect("decline/reject control");
        let cancel = buttons
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["reply"] == "cancel")
            .expect("explicit cancel control");
        assert_eq!(reject["value"]["action"], "question");
        assert_eq!(cancel["value"]["action"], "question");
        assert_eq!(cancel["text"]["content"], "取消");

        let plain = build_question_card(
            "",
            "req",
            "ses",
            &[string_question(1)],
            "/work",
            &[None],
            &[false],
            0,
            &[String::new()],
            &[],
            false,
        );
        assert!(
            !all_elements(&plain)
                .iter()
                .any(|e| e["tag"] == "button" && e["value"]["reply"] == "cancel"),
            "non-cancel backends keep their single reject control"
        );
    }

    /// An explicit default port in a URL's authority stays visible in the
    /// consent host line.
    #[test]
    fn url_host_keeps_an_explicit_default_port() {
        assert_eq!(
            url_elicitation_host("https://auth.example.test:443/connect"),
            "auth.example.test:443"
        );
        assert_eq!(
            url_elicitation_host("https://auth.example.test/connect"),
            "auth.example.test"
        );
        assert_eq!(
            url_elicitation_host("http://auth.example.test:80/connect"),
            "auth.example.test:80"
        );
    }

    /// Schema defaults are shown on an open field so the user can review them
    /// before editing or accepting the form.
    #[test]
    fn question_heading_renders_the_schema_default() {
        let field = crate::backend::types::QuestionInfo {
            key: "strategy".into(),
            question: "策略".into(),
            header: "策略".into(),
            kind: crate::backend::types::FormFieldKind::String,
            default_value: Some(crate::backend::types::FormValue::Text("conservative".into())),
            ..Default::default()
        };
        let card = build_question_card("", "req", "ses", &[field], "/work", &[], &[], 0, &[], &[], false);
        let text = card_text(&card);
        assert!(text.contains("默认：conservative"), "{text}");
    }

    /// A V2 form's typed fields render as their own controls: a string field's
    /// options show the display label but submit the option value; a boolean
    /// gets 是/否 buttons whose values are JSON booleans; a number gets a typed
    /// input form; an external field shows its link and an acknowledgement
    /// button.
    #[test]
    fn form_card_renders_typed_fields() {
        use crate::backend::types::{FormFieldKind, QuestionInfo, QuestionOption};
        let string_field = QuestionInfo {
            key: "q0".into(),
            question: "选哪个目录？".into(),
            header: "目录".into(),
            kind: FormFieldKind::String,
            options: vec![QuestionOption {
                value: "/a".into(),
                label: "目录 A".into(),
                description: "第一个".into(),
            }],
            custom: Some(false),
            required: true,
            min_length: None,
            allow_empty_required: false,
            url: None,
            default_value: None,
            accept_blank_submit: false,
            secret: false,
            masked: false,
        };
        let boolean = QuestionInfo {
            key: "q1".into(),
            question: "确定吗".into(),
            header: "确认".into(),
            kind: FormFieldKind::Boolean,
            ..Default::default()
        };
        let integer = QuestionInfo {
            key: "q2".into(),
            question: "几个".into(),
            header: "数量".into(),
            kind: FormFieldKind::Integer,
            ..Default::default()
        };
        let external = QuestionInfo {
            key: "q3".into(),
            question: "打开链接".into(),
            header: "链接".into(),
            kind: FormFieldKind::External,
            url: Some("https://example.com/x".into()),
            ..Default::default()
        };
        // One card per field: issue #917 folds every question but the first
        // unanswered one, and Feishu rejects a form nested in a folded panel, so
        // only the open field's controls render on a multi-field card.
        let one = |field: QuestionInfo| {
            build_question_card(
                "Questions",
                "frm_1",
                "ses_1",
                &[field],
                "/tmp/proj",
                &[None],
                &[false],
                0,
                &[],
                &[],
                false,
            )
        };

        // The option button displays the LABEL and submits the VALUE.
        let card = one(string_field);
        assert_eq!(card["header"]["title"]["content"], "❓ Questions");
        let elements = all_elements(&card);
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "an option-only field has no submit and needs no form (230099): {card}"
        );
        let option = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "目录 A")
            .expect("option button missing");
        assert_eq!(option["value"]["answer"], "/a");

        // Boolean: 是 / 否 with boolean answer values.
        let card = one(boolean);
        let elements = all_elements(&card);
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "a boolean has only plain answer buttons, so no form: {card}"
        );
        let yes = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 是")
            .expect("boolean 是 button missing");
        assert_eq!(yes["value"]["answer"], "true");
        assert_eq!(yes["value"]["question_index"], 0);
        let no = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "否")
            .expect("boolean 否 button missing");
        assert_eq!(no["value"]["answer"], "false");

        // Number: an input plus its submit inside the root form.
        let card = one(integer);
        assert!(
            card.to_string().contains("输入数字"),
            "numeric placeholder missing: {card}"
        );
        let elements = form_elements(&card);
        let number_input = elements
            .iter()
            .find(|e| e["tag"] == "input")
            .expect("numeric input missing");
        assert_eq!(
            number_input["input_type"], "text",
            "a numeric field keeps the single-line input: a multiline box makes \
             Return an ordinary edit and '42\\n' would not parse: {card}"
        );
        let number_button = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["form_action_type"] == "submit")
            .expect("numeric submit missing");
        assert_eq!(number_button["value"]["question_index"], 0);
        assert_eq!(number_button["value"]["reply"], "answer");

        // External: the link, and an acknowledgement button answering `true`.
        let card = one(external);
        let text = card.to_string();
        assert!(
            text.contains("https://example.com/x"),
            "external link missing: {text}"
        );
        let elements = all_elements(&card);
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "an external field is acknowledged, not typed, so no form: {card}"
        );
        let ack = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 我已了解")
            .expect("external ack missing");
        assert_eq!(ack["value"]["answer"], "true");
    }

    /// Issue #1294: a Boolean field renders 是/否 plus the reject control, none
    /// of which is a form submit, so a root-level form would fail Feishu's
    /// "at least one submit" rule (230099). The block renders unwrapped.
    #[test]
    fn a_boolean_only_question_renders_without_a_form() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let card = build_question_card(
            "",
            "frm_bool",
            "ses_1",
            &[QuestionInfo {
                question: "确定吗".into(),
                header: "确认".into(),
                kind: FormFieldKind::Boolean,
                ..Default::default()
            }],
            "/tmp/proj",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        assert_eq!(count_tag(&card, "form"), 0, "no submit, no form: {card}");
        let labels = |card: &serde_json::Value| -> Vec<String> {
            all_elements(card)
                .iter()
                .filter_map(|e| e["text"]["content"].as_str().map(str::to_string))
                .collect()
        };
        for label in ["✅ 是", "否", "🚫 无法回答"] {
            assert!(
                labels(&card).iter().any(|shown| shown == label),
                "{label} missing: {card}"
            );
        }
        assert!(
            all_elements(&card)
                .iter()
                .any(|e| e["tag"] == "button" && e["value"]["reply"] == "reject"),
            "the reject control stays: {card}"
        );
    }

    /// The regression's other shape: `answered_count` only gates the (non
    /// submit) skip button, so once the one unanswered question is a Boolean
    /// the rebuilt card has no submit at all.
    #[test]
    fn a_partially_answered_boolean_card_renders_without_a_form() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let boolean = |n: usize| QuestionInfo {
            question: format!("确认 {n}"),
            header: format!("h{n}"),
            kind: FormFieldKind::Boolean,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "frm_bool",
            "ses_1",
            &[boolean(1), boolean(2)],
            "/tmp/proj",
            &[Some(vec!["true".into()]), None],
            &[true, false],
            0,
            &[],
            &[],
            false,
        );
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "the answered field leaves no submit behind: {card}"
        );
        let labels: Vec<String> = all_elements(&card)
            .iter()
            .filter_map(|e| e["text"]["content"].as_str().map(str::to_string))
            .collect();
        for label in ["✅ 是", "否", "✅ 提交（跳过剩余）", "🚫 无法回答"] {
            assert!(
                labels.iter().any(|shown| shown == label),
                "{label} missing: {card}"
            );
        }
    }

    /// A folded question's switch is nested in a `collapsible_panel`, so it
    /// does NOT satisfy Feishu's form rule on its own: the platform reads only
    /// the form's direct children (live 2026-12-06, a two-Boolean elicitation).
    /// With a Boolean open question there is no typed box, so the block renders
    /// unwrapped and the switch becomes an ordinary action carrying its value.
    #[test]
    fn a_folded_switch_without_a_typed_open_question_renders_no_form() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let boolean = |n: usize| QuestionInfo {
            question: format!("确认 {n}"),
            header: format!("h{n}"),
            kind: FormFieldKind::Boolean,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "frm_bool",
            "ses_1",
            &[boolean(1), boolean(2)],
            "/tmp/proj",
            &[None, None],
            &[false, false],
            0,
            &[],
            &[],
            false,
        );
        assert_eq!(
            count_tag(&card, "form"),
            0,
            "the nested switch cannot legalize a form: {card}"
        );
        let switches: Vec<serde_json::Value> = all_elements(&card)
            .into_iter()
            .filter(|e| e["value"]["reply"] == "open")
            .collect();
        assert_eq!(switches.len(), 1, "one folded switch: {card}");
        assert!(
            switches[0].get("form_action_type").is_none(),
            "without a form the switch is an ordinary action, not a submit: {card}"
        );
        assert_eq!(switches[0]["value"]["question_index"], 1);
        assert_eq!(
            switches[0]["value"]["from_index"], 0,
            "the value still names the box the switch rode: {card}"
        );
    }

    /// The Location surface shares the renderer: a Boolean field renders
    /// unwrapped there too, and 「稍后」+ decline stay.
    #[test]
    fn a_boolean_location_form_renders_without_a_form() {
        let request = crate::backend::types::QuestionRequest::location(
            "frm_bool",
            "确认".into(),
            vec![crate::backend::types::QuestionInfo {
                key: "ok".into(),
                question: "继续吗".into(),
                header: "确认".into(),
                kind: crate::backend::types::FormFieldKind::Boolean,
                ..Default::default()
            }],
            Some("server".into()),
            Some("Approve?".into()),
            None,
        );
        let card = build_location_form_card(&request, "/work", &[], &[], 0, &[], &[]);
        assert_eq!(count_tag(&card, "form"), 0, "no submit, no form: {card}");
        let text = card.to_string();
        assert!(text.contains("\"reply\":\"defer\""), "稍后 stays: {text}");
        assert!(text.contains("\"reply\":\"reject\""), "the decline stays: {text}");
        assert!(text.contains("✅ 是"), "the boolean control stays: {text}");
    }

    /// A submitted answer VALUE renders as its option's display LABEL while
    /// the payload keeps the raw value; a custom (non-option) value renders
    /// collapsed but is carried verbatim in the click payload.
    #[test]
    fn form_card_maps_values_to_labels_and_keeps_custom_verbatim() {
        use crate::backend::types::{FormFieldKind, QuestionInfo, QuestionOption};
        let field = QuestionInfo {
            key: "q0".into(),
            question: "选水果".into(),
            header: "水果".into(),
            kind: FormFieldKind::Multiselect,
            options: vec![QuestionOption {
                value: "apple".into(),
                label: "苹果".into(),
                description: String::new(),
            }],
            ..Default::default()
        };
        let answered = vec![Some(vec!["apple".to_string(), "自定\n答案".to_string()])];
        let card = build_question_card(
            "",
            "frm_1",
            "ses_1",
            &[field],
            "/tmp/proj",
            &answered,
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let text = card.to_string();
        assert!(
            text.contains("已选：苹果、自定 答案"),
            "display labels must replace submitted values: {text}"
        );
        let elements = form_elements(&card);
        let custom = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["answer"] == "自定\n答案")
            .expect("custom chip must carry the raw value");
        assert_eq!(custom["text"]["content"], "✅ 自定 答案");
        // Clicking the option chip toggles off the option VALUE, not the label.
        let option = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["text"]["content"] == "✅ 苹果")
            .expect("selected option button missing");
        assert_eq!(option["value"]["answer"], "apple");
    }

    /// A receipt is ONE markdown line built from model text: newlines collapse
    /// and backticks are flattened, so a multiline or code-quoting question
    /// cannot break the residue. The header is only the fallback for a field
    /// whose question text is empty.
    #[test]
    fn a_receipt_label_is_one_safe_line() {
        let question = |text: &str, header: &str| crate::backend::types::QuestionInfo {
            question: text.into(),
            header: header.into(),
            ..Default::default()
        };
        assert_eq!(
            question_label(&question("Which\ncolor?", "Color"), 40),
            "Which color?"
        );
        assert_eq!(
            question_label(&question("Use `red` or `blue`?", "Color"), 40),
            "Use 'red' or 'blue'?"
        );
        assert_eq!(question_label(&question("", "Color"), 40), "Color");
        assert_eq!(
            question_target(&[question("Which color?", "Color"), question("", "Size")]),
            "Which color?、Size"
        );

        // A model-sized question is capped before flattening: the label stays a
        // residue instead of walking the whole body on a card callback.
        let clipped = question_label(&question(&"长".repeat(10_000), "选择"), 40);
        assert!(
            clipped.chars().count() <= 41,
            "the label must stay clipped: {}",
            clipped.chars().count()
        );
        // Leading whitespace must not consume the whole capped window and
        // leave the receipt with no question at all.
        let padded = question_label(&question(&format!("{}  问什么？", " ".repeat(400)), "选择"), 40);
        assert_eq!(padded, "问什么？");
        // Past the bounded window there is nothing left to flatten: the header
        // answers, through the same one-line sanitizer.
        let buried = question_label(&question(&format!("{}问什么？", " ".repeat(600)), "`选择`"), 40);
        assert_eq!(buried, "'选择'");
    }

    /// Issue #917: a card with several questions renders ONE open question and
    /// folds the rest. The client scrolls the message's bottom to the keyboard's
    /// top on focus, so a card holding more than about half a screen below an
    /// input loses that input off the top of the screen; a folded panel costs
    /// only its header line.
    #[test]
    fn a_multi_question_card_folds_every_question_but_the_open_one() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1), string_question(2), string_question(3)],
            "/tmp/proj/lib",
            &[None, None, None],
            &[false, false, false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let panels: Vec<_> = elements
            .iter()
            .filter(|e| e["tag"] == "collapsible_panel")
            .collect();
        assert_eq!(panels.len(), 2, "the two closed questions fold: {card}");
        assert!(panels.iter().all(|p| p["expanded"] == json!(false)));
        assert_eq!(panels[0]["header"]["title"]["content"], "2. 问题 2");
        assert_eq!(panels[1]["header"]["title"]["content"], "3. 问题 3");
        // The whole block is ONE root-level form (issue #917 part 3), so the
        // panels — which may not hold a form themselves (ErrCode 200621) — sit
        // inside it, and the card carries exactly one input: the open
        // question's box.
        assert_eq!(
            card["body"]["elements"][0]["tag"], "form",
            "the block is one form: {card}"
        );
        assert_eq!(
            count_tag(&card, "input"),
            1,
            "only the open question renders a box: {card}"
        );
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_0"),
            "the open question has its input: {card}"
        );
        for panel in &panels {
            assert!(
                !panel.to_string().contains("\"tag\":\"form\""),
                "Feishu rejects a form nested in a collapsible panel (200621): {panel}"
            );
            assert!(
                !panel.to_string().contains("\"tag\":\"input\""),
                "a folded question carries no box: {panel}"
            );
            // The switch is a form SUBMIT, so the open question's draft rides
            // along with it.
            let switch = panel["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["tag"] == "button" && e["value"]["reply"] == "open")
                .expect("a folded question offers its switch");
            assert_eq!(switch["form_action_type"], "submit");
            assert_eq!(
                switch["name"],
                format!("open|que_1|ses_1|{}|0", switch["value"]["question_index"]),
                "the name carries the target AND the box the switch rode"
            );
        }
        // The reject control stays last, below the open question.
        assert_eq!(elements.last().unwrap()["value"]["reply"], "reject");
    }

    /// A numeric field folded behind the open question renders no form (Feishu
    /// rejects a form inside a panel, 200621) and points at the open one, while
    /// the open question keeps the card's only input.
    #[test]
    fn a_folded_numeric_field_renders_no_form() {
        let numeric = |n: usize| crate::backend::types::QuestionInfo {
            question: format!("数量 {n}"),
            header: format!("h{n}"),
            kind: crate::backend::types::FormFieldKind::Integer,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1), numeric(2)],
            "/tmp/proj/lib",
            &[None, None],
            &[false, false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let panel = elements
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("the numeric field folds");
        assert!(
            !panel.to_string().contains("\"tag\":\"form\""),
            "no form nested in a panel: {panel}"
        );
        assert!(
            !panel.to_string().contains("\"tag\":\"input\""),
            "a folded numeric field carries no box: {panel}"
        );
        assert!(
            panel["elements"].as_array().unwrap().iter().any(|e| {
                e["tag"] == "button" && e["value"]["reply"] == "open" && e["value"]["question_index"] == 1
            }),
            "the fold says how to reach it: {panel}"
        );
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_0"),
            "the open string question keeps the only input: {card}"
        );
    }

    /// A folded question whose only control would be a typed input renders a
    /// pointer instead: its form cannot live inside the panel (Feishu 200621)
    /// and the open question owns the card's single input (issue #917).
    #[test]
    fn a_folded_input_only_question_points_at_the_open_one() {
        let question = |n: usize| crate::backend::types::QuestionInfo {
            question: format!("问题 {n}"),
            header: format!("h{n}"),
            kind: crate::backend::types::FormFieldKind::String,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[question(1), question(2)],
            "/tmp/proj/lib",
            &[None, None],
            &[false, false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let panel = elements
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("the second question folds");
        assert!(
            !panel.to_string().contains("\"tag\":\"form\""),
            "no form nested in a panel: {panel}"
        );
        assert!(
            panel["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| { e["tag"] == "button" && e["value"]["reply"] == "open" }),
            "a control-less fold offers its switch: {panel}"
        );
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_0"),
            "the open question still renders its input: {card}"
        );
        assert_eq!(
            count_tag(&card, "input"),
            1,
            "the folded question renders no second box: {card}"
        );
    }

    /// The open question's form keeps ITS index in the routing payload even when
    /// earlier questions are already answered and off the card: the submit's
    /// `question_index` is what ws.rs echoes back as the answered field.
    #[test]
    fn the_open_questions_form_keeps_its_index() {
        let numeric = |n: usize| crate::backend::types::QuestionInfo {
            question: format!("数量 {n}"),
            header: format!("h{n}"),
            kind: crate::backend::types::FormFieldKind::Integer,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1), numeric(2)],
            "/tmp/proj/lib",
            &[Some(vec!["/a1".into()]), None],
            &[true, false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let submit = elements
            .iter()
            .find(|e| e["tag"] == "button" && e["form_action_type"] == "submit")
            .expect("the open question has its submit");
        assert_eq!(submit["name"], "submit|que_1|ses_1|1");
        assert_eq!(submit["value"]["question_index"], 1);
        assert_eq!(submit["value"]["reply"], "answer");
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_1"),
            "the box is named for ITS question: {card}"
        );
    }

    /// Answering the open question moves the fold: the next unanswered question
    /// opens, the answered one becomes its one-line receipt.
    #[test]
    fn the_open_question_is_the_first_unanswered_one() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1), string_question(2), string_question(3)],
            "/tmp/proj/lib",
            &[Some(vec!["/a1".into()]), None, None],
            &[true, false, false],
            0,
            &[],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let panels: Vec<_> = elements
            .iter()
            .filter(|e| e["tag"] == "collapsible_panel")
            .collect();
        assert_eq!(panels.len(), 1, "only question 3 folds: {card}");
        assert_eq!(panels[0]["header"]["title"]["content"], "3. 问题 3");
        assert!(
            elements
                .iter()
                .any(|e| e["tag"] == "input" && e["name"] == "custom_1"),
            "question 2 is open and renders its input: {card}"
        );
        assert!(
            elements.iter().any(|e| {
                e["tag"] == "markdown" && e["content"].as_str().is_some_and(|c| c.contains("✅ **1."))
            }),
            "the answered question stays a one-line receipt: {card}"
        );
    }

    /// Issue #917 part 3: the reader picks the open question, and the text
    /// typed into the previous one is seeded back into its box.
    #[test]
    fn a_switch_opens_the_chosen_question_and_seeds_its_draft() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1), string_question(2)],
            "/tmp/proj/lib",
            &[None, None],
            &[false, false],
            1,
            &["草稿一".to_string(), "草稿二".to_string()],
            &[],
            false,
        );
        let elements = form_elements(&card);
        let input = elements
            .iter()
            .find(|e| e["tag"] == "input")
            .expect("the open question renders its box");
        assert_eq!(input["name"], "custom_1", "the box belongs to question 2");
        assert_eq!(
            input["default_value"], "草稿二",
            "the draft is seeded back into the box"
        );
        // Question 1 folded, and its panel offers the way back.
        let panel = elements
            .iter()
            .find(|e| e["tag"] == "collapsible_panel")
            .expect("question 1 folds");
        assert_eq!(panel["header"]["title"]["content"], "1. 问题 1");
        let switch = panel["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["tag"] == "button" && e["value"]["reply"] == "open")
            .expect("the folded question offers its switch");
        assert_eq!(switch["value"]["question_index"], 0);
        assert_eq!(
            switch["name"], "open|que_1|ses_1|0|1",
            "target 0, riding question 2's open box"
        );
        assert_eq!(
            switch["form_action_type"], "submit",
            "the switch must submit the form so the draft travels with it"
        );
    }

    /// An empty draft is not a `default_value`: the box renders its
    /// placeholder instead of an empty seeded value.
    #[test]
    fn an_empty_draft_renders_no_default_value() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[string_question(1)],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[String::new()],
            &[],
            false,
        );
        let input = form_elements(&card)
            .iter()
            .find(|e| e["tag"] == "input")
            .expect("the open question renders its box")
            .clone();
        assert!(
            input.get("default_value").is_none(),
            "no draft, no seeded value: {input}"
        );
    }

    /// Issue #917 part 3, ADR-0094 decision 3: only the two intentional submits
    /// (the open question's answer box, and a folded question's switch) may
    /// carry the form action. An option, a multi-select confirm, the skip submit
    /// or the reject button that accidentally submitted the form would let
    /// `form_value` overwrite an option's answer in `ws.rs`.
    #[test]
    fn only_the_answer_box_and_the_switch_submit_the_form() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[
                crate::backend::types::QuestionInfo {
                    question: "选水果".into(),
                    header: "水果".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "苹果".into(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::Multiselect,
                    custom: None,
                    ..Default::default()
                },
                // Answered, so the skip submit renders too.
                string_question(2),
                many_option_question(),
            ],
            "/tmp/proj/lib",
            &[None, Some(vec!["/a2".into()]), None],
            &[false, true, false],
            0,
            &[String::new(), String::new(), String::new()],
            &[],
            false,
        );
        let mut submits: Vec<String> = all_elements(&card)
            .iter()
            .filter(|e| e["tag"] == "button" && e["form_action_type"] == "submit")
            .map(|e| e["text"]["content"].as_str().unwrap_or("").to_string())
            .collect();
        submits.sort();
        let mut expected = vec!["✍️ 自定义".to_string(), "▸ 作答这道题".to_string()];
        expected.sort();
        assert_eq!(
            submits, expected,
            "only the answer box and the switch may submit the form: {card}"
        );
        // The controls that must stay non-submit are all present on this card.
        let elements = all_elements(&card);
        let labels: Vec<&str> = elements
            .iter()
            .filter_map(|e| e["text"]["content"].as_str())
            .collect();
        for required in ["苹果", "✅ 确定该题", "✅ 提交（跳过剩余）", "🚫 无法回答"] {
            assert!(
                labels.contains(&required),
                "the card must show the non-submit control {required}: {card}"
            );
        }
        // And none of them is a submit.
        for element in all_elements(&card) {
            let label = element["text"]["content"].as_str().unwrap_or("");
            if ["苹果", "✅ 确定该题", "✅ 提交（跳过剩余）", "🚫 无法回答"].contains(&label)
            {
                assert!(
                    element.get("form_action_type").is_none(),
                    "{label} must not submit the form: {element}"
                );
            }
        }
    }

    /// A numeric field's box is seeded from its draft like any other, so a
    /// switch away and back does not lose a half-typed number — and it stays
    /// single-line while doing it.
    #[test]
    fn a_numeric_field_seeds_its_draft_into_a_single_line_box() {
        let numeric = crate::backend::types::QuestionInfo {
            question: "数量".into(),
            header: "h".into(),
            kind: crate::backend::types::FormFieldKind::Integer,
            ..Default::default()
        };
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[numeric],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &["12".to_string()],
            &[],
            false,
        );
        let input = form_elements(&card)
            .iter()
            .find(|e| e["tag"] == "input")
            .expect("the numeric field renders a box")
            .clone();
        assert_eq!(input["input_type"], "text", "still single-line: {card}");
        assert_eq!(input["default_value"], "12", "the draft is seeded: {card}");
    }

    /// One question — the common ask — keeps today's flat layout: no fold, no
    /// switch, no extra tap.
    #[test]
    fn a_single_question_card_does_not_fold() {
        let card = build_question_card(
            "",
            "que_1",
            "ses_1",
            &[many_option_question()],
            "/tmp/proj/lib",
            &[None],
            &[false],
            0,
            &[],
            &[],
            false,
        );
        let elements = card["body"]["elements"].as_array().unwrap();
        assert!(
            !all_elements(&card)
                .iter()
                .any(|e| e["tag"] == "collapsible_panel"),
            "a one-question card has nothing to fold: {card}"
        );
        assert!(elements.iter().any(|e| e["tag"] == "form"));
    }

    /// A request carries the agent's ordered Permission Options: the card
    /// renders every option's name verbatim, styles it by kind, and emits the
    /// selected option id and kind in its callback.
    #[test]
    fn permission_card_renders_agent_options_with_kind_styling() {
        use crate::backend::types::PermissionOptionKind;
        let options = vec![
            PermissionOption {
                option_id: "opt_allow_once".into(),
                name: "Just this once".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_allow_always".into(),
                name: "Yes, and auto-accept all actions".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "opt_reject_once".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
            PermissionOption {
                option_id: "opt_reject_always".into(),
                name: "No, and never ask again".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
        ];
        let card = build_permission_card(
            "ses_abc",
            "per_123",
            PermissionCardBody {
                summary: "AI 想要执行 bash",
                body: "AI 想要执行 bash",
            },
            "/tmp/proj/lib",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        let buttons: Vec<_> = card["body"]["elements"]
            .as_array()
            .expect("body elements")
            .iter()
            .filter(|element| element["tag"] == "button")
            .collect();
        assert_eq!(buttons.len(), 5, "four options plus Auto-Accept: {card}");
        let texts: Vec<&str> = buttons
            .iter()
            .map(|button| button["text"]["content"].as_str().expect("button text"))
            .collect();
        assert_eq!(
            &texts[..4],
            [
                "Just this once",
                "Yes, and auto-accept all actions",
                "No",
                "No, and never ask again",
            ],
            "the agent-supplied names render verbatim in request order"
        );
        let types: Vec<&str> = buttons
            .iter()
            .map(|button| button["type"].as_str().expect("button type"))
            .collect();
        assert_eq!(&types[..4], ["primary", "default", "danger", "danger"]);
        let replies: Vec<&str> = buttons[..4]
            .iter()
            .map(|button| button["value"]["reply"].as_str().expect("option id"))
            .collect();
        assert_eq!(
            replies,
            [
                "opt_allow_once",
                "opt_allow_always",
                "opt_reject_once",
                "opt_reject_always",
            ]
        );
        let kinds: Vec<&str> = buttons[..4]
            .iter()
            .map(|button| button["value"]["option_kind"].as_str().expect("option kind"))
            .collect();
        assert_eq!(
            kinds,
            ["allow_once", "allow_always", "reject_once", "reject_always"]
        );
        let colors: Vec<&str> = buttons[..4]
            .iter()
            .map(|button| button["value"]["perm_color"].as_str().expect("perm color"))
            .collect();
        assert_eq!(colors, ["green", "green", "red", "red"]);
        assert!(
            buttons[1]["value"]["perm_label"]
                .as_str()
                .is_some_and(|label| label.contains("Yes, and auto-accept all actions")),
            "the custom label survives into the result callback: {card}"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .expect("body elements")
                .iter()
                .any(|element| element["content"] == ALWAYS_SCOPE_NOTE),
            "an allow-always option keeps the scope note: {card}"
        );
    }

    /// An Ordinary request with no allow-once option cannot be answered through
    /// `/autoaccept`, so the card must not offer its toggle.
    #[test]
    fn permission_card_hides_auto_accept_without_an_allow_once_option() {
        use crate::backend::types::PermissionOptionKind;
        let options = vec![
            PermissionOption {
                option_id: "always".into(),
                name: "Always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        let card = build_permission_card(
            "ses",
            "per",
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            "/w",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        let text = card.to_string();
        assert!(
            !text.contains("⚡ 开启自动授权"),
            "no Auto-Accept toggle without an allow-once option: {text}"
        );
        assert_eq!(
            permission_button_count(&options, PermissionDecision::Ordinary),
            3,
            "two options plus the scope note, no Auto-Accept button"
        );
    }

    /// The legacy completed-label copy is keyed on the id **and** its kind: an
    /// agent option that happens to use the id `always` with a reject kind is
    /// styled as a refusal, not as the legacy allow-always decision.
    #[test]
    fn legacy_result_copy_requires_the_matching_option_kind() {
        use crate::backend::types::PermissionOptionKind;
        let options = vec![PermissionOption {
            option_id: "always".into(),
            name: "Never".into(),
            kind: PermissionOptionKind::RejectAlways,
        }];
        let card = build_permission_card(
            "ses",
            "per",
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            "/w",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        let reject = card["body"]["elements"]
            .as_array()
            .expect("body elements")
            .iter()
            .find(|element| element["tag"] == "button")
            .expect("the option button");
        let label = reject["value"]["perm_label"].as_str().expect("result label");
        assert!(
            label.contains("Never") && !label.contains("已始终允许"),
            "a reject-kind option does not borrow the allow-always copy: {label}"
        );
        assert_eq!(reject["value"]["perm_color"], "red");
    }

    fn large_permission_options() -> Vec<PermissionOption> {
        use crate::backend::types::PermissionOptionKind;
        (0..25)
            .map(|index| PermissionOption {
                option_id: format!("opt_{index:02}"),
                name: format!("Option {index:02} {}", "x".repeat(90)),
                kind: match index {
                    0 => PermissionOptionKind::AllowOnce,
                    1 => PermissionOptionKind::AllowAlways,
                    _ => PermissionOptionKind::RejectOnce,
                },
            })
            .collect()
    }

    /// A fallback card with many long agent options keeps every callback
    /// minimal (no duplicated option list), so the rendered JSON stays inside
    /// the card budget and the selected option id still reaches the reply.
    #[test]
    fn a_large_option_list_fallback_card_stays_within_budget() {
        let options = large_permission_options();
        let summary = "⚡ **执行 Shell 命令** `echo long`\n**目标长度**: 5000 字符\n**完整内容**: 未能送达。\n**风险**: 完整目标未能送达。";
        let card = build_fallback_permission_card(
            "ses",
            "per_long",
            "/proj",
            summary,
            &options,
            PermissionDecision::Ordinary,
            42,
            FallbackLoss::NotDelivered,
        );
        let json = card.to_string();
        assert!(
            json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "fallback card is {} bytes, over the {} budget",
            json.len(),
            crate::feishu::card::MAX_CARD_JSON_CHARS
        );
        assert!(
            !json.contains("permission_options"),
            "the fallback card does not copy the whole option list into callbacks"
        );
        assert!(
            crate::feishu::card::session::card_components(&card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
            "fallback card crosses the component budget"
        );
        let first = button_with_label(&card, &clipped_option_label(&options[0].name));
        assert_eq!(first["reply"], "confirm");
        assert_eq!(first["decision"], options[0].option_id);
        assert_eq!(first["perm_control"], "confirm");
        assert_eq!(first["option_name"], clipped_option_label(&options[0].name));
        let next = button_with_label(&card, "下一页 ▶");
        assert_eq!(next["perm_control"], "option_page");
        assert_eq!(next["option_page"], 1);
        assert!(
            !card.to_string().contains(&options[24].name),
            "page 1 does not render a later option"
        );

        let last_page = build_fallback_permission_card_at_page(
            "ses",
            "per_long",
            "/proj",
            summary,
            &options,
            PermissionDecision::Ordinary,
            42,
            FallbackLoss::NotDelivered,
            2,
        );
        let last = button_with_label(&last_page, &clipped_option_label(&options[24].name));
        assert_eq!(last["option_id"], options[24].option_id);
        assert!(
            last_page.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "last fallback page fits the JSON budget"
        );
    }

    /// A 200-option ordinary card pages its option buttons: every page stays
    /// under both card ceilings and the last option is reachable by page index.
    #[test]
    fn a_200_option_ordinary_card_pages_within_budget() {
        use crate::backend::types::PermissionOptionKind;
        let options: Vec<PermissionOption> = (0..200)
            .map(|index| PermissionOption {
                option_id: format!("opt_{index:03}"),
                name: format!("Option {index:03} {}", "y".repeat(89)),
                kind: match index {
                    0 => PermissionOptionKind::AllowOnce,
                    1 => PermissionOptionKind::AllowAlways,
                    _ => PermissionOptionKind::RejectOnce,
                },
            })
            .collect();
        let body = "AI 想要执行这个操作，是否允许？";
        let card = build_permission_card(
            "ses",
            "per_many",
            PermissionCardBody {
                summary: "⚡ **执行 Shell 命令** `ls`",
                body,
            },
            "/proj",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        let json = card.to_string();
        assert!(
            json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "{json_len}",
            json_len = json.len()
        );
        assert!(
            crate::feishu::card::session::card_components(&card) <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        assert!(button_with_label(&card, "⚡ 开启自动授权")["perm_control"] == "autoaccept");
        assert_eq!(button_with_label(&card, "下一页 ▶")["option_page"], 1);
        assert!(!json.contains(&options[199].name), "page 1 stops at 12 options");

        let last_page_index =
            crate::feishu::card::permission::permission_option_page_count(options.len()) - 1;
        let last = build_permission_card_at_page(
            "ses",
            "per_many",
            PermissionCardBody {
                summary: "⚡ **执行 Shell 命令** `ls`",
                body,
            },
            "/proj",
            &options,
            PermissionDecision::Ordinary,
            None,
            last_page_index,
        );
        let button = button_with_label(&last, &clipped_option_label(&options[199].name));
        assert_eq!(button["option_id"], "opt_199");
        assert!(
            last.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the last ordinary page fits the JSON budget"
        );
    }

    /// The confirmation card carries only the selected option/control data and
    /// stays inside the card budget even when the request had a large option
    /// list.
    #[test]
    fn a_large_option_list_fallback_confirm_card_stays_within_budget() {
        let options = large_permission_options();
        let summary = "⚡ **执行 Shell 命令** `echo long`\n**目标长度**: 5000 字符\n**完整内容**: 未能送达。\n**风险**: 完整目标未能送达。";
        let card = build_fallback_permission_confirm_card(
            "ses",
            "per_long",
            "/proj",
            summary,
            42,
            &options[0],
            None,
            None,
            PermissionDecision::Ordinary,
            true,
            true,
            FallbackLoss::NotDelivered,
        );
        let json = card.to_string();
        assert!(
            json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "confirmation card is {} bytes, over the {} budget",
            json.len(),
            crate::feishu::card::MAX_CARD_JSON_CHARS
        );
        assert!(
            !json.contains("permission_options"),
            "the confirmation card does not duplicate the option list"
        );
        let confirm = button_with_label(&card, "✅ 确认批准");
        assert_eq!(confirm["reply"], "opt_00");
        assert_eq!(confirm["option_id"], "opt_00");
        assert_eq!(confirm["option_kind"], "allow_once");
        let cancel = button_with_label(&card, "取消");
        assert_eq!(cancel["perm_control"], "cancel_confirm");
        assert_eq!(cancel["custom_options"], true);
    }

    /// A very long agent-supplied option name is clipped through the shared
    /// budget on the ordinary, fallback and confirmation cards: each surface
    /// stays inside the card limits, carries the ellipsis marker, and keeps
    /// the exact option id for the reply.
    #[test]
    fn very_long_permission_option_names_are_clipped_on_all_card_surfaces() {
        use crate::backend::types::PermissionOptionKind;
        for name in ["a".repeat(13_000), "长".repeat(13_000)] {
            let option = PermissionOption {
                option_id: "opt_very_long".into(),
                name: name.clone(),
                kind: PermissionOptionKind::AllowOnce,
            };
            let options = vec![option.clone()];
            let ordinary = build_permission_card(
                "ses",
                "per",
                PermissionCardBody {
                    summary: "summary",
                    body: "body",
                },
                "/w",
                &options,
                PermissionDecision::Ordinary,
                None,
            );
            let ordinary_json = ordinary.to_string();
            assert!(ordinary_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
            assert!(
                crate::feishu::card::session::card_components(&ordinary)
                    <= crate::feishu::card::MAX_CARD_COMPONENTS
            );
            assert!(!ordinary_json.contains(&name), "raw name never reaches the card");
            let button = button_with_label(&ordinary, &clipped_option_label(&name));
            assert_eq!(button["option_id"], "opt_very_long");
            assert!(button["perm_label"].as_str().unwrap().contains('…'));

            let fallback = build_fallback_permission_card(
                "ses",
                "per",
                "/w",
                "summary",
                &options,
                PermissionDecision::Ordinary,
                42,
                FallbackLoss::NotDelivered,
            );
            let fallback_json = fallback.to_string();
            assert!(fallback_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
            assert!(!fallback_json.contains(&name));
            let first = button_with_label(&fallback, &clipped_option_label(&name));
            assert_eq!(first["decision"], "opt_very_long");
            assert_eq!(first["option_name"], clipped_option_label(&name));
            assert!(first["perm_label"].as_str().unwrap().contains('…'));

            let confirm = build_fallback_permission_confirm_card(
                "ses",
                "per",
                "/w",
                "summary",
                42,
                &option,
                None,
                None,
                PermissionDecision::Ordinary,
                true,
                true,
                FallbackLoss::NotDelivered,
            );
            let confirm_json = confirm.to_string();
            assert!(confirm_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
            assert!(!confirm_json.contains(&name));
            let confirm_button = button_with_label(&confirm, "✅ 确认批准");
            assert_eq!(confirm_button["reply"], "opt_very_long");
            assert!(confirm_button["perm_label"].as_str().unwrap().contains('…'));
        }
    }

    fn clipped_option_label(name: &str) -> String {
        crate::feishu::card::clip::clip(name).cut(crate::feishu::card::budget::PERMISSION_OPTION_NAME)
    }

    /// A full 12-option page whose every name is 13,000 CJK characters still
    /// fits the ordinary, fallback and confirmation card ceilings; every label
    /// is clipped and every option id is preserved.
    #[test]
    fn a_full_page_of_very_long_names_stays_within_card_budgets() {
        use crate::backend::types::PermissionOptionKind;
        let options: Vec<PermissionOption> = (0..12)
            .map(|index| PermissionOption {
                option_id: format!("opt_{index:02}"),
                name: format!("Option {index:02} {}", "长".repeat(12_990)),
                kind: if index == 0 {
                    PermissionOptionKind::AllowOnce
                } else {
                    PermissionOptionKind::RejectOnce
                },
            })
            .collect();
        let ordinary = build_permission_card(
            "ses",
            "per_page_long",
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            "/w",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        assert!(ordinary.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(&ordinary)
                <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        let fallback = build_fallback_permission_card(
            "ses",
            "per_page_long",
            "/w",
            "summary",
            &options,
            PermissionDecision::Ordinary,
            42,
            FallbackLoss::NotDelivered,
        );
        assert!(fallback.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(&fallback)
                <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        for option in &options {
            let button = button_with_label(&ordinary, &clipped_option_label(&option.name));
            assert_eq!(button["option_id"], option.option_id);
        }
        let confirm = build_fallback_permission_confirm_card(
            "ses",
            "per_page_long",
            "/w",
            "summary",
            42,
            &options[0],
            None,
            None,
            PermissionDecision::Ordinary,
            true,
            true,
            FallbackLoss::NotDelivered,
        );
        assert!(confirm.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        let confirm_button = button_with_label(&confirm, "✅ 确认批准");
        assert_eq!(confirm_button["reply"], "opt_00");
        assert!(confirm_button["perm_label"].as_str().unwrap().contains('…'));
    }

    /// Arbitrarily long option ids ride only `option_index` in callbacks: a
    /// full page of 11,000-character ids stays within ordinary, fallback and
    /// confirmation card budgets without embedding any raw id.
    #[test]
    fn a_full_page_of_very_long_option_ids_stays_within_card_budgets() {
        use crate::backend::types::PermissionOptionKind;
        let options: Vec<PermissionOption> = (0..12)
            .map(|index| PermissionOption {
                option_id: format!("Option-{index:02}-{}", "z".repeat(11_000)),
                name: format!("Choice {index:02}"),
                kind: if index == 0 {
                    PermissionOptionKind::AllowOnce
                } else {
                    PermissionOptionKind::RejectOnce
                },
            })
            .collect();
        let ordinary = build_permission_card(
            "ses",
            "per_long_ids",
            PermissionCardBody {
                summary: "summary",
                body: "body",
            },
            "/w",
            &options,
            PermissionDecision::Ordinary,
            None,
        );
        let ordinary_json = ordinary.to_string();
        assert!(ordinary_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(&ordinary)
                <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        for option in &options {
            assert!(
                !ordinary_json.contains(&option.option_id),
                "long option id must not embed in card JSON"
            );
        }
        let reject = button_with_label(&ordinary, "Choice 01");
        assert_eq!(reject["option_index"], 1);
        assert!(reject.get("option_id").is_none());
        assert_eq!(reject["reply"], "");

        let fallback = build_fallback_permission_card(
            "ses",
            "per_long_ids",
            "/w",
            "summary",
            &options,
            PermissionDecision::Ordinary,
            42,
            FallbackLoss::NotDelivered,
        );
        let fallback_json = fallback.to_string();
        assert!(fallback_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(&fallback)
                <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        for option in &options {
            assert!(!fallback_json.contains(&option.option_id));
        }
        let first = button_with_label(&fallback, "Choice 00");
        assert_eq!(first["decision"], "");
        assert_eq!(first["option_index"], 0);

        let confirm = build_fallback_permission_confirm_card(
            "ses",
            "per_long_ids",
            "/w",
            "summary",
            42,
            &options[0],
            Some(0),
            None,
            PermissionDecision::Ordinary,
            true,
            true,
            FallbackLoss::NotDelivered,
        );
        let confirm_json = confirm.to_string();
        assert!(confirm_json.len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(!confirm_json.contains(&options[0].option_id));
        let confirm_button = button_with_label(&confirm, "✅ 确认批准");
        assert_eq!(confirm_button["reply"], "");
        assert_eq!(confirm_button["option_index"], 0);
    }
}
