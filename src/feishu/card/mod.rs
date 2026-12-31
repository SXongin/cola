use std::borrow::Cow;

pub(crate) mod auth;
pub(crate) mod budget;
pub(crate) mod capability;
pub(crate) mod client_switch;
pub(crate) mod clip;
pub(crate) mod command;
pub(crate) mod compaction;
pub(crate) mod element;
pub(crate) mod help;
pub(crate) mod lang;
pub(crate) mod ledger;
pub(crate) mod list_notice;
pub(crate) mod mcp;
pub(crate) mod notify;
pub(crate) mod permission;
pub(crate) mod picker;
pub(crate) mod question;
pub(crate) mod question_input;
pub(crate) mod quote;
pub(crate) mod restart;
pub(crate) mod sanitize;
pub(crate) mod session;
pub(crate) mod settings;
pub(crate) mod shell;
pub(crate) mod skill;
pub(crate) mod terminal;
pub(crate) mod thread_settings;
pub(crate) mod tool_render;
pub(crate) mod tool_view;
pub(crate) mod turn_diff;
pub(crate) mod viewer;
pub(crate) mod vocab;

/// Set the given callback fields on a button's callback payload (overwriting
/// any same-named key). Shared by the `/skill` picker's row buttons — which
/// carry the Chat/Topic's `chat_type` and the original user message
/// `reply_message_id`, so a tap reconstructs the
/// [`ConversationKind`](crate::config::ConversationKind) and replies the
/// Turn card under that message — and the list cards' search/pager
/// controls, which carry the same pair through a rebuild. Every other caller
/// passes an empty slice.
pub(crate) fn with_callback_field(
    mut payload: serde_json::Value,
    callback_fields: &[(&str, &str)],
) -> serde_json::Value {
    for (key, value) in callback_fields {
        payload[*key] = serde_json::Value::String((*value).to_string());
    }
    payload
}

/// The one synthetic prompt a **Continue** submits (ADR-0120): resume from
/// where the run stopped, never re-ask the original question, and re-raise a
/// question or authorization that never got an answer. It is fixed on purpose —
/// the Session's own history supplies the request — and pinned verbatim by a
/// test so the copy cannot drift silently.
pub(crate) const CONTINUE_PROMPT: &str =
    "请从中断处继续：不要重复已经完成的步骤；如果有提问或授权请求一直没等到回答，请重新发起。";

/// Card state for Feishu interactive message cards.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CardState {
    #[default]
    Loading,
    Reasoning,
    Streaming,
    /// A card that was finalized mid-turn because the content filled the card;
    /// the rest continues in the next card. Shown as "部分完成，继续中".
    Continued,
    Done,
    Error,
    /// A card whose Turn's step was interrupted rather than failing (ADR-0120):
    /// another client's interrupt, a declined permission, a dismissed question
    /// — upstream's `STEP_INTERRUPTED`. Terminal, grey, header 「⏸ 已中断」, no
    /// failure line and no Completion Notice — nothing failed — and it offers
    /// Continue. Distinct from `Stopped` (the operator's own deliberate
    /// `/stop`) and from `Error` (a genuine agent/provider failure).
    Interrupted,
    /// A card whose run cola stopped hearing from (ADR-0120, #1242): no full
    /// read pair answered for the grace, so cola's own observation failed —
    /// NOT the Turn, which may still be alive and healthy. Terminal, grey,
    /// header 「📡 已失去联系」, no failure line and no Completion Notice, and it
    /// offers Continue: the click's read re-attaches the card when the run turns
    /// out to still be live. Distinct from `Error` (a genuine agent/provider
    /// failure) and from `Interrupted` (an aborted step).
    LostContact,
    /// A failed card whose Continue was submitted (ADR-0120): terminal, all
    /// failed content preserved, header 「↩️ 已继续」, no button. The continued
    /// attempt renders on a NEW card below it, so the record of the failure
    /// stays readable and cannot be continued again by mistake.
    FollowedUp,
    /// A card whose run the operator deliberately stopped with `/stop`
    /// (#394): terminal, header 「⏹ 已停止」, grey, no recovery button. The abort
    /// the server recorded on the transcript is NOT a failure and its text is
    /// never written to the card. The next Turn clears the session's stopped
    /// marker and replaces this card.
    Stopped,
    /// A card whose Execution ended but whose Turn still has live Background
    /// Tasks (ADR-0059): it yields with 「⏳ 等待后台任务」 — NOT a terminal and
    /// never ✅ — and stops receiving updates. A shell/subagent completion Wake
    /// resumes it IN PLACE as `Resuming` (ADR-0066); every other continuation
    /// keeps the ADR-0059 split onto a new card — restart/interrupt Wakes, the
    /// Wake-less content-diff fallback, a Wake arriving after an ending (a
    /// terminal card), the size and supplement splits, and the post-restart
    /// Fresh card. A later Turn supersedes this one or a switch-away collects
    /// it (spec #405).
    Waiting,
    /// A card whose Wait a shell/subagent completion Wake resumed IN PLACE
    /// (ADR-0066): no new card is sent — the retiring task's completion entry
    /// lands on this card and the shared out-of-turn settle loop streams the
    /// resumed work into it. Header 「🔄 后台任务完成，继续处理中…」 with the
    /// live phase timer, blue like the other working states. Render-owned: a
    /// live renderer holds the chain, so a mid-resume user message is a
    /// Supplement (ADR-0043) and a later Wake never double-renders. Not
    /// terminal — the resumed run ends ✅/❌/⏹ or yields back to `Waiting`
    /// while Background Tasks remain live — and it owns no recovery action.
    Resuming,
    /// A card whose Turn's submitted message never reached the session
    /// transcript and whose Session is not live (ADR-0062): a steered admit
    /// no runner promoted, so nobody will answer it. Header
    /// 「⚠️ 这条消息未被接收」, terminal and never ✅ — the card offers the
    /// 重新发起 action (#437). Distinct from `Error`: nothing failed, the
    /// message was simply never received.
    Unreceived,
    /// A waiting card collected because a new Turn in the thread superseded it
    /// (ADR-0059, spec #405): header 「⏳ 部分完成 · 已由新消息接管」. Terminal —
    /// the card stops updating — and no Completion Notice follows (the notice
    /// belongs to a true end). The background work is unaffected: a later Wake
    /// continues the newest chain.
    Superseded,
    /// A waiting card collected because its Session stopped being the thread's
    /// Active Session — `/switch` away, `/switch forget` (ADR-0059, spec
    /// #405): header 「⏳ 已切换会话 · 后台任务仍在运行」. Terminal, no
    /// Completion Notice; switching back reports the Session through `/card`,
    /// and the background work runs on.
    SwitchedAway,
    /// A persisted live card collected because a new card took the chain over
    /// after a cola restart (ADR-0063): the Wake continuation the restart's
    /// Session Sync posted, or a fresh Turn's card. The orphaned card stops
    /// looking live — header 「⏳ 已由新卡片接管 · 已停止更新」 — so two cards
    /// never both claim the session. Terminal, grey, no Completion Notice and
    /// no recovery action: the successor owns the chain.
    TakenOver,
    /// A persisted live card still owned by no in-process renderer whose
    /// Session reads live after a cola restart (#443): the run is still being
    /// awaited — the reap never invents an ending for it — but the accumulator
    /// that would keep the card moving died with the restart, so the card sat
    /// frozen. Session Sync stamps it once per process life — header
    /// 「⏳ 已重启，等待运行结束」, body kept, controls stripped like every
    /// ending — and the transcript-truth settle (or a successor's collect)
    /// replaces the stamp when the run ends. Not terminal: the record stays,
    /// still owed a reap; not render-owned: no renderer survived the restart.
    Restarted,
    /// The Session Card's idle state (ADR-0100): a one-shot read of a Session
    /// that no renderer owns, posted by `/card`. Terminal — the read ends when
    /// it is posted, so `CardSession::is_running` is false and every live-card
    /// predicate refuses it — and neutral: no phase timer and no Turn Footer.
    /// Read-only by construction, so an unanswered Permission/Question never
    /// rides it (it always lives on a live card or its own standalone card).
    Idle,
}

impl CardState {
    /// Whether this state ends the card's lifecycle: no more content arrives,
    /// the header timer stops, and the only actions left are the ending's own
    /// recovery ones (the Error card's Continue; the Unreceived card's 重新发起,
    /// spec #434). `Continued` is NOT terminal — the chain continues on a new
    /// card — and neither is `Waiting`: the Turn's Background Tasks are still
    /// live and a shell/subagent completion Wake resumes its card in place
    /// (ADR-0066), while the remaining continuations keep the ADR-0059 split
    /// onto a new card. The collected waiting states (`Superseded`,
    /// `SwitchedAway`) ARE terminal: the wait is over even though its
    /// background work is not, so the card stops updating (ADR-0059).
    /// `Resuming` is NOT terminal either (ADR-0066):
    /// the Wake resumed the run on this card, so it is live again and must be
    /// able to end ✅/❌/⏹ or yield back to `Waiting`.
    /// One definition, so a new terminal state (#394's `Stopped`) cannot leave
    /// a probe reading the set differently.
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done
                | Self::Error
                | Self::Interrupted
                | Self::LostContact
                | Self::FollowedUp
                | Self::Stopped
                | Self::Unreceived
                | Self::Superseded
                | Self::SwitchedAway
                | Self::TakenOver
                | Self::Idle
        )
    }

    /// Whether a live renderer still owns the card's chain: the card is
    /// neither ended nor yielded to its Background Tasks. `Waiting` is NOT
    /// owned in this sense — the Turn that owned it yielded; a shell/subagent
    /// completion Wake re-owns it as `Resuming` (ADR-0066) and the remaining
    /// continuations keep the ADR-0059 split onto a new card — and neither is
    /// a terminal card. `Restarted` is not owned either: no renderer survived
    /// the restart that orphaned the card, so the stamped orphan is no live
    /// chain for Session Sync to guard. `Resuming` IS owned: an in-place Wake
    /// handed the chain to the resumed run's renderer (ADR-0066). Session
    /// Sync's Wake step reads this to decide whether the chain can be handed
    /// over without double-rendering. Distinct from `CardSession::card_is_live`
    /// (the last send reached Feishu) and `CardSession::is_running` (non-terminal,
    /// `Waiting` included).
    pub(crate) fn is_render_owned(&self) -> bool {
        !self.is_terminal() && !matches!(self, Self::Waiting | Self::Restarted)
    }

    /// Whether this state's own header beats the awaiting-permission/question
    /// override (ADR-0014). A card paused on the operator keeps the override;
    /// every state that is no longer waiting for anyone must show itself
    /// instead — a terminal card (its wait is over: #386's fallback Error,
    /// #394's Stopped) and a Waiting card, which yields for its Background
    /// Tasks rather than for the operator (ADR-0059). `Resuming` is live: a
    /// resumed run blocked on a permission/question keeps the override
    /// (ADR-0066). One definition, so a new state cannot leave the header
    /// probe reading the set differently.
    pub(crate) fn overrides_awaiting(&self) -> bool {
        self.is_terminal() || matches!(self, Self::Waiting)
    }

    /// Whether the header appends the live phase timer (ADR-0014): only the
    /// states a renderer is actively driving. `Idle` is a one-shot read, so it
    /// shows a plain label even if a progress read carries an elapsed value.
    pub(crate) fn shows_phase_timer(&self) -> bool {
        matches!(
            self,
            Self::Loading | Self::Reasoning | Self::Streaming | Self::Resuming
        )
    }

    /// Whether a card of this state may carry the Turn Footer (ADR-0019,
    /// ADR-0044): the footer describes the Turn that ran, and an `Idle` read
    /// has no Turn to describe. The builder checks this, so a caller that
    /// passes one by mistake still renders an idle card with no footer.
    pub(crate) fn carries_turn_footer(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// Whether this state owns a recovery action: `Error`, `Interrupted` and
    /// `LostContact` (Continue, ADR-0120) and `Unreceived` (重新发起, #437). The
    /// card render, the accumulator's button builder and `Turn::claim_recovery`'s
    /// contract all read this one predicate, so the set of action-owning states
    /// cannot drift.
    pub(crate) fn offers_recovery(&self) -> bool {
        matches!(
            self,
            Self::Error | Self::Interrupted | Self::LostContact | Self::Unreceived
        )
    }

    /// Whether this state offers the Continue action (ADR-0120): an Error, an
    /// Interrupted step and a Lost contact — the endings whose run may be moved
    /// on from (a live one is re-attached instead). The button render and the
    /// click claim both read it, so they cannot disagree about what is
    /// continuable.
    pub(crate) fn offers_continue(&self) -> bool {
        matches!(self, Self::Error | Self::Interrupted | Self::LostContact)
    }

    /// Whether this ending has a step that is over (`Error`, `Interrupted`,
    /// `Stopped`, `Done`, `FollowedUp`, `Unreceived`). Used for live tool
    /// panels, which degrade to 「⚠️ 状态未知」 on an ended step. A live
    /// permission/question block does **not** retire: a still-pending request
    /// stays answerable until it resolves (ADR-0144). Deliberately NOT
    /// `is_terminal()`, which also names the collected/orphan states.
    pub(crate) fn step_ended(&self) -> bool {
        matches!(
            self,
            Self::Error
                | Self::Interrupted
                | Self::Stopped
                | Self::Done
                | Self::FollowedUp
                | Self::Unreceived
        )
    }

    /// The reap's word in Session Sync's INFO line (ADR-0063): one match
    /// here, so the reap cannot restate the state vocabulary. The states the
    /// reap writes — the settle endings, the takeover collect and the restart
    /// stamp — have their own words; a state it never writes falls back to the
    /// bare word rather than inventing a meaning.
    pub(crate) fn reap_word(&self) -> &'static str {
        match self {
            Self::Done => "settled done",
            Self::Error => "settled error",
            Self::Interrupted => "settled interrupted",
            Self::LostContact => "lost contact",
            Self::Waiting => "settled waiting",
            Self::Unreceived => "ended unreceived",
            Self::TakenOver => "collected the orphaned card",
            Self::Restarted => "stamped the restarted orphan",
            _ => "settled",
        }
    }
}

/// The one line a card records a settled failure on (the accumulator's Error
/// card, the reap's reaped ending): the failure's own text, written verbatim
/// after `**错误**: ` and preceded by a blank line, so it reads as its own
/// paragraph under whatever content the card carries.
pub(crate) fn error_line(error: &str) -> String {
    format!("\n**错误**: {error}")
}

/// The one line a settling card records a Session's location move on (#428,
/// #439), [`error_line`]'s sibling: the move named, the new directory in
/// backticks. Built from the session's own directory alone — no chat content.
/// The reap renders it as its own markdown element, so it carries no leading
/// blank line.
pub(crate) fn move_line(directory: &str) -> String {
    format!("**会话已迁移**: `{directory}`")
}

/// The External Message's user block on a live card (ADR-0028): the text
/// another client — the TUI, another IDE — sent into the Session, as a Feishu
/// blockquote that names the role. The blockquote is what makes it read as the
/// user's message rather than the first paragraph of the agent's answer; every
/// line is quoted, so a multi-line message stays one visual block.
pub(crate) fn user_message_block(text: &str) -> String {
    let quoted = text
        .lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("> 👤 **用户**\n{quoted}")
}

/// How much text ONE card carries before it is finalized and the rest continues
/// on the next card. Kept below Feishu's card limits so a card full of text
/// never overflows; long answers flow across continuation cards instead of a
/// separate plain-text message.
pub const MAX_CARD_TEXT_CHARS: usize = 6000;

/// Estimated component ceiling for a card body. Feishu rejects cards over ~200
/// components (ErrCode 11310); when a streaming card would cross this it is
/// finalized with a "to be continued" marker and a fresh continuation card is
/// sent instead.
pub const MAX_CARD_COMPONENTS: usize = 150;

/// Feishu's documented ceiling for a card's serialized body (the message API
/// rejects cards above it; ~30KB, returned as `230099` / "create universal
/// card fail" 200800). `MAX_CARD_JSON_CHARS` keeps cards under this by a
/// comfortable margin, since the split estimate trails the real serialized
/// size by the un-accounted tail (footer, inline buttons) plus per-element
/// overhead.
pub const FEISHU_CARD_LIMIT_BYTES: usize = 30_000;

/// Estimated JSON size ceiling for a card body. Feishu's documented card limit
/// is [`FEISHU_CARD_LIMIT_BYTES`], and the message API rejects cards far below
/// the old 100KB assumption — a real 44KB card fails with 230099 / "create
/// universal card fail" (200800). A streaming card splits when the estimate
/// crosses this, keeping every card comfortably under the 30KB cap (the
/// estimate trails the serialized size by a few hundred bytes per element, so
/// the margin absorbs it). The 5KB gap to the hard limit covers the tail
/// sections (footer, inline permission/question buttons) the estimate doesn't
/// count.
pub const MAX_CARD_JSON_CHARS: usize = FEISHU_CARD_LIMIT_BYTES - 5_000;

/// Which kind of request keeps the turn paused (ADR-0014): the header names
/// the one that is actually pending (permission vs question) instead of
/// lumping both under one title.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AwaitingAction {
    /// Nothing pending: the header keeps its phase label.
    #[default]
    None,
    Permission,
    Question,
    /// A permission and a question are live at the same time.
    Both,
}

impl AwaitingAction {
    /// The header title for this awaiting state, if the turn is paused.
    pub(crate) fn title(self) -> Option<&'static str> {
        match self {
            AwaitingAction::None => None,
            AwaitingAction::Permission => Some(AWAITING_PERMISSION_TITLE),
            AwaitingAction::Question => Some(AWAITING_QUESTION_TITLE),
            AwaitingAction::Both => Some(AWAITING_BOTH_TITLE),
        }
    }

    /// The wait's words without the header's icon: the same vocabulary the
    /// task liveness line reuses (ADR-0054). Kept in lockstep with [`title`]
    /// by a test, so the card can never say two things for one state.
    ///
    /// [`title`]: Self::title
    pub(crate) fn label(self) -> Option<&'static str> {
        match self {
            AwaitingAction::None => None,
            AwaitingAction::Permission => Some(vocab::AWAITING_PERMISSION),
            AwaitingAction::Question => Some(vocab::AWAITING_QUESTION),
            AwaitingAction::Both => Some(vocab::AWAITING_BOTH),
        }
    }
}

/// Progress/liveness signals for the card header (ADR-0014): which request
/// kinds pause the turn, how long the current phase has run, and the reasoning
/// text length. Bundled so they travel through the builder, the header
/// renderer, and the accumulator as one unit instead of three loose values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeaderProgress {
    /// The live request kind(s): the header shows the matching title instead
    /// of the phase label — the turn is paused, not stuck.
    pub awaiting: AwaitingAction,
    /// Seconds the current phase (thinking/reasoning/tool/streaming) has run.
    pub elapsed: Option<u64>,
    /// Reasoning text length, shown on the thinking header as real progress.
    pub reasoning_chars: usize,
}

/// A JSON 2.0 button (tag: `button`, sits directly in `body.elements`).
#[derive(Debug, Clone)]
pub struct CardActionButton {
    pub text: String,
    /// `primary` | `default` | `danger`.
    pub kind: &'static str,
    /// Callback payload delivered to cola on click.
    pub value: serde_json::Value,
}

/// The header titles while a request blocks the turn (ADR-0014). They live in
/// [`vocab`] beside the wait words they render, and are re-exported here so
/// every existing import path keeps resolving.
pub(crate) use vocab::{AWAITING_BOTH_TITLE, AWAITING_PERMISSION_TITLE, AWAITING_QUESTION_TITLE};

/// Wrap `text` in a fenced code block so long lines render without wrapping.
/// The fence is sized longer than any backtick run in the content, capped at
/// [`sanitize::FENCE_RUN_CAP`]; over-cap runs in the content are neutralized
/// in place so the fence can never be clamped into an empty block that leaves
/// the content as live Markdown.
pub(crate) fn fenced_code(text: &str, lang: Option<&str>) -> String {
    let body = neutralize_overcap_backtick_runs(text);
    let fence = "`".repeat(fenced_run(&body).max(MIN_FENCE_LEN));
    let head = match lang {
        Some(l) if !l.is_empty() => format!("{fence}{l}"),
        _ => fence.clone(),
    };
    format!("{head}\n{body}\n{fence}")
}

/// The longest backtick run fenced content may keep: one shorter than the
/// capped fence so it can never close the block.
const MAX_FENCED_CONTENT_TICKS: usize = sanitize::FENCE_RUN_CAP - 1;

/// Leave at most [`MAX_FENCED_CONTENT_TICKS`] backticks per run, replacing the
/// excess with apostrophes at the same byte length so an over-cap run stays
/// inside the fence and the size charge stays exact.
fn neutralize_overcap_backtick_runs(text: &str) -> Cow<'_, str> {
    if longest_backtick_run(text) <= MAX_FENCED_CONTENT_TICKS {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            if run < MAX_FENCED_CONTENT_TICKS {
                out.push('`');
            } else {
                out.push('\'');
            }
            run += 1;
        } else {
            run = 0;
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// The shortest fence [`fenced_code`] ever emits, in backticks.
const MIN_FENCE_LEN: usize = 3;

/// The longest run of consecutive backticks in `text` — the content fact both
/// the fence length and its size charge derive from.
fn longest_backtick_run(text: &str) -> usize {
    text.chars()
        .fold((0usize, 0usize), |(best, run), c| {
            if c == '`' {
                let run = run + 1;
                (best.max(run), run)
            } else {
                (best, 0)
            }
        })
        .0
}

/// The fence length [`fenced_code`] needs for `text`: one backtick longer than
/// the text's longest backtick run, capped at [`sanitize::FENCE_RUN_CAP`].
/// [`fenced_code`] neutralizes runs wider than the cap before sizing, so the
/// capped fence still encloses them; [`fenced_table`](sanitize::fenced_table)
/// relies on table rows never starting with backticks. The one place the rule
/// lives — the fence and the size charge that must cover it both read it.
fn fenced_run(text: &str) -> usize {
    (longest_backtick_run(text) + 1).min(sanitize::FENCE_RUN_CAP)
}

/// The bytes [`fenced_code`] adds around a body whose longest backtick run is
/// `longest_run`: the two fences and the two newlines that pad the body, NOT
/// the language token (it rides the header, covered by the per-element wrapper
/// constant like the minimum fence). Expressed on the run itself so a byte
/// budget can include the fence while a clip grows the run one character at a
/// time — [`fenced_block_overhead`] is the same rule over a finished text, so
/// the two cannot disagree.
pub(crate) fn fenced_block_bytes(longest_run: usize) -> usize {
    let fence = (longest_run + 1).clamp(MIN_FENCE_LEN, sanitize::FENCE_RUN_CAP);
    2 * fence + 2
}

/// The whole fence-and-newline cost [`fenced_code`] adds around `text`,
/// minimum fence included. A caller that must keep the body AND its fence
/// inside one byte budget reads this; [`fenced_overhead`] is the same quantity
/// minus the minimum fence, which the per-element wrapper constant already
/// covers.
pub(crate) fn fenced_block_overhead(text: &str) -> usize {
    fenced_block_bytes(longest_backtick_run(text))
}

/// The bytes the **rejection fallback**'s fence adds around `text`, beyond the
/// minimum fence every fenced element carries: [`fenced_code`] wraps the text in
/// two fences as long as its longest backtick run (plus one), so a chunk of 3,000
/// backticks gains ~6 KB of fence while ordinary prose gains nothing at all.
///
/// The minimum fence's own bytes are NOT part of this quantity: the per-element
/// wrapper constant the callers add on top already covers them. Pure, and
/// measured from the text alone — the same [`longest_backtick_run`] the render
/// sizes its fence with, so the charge cannot drift from what will be written.
pub(crate) fn fenced_overhead(text: &str) -> usize {
    fenced_block_overhead(text).saturating_sub(fenced_block_bytes(0))
}

/// The markers of the tool-call markup a hallucinating `title` model can emit
/// in place of a title (real example:
/// `<tool_call><function=bash><parameter=command>ls -la …`). Matched
/// ASCII-case-insensitively.
const TOOL_CALL_MARKERS: &[&str] = &[
    "<tool_call",
    "<tool_calls",
    "</tool_call",
    "</tool_calls",
    "<function",
    "</function",
    "<parameter",
    "</parameter",
];

/// The part of `title` before any tool-call markup. A title that is nothing
/// but markup becomes empty — the caller then shows the session ID, exactly
/// like the other meaningless defaults. ASCII-only case folding keeps the
/// marker offsets valid for slicing `title`.
fn cut_tool_call_markup(title: &str) -> &str {
    let folded = title.to_ascii_lowercase();
    TOOL_CALL_MARKERS
        .iter()
        .filter_map(|marker| folded.find(marker))
        .min()
        .map_or(title, |at| title[..at].trim_end())
}

/// A display label for a session title: strips raw Feishu mention tokens
/// (`@_user_N`) and drops meaningless default titles — the `/new`-generated
/// `sess-<uuid>` and the server's `New session - <iso>` / `Child session - <iso>`
/// placeholders (the caller then shows the session ID instead). Used for card
/// subtitles and notification cards.
///
/// A server title is untrusted display text: the title model can emit
/// tool-call markup instead of a title (see `cut_tool_call_markup`) and only
/// the server's own path applies a cap, so the label is cut at that markup and
/// its content capped at [`budget::CARD_TITLE`] (the truncation marker
/// rides on top) — a card subtitle stays a subtitle.
pub fn clean_session_label(name: &str) -> String {
    let cleaned = crate::feishu::message::strip_mention_tokens(name);
    let cleaned = cut_tool_call_markup(&cleaned);
    if (cleaned.starts_with("sess-") && cleaned.len() == 41)
        || cleaned.starts_with("New session - ")
        || cleaned.starts_with("Child session - ")
    {
        String::new()
    } else {
        clip::clip(cleaned).cut(budget::CARD_TITLE)
    }
}

/// `HH:MM` in the machine's local time for an epoch-millisecond instant — the
/// panel header suffix (#183) and the permission receipt's clock (ADR-0038
/// rule 4) read the same format. `None` for a value outside jiff's
/// representable range (never a real part key), so callers can skip the suffix.
pub(crate) fn fmt_local_time(epoch_ms: i64) -> Option<String> {
    format_local(epoch_ms, "%H:%M")
}

/// `MM-DD` in the machine's local time — the card header's date anchor
/// (#183), taken from the turn's SERVER time so it is stable across flushes
/// and can't disagree with the panels.
pub(crate) fn fmt_local_date(epoch_ms: i64) -> Option<String> {
    format_local(epoch_ms, "%m-%d")
}

fn format_local(epoch_ms: i64, fmt: &str) -> Option<String> {
    jiff::Timestamp::from_millisecond(epoch_ms).ok().map(|at| {
        at.to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime(fmt)
            .to_string()
    })
}

/// Build an epoch-millisecond instant from a local wall time, so tests can
/// assert `HH:MM` / `MM-DD` strings that hold in any machine timezone.
#[cfg(test)]
pub(crate) fn test_local_ms(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    jiff::civil::date(y as i16, m as i8, d as i8)
        .at(h as i8, min as i8, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .expect("unambiguous local time")
        .timestamp()
        .as_millisecond()
}

/// Byte length of the first `n` characters of `s` — what a render that clips
/// at `n` characters contributes to the card's serialized size. Card budgets
/// count UTF-8 bytes (Feishu rejects on bytes, not characters) while every
/// clip ([`clip::Clip::cut`]) counts characters, so this is the one conversion
/// between the two units a size estimate may use.
pub(crate) fn first_n_chars_bytes(s: &str, n: usize) -> usize {
    s.chars().take(n).map(|c| c.len_utf8()).sum()
}

/// A token count as the card shows it: `842`, `84k`, `1.2M` — one formatter for
/// every figure a card renders (the Turn Footer's context segment, a Compaction
/// row's own usage), so two places can never spell the same count differently.
pub(crate) fn format_tokens(n: i64) -> String {
    if n >= 10_000_000 {
        format!("{}M", n / 1_000_000)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod quote {

        use super::super::quote::quoted_view;

        /// The rendered view is read as prose in document order; a control's labels
        /// and the header (a state line) never leak into the quote.
        #[test]
        fn view_text_reads_the_body_and_skips_chrome() {
            let view = serde_json::json!({
                "schema": "2.0",
                "header": { "title": { "tag": "plain_text", "content": "✍️ responding" } },
                "body": { "elements": [
                    { "tag": "markdown", "content": "\n### 结论\n> 引用块" },
                    { "tag": "plain_text", "content": "第二段" },
                    { "tag": "button", "text": { "tag": "plain_text", "content": "允许" } },
                    { "tag": "form", "elements": [
                        { "tag": "input", "label": { "tag": "plain_text", "content": "备注" }, "name": "note" }
                    ] },
                    { "tag": "img", "img_key": "img_1" }
                ] }
            });
            assert_eq!(
                quoted_view(&view).text.as_deref(),
                Some("### 结论\n> 引用块\n第二段\n[图片]")
            );
        }

        /// A Card JSON 1.0 card has no `body`; its prose hides under `div.text`,
        /// which the same walk must still read.
        #[test]
        fn view_text_reads_a_one_point_oh_div() {
            let view = serde_json::json!({
                "config": {},
                "elements": [
                    { "tag": "div", "text": { "tag": "lark_md", "content": "旧卡正文" } },
                    { "tag": "action", "actions": [
                        { "tag": "button", "text": { "tag": "plain_text", "content": "忽略我" } }
                    ] }
                ]
            });
            assert_eq!(quoted_view(&view).text.as_deref(), Some("旧卡正文"));
        }

        /// Container elements (a `column_set`, a collapsed panel) keep their prose in
        /// the quote, in document order.
        #[test]
        fn view_text_walks_containers() {
            let view = serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "column_set", "columns": [
                        { "tag": "column", "elements": [ { "tag": "markdown", "content": "左栏" } ] },
                        { "tag": "column", "elements": [ { "tag": "markdown", "content": "右栏" } ] }
                    ] }
                ] }
            });
            assert_eq!(quoted_view(&view).text.as_deref(), Some("左栏\n右栏"));
        }

        /// A completed turn card keeps its reasoning and tool detail in folded
        /// panels; the quote is the answer beside them, not that chrome (found
        /// live: quoting a finished card injected the thinking text).
        #[test]
        fn view_text_skips_folded_reasoning_and_tool_panels() {
            let view = serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "collapsible_panel", "header": { "title": { "tag": "plain_text", "content": "🧠 思考过程" } },
                      "elements": [ { "tag": "markdown", "content": "The user asks whether it compiled." } ] },
                    { "tag": "markdown", "content": "最终答案" },
                    { "tag": "collapsible_panel", "header": { "title": { "tag": "plain_text", "content": "🛠 shell" } },
                      "elements": [ { "tag": "markdown", "content": "**输入** ls" } ] }
                ] }
            });
            assert_eq!(quoted_view(&view).text.as_deref(), Some("最终答案"));
        }

        /// A card whose only content is folded (a compaction row, a viewer)
        /// still quotes it rather than degrading to the placeholder.
        #[test]
        fn view_text_reads_a_panel_when_it_is_all_there_is() {
            let view = serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "collapsible_panel", "elements": [
                        { "tag": "plain_text", "content": "折叠内" }
                    ] }
                ] }
            });
            assert_eq!(quoted_view(&view).text.as_deref(), Some("折叠内"));
        }

        /// A Card JSON 1.0 `fields` row carries its prose under each field's `text`.
        #[test]
        fn view_text_reads_a_one_point_oh_fields_row() {
            let view = serde_json::json!({
                "elements": [
                    { "tag": "div", "fields": [
                        { "is_short": true, "text": { "tag": "lark_md", "content": "**负责人**" } },
                        { "is_short": true, "text": { "tag": "lark_md", "content": "张三" } }
                    ] }
                ]
            });
            assert_eq!(quoted_view(&view).text.as_deref(), Some("**负责人**\n张三"));
        }

        #[test]
        fn view_text_is_none_when_there_is_no_prose() {
            assert_eq!(
                quoted_view(&serde_json::json!({
                    "schema": "2.0",
                    "header": { "title": { "tag": "plain_text", "content": "✍️ responding" } },
                    "body": { "elements": [] }
                }))
                .text,
                None
            );
        }

        /// A schema-2.0 view without a `body` is not a card body: walking the
        /// envelope would read the header, which a quote never includes.
        #[test]
        fn a_two_point_oh_view_without_a_body_reads_nothing() {
            let view = serde_json::json!({
                "schema": "2.0",
                "header": { "title": { "tag": "plain_text", "content": "标题不是正文" } }
            });
            assert_eq!(quoted_view(&view).text, None);
            assert!(quoted_view(&view).image_keys.is_empty());
        }

        /// An image element names both the marker and the key a quote downloads; a
        /// control that selects an image contributes neither.
        #[test]
        fn view_image_keys_are_the_body_images() {
            let view = serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "column_set", "columns": [
                        { "tag": "column", "elements": [
                            { "tag": "img", "img_key": "img_a" },
                            { "tag": "img", "img_key": "img_b" }
                        ] }
                    ] },
                    { "tag": "select_img", "img_key": "img_control" }
                ] }
            });
            assert_eq!(quoted_view(&view).image_keys, vec!["img_a", "img_b"]);
            assert_eq!(quoted_view(&view).text.as_deref(), Some("[图片]\n[图片]"));
        }
    }

    mod restart {
        use super::super::restart::{
            RESTART_ACTION, RESTART_CANCEL_OP, RESTART_CONFIRM_OP, build_cancelled_card, build_confirm_card,
            build_progress_card, build_result_card, runtime_noun,
        };
        use crate::config::{ClientKind, ThreadKey};

        fn key() -> ThreadKey {
            ThreadKey::new("oc_1".into(), "omt_1".into())
        }

        #[test]
        fn the_confirmation_carries_the_counts_the_blind_spot_and_two_buttons() {
            let card = build_confirm_card(ClientKind::Opencode, "将中断 2 个正在进行的回合。", &key());
            let text = card.to_string();
            assert!(text.contains("将中断 2 个正在进行的回合。"), "{text}");
            assert!(text.contains("cola 看不到它们"), "{text}");
            assert!(text.contains("发起时的状态"), "{text}");
            assert!(
                text.contains(RESTART_CONFIRM_OP) && text.contains(RESTART_CANCEL_OP),
                "{text}"
            );
            assert!(text.contains("重启") && text.contains("取消"), "{text}");
            // A confirmation is not a form: no input, no form element.
            assert!(!text.contains("\"form\""), "{text}");
            assert!(!text.contains("\"input\""), "{text}");
        }

        #[test]
        fn the_click_surfaces_are_buttonless() {
            for card in [
                build_progress_card(ClientKind::Codex, "已无进行中的回合，正在重启…"),
                build_cancelled_card(ClientKind::Codex),
                build_result_card(ClientKind::Codex, "Codex app-server daemon 由 Codex 自己管理"),
            ] {
                let text = card.to_string();
                assert!(!text.contains("\"tag\":\"button\""), "{text}");
                assert!(!text.contains(RESTART_ACTION), "{text}");
            }
        }

        #[test]
        fn the_runtime_noun_is_per_client() {
            assert_eq!(runtime_noun(ClientKind::Opencode), "OpenCode 服务器");
            assert_eq!(runtime_noun(ClientKind::Codex), "Codex app-server daemon");
            assert_eq!(runtime_noun(ClientKind::Acp), "ACP Agent 进程");
        }
    }

    mod client_selector_acp {
        use crate::config::{ClientKind, ThreadKey};
        use crate::feishu::card::client_switch::build_selector_cards;

        #[test]
        fn the_selector_lists_an_acp_client_kind() {
            let key = ThreadKey::new("oc_1".into(), "omt_1".into());
            let cards = build_selector_cards(
                &[
                    ("default".to_string(), ClientKind::Opencode),
                    ("ada".to_string(), ClientKind::Acp),
                ],
                "default",
                ClientKind::Opencode,
                &key,
            )
            .expect("selector cards");
            let text = cards[0].to_string();
            assert!(text.contains("ada`（acp）"), "{text}");
            assert!(
                text.contains("切换到 `ada`（acp）"),
                "button labels carry the target: {text}"
            );
        }
    }

    mod element_schema {
        use super::super::element::{CardElement, ElementTag, is, is_running_panel, tag};

        use serde_json::{Value, json};

        /// Every constructor writes the exact 2.0 shape — the wire contract a
        /// refactor must not move. Strings are the serialized form so key order
        /// (`serde_json`'s sorted map) and an accidental extra key both fail.
        #[test]
        fn the_constructors_write_the_exact_wire_shapes() {
            assert_eq!(
                CardElement::markdown("正文").into_value().to_string(),
                r#"{"content":"正文","tag":"markdown"}"#
            );
            assert_eq!(
                CardElement::plain_text("标题").into_value().to_string(),
                r#"{"content":"标题","tag":"plain_text"}"#
            );
            assert_eq!(CardElement::hr().into_value().to_string(), r#"{"tag":"hr"}"#);
            assert_eq!(
                CardElement::button("重试", "primary", json!({ "op": "retry" }))
                    .into_value()
                    .to_string(),
                r#"{"tag":"button","text":{"content":"重试","tag":"plain_text"},"type":"primary","value":{"op":"retry"}}"#
            );
        }

        /// A panel is folded, carries the shared fold icon, and gains its
        /// `element_id` only when one is named.
        #[test]
        fn the_panel_shape_is_folded_and_keeps_its_optional_id() {
            let element = CardElement::markdown("正文").into_value();
            let panel = CardElement::panel("⏳ bash", vec![element], Some("tool_call_1")).into_value();
            assert_eq!(
                panel.to_string(),
                r#"{"element_id":"tool_call_1","elements":[{"content":"正文","tag":"markdown"}],"expanded":false,"header":{"icon":{"tag":"standard_icon","token":"down-small-ccm_outlined"},"icon_position":"right","title":{"content":"⏳ bash","tag":"plain_text"}},"tag":"collapsible_panel"}"#
            );
            assert_eq!(element_tag(&panel, "element_id"), Some("tool_call_1"));

            let anonymous = CardElement::panel("标题", Vec::new(), None).into_value();
            assert_eq!(anonymous.get("element_id"), None, "{anonymous}");
        }

        /// The tag table is total in both directions and refuses a non-element.
        #[test]
        fn the_tag_table_round_trips_and_refuses_unknown_tags() {
            for tag in [
                ElementTag::Markdown,
                ElementTag::PlainText,
                ElementTag::Button,
                ElementTag::Panel,
                ElementTag::ColumnSet,
                ElementTag::Input,
                ElementTag::Form,
                ElementTag::Hr,
                ElementTag::Action,
                ElementTag::Image,
            ] {
                assert_eq!(ElementTag::from_wire(tag.wire()), Some(tag));
            }
            assert_eq!(ElementTag::from_wire("div"), None);
            assert_eq!(ElementTag::from_wire("md"), None, "a post node is not an element");
        }

        /// A named element is identified by its tag and nothing else; a value with
        /// no tag (or a tag outside the schema) is no element.
        #[test]
        fn only_a_known_tag_names_an_element() {
            assert!(is(
                &json!({ "tag": "markdown", "content": "一" }),
                ElementTag::Markdown
            ));
            assert!(!is(
                &json!({ "tag": "markdown", "content": "一" }),
                ElementTag::Panel
            ));
            assert_eq!(
                tag(&json!({ "tag": "collapsible_panel", "elements": [] })),
                Some(ElementTag::Panel)
            );
            assert_eq!(tag(&json!({ "no": "tag" })), None);
            assert_eq!(tag(&json!("plain string")), None);
        }

        /// A running panel is the fold whose plain-text title opens with the running
        /// glyph; the ledger shares the glyph but is matched before this is asked,
        /// and a completed panel's title opens with its ending icon.
        #[test]
        fn only_a_running_panels_title_counts_as_running() {
            let panel = |title: &str| json!({ "tag": "collapsible_panel", "header": { "title": { "tag": "plain_text", "content": title } } });
            assert!(is_running_panel(&panel("⏳ bash")));
            assert!(!is_running_panel(&panel("✅ bash")));
            assert!(!is_running_panel(&json!({ "tag": "markdown", "content": "⏳" })));
            assert!(!is_running_panel(&json!({ "tag": "collapsible_panel" })));
            assert!(!is_running_panel(&json!({
                "tag": "collapsible_panel",
                "header": { "title": { "tag": "markdown", "content": "⏳ bash" } },
            })));
        }

        fn element_tag<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
            value.get(key).and_then(Value::as_str)
        }
    }

    mod surface_budgets {
        use super::super::budget::*;

        /// The numbers are the ones the card has always used, and a shrink never
        /// underflows.
        #[test]
        fn the_surface_budgets_keep_their_measured_values() {
            assert_eq!(CARD_ELEMENT.max, 3_000);
            assert_eq!(TIMELINE_ENTRY.max, 6_000);
            assert_eq!(TOOL_PANEL.max, 3_000);
            assert_eq!(TOOL_PANEL_FENCED.max, 3_000);
            assert_eq!(DIFF_FENCED.max, 12_000);
            assert_eq!(TOOL_INPUT.max, 400);
            assert_eq!(REASONING_ELEMENT.max, 800);
            assert_eq!(CARD_TITLE.max, 100);
            assert_eq!(CARD_ELEMENT.less(10).max, 2_990);
            assert_eq!(CARD_ELEMENT.less(usize::MAX).max, 0);
            assert_eq!(
                TOOL_PANEL_FENCED.under_prefix("**目录**").max,
                3_000 - "**目录**".len() - 1
            );
        }

        /// The rule travels with the surface: a narrative budget keeps its marker
        /// and construct-aware split, a fenced one counts escaped bytes, a bare one
        /// drops the marker, and a plain one is fence-blind.
        #[test]
        fn the_rules_travel_with_the_budget() {
            assert_eq!(CARD_ELEMENT.cut, CutRule::Marked);
            assert_eq!(CARD_ELEMENT.split, SplitRule::Markdown);
            assert_eq!(TOOL_PANEL.bare().cut, CutRule::Bare);
            assert_eq!(TOOL_PANEL_FENCED.cut, CutRule::FencedBytes);
            assert_eq!(TOOL_PANEL_FENCED_TAIL.cut, CutRule::FencedBytesTail);
            // A fenced budget is already bare; `bare()` must keep its byte
            // unit rather than turn it into a character take (#1375).
            assert_eq!(TOOL_PANEL_FENCED.bare(), TOOL_PANEL_FENCED);
            assert_eq!(TOOL_PANEL_FENCED_TAIL.bare(), TOOL_PANEL_FENCED_TAIL);
            assert_eq!(PLAIN_ELEMENT.split, SplitRule::Plain);
        }
    }

    mod clip_entry_point {
        use super::super::budget;
        use super::super::clip::clip;

        /// The marked cut appends the shared `…` only when it cuts; the bare cut
        /// drops the marker and keeps the same head (#788).
        #[test]
        fn a_marked_cut_keeps_the_marker_and_a_bare_cut_drops_it() {
            let budget = budget::CARD_ELEMENT.less(2_997);
            assert_eq!(clip("abcdef").cut(budget), "abc…");
            assert_eq!(
                clip("abc").cut(budget),
                "abc",
                "a body inside the budget is whole"
            );
            assert_eq!(clip("abcdef").cut(budget.bare()), "abc");
            assert!(clip("abcdef").exceeds(budget));
            assert!(!clip("abc").exceeds(budget));
        }

        /// A character clip counts characters, not bytes: CJK content clips at the
        /// same visual length as ASCII.
        #[test]
        fn a_character_cut_counts_characters_not_bytes() {
            let budget = budget::CARD_ELEMENT.less(2_998);
            assert_eq!(clip("中文字").cut(budget), "中文…");
        }

        /// The plain split keeps the full content and cuts only on the count; the
        /// markdown split keeps each chunk self-contained, closing and re-opening a
        /// fence that crosses the budget (#1096).
        #[test]
        fn the_plain_split_is_fence_blind_and_the_markdown_split_is_not() {
            assert_eq!(
                clip("abcdef").split(budget::SurfaceBudget::plain(2)),
                ["ab", "cd", "ef"]
            );
            assert!(clip("").split(budget::SurfaceBudget::plain(2)).is_empty());

            let fenced = "```\nlet x = 1;\nlet y = 2;\n```";
            let chunks = clip(fenced).split(budget::SurfaceBudget::chars(20));
            assert!(chunks.len() > 1, "the fixture must cross the budget: {chunks:?}");
            for chunk in &chunks {
                assert!(chunk.starts_with("```"), "a chunk re-opens the fence: {chunk:?}");
                assert!(chunk.ends_with("```"), "a chunk closes the fence: {chunk:?}");
            }
        }

        /// A zero or one-character plain budget still terminates and yields the
        /// whole text: the split clamps like the markdown walker, so a shrunk
        /// surface budget (`…less(n)`) can never spin.
        #[test]
        fn a_degenerate_plain_budget_still_terminates() {
            assert_eq!(
                clip("abc").split(budget::SurfaceBudget::plain(0)),
                ["a", "b", "c"]
            );
            assert_eq!(
                clip("abc").split(budget::SurfaceBudget::plain(1)),
                ["a", "b", "c"]
            );
        }

        /// The fenced cut charges the fence and the language token against its
        /// escaped-byte budget: a body whose text fits can still clip once the
        /// block around it is counted, and the tail rule keeps the newest bytes.
        #[test]
        fn a_fenced_cut_charges_the_fence_and_the_language() {
            let budget = budget::SurfaceBudget::fenced(15);
            // 8 bytes of minimum fence + 7 body characters.
            assert_eq!(clip("abcdefghij").cut(budget), "abcdefg");
            assert_eq!(
                clip("abcdefghij").cut(budget::SurfaceBudget::fenced_tail(15)),
                "defghij"
            );
            // The `rust` token costs four more bytes: 8 fence + 4 lang + 3 body.
            assert_eq!(
                clip("abcdefghij").cut_fenced(Some("rust"), budget::SurfaceBudget::fenced(15)),
                "abc"
            );
        }
    }

    /// The fence charge is exactly the fence the render writes: `fenced_overhead`
    /// plus the minimum fence (which the per-element wrapper constant covers)
    /// equals the bytes `fenced_code` adds around the text — and it is zero for
    /// text whose longest backtick run the minimum fence already contains, so
    /// ordinary prose is charged nothing extra.
    #[test]
    fn the_fence_charge_is_the_fence_the_render_writes() {
        /// The minimum fence's own bytes: two fences of [`MIN_FENCE_LEN`] plus
        /// their line breaks — the part the wrapper constant covers.
        const MIN_FENCE_BYTES: usize = 2 * MIN_FENCE_LEN + 2;
        for (label, text) in [
            ("prose", "a plain summary。".to_string()),
            ("a quoted command", "run `cargo test`".to_string()),
            ("a two-tick run", "``".to_string()),
            ("a three-tick run", "```".to_string()),
            ("a long run", "`".repeat(3_000)),
            ("a long run inside prose", format!("a{}b", "`".repeat(50))),
            (
                "markup and backticks",
                format!("{}`{}", "<".repeat(10), "`".repeat(9)),
            ),
        ] {
            assert_eq!(
                fenced_overhead(&text) + MIN_FENCE_BYTES,
                fenced_code(&text, None).len() - text.len(),
                "{label}: the charge plus the minimum fence must be what the render adds"
            );
            if !text.contains("```") && !text.contains("``") {
                assert_eq!(fenced_overhead(&text), 0, "{label}: no extra fence to charge");
            }
        }
    }

    #[test]
    fn format_tokens_is_compact() {
        assert_eq!(format_tokens(842), "842");
        assert_eq!(format_tokens(84_200), "84k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(1_200_000), "1.2M");
        assert_eq!(format_tokens(20_000_000), "20M");
    }

    /// The one set of states whose header must beat the awaiting override
    /// (ADR-0014/#386, ADR-0059): a terminal card's wait is over and a Waiting
    /// card yields for its Background Tasks. Pinned here so a new state cannot
    /// quietly change the header probe.
    #[test]
    fn only_ended_states_override_the_awaiting_title() {
        for state in [
            CardState::Loading,
            CardState::Reasoning,
            CardState::Streaming,
            CardState::Continued,
            CardState::Resuming,
        ] {
            assert!(
                !state.overrides_awaiting(),
                "a live card still waits for the operator: {state:?}"
            );
        }
        for state in [
            CardState::Done,
            CardState::Error,
            CardState::Interrupted,
            CardState::LostContact,
            CardState::FollowedUp,
            CardState::Stopped,
            CardState::Waiting,
            CardState::Unreceived,
            CardState::Superseded,
            CardState::SwitchedAway,
            CardState::TakenOver,
            CardState::Idle,
        ] {
            assert!(state.overrides_awaiting(), "{state:?} has its own ending to show");
        }
    }

    /// The reap's INFO line reads its ending word from the state itself
    /// (ADR-0063): each ending the reap stamps has its own word, so the log
    /// vocabulary cannot drift from the card vocabulary.
    #[test]
    fn reap_words_name_each_ending_and_the_restart_stamp() {
        assert_eq!(CardState::Done.reap_word(), "settled done");
        assert_eq!(CardState::Error.reap_word(), "settled error");
        assert_eq!(CardState::Waiting.reap_word(), "settled waiting");
        assert_eq!(CardState::Unreceived.reap_word(), "ended unreceived");
        assert_eq!(
            CardState::TakenOver.reap_word(),
            "collected the orphaned card",
            "the takeover collect has its own word too"
        );
        assert_eq!(
            CardState::Restarted.reap_word(),
            "stamped the restarted orphan",
            "the restart stamp has its own word too"
        );
        assert_eq!(
            CardState::Streaming.reap_word(),
            "settled",
            "a state the reap never stamps keeps the bare word"
        );
    }

    /// The settle card's move line (#439) names the new directory alone — no
    /// chat content can ride a directory formatter.
    #[test]
    fn the_move_line_names_the_directory_alone() {
        assert_eq!(
            move_line("/work/.worktrees/zh-user-guide"),
            "**会话已迁移**: `/work/.worktrees/zh-user-guide`"
        );
    }

    /// The TakenOver collect (ADR-0063) is terminal — the successor owns the
    /// chain, so the orphan stops updating — and never render-owned: Session
    /// Sync must not treat it as a live renderer's card.
    #[test]
    fn the_taken_over_collect_is_terminal_and_not_render_owned() {
        assert!(CardState::TakenOver.is_terminal());
        assert!(!CardState::TakenOver.is_render_owned());
        assert!(!CardState::TakenOver.offers_recovery());
    }

    /// The restart stamp (#443) is not terminal — the still-live orphan's
    /// record stays, still owed a real ending — and not render-owned: no
    /// renderer survived the restart that orphaned the card, so Session Sync
    /// must not read the stamped card as a live renderer's chain. It owns no
    /// recovery action: the stamp's card keeps its body but loses its
    /// controls (a whole-card read cannot preserve a control's value).
    #[test]
    fn the_restart_stamp_is_not_terminal_and_not_render_owned() {
        assert!(!CardState::Restarted.is_terminal());
        assert!(!CardState::Restarted.is_render_owned());
        assert!(!CardState::Restarted.offers_recovery());
    }

    /// The Unreceived ending (ADR-0062) is terminal — the card stops updating
    /// and its 重新发起 action is the only way forward (#437) — and never
    /// render-owned, so the prompt router and the Wake step see no live chain
    /// over a message nobody will answer.
    #[test]
    fn the_unreceived_ending_is_terminal_and_not_render_owned() {
        assert!(CardState::Unreceived.is_terminal());
        assert!(!CardState::Unreceived.is_render_owned());
        assert!(CardState::Unreceived.overrides_awaiting());
    }

    /// The Interrupted ending (ADR-0120) is terminal, grey and silent, and it
    /// offers the Continue action: the state an `aborted` step stamps. It is
    /// distinct from the two endings it sits between — `Stopped` (the
    /// operator's deliberate stop) and `Error` (a genuine failure) mean different
    /// things and own different actions.
    #[test]
    fn the_interrupted_ending_is_terminal_silent_and_continuable() {
        assert!(CardState::Interrupted.is_terminal());
        assert!(!CardState::Interrupted.is_render_owned());
        assert!(CardState::Interrupted.overrides_awaiting());
        assert!(!CardState::Interrupted.shows_phase_timer());
        assert!(CardState::Interrupted.offers_recovery());
        assert!(CardState::Interrupted.offers_continue());
        assert_eq!(CardState::Interrupted.reap_word(), "settled interrupted");

        // Continue is Error's and Interrupted's alone: 重新发起 is not Continue,
        // and a deliberate stop stays actionless.
        assert!(CardState::Error.offers_continue());
        for state in [CardState::Unreceived, CardState::Stopped, CardState::Done] {
            assert!(
                !state.offers_continue(),
                "{state:?} must not accept a Continue claim"
            );
        }
    }

    /// The six endings whose step is over are the tool-panel `step_ended`
    /// states; a live permission/question is governed by `live_request_ids`
    /// instead (ADR-0144). This is deliberately not `is_terminal()`: the
    /// collected/orphan terminals never host a panel at all.
    #[test]
    fn the_ended_steps_are_the_six_step_over_states() {
        for state in [
            CardState::Error,
            CardState::Interrupted,
            CardState::Stopped,
            CardState::Done,
            CardState::FollowedUp,
            CardState::Unreceived,
        ] {
            assert!(state.step_ended(), "{state:?} ended its step");
        }
        for state in [
            CardState::LostContact,
            CardState::Loading,
            CardState::Reasoning,
            CardState::Streaming,
            CardState::Resuming,
            CardState::Waiting,
            CardState::Continued,
        ] {
            assert!(!state.step_ended(), "{state:?} is not a step-over ending");
        }
    }

    /// The Lost contact ending (ADR-0120, #1242) is cola's own failure to
    /// observe the run, not the Turn's: terminal, grey, no phase timer, silent,
    /// and it offers Continue so a run that turns out to still be alive is
    /// re-attached. It is neither `Error` (a genuine agent/provider failure) nor
    /// `Interrupted` (an aborted step): the run may be perfectly healthy, cola
    /// just stopped hearing from it.
    #[test]
    fn the_lost_contact_ending_is_terminal_silent_and_continuable() {
        assert!(CardState::LostContact.is_terminal());
        assert!(!CardState::LostContact.is_render_owned());
        assert!(CardState::LostContact.overrides_awaiting());
        assert!(!CardState::LostContact.shows_phase_timer());
        assert!(CardState::LostContact.offers_recovery());
        assert!(CardState::LostContact.offers_continue());
        assert_eq!(CardState::LostContact.reap_word(), "lost contact");
        assert_ne!(
            CardState::LostContact,
            CardState::Error,
            "a Turn failure and cola's blindness are different endings"
        );
        assert_ne!(CardState::LostContact, CardState::Interrupted);
    }

    /// The collected waiting states (ADR-0059) are terminal — the card stops
    /// updating — and never render-owned: a later Wake continues a collected
    /// chain, so Session Sync reading `is_render_owned` must not treat the
    /// collected card as a live renderer's card.
    #[test]
    fn collected_waiting_states_are_terminal_and_not_render_owned() {
        for state in [CardState::Superseded, CardState::SwitchedAway] {
            assert!(state.is_terminal(), "{state:?} collected a finished wait");
            assert!(
                !state.is_render_owned(),
                "{state:?} must not block a Wake continuation"
            );
        }
    }

    /// The idle state (ADR-0100) is the Session Card's read: terminal — no
    /// renderer owns it, so `CardSession::is_running` is false and every
    /// live-card gate refuses it — and it carries no Turn furniture: the header
    /// shows no phase timer and the builder renders no Turn Footer. It owns no
    /// recovery action and beats the awaiting title (its wait is over).
    #[test]
    fn the_idle_state_is_terminal_and_carries_no_turn_furniture() {
        assert!(CardState::Idle.is_terminal());
        assert!(!CardState::Idle.is_render_owned());
        assert!(!CardState::Idle.offers_recovery());
        assert!(CardState::Idle.overrides_awaiting());
        assert!(!CardState::Idle.shows_phase_timer());
        assert!(!CardState::Idle.carries_turn_footer());
    }

    /// The resuming state (ADR-0066) is LIVE: an in-place resumed run holds the
    /// chain — render-owned, so a mid-resume user message is a Supplement
    /// (ADR-0043) and the Wake step never double-renders — and it is not
    /// terminal: the resumed run ends ✅/❌/⏹ or yields back to Waiting while
    /// tasks remain live. It owns no recovery action (the ending that needs one
    /// is the resumed run's own Error) and never overrides the awaiting title:
    /// a pending permission/question pauses the resumed run for the operator,
    /// exactly as it pauses any other live card.
    #[test]
    fn the_resuming_state_is_live_render_owned_and_actionless() {
        assert!(!CardState::Resuming.is_terminal());
        assert!(CardState::Resuming.is_render_owned());
        assert!(!CardState::Resuming.offers_recovery());
        assert!(!CardState::Resuming.overrides_awaiting());
    }

    /// The liveness line's wait label (ADR-0054) must always be the header
    /// title minus its icon — one vocabulary, two render sites.
    #[test]
    fn awaiting_labels_are_the_header_titles_without_the_icon() {
        for action in [
            AwaitingAction::Permission,
            AwaitingAction::Question,
            AwaitingAction::Both,
        ] {
            assert_eq!(
                action.title().unwrap(),
                format!("⏳ {}", action.label().unwrap()),
                "the wait vocabulary drifted for {action:?}"
            );
        }
        assert_eq!(AwaitingAction::None.label(), None);
    }

    /// #183: both panel headers and the card header date read the same local
    /// clock through these helpers. The expected strings are built from a local
    /// wall time, so they hold on any test-machine timezone.
    #[test]
    fn local_time_helpers_format_the_machine_zone() {
        let at = test_local_ms(2026, 9, 16, 14, 3);
        assert_eq!(fmt_local_time(at).as_deref(), Some("14:03"));
        assert_eq!(fmt_local_date(at).as_deref(), Some("09-16"));
        // Unrepresentable epochs (never a real server key) format to nothing
        // instead of panicking.
        assert_eq!(fmt_local_time(i64::MAX), None);
        assert_eq!(fmt_local_date(i64::MIN), None);
    }

    #[test]
    fn clean_session_label_handles_uuid_and_mentions() {
        // `/new`-generated `sess-<uuid>` names are meaningless → empty label, so
        // the caller shows the session ID instead (never "新会话").
        assert_eq!(
            clean_session_label("sess-7a025fa5-74a1-44e0-b5c5-80b9a21f71bc"),
            ""
        );
        assert_eq!(clean_session_label("@_user_1 你好"), "你好");
        assert_eq!(clean_session_label("frontend-refactor"), "frontend-refactor");
        // A notification card shows the cleaned label, not the raw name.
        let card = notify::build_external_message_card("sess-7a025fa5-74a1-44e0-b5c5-80b9a21f71bc", "hi");
        let text = card.to_string();
        assert!(!text.contains("sess-"), "raw sess-uuid must not leak: {}", text);
    }

    /// The server's `title` model can emit a tool call instead of a title; the
    /// card must show the human prefix, never the markup. A title that is
    /// nothing but markup degrades to the empty label (the caller falls back
    /// to the session ID).
    #[test]
    fn clean_session_label_strips_hallucinated_tool_call_markup() {
        assert_eq!(
            clean_session_label("我来测试 patch 效果。<tool_call><function=bash><parameter=command>ls -la"),
            "我来测试 patch 效果。"
        );
        assert_eq!(clean_session_label("<tool_call><function=bash>ls"), "");
        assert_eq!(
            clean_session_label("Tail </TOOL_CALL> markup"),
            "Tail",
            "marker matching is case-insensitive"
        );
        // A legit title carrying angle brackets is not markup and stays intact.
        assert_eq!(
            clean_session_label("Fix <Component> props"),
            "Fix <Component> props"
        );
    }

    /// AR-0120's Continue prompt is ONE fixed synthetic string: resume where
    /// the run stopped, do not repeat finished steps, re-raise an unanswered
    /// question/authorization. Pinned verbatim so a copy edit is deliberate.
    #[test]
    fn the_continue_prompt_is_pinned_verbatim() {
        assert_eq!(
            CONTINUE_PROMPT,
            "请从中断处继续：不要重复已经完成的步骤；如果有提问或授权请求一直没等到回答，请重新发起。"
        );
        assert!(CONTINUE_PROMPT.contains("继续"));
        assert!(CONTINUE_PROMPT.contains("不要重复已经完成的步骤"));
        assert!(CONTINUE_PROMPT.contains("重新发起"));
    }

    /// A server title's content is capped at the same character budget the
    /// server's own title agent uses (the `…` marker rides on top), so an
    /// over-long title — or one from a server that does not cap — cannot become
    /// a card-length paragraph; CJK is cut by character, not by byte.
    #[test]
    fn clean_session_label_caps_the_display_length() {
        let long = "修".repeat(budget::CARD_TITLE.max + 40);
        let label = clean_session_label(&long);
        assert_eq!(label.chars().count(), budget::CARD_TITLE.max + 1);
        assert!(label.ends_with('…'), "clipped label is marked: {label}");
        let at_cap = "短".repeat(budget::CARD_TITLE.max);
        assert_eq!(clean_session_label(&at_cap), at_cap, "at the cap stays verbatim");
    }
}
