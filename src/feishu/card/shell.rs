use serde_json::json;

use super::compaction::compaction_elements;
use super::element::CardElement;
use super::ledger::{
    TASK_LEDGER_ELEMENT_ID, TaskCompletionEntry, TaskLedgerRow, task_entry_body, task_entry_title,
    task_ledger_text, task_ledger_title,
};
use super::sanitize::CardMarkdown;
use super::skill::LoadedSkillFold;
use super::tool_render::{
    TodoPanel, ToolPanel, file_image_elements, todo_panel_element, tool_display_name, tool_panel_element,
};
use super::vocab::{self, phase_token};
use super::{CardActionButton, CardState, HeaderProgress, budget, clip, fenced_code, fmt_local_time};
use crate::backend::{Compaction, Phase};

/// Format a duration in seconds for the header's live timer (ADR-0014):
/// `42s`, `1m23s`, `2h5m`, `3d4h`. Whole seconds, so a header signature built
/// from it changes at most once per second — the natural flush throttle.
pub(crate) fn fmt_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// A compact reasoning-length label for the thinking header: `832字`, `2.1k字`.
fn format_chars(n: usize) -> String {
    if n >= 1000 {
        format!("{:.1}k字", n as f64 / 1000.0)
    } else {
        format!("{n}字")
    }
}

/// The header's rendering of the Turn's current running tool or Todo Panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunningToolView {
    icon: &'static str,
    label: String,
}

impl RunningToolView {
    pub(crate) fn new(icon: &'static str, label: impl Into<String>) -> Self {
        Self {
            icon,
            label: label.into(),
        }
    }

    fn from_tool(tool: &ToolPanel) -> Self {
        Self::new(tool.status_icon(), tool_display_name(tool))
    }
}

/// Builds Feishu interactive card JSON (v2 schema with collapsible panels).
/// Body elements are appended in the order the builder methods are called, so
/// text and tool panels can be interleaved chronologically.
pub struct CardBuilder {
    state: CardState,
    /// Tool panels in call order (also drives the header's running-tool hint).
    tools: Vec<ToolPanel>,
    /// The Turn's globally running tool, used for the header when this card's
    /// slice carries none of its own (a split continuation's slice may not
    /// include the panel the Turn is still executing — the header describes
    /// the Turn's state, not just this card's contents). `None` keeps the
    /// slice-local selection.
    header_running_tool: Option<RunningToolView>,
    /// Body elements, in call order.
    body: Vec<serde_json::Value>,
    footer: Option<String>,
    subtitle: Option<String>,
    /// The card's date anchor (`MM-DD`, from the turn's server time), joined
    /// to the subtitle so a card spanning midnight stays readable (#183).
    date: Option<String>,
    /// JSON 2.0 recovery buttons (the Error card's Continue, the Unreceived
    /// card's 重新发起): rendered only in those states.
    recovery_buttons: Vec<CardActionButton>,
    /// Progress/liveness inputs for the header (ADR-0014): the waiting flag,
    /// the phase timer, and the reasoning length. When absent (all defaults)
    /// the header renders the plain phase label — non-streaming builders
    /// (permission/switch cards) stay unchanged.
    progress: HeaderProgress,
    /// This card's markdown hygiene: Feishu-hostile model text is neutralized
    /// and the card's table budget tracked (see [`CardMarkdown`]).
    markdown: CardMarkdown,
}

/// Assemble a JSON 2.0 card from a ready-made header and body elements: the
/// one place the schema-2.0 skeleton is written. Callers that only need a
/// plain-text title plus a color template use [`card_shell`]; the streaming
/// [`CardBuilder`] passes its own header so it can add a subtitle.
fn card_with_header(header: serde_json::Value, elements: Vec<serde_json::Value>) -> serde_json::Value {
    json!({
        "schema": "2.0",
        "config": { "wide_screen_mode": true },
        "header": header,
        "body": { "elements": elements }
    })
}

/// Assemble a JSON 2.0 card whose header is a plain-text title and a color
/// template. Every non-streaming card goes through this shell, so schema churn
/// happens in exactly one place.
pub(crate) fn card_shell(title: &str, template: &str, elements: Vec<serde_json::Value>) -> serde_json::Value {
    card_with_header(
        json!({
            "title": CardElement::plain_text(title).into_value(),
            "template": template
        }),
        elements,
    )
}

/// Markdown element contents `CardBuilder::with_text` pushes for `text`, shared
/// with the split estimates that mirror the builder's output.
pub(crate) fn markdown_text_chunks(markdown: &mut CardMarkdown, text: &str) -> Vec<String> {
    if markdown.is_fenced() {
        // Fallback mode: fence each chunk separately, so no element holds an
        // unclosed fence.
        clip::clip(text)
            .split(budget::PLAIN_ELEMENT)
            .into_iter()
            .map(|chunk| fenced_code(&chunk, None))
            .collect()
    } else {
        let text = markdown.clean(text);
        clip::clip(&text).split(budget::CARD_ELEMENT)
    }
}

impl CardBuilder {
    pub fn new() -> Self {
        Self {
            state: CardState::Loading,
            tools: Vec::new(),
            header_running_tool: None,
            body: Vec::new(),
            footer: None,
            subtitle: None,
            date: None,
            recovery_buttons: Vec::new(),
            progress: HeaderProgress::default(),
            markdown: CardMarkdown::new(),
        }
    }

    /// Progress/liveness inputs for the header (ADR-0014): a waiting flag for
    /// pending permission/question interactions, the phase timer, and the
    /// reasoning length. When absent the header renders the plain phase label —
    /// builders that don't set progress (e.g. permission/switch cards) stay
    /// unchanged.
    pub fn with_progress(mut self, progress: HeaderProgress) -> Self {
        self.progress = progress;
        self
    }

    /// The session/thread name, shown as the card's subtitle so the header can
    /// stay focused on state. The card is a reply to the user's message, so the
    /// question itself is already visible in the reply context — no need to echo
    /// it again. Empty subtitles are omitted.
    pub fn with_subtitle(mut self, subtitle: &str) -> Self {
        if !subtitle.is_empty() {
            self.subtitle = Some(subtitle.to_string());
        }
        self
    }

    /// The card's date anchor (`MM-DD`, from the turn's server time — the user
    /// message the server stored): appended to the subtitle so a card that
    /// lives across midnight stays readable (#183). The caller sources it from
    /// the server, never cola's clock, so the date can't disagree with the
    /// panels; every flush (and split continuation) keeps the same value.
    /// Empty dates are ignored.
    pub fn with_date(mut self, date: &str) -> Self {
        if !date.is_empty() {
            self.date = Some(date.to_string());
        }
        self
    }

    /// Recovery buttons for a terminal card's own action: the Error card's
    /// Continue (ADR-0120) or the Unreceived card's 重新发起 (#437). Rendered
    /// only in those states (see [`CardBuilder::build`]), so a live or
    /// collected card can never offer one.
    pub fn with_recovery_buttons(mut self, buttons: Vec<CardActionButton>) -> Self {
        self.recovery_buttons = buttons;
        self
    }

    pub fn with_state(mut self, state: CardState) -> Self {
        self.state = state;
        self
    }

    /// The card-content rejection fallback (`230099`): render every
    /// model-markdown element as a fenced code block. Set by the flush after
    /// Feishu refused a card it built, so the rebuilt slice can land instead
    /// of freezing the card on a rejection that repeats forever.
    pub fn with_fenced_markdown(mut self, fenced: bool) -> Self {
        if fenced {
            self.markdown = CardMarkdown::fenced();
        }
        self
    }

    pub fn with_text(mut self, text: &str) -> Self {
        // Long text is split across multiple elements, each within cola's
        // per-element budget (`budget::CARD_ELEMENT`), while the card splitter
        // bounds how much text one card carries. The split is a size budget,
        // not a workaround for a Feishu truncation. The text is sanitized as
        // one blob (per-card table budget), then chunked self-containedly: a
        // construct the cut crosses is closed on one element and re-opened on
        // the next, since Feishu parses each element on its own (#1096).
        for chunk in markdown_text_chunks(&mut self.markdown, text) {
            self.body.push(CardElement::markdown(chunk).into_value());
        }
        self
    }

    /// A reasoning panel with its part's start time (`HH:MM`, local) in the
    /// panel header (#183), so the time is visible while collapsed. `at_ms` is
    /// the part's server `time.start`; `None` (a payload without one) renders
    /// no clock — the card only ever shows server times. `element_id` is the
    /// panel's stable identity on the card (see [`collapsible_panel_chunks`]).
    pub fn with_reasoning_at(
        mut self,
        reasoning: &str,
        at_ms: Option<i64>,
        element_id: Option<&str>,
    ) -> Self {
        if !reasoning.is_empty() {
            let body = self
                .markdown
                .element(&clip::clip(reasoning).cut(budget::REASONING_ELEMENT));
            self.body.push(collapsible_panel(
                &format!("💭 推理过程{}", panel_time_suffix(at_ms)),
                &body,
                element_id,
            ));
        }
        self
    }

    /// [`Self::with_reasoning_at`] for synthetic content with no part time —
    /// tests only, mirroring the accumulator's unkeyed push forms.
    #[cfg(test)]
    pub fn with_reasoning(self, reasoning: &str) -> Self {
        self.with_reasoning_at(reasoning, None, None)
    }

    /// A tool panel with the call's start time (`HH:MM`, local) in its header
    /// (#183). `at_ms` is the part's server `state.time.start`, so a
    /// running → completed update keeps the start time (the item is keyed once,
    /// on first appearance); `None` renders no clock. `element_id` is the
    /// panel's stable identity on the card (see [`collapsible_panel_chunks`]).
    /// `session_id` is the Turn's Session when known: a `write`/`edit` panel —
    /// or a file `read` (ADR-0083 §8 amendment, #770) — then carries its
    /// 「📂 打开」 button INSIDE the fold, the panel body's first element, so the
    /// collapsed card has no button row (ADR-0083 §8 amendment, #766), and the
    /// folded header still names the file.
    pub fn with_tool_at(
        mut self,
        tool: ToolPanel,
        at_ms: Option<i64>,
        element_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Self {
        let panel = tool.clone();
        self.tools.push(tool);
        // All tools are shown; the streaming card splits into continuation
        // cards when the component estimate exceeds the Feishu limit. The
        // 「📂 打开」 button is built into the panel itself (ADR-0083 §8
        // amendment, #766), so it is not a body element here: no Session to
        // route the click by means no button rather than a broken one.
        // A card whose step is over degrades any call still live on it to
        // 「⚠️ 状态未知」: the deterministic-event ordering means the build's own
        // state is the one the card shows.
        self.body.push(tool_panel_element(
            &panel,
            at_ms,
            element_id,
            session_id,
            self.state.step_ended(),
            &mut self.markdown,
        ));
        // An embedded File Content shows immediately AFTER its panel (ADR-0076):
        // a standalone `img` element, never folded into the panel (which starts
        // collapsed), so the image is visible and its adjacency gives the
        // correspondence to the call that read it. Pushed raw, so the
        // whole-card content-rejection fallback never fences it.
        self.body.extend(file_image_elements(&panel));
        self
    }

    /// A card-tail Todo Panel with its last-write clock.
    pub(crate) fn with_todo_at(
        mut self,
        todo: TodoPanel,
        at_ms: Option<i64>,
        element_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Self {
        self.body.push(todo_panel_element(
            &todo,
            at_ms,
            element_id,
            session_id,
            self.state.step_ended(),
            &mut self.markdown,
        ));
        // A malformed `todowrite` fallback is an ordinary Tool Panel: its
        // embedded File Contents follow it, exactly as `with_tool_at` renders
        // them (ADR-0076).
        if let TodoPanel::Tool(panel) = &todo {
            self.body.extend(file_image_elements(panel));
        }
        self
    }

    /// [`Self::with_tool_at`] for panels with no part time — tests only.
    #[cfg(test)]
    pub fn with_tool(self, tool: ToolPanel) -> Self {
        self.with_tool_at(tool, None, None, None)
    }

    /// The Background Task Ledger section (ADR-0060): a Session's live
    /// Background Tasks as one card-tail collapsible panel, folded by default,
    /// in the order given (the transcript's own). The pinned count
    /// (`⏳ 后台任务（N）`) is the panel title, so the folded panel still answers
    /// how many tasks are running; the rows are its markdown body. The stable
    /// [`TASK_LEDGER_ELEMENT_ID`] keeps the reader's fold state across
    /// re-renders. Pushed where the caller calls it, so the tail's section
    /// order stays the accumulator's; a no-op while no task is live, so an
    /// empty ledger never leaves an empty panel.
    pub fn with_task_ledger(mut self, rows: &[TaskLedgerRow]) -> Self {
        let now_ms = jiff::Timestamp::now().as_millisecond();
        if let (Some(title), Some(body)) = (task_ledger_title(rows), task_ledger_text(rows, now_ms)) {
            let content = self.markdown.element(&body);
            self.body
                .push(collapsible_panel(&title, &content, Some(TASK_LEDGER_ELEMENT_ID)));
        }
        self
    }

    /// One loaded-skill fold (#1272): a folded `🧩 已加载技能：<name>` panel
    /// whose body is the skill's own markdown, clipped under the skill fold
    /// budget. `element_id` keeps the reader's fold state across re-renders.
    pub(crate) fn with_skill_fold(mut self, fold: &LoadedSkillFold, element_id: Option<&str>) -> Self {
        let body = self.markdown.element(&fold.body);
        self.body.push(collapsible_panel(&fold.title, &body, element_id));
        self
    }

    /// One completed Background Task's ledger entry (ADR-0060): a folded
    /// collapsible panel whose title is the mechanical completion line and
    /// whose fold carries the task's identity and timing. Pushed where the
    /// caller calls it, so the entry keeps the Wake's place in the timeline;
    /// `element_id` names the panel for the reader's fold state, like the tool
    /// panels'.
    pub fn with_task_entry(mut self, entry: &TaskCompletionEntry, element_id: Option<&str>) -> Self {
        let title = task_entry_title(entry);
        let body = self.markdown.element(&task_entry_body(entry));
        self.body.push(collapsible_panel(&title, &body, element_id));
        self
    }

    /// One Compaction row (ADR-0082, [`crate::feishu::card::compaction`]): a
    /// folded panel naming its reason with the summary in the fold, or — while
    /// it runs or when it failed — a plain live or failure line. `element_id` is
    /// the panel's stable identity on the card; the in-flight row and its
    /// terminal successor share one timeline entry, so the id keeps the reader's
    /// fold state across the in-place update. The compaction's own usage rides
    /// the title when the server reports one, never the Turn Footer's context
    /// figure. The elements themselves are shared with the Session Card's
    /// tail marker row (ticket #723), so the two surfaces cannot disagree — and
    /// the fold body is that module's capped, chunked body
    /// ([`crate::feishu::card::compaction::compaction_fold_body`]): one timeline
    /// row cannot be split, so the row's own body must fit one card.
    pub fn with_compaction(mut self, compaction: &Compaction, element_id: Option<&str>) -> Self {
        let elements = compaction_elements(compaction, element_id, &mut self.markdown);
        self.body.extend(elements);
        self
    }

    /// The Turn's globally running tool for the header, preferred over this
    /// card's slice-local panels: a split continuation's slice may not carry
    /// the panel the Turn is still executing (`sleep 30` at split time), yet
    /// its header must keep saying "⏳ tool", not fall back to the responding phase.
    #[cfg(test)]
    pub fn with_header_running_tool(mut self, tool: Option<ToolPanel>) -> Self {
        // Self-defending: only a LIVE panel may drive the header. A stale
        // override (finished/failed) would both lie and suppress the
        // slice-local fallback, so it is treated as absent.
        self.header_running_tool = tool
            .as_ref()
            .filter(|tool| tool.is_running())
            .map(RunningToolView::from_tool);
        self
    }

    /// Set the header's running-tool view directly. Used when the live item is
    /// a Todo Panel rather than a Tool Panel.
    pub(crate) fn with_header_running_tool_view(mut self, tool: Option<RunningToolView>) -> Self {
        self.header_running_tool = tool;
        self
    }

    pub fn with_footer(mut self, footer: &str) -> Self {
        self.footer = Some(footer.to_string());
        self
    }

    /// Push an already-built body element (used for inline permission/question
    /// sections on the streaming card).
    pub fn with_element(mut self, element: serde_json::Value) -> Self {
        self.body.push(element);
        self
    }

    /// How many body elements have been pushed so far — the streaming card
    /// records each interaction block's element range with it (ADR-0038, rule
    /// 2), so a cached card can be edited in place later.
    pub(crate) fn body_len(&self) -> usize {
        self.body.len()
    }

    /// Build the Feishu card JSON payload (v2 schema).
    pub fn build(&self) -> serde_json::Value {
        let mut elements = self.body.clone();

        // The Turn Footer describes the Turn that ran. An idle Session Card is
        // a read with no Turn behind it, so it never carries one even when a
        // caller hands the builder one (ADR-0044, kept by ADR-0100).
        if let Some(ref footer) = self.footer
            && self.state.carries_turn_footer()
        {
            elements.push(CardElement::hr().into_value());
            elements.push(CardElement::markdown(footer).into_value());
        }

        // Terminal-card recovery actions: the Error card's Continue (ADR-0120)
        // and the Unreceived card's 重新发起 (#437), so the user can recover
        // without retyping. `offers_recovery` is the one predicate naming the
        // states that own one — a live, Done or collected card renders none.
        if self.state.offers_recovery() {
            for btn in &self.recovery_buttons {
                elements.push(CardElement::button(&btn.text, btn.kind, btn.value.clone()).into_value());
            }
        }

        // The caller's global running tool first (a continuation's slice may
        // lack the panel), else the slice-local one — unchanged for callers
        // that never set the override. Both are first-match in insertion
        // order (`Vec`/`IndexMap`), so multiple running tools pick
        // deterministically: the one started first.
        let slice_running = self
            .tools
            .iter()
            .find(|tool| tool.is_running())
            .map(RunningToolView::from_tool);
        let running = self.header_running_tool.as_ref().or(slice_running.as_ref());
        let (header_title, template) = header_title_and_template(&self.state, running, &self.progress);
        let mut header = serde_json::json!({
            "title": CardElement::plain_text(header_title).into_value(),
            "template": template
        });
        if let Some(subtitle) = match (self.subtitle.as_deref(), self.date.as_deref()) {
            (Some(title), Some(date)) => Some(format!("{title} · {date}")),
            (Some(title), None) => Some(title.to_string()),
            (None, Some(date)) => Some(date.to_string()),
            (None, None) => None,
        } {
            header["subtitle"] = CardElement::plain_text(subtitle).into_value();
        }
        card_with_header(header, elements)
    }
}

/// The header a RUNNING tool owns, in either state that can show one —
/// `Streaming` (a live panel) or `Reasoning` (a reasoning render while the
/// call still runs, issue #1025) — so the label and the colour cannot drift.
/// One icon only: `status_icon` already marks running/pending with ⏳, so an
/// extra hardcoded 🔧 would show TWO icons (e.g. "🔧 ⏳ bench") on long-running
/// tools. The name goes through [`tool_display_name`], so a Codex item kind
/// reads its token (`shell`) here too, never `codex/command_execution`.
fn running_tool_header(tool: &RunningToolView) -> (String, &'static str) {
    (format!("{} {}", tool.icon, tool.label), "orange")
}

/// Header title + template for a card. `running_tool` is the tool currently
/// running (the builder's slice-local panel, or the caller's global selection
/// via [`CardBuilder::with_header_running_tool`]), driving the "⏳ tool"
/// streaming header.
/// Active states append the progress signals passed in from the accumulator;
/// `progress.awaiting` (a pending permission and/or question) overrides the
/// phase label entirely, naming whichever kind is pending — for states that are
/// still waiting on the operator. A state whose
/// [`overrides_awaiting`](CardState::overrides_awaiting) is true shows its own
/// header instead: a fallback Error (or Done/Stopped) under a still-pending
/// block must not read as "waiting for your authorization" forever (#386), and
/// a Waiting card yields for its Background Tasks, not for the operator
/// (ADR-0059).
pub(crate) fn header_title_and_template(
    state: &CardState,
    running_tool: Option<&RunningToolView>,
    progress: &HeaderProgress,
) -> (String, &'static str) {
    if !state.overrides_awaiting()
        && let Some(title) = progress.awaiting.title()
    {
        return (title.to_string(), "orange");
    }
    let (label, template) = match state {
        CardState::Loading => (format!("⏳ {}", phase_token(Phase::Waiting)), "blue"),
        // A running tool outranks reasoning (issue #1025): a reasoning part can
        // render while a `task`/`subagent` call is still running — a seeded
        // tail replay, or the model reasoning before the wait is live — and the
        // card is then waiting on that tool, not thinking. The state stays
        // Reasoning, so a settled tool falls back to the reasoning header
        // rather than claiming a reply that was never written.
        CardState::Reasoning => match running_tool {
            Some(tool) => running_tool_header(tool),
            None => (format!("💭 {}", phase_token(Phase::Reasoning)), "blue"),
        },
        CardState::Streaming => {
            if let Some(tool) = running_tool {
                running_tool_header(tool)
            } else {
                (format!("✍️ {}", phase_token(Phase::Responding)), "blue")
            }
        }
        CardState::Continued => ("⏳ 部分完成，继续中…".to_string(), "blue"),
        CardState::Done => ("✅ 完成".to_string(), "green"),
        CardState::Error => ("❌ 出错".to_string(), "red"),
        // An interrupted step (ADR-0120): nothing failed, the run just stopped
        // — grey like the other not-failure ends, never ❌. It offers Continue.
        CardState::Interrupted => ("⏸ 已中断".to_string(), "grey"),
        // cola's own observation failed, not the Turn (ADR-0120, #1242): grey
        // like the other not-failure ends, never ❌, and it offers Continue —
        // the click's read re-attaches a run that turns out to still be alive.
        CardState::LostContact => ("📡 已失去联系".to_string(), "grey"),
        CardState::FollowedUp => ("↩️ 已继续".to_string(), "grey"),
        CardState::Stopped => ("⏹ 已停止".to_string(), "grey"),
        // The Turn's Execution ended but its Background Tasks are still live
        // (ADR-0059): the card yields, grey like the other non-working ends —
        // it is not ✅ and not a terminal. The next Wake continues the chain.
        CardState::Waiting => (vocab::WAITING_BACKGROUND_CHIP.to_string(), "grey"),
        // A yielded card resumed IN PLACE by a shell/subagent completion Wake
        // (ADR-0066): the resumed run works on, so the card says so — blue like
        // the other working states — and keeps the live phase timer (below),
        // not the waiting header it left behind.
        CardState::Resuming => ("🔄 后台任务完成，继续处理中…".to_string(), "blue"),
        // The Turn's submitted message never reached the transcript and the
        // Session is not live (ADR-0062): nobody will answer it. Orange, like
        // the other attention-needing non-failure ends — it is never ✅, and
        // the card action offers to resubmit (#437).
        CardState::Unreceived => ("⚠️ 这条消息未被接收".to_string(), "orange"),
        // A waiting card collected by a new Turn in its thread (ADR-0059): the
        // wait is over — the new message took over — while the background work
        // runs on. 部分完成 echoes the split header, pointing at the takeover.
        CardState::Superseded => ("⏳ 部分完成 · 已由新消息接管".to_string(), "grey"),
        // A waiting card collected by a switch away (ADR-0059): its Session is
        // no longer the thread's Active Session, so this chain can no longer be
        // continued by a message here; the background work runs on.
        CardState::SwitchedAway => ("⏳ 已切换会话 · 后台任务仍在运行".to_string(), "grey"),
        // A persisted live card collected because a new card took the chain
        // over after a restart (ADR-0063): the orphan stops looking live —
        // the successor card below is the session's one live card now.
        CardState::TakenOver => ("⏳ 已由新卡片接管 · 已停止更新".to_string(), "grey"),
        // A persisted live card still orphaned after a cola restart while its
        // Session reads live (#443): the run is still being awaited, but no
        // accumulator survived the restart to keep the card moving. Grey like
        // the other not-working ends — cola is not working on this card, it is
        // waiting on the run — and this header is the whole point of the
        // one-time stamp.
        CardState::Restarted => ("⏳ 已重启，等待运行结束".to_string(), "grey"),
        // The Session Card's idle state (ADR-0100): a one-shot read with no
        // renderer and no Turn behind it. Neutral grey, no phase timer and no
        // footer — the body is the whole read.
        CardState::Idle => ("📄 会话".to_string(), "grey"),
    };
    let mut title = label;
    if state.shows_phase_timer() {
        if let Some(e) = progress.elapsed {
            title.push_str(&format!(" {}", fmt_elapsed(e)));
        }
        // Reasoning is streamed incrementally by OpenCode, so its length is
        // real progress during the thinking phase — but not while the header
        // names a running tool instead (issue #1025).
        if *state == CardState::Reasoning && running_tool.is_none() && progress.reasoning_chars > 0 {
            title.push_str(&format!(" · {}", format_chars(progress.reasoning_chars)));
        }
    }
    (title, template)
}

/// Build a collapsible panel (v2), folded by default. `element_id` is the
/// panel's stable identity on the card — see [`collapsible_panel_chunks`].
pub(super) fn collapsible_panel(title: &str, content: &str, element_id: Option<&str>) -> serde_json::Value {
    collapsible_panel_chunks(title, &[content.to_string()], element_id)
}

/// The `· HH:MM` suffix a panel header shows for its part's start time
/// (#183); empty when the part carries no server time — a fallback key is an
/// ordering device, not a clock, and rendering cola's moment in the same
/// costume would mix two clocks on one card.
pub(super) fn panel_time_suffix(at_ms: Option<i64>) -> String {
    at_ms
        .and_then(fmt_local_time)
        .map(|t| format!(" · {t}"))
        .unwrap_or_default()
}

/// Build a collapsible panel (v2) holding several markdown chunks, folded by
/// default. Used when one logical section (e.g. an idle card tail entry's full
/// text) needs splitting across multiple markdown elements to stay within
/// cola's per-element budget ([`budget::CARD_ELEMENT`]) — Feishu does not
/// truncate a long element itself; the budget keeps the card's total size and
/// element count bounded.
///
/// `element_id` names the panel for the duration of the card: the streaming
/// card re-renders its whole JSON on every flush, and the client holds each
/// panel's open/closed state locally. A panel whose id is derived from the
/// thing it renders — a tool panel from its call (`tool_{call_id}`), a
/// reasoning panel from its timeline item (`reason_{seq}`) — keeps that id as
/// the timeline grows or reorders, so the fold state follows the panel instead
/// of whichever panel happens to sit at its old position. A tool panel's
/// call-named id also lets a takeover's collect identify the running marker of
/// a call the successor resolved (spec #561, review #569).
pub(crate) fn collapsible_panel_chunks(
    title: &str,
    chunks: &[String],
    element_id: Option<&str>,
) -> serde_json::Value {
    let elements = chunks
        .iter()
        .map(|c| CardElement::markdown(c).into_value())
        .collect::<Vec<_>>();
    collapsible_panel_elements(title, elements, element_id)
}

/// [`collapsible_panel_chunks`] with arbitrary body elements, folded by
/// default. Folded content costs only the header line, which is what lets a
/// card keep its input within reach on mobile: the Feishu Android client scrolls
/// the message's bottom to the keyboard's top, so anything more than about half
/// a screen BELOW an input pushes the input off the top of the screen when it
/// takes focus (issue #917, measured on Android 14 / Feishu 8.4.9).
pub(crate) fn collapsible_panel_elements(
    title: &str,
    elements: Vec<serde_json::Value>,
    element_id: Option<&str>,
) -> serde_json::Value {
    CardElement::panel(title, elements, element_id).into_value()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Phase, ToolDetail, ToolKind, ToolStatus};
    use crate::feishu::card::tool_view::{ChildActivity, TaskLiveness};
    use crate::feishu::card::{
        AWAITING_BOTH_TITLE, AWAITING_PERMISSION_TITLE, AWAITING_QUESTION_TITLE, AwaitingAction,
    };

    /// Feishu's card parser recognizes its own tag names inside markdown and
    /// rejects a card whose tag is malformed (`<number_tag>` without a 1-99
    /// body is `230099/11311 markdown content parse error`). Text reaches the
    /// card from the model, so every `<` outside a code context is neutralized
    /// with Feishu's own escape — visually identical in normal text, never a
    /// tag. Both code contexts (fenced blocks and inline spans) pass through
    /// verbatim: the platform renders code literally and does not decode
    /// entities there, so an injected escape would be displayed as the escape
    /// itself (#519, observed 2026-10-04 on a live card). A span that still
    /// trips the parser falls through to the fenced retry like any other
    /// rejection.
    #[test]
    fn text_escapes_tag_openers_outside_code() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text("a <number_tag> b\n\n```\n<number_tag>\n```\n\n`<at id=x></at>`")
            .build();
        let content = card["body"]["elements"][0]["content"].as_str().unwrap();
        assert!(content.contains("a &#60;number_tag> b"), "{content}");
        assert!(
            content.contains("```\n<number_tag>\n```"),
            "fenced code untouched: {content}"
        );
        assert!(
            content.contains("`<at id=x></at>`"),
            "inline code untouched: {content}"
        );
    }

    /// Issue #1096: a fence crossing the per-element budget must be closed on
    /// one element and re-opened on the next. The platform parses each element
    /// on its own, so an opener left open on element N renders element N+1's
    /// code as prose and turns the original closer into a new opener, swallowing
    /// what follows.
    #[test]
    fn a_fence_crossing_the_element_budget_reopens_on_the_next_element() {
        let code: String = (0..200).map(|i| format!("print(<{i}>)  # 一行代码\n")).collect();
        let text = format!("说明\n```python\n{code}```\n后的 <文字>");
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text(&text)
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert!(elements.len() > 1, "the fixture must cross the element budget");
        for element in elements {
            let content = element["content"].as_str().unwrap();
            assert_eq!(
                crate::feishu::card::sanitize::neutralize_tail(content, "尾"),
                None,
                "an element ends inside a fence: {content:?}"
            );
        }
        let joined: String = elements
            .iter()
            .map(|element| element["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("&#60;文字>"),
            "prose swallowed into code: {joined}"
        );
    }

    /// Feishu validates image keys: any `![alt](dest)` whose dest is not an
    /// image this app uploaded fails the whole card with `230099/200570 card
    /// contains invalid image keys`. Model text can never hold a valid key, so
    /// images become plain links (same target, no validation); fenced code
    /// stays literal.
    #[test]
    fn images_become_links_outside_fences() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text("shot ![x](./x.png) here\n\n```\n![y](./y.png)\n```")
            .build();
        let content = card["body"]["elements"][0]["content"].as_str().unwrap();
        assert!(content.contains("shot [x](./x.png) here"), "{content}");
        assert!(!content.contains("![x]"), "no image syntax left: {content}");
        assert!(
            content.contains("```\n![y](./y.png)\n```"),
            "fenced code untouched: {content}"
        );
    }

    /// Feishu counts markdown tables across the whole card (elements and
    /// panels): a 6th table fails with `230099/11310 card table number over
    /// limit`. Cola budgets 5 per card build; the overflow renders as code.
    #[test]
    fn tables_beyond_the_card_budget_become_code() {
        let table = |n: usize| format!("| t{n} | b |\n|---|---|\n| 1 | 2 |");
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text(&format!("{}\n\n{}\n\n{}\n\n", table(1), table(2), table(3)))
            .with_text(&format!("{}\n\n{}\n\n{}\n\n", table(4), table(5), table(6)))
            .build();
        let content: String = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["content"].as_str().unwrap_or_default())
            .collect();
        assert!(
            content.contains("| t5 | b |\n|---|---|"),
            "the fifth table still renders natively: {content}"
        );
        assert!(
            content.contains("```\n| t6 | b |\n|---|---|\n| 1 | 2 |\n```"),
            "the sixth table is fenced: {content}"
        );
    }

    /// Feishu rejects a markdown table with 50 body rows (`230099/11310
    /// element exceeds the limit`); 49 render. The whole table becomes code
    /// instead of losing rows.
    #[test]
    fn over_long_tables_become_code() {
        let table = |rows: usize| {
            let mut t = String::from("| a | b |\n|---|---|\n");
            for i in 0..rows {
                t.push_str(&format!("| {i} | 2 |\n"));
            }
            t
        };
        let content_of = |rows: usize| {
            let card = CardBuilder::new()
                .with_state(CardState::Done)
                .with_text(&table(rows))
                .build();
            card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(
            content_of(49).contains("| a | b |\n|---|---|"),
            "49 rows render natively"
        );
        assert!(
            content_of(50).contains("```\n| a | b |\n|---|---|"),
            "50 rows are fenced: {}",
            content_of(50)
        );
    }

    /// The production 11311 hit a collapsible reasoning panel (the reporter's
    /// log named `elements -> [3](tag: collapsible_panel)`), so the panel body
    /// is sanitized like any other model text.
    #[test]
    fn reasoning_panels_are_sanitized() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_reasoning_at("thinking about <number_tag> and <link>", None, Some("reason_1"))
            .build();
        let content = card["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            content.contains("&#60;number_tag>") && content.contains("&#60;link>"),
            "reasoning markdown is escaped: {content}"
        );
    }

    /// The Background Task Ledger (ADR-0060, #423): the live list is one
    /// card-tail `collapsible_panel`, folded by default — the count as its
    /// title, the rows as its sanitized markdown body, one stable element id
    /// for the reader's fold state — rendered where the caller puts it (the
    /// tail's order).
    #[test]
    fn task_ledger_renders_where_it_is_called() {
        use crate::feishu::card::ledger::{TASK_LEDGER_ELEMENT_ID, TaskKind, TaskLedgerRow};

        // A fixed server start: the row's start clock is the task's own
        // `started_at`, so it renders exactly (only the elapsed depends on the
        // build clock).
        let start = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
        let rows = vec![TaskLedgerRow {
            kind: TaskKind::Shell,
            render_elapsed: true,
            child_job: None,
            label: Some("a <number_tag> | b".into()),
            started_at: Some(start),
            unconfirmed: false,
            activity: None,

            output: None,
        }];
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("正文")
            .with_task_ledger(&rows)
            .with_text("后续")
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 3, "{card}");
        let panel = &elements[1];
        assert_eq!(panel["tag"], "collapsible_panel", "{card}");
        assert_eq!(panel["expanded"], false, "the live list folds by default");
        assert_eq!(
            panel["element_id"], TASK_LEDGER_ELEMENT_ID,
            "stable fold identity"
        );
        assert_eq!(panel["header"]["title"]["content"], "⏳ 后台任务（1）");
        let body = panel["elements"][0]["content"].as_str().unwrap();
        let row = body.lines().next().expect("the row");
        let (clock, elapsed) = row
            .strip_prefix("· shell：**a &#60;number&#95;tag> | b** · ")
            .and_then(|rest| rest.split_once(" · "))
            .unwrap_or_else(|| panic!("the row carries its clock and elapsed: {row:?}"));
        assert_eq!(
            clock, "14:02",
            "the start clock is the row's own fixed started_at: {row:?}"
        );
        // The ledger row's bare elapsed shape: `XmYYs` / `XhYYm` — digits and
        // units only (a suffix check would pass `garbage-s`).
        fn elapsed_shaped(elapsed: &str) -> bool {
            let bytes = elapsed.as_bytes();
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            digits > 0
                && matches!(
                    bytes.get(digits..),
                    Some([b'm' | b'h', b'0'..=b'9', b'0'..=b'9', b's' | b'm'])
                )
        }
        assert!(
            elapsed_shaped("3m12s") && elapsed_shaped("1h05m"),
            "the helper accepts both bare shapes"
        );
        assert!(
            !elapsed_shaped("garbage-s") && !elapsed_shaped("99:99") && !elapsed_shaped("3m12"),
            "the helper rejects a suffix or a clock wearing the elapsed's tail"
        );
        assert!(
            elapsed_shaped(elapsed),
            "the bare elapsed follows the clock: {row:?}"
        );
        assert!(
            !body.contains("后台任务（"),
            "the count lives in the title, not the body: {body}"
        );
        assert_eq!(elements[2]["content"], "后续");

        // No live task: no element at all — an empty ledger renders nothing.
        let bare = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_task_ledger(&[])
            .build();
        assert_eq!(bare["body"]["elements"].as_array().unwrap().len(), 0);
    }

    /// ADR-0118: a job-sourced row rides the same folded ledger panel as a
    /// shell row, with the job's own kind, its label, the start clock and the
    /// elapsed, and a **Child Job** appends its `↳` owner after the elapsed.
    #[test]
    fn a_job_row_renders_in_the_ledger_panel() {
        use crate::feishu::card::ledger::{ChildJobOwner, TaskKind, TaskLedgerRow};

        let start = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
        let rows = vec![TaskLedgerRow {
            kind: TaskKind::CodeMode,
            render_elapsed: true,
            child_job: Some(ChildJobOwner::Named("review the diff".into())),
            label: Some("const answer = 42".into()),
            started_at: Some(start),
            unconfirmed: false,
            activity: None,
            output: None,
        }];
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("正文")
            .with_task_ledger(&rows)
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 2, "{card}");
        let panel = &elements[1];
        assert_eq!(panel["tag"], "collapsible_panel", "{card}");
        assert_eq!(panel["header"]["title"]["content"], "⏳ 后台任务（1）");
        let body = panel["elements"][0]["content"].as_str().unwrap();
        let row = body.lines().next().expect("the row");
        assert!(
            row.starts_with("· codemode：**const answer = 42** · 14:02 · "),
            "the job's own kind, label and start clock: {row:?}"
        );
        assert!(
            row.ends_with(" · ↳ review the diff"),
            "the Child Job marker follows the elapsed: {row:?}"
        );
    }

    /// A completion entry (ADR-0060): a folded panel whose header is the
    /// mechanical completion line and whose body is the identity/timing line,
    /// rendered where the caller puts it (the timeline's own order) with a
    /// stable element id for the reader's fold state.
    #[test]
    fn task_entry_renders_a_folded_panel_where_it_is_called() {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind};

        let finished = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
        let entry = TaskCompletionEntry {
            kind: TaskKind::Shell,
            label: Some("gh run watch".into()),
            id: Some("sh_abc".into()),
            started_at: Some(finished - 12 * 60_000),
            finished_at: Some(finished),
            ending: TaskEnding::Wake { state: None },
            output: None,
        };
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("正文")
            .with_task_entry(&entry, Some("entry_1"))
            .with_text("后续")
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 3, "{card}");
        assert_eq!(elements[1]["tag"], "collapsible_panel");
        assert_eq!(elements[1]["expanded"], false, "the entry starts collapsed");
        assert_eq!(elements[1]["element_id"], "entry_1", "stable fold identity");
        assert_eq!(
            elements[1]["header"]["title"]["content"],
            "🔔 shell 完成：gh run watch"
        );
        assert_eq!(
            elements[1]["elements"][0]["content"],
            "shell sh_abc · 14:02 · 12m"
        );
        assert_eq!(elements[2]["content"], "后续");

        // An unnamed completion renders the bare title and no dangling `：`.
        let unnamed = TaskCompletionEntry { label: None, ..entry };
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_task_entry(&unnamed, None)
            .build();
        assert_eq!(
            card["body"]["elements"][0]["header"]["title"]["content"],
            "🔔 shell 完成"
        );
        assert!(
            card["body"]["elements"][0]["element_id"].is_null(),
            "no id → no element_id"
        );

        // ADR-0118: a job's completion entry rides the same folded panel, with
        // its own kind as the mechanical line and the job id as its identity.
        let job = TaskCompletionEntry {
            kind: TaskKind::CodeMode,
            label: Some("const answer = 42".into()),
            id: Some("job_cc".into()),
            started_at: Some(finished - 3 * 60_000),
            finished_at: Some(finished),
            ending: TaskEnding::Wake {
                state: Some("completed".into()),
            },
            output: None,
        };
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_task_entry(&job, None)
            .build();
        let panel = &card["body"]["elements"][0];
        assert_eq!(
            panel["header"]["title"]["content"],
            "🔔 codemode 完成：const answer = 42"
        );
        assert_eq!(panel["elements"][0]["content"], "codemode job_cc · 14:02 · 3m");
    }

    /// Issue #1231's card snapshot: all five kinds' completion entries ride one
    /// built card as their own folded panels, and each title names the kind's
    /// real fact (a job's saved path or script line), never only its id.
    #[test]
    fn every_kind_completion_entry_renders_on_a_card() {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind};

        let finished = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
        let started = finished - 12 * 60_000;
        let entry = |kind: TaskKind, label: &str, id: &str| TaskCompletionEntry {
            kind,
            label: Some(label.into()),
            id: Some(id.into()),
            started_at: Some(started),
            finished_at: Some(finished),
            ending: TaskEnding::Wake {
                state: Some("completed".into()),
            },
            output: None,
        };
        let entries = [
            entry(TaskKind::Shell, "npm run build", "sh_abc"),
            entry(TaskKind::Subagent, "review the diff", "ses_child"),
            entry(TaskKind::CodeMode, "const answer = 42", "cm_abc"),
            entry(TaskKind::Image, "/tmp/out/cat.png", "image_abc"),
            entry(TaskKind::Video, "/tmp/out/live.mp4", "video_abc"),
        ];

        let mut builder = CardBuilder::new().with_state(CardState::Streaming);
        for (index, entry) in entries.iter().enumerate() {
            builder = builder.with_task_entry(entry, Some(&format!("task_entry_{index}")));
        }
        let card = builder.build();
        let elements = card["body"]["elements"].as_array().unwrap();
        let titles: Vec<&str> = elements
            .iter()
            .map(|element| element["header"]["title"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "🔔 shell 完成：npm run build",
                "🔔 subagent 完成：review the diff",
                "🔔 codemode 完成：const answer = 42",
                "🔔 image 完成：/tmp/out/cat.png",
                "🔔 video 完成：/tmp/out/live.mp4",
            ],
            "{card}"
        );
        let bodies: Vec<&str> = elements
            .iter()
            .map(|element| element["elements"][0]["content"].as_str().unwrap())
            .collect();
        assert_eq!(bodies[3], "image image_abc · 14:02 · 12m");
        assert_eq!(bodies[4], "video video_abc · 14:02 · 12m");
    }

    #[test]
    fn card_shell_builds_the_json_2_0_skeleton() {
        let card = card_shell(
            "标题",
            "blue",
            vec![json!({ "tag": "markdown", "content": "正文" })],
        );
        assert_eq!(card["schema"].as_str().unwrap(), "2.0");
        assert_eq!(card["config"]["wide_screen_mode"], true);
        assert_eq!(card["header"]["title"]["content"], "标题");
        assert_eq!(card["header"]["template"], "blue");
        assert_eq!(card["body"]["elements"][0]["content"], "正文");
    }

    #[test]
    fn card_with_header_carries_the_subtitle() {
        let header = json!({
            "title": { "tag": "plain_text", "content": "标题" },
            "template": "blue",
            "subtitle": { "tag": "plain_text", "content": "会话" }
        });
        let card = card_with_header(header, vec![]);
        assert_eq!(card["header"]["subtitle"]["content"], "会话");
        assert_eq!(card["body"]["elements"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn loading_card_header() {
        let card = CardBuilder::new().with_state(CardState::Loading).build();
        let header = &card["header"]["title"]["content"];
        assert!(header.as_str().unwrap().contains(phase_token(Phase::Waiting)));
        assert_eq!(card["schema"].as_str().unwrap(), "2.0");
    }

    /// ADR-0107 §3: a built card speaks the three phase tokens and none of the
    /// Chinese synonyms, on the header and on the child-agent activity line.
    #[test]
    fn a_built_card_speaks_the_phase_tokens() {
        let cases = [
            (CardState::Loading, Phase::Waiting, "⏳"),
            (CardState::Reasoning, Phase::Reasoning, "💭"),
            (CardState::Streaming, Phase::Responding, "✍️"),
        ];
        for (state, phase, icon) in cases {
            let card = CardBuilder::new().with_state(state.clone()).build();
            let header = card["header"]["title"]["content"].as_str().unwrap();
            assert_eq!(
                header,
                format!("{icon} {}", phase_token(phase)),
                "{state:?} must read its token"
            );
            for old in ["思考中", "推理中", "回复中"] {
                assert!(!header.contains(old), "{state:?} still says {old}: {header}");
            }
        }

        // The child-agent activity line reads the same three words (ADR-0054).
        let activity = |activity: ChildActivity| TaskLiveness {
            activity,
            last_activity_ms: None,
            wait: None,
        };
        assert_eq!(
            activity(ChildActivity::Phase(Phase::Waiting)).title_fragment(1_000),
            phase_token(Phase::Waiting)
        );
        assert_eq!(
            activity(ChildActivity::Phase(Phase::Reasoning)).title_fragment(1_000),
            phase_token(Phase::Reasoning)
        );
        assert_eq!(
            activity(ChildActivity::Phase(Phase::Responding)).title_fragment(1_000),
            phase_token(Phase::Responding)
        );
    }

    #[test]
    fn reasoning_is_collapsible_panel() {
        let card = CardBuilder::new()
            .with_state(CardState::Reasoning)
            .with_reasoning("Let me analyze this code...")
            .build();
        let header = &card["header"]["title"]["content"];
        assert!(header.as_str().unwrap().contains(phase_token(Phase::Reasoning)));
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(elements[0]["tag"].as_str().unwrap(), "collapsible_panel");
        assert!(!elements[0]["expanded"].as_bool().unwrap());
        assert!(elements[0].to_string().contains("analyze"));
    }

    #[test]
    fn streaming_card_shows_text() {
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("pub fn main() {")
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(
            elements.last().unwrap()["content"].as_str().unwrap(),
            "pub fn main() {"
        );
    }

    #[test]
    fn running_tool_shows_in_header() {
        let tool = ToolPanel::for_test(
            "bash",
            ToolStatus::Running,
            Some(json!({"command": "cargo test"})),
            None,
        );
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_tool(tool)
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert!(header.contains("bash"));
        // The running tool's header must show exactly ONE icon (the status icon
        // ⏳), not a duplicated "🔧 ⏳" pair.
        assert_eq!(
            header, "⏳ bash",
            "running-tool header must be a single icon: {}",
            header
        );
        assert_eq!(card["header"]["template"].as_str().unwrap(), "orange");
    }

    /// A running Codex command reaches the header as the same `shell` token the
    /// panel shows — never the adapter's namespaced id.
    #[test]
    fn a_running_codex_command_shows_its_token_in_the_header() {
        let tool = ToolPanel::new(crate::backend::ToolCall {
            identity: crate::backend::ToolIdentity {
                name: "codex/command_execution".to_string(),
                call_id: "call_codex".to_string(),
            },
            kind: ToolKind::Execute,
            detail: ToolDetail::Command {
                command: "cargo test".to_string(),
                cwd: Some("/w".to_string()),
                description: None,
                exit: None,
                timeout: false,
            },
            status: ToolStatus::Running,
            ..Default::default()
        });
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_tool(tool)
            .build();
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            format!("⏳ {}", crate::feishu::card::vocab::TOOL_SHELL)
        );
    }

    /// A card whose slice has NO tool panel still shows the Turn's running tool
    /// when the caller passes the global override (a split continuation), and
    /// falls back to today's slice-local selection when it does not.
    #[test]
    fn header_running_tool_override_wins_over_the_slice() {
        let tool = ToolPanel::for_test(
            "bash",
            ToolStatus::Running,
            Some(json!({"command": "sleep 30"})),
            None,
        );
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("补充后的内容。")
            .with_header_running_tool(Some(tool))
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert_eq!(
            header, "⏳ bash",
            "the global running tool must drive the header: {header}"
        );
        assert_eq!(card["header"]["template"].as_str().unwrap(), "orange");

        // No override: the slice-local fallback (no panel here → phase label).
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("补充后的内容。")
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert_eq!(
            header,
            &format!("✍️ {}", phase_token(Phase::Responding)),
            "without the override the slice-local fallback stays: {header}"
        );
    }

    /// A stale override (a finished tool) is treated as absent: it neither
    /// lies in the header nor suppresses the slice-local running panel.
    #[test]
    fn a_non_running_header_tool_override_is_ignored() {
        let finished = |name: &str| ToolPanel::for_test(name, ToolStatus::Completed, None, None);

        // The slice still has a running panel: the stale override must not
        // hide it.
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_tool(ToolPanel::for_test(
                "bash",
                ToolStatus::Running,
                Some(json!({"command": "sleep 30"})),
                None,
            ))
            .with_header_running_tool(Some(finished("stale")))
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert!(
            header.starts_with("⏳ bash"),
            "the slice-local running panel must win over a stale override: {header}"
        );
        assert!(
            !header.contains("stale"),
            "the stale panel must not show: {header}"
        );

        // No running panel anywhere: the stale override falls back to the
        // plain streaming label, not to itself.
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_text("补充后的内容。")
            .with_header_running_tool(Some(finished("stale")))
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert_eq!(
            header,
            &format!("✍️ {}", phase_token(Phase::Responding)),
            "a non-running override must fall back to the phase label: {header}"
        );
    }

    #[test]
    fn done_card_green() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text("Done!")
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "green");
        assert!(
            card["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("✅")
        );
    }

    #[test]
    fn error_card_shows_red_header() {
        let card = CardBuilder::new()
            .with_state(CardState::Error)
            .with_text("**错误**: 503 request queue full")
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "red");
        assert!(
            card["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("出错")
        );
        assert!(
            card["body"]["elements"][0]["content"]
                .as_str()
                .unwrap()
                .contains("503")
        );
    }

    /// The in-place resumption (ADR-0066): a yielded card a completion Wake
    /// resumed renders 「🔄 后台任务完成，继续处理中…」 like the other working
    /// states — blue, with the live phase timer appended — not the waiting
    /// copy it left behind.
    #[test]
    fn resuming_header_names_the_resumed_run_with_its_phase_timer() {
        let card = CardBuilder::new()
            .with_state(CardState::Resuming)
            .with_progress(HeaderProgress {
                elapsed: Some(83),
                ..Default::default()
            })
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "blue");
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "🔄 后台任务完成，继续处理中… 1m23s"
        );
    }

    /// A pending permission/question pauses a resumed card like any other live
    /// card (ADR-0014, ADR-0066): the wait's own title wins over the resuming
    /// copy, so the header names what blocks the run.
    #[test]
    fn a_pending_request_beats_the_resuming_header() {
        for (awaiting, title) in [
            (AwaitingAction::Permission, AWAITING_PERMISSION_TITLE),
            (AwaitingAction::Question, AWAITING_QUESTION_TITLE),
            (AwaitingAction::Both, AWAITING_BOTH_TITLE),
        ] {
            let card = CardBuilder::new()
                .with_state(CardState::Resuming)
                .with_progress(HeaderProgress {
                    awaiting,
                    elapsed: Some(83),
                    ..Default::default()
                })
                .build();
            assert_eq!(
                card["header"]["title"]["content"].as_str().unwrap(),
                title,
                "awaiting {awaiting:?} must beat the resuming header"
            );
            assert_eq!(card["header"]["template"].as_str().unwrap(), "orange");
        }
    }

    /// The Continue marker (ADR-0120): a FollowedUp card is grey-titled
    /// 「↩️ 已继续」, keeps the failed content and renders NO recovery button —
    /// only the states `offers_recovery` names offer an action.
    #[test]
    fn followed_up_card_is_grey_and_offers_no_button() {
        let card = CardBuilder::new()
            .with_state(CardState::FollowedUp)
            .with_text("**错误**: 503 request queue full")
            .with_recovery_buttons(vec![CardActionButton {
                text: "▶️ 继续".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "continue" }),
            }])
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "grey");
        assert_eq!(card["header"]["title"]["content"].as_str().unwrap(), "↩️ 已继续");
        assert!(
            card.to_string().contains("503"),
            "the failed content stays on the card: {card}"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|element| element["tag"] != "button"),
            "a FollowedUp card must not render a recovery button: {card}"
        );
    }

    /// The awaiting override is for live states only: a FollowedUp card is
    /// terminal, so a still-pending interaction block must not restyle its
    /// header as "waiting for your authorization" (#386's rule, extended).
    #[test]
    fn awaiting_override_does_not_touch_a_followed_up_card() {
        let progress = HeaderProgress {
            awaiting: AwaitingAction::Permission,
            ..Default::default()
        };
        let (title, template) = header_title_and_template(&CardState::FollowedUp, None, &progress);
        assert_eq!(title, "↩️ 已继续");
        assert_eq!(template, "grey");
    }

    /// The stop terminal (#394): a Stopped card is grey-titled 「⏹ 已停止」,
    /// keeps whatever content the turn rendered and renders NO recovery button —
    /// a deliberate stop is not a failure and must not invite a re-run.
    #[test]
    fn stopped_card_is_grey_and_offers_no_recovery_button() {
        let card = CardBuilder::new()
            .with_state(CardState::Stopped)
            .with_text("正在分析…")
            .with_recovery_buttons(vec![CardActionButton {
                text: "▶️ 继续".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "continue" }),
            }])
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "grey");
        assert_eq!(card["header"]["title"]["content"].as_str().unwrap(), "⏹ 已停止");
        assert!(
            card.to_string().contains("正在分析…"),
            "the stopped content stays on the card: {card}"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|element| element["tag"] != "button"),
            "a Stopped card must not render a recovery button: {card}"
        );
    }

    /// The awaiting override is for live states only: a Stopped card is
    /// terminal, so a still-pending interaction block must not restyle its
    /// header as "waiting for your authorization" (#386's rule, extended to
    /// the stop terminal).
    #[test]
    fn awaiting_override_does_not_touch_a_stopped_card() {
        let progress = HeaderProgress {
            awaiting: AwaitingAction::Both,
            ..Default::default()
        };
        let (title, template) = header_title_and_template(&CardState::Stopped, None, &progress);
        assert_eq!(title, "⏹ 已停止");
        assert_eq!(template, "grey");
    }

    /// The interrupted ending (ADR-0120): grey 「⏸ 已中断」 — not the ❌ a
    /// failure wears — with no phase timer even when a progress read carries an
    /// elapsed value, and it is one of the two states that render the Continue
    /// button it is handed.
    #[test]
    fn interrupted_card_is_grey_timerless_and_offers_continue() {
        let card = CardBuilder::new()
            .with_state(CardState::Interrupted)
            .with_text("做到一半的内容…")
            .with_progress(HeaderProgress {
                awaiting: AwaitingAction::Both,
                elapsed: Some(83),
                ..Default::default()
            })
            .with_recovery_buttons(vec![CardActionButton {
                text: "▶️ 继续".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "continue", "session_id": "ses_1" }),
            }])
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "grey");
        assert_eq!(card["header"]["title"]["content"].as_str().unwrap(), "⏸ 已中断");
        assert!(
            card.to_string().contains("做到一半的内容…"),
            "the interrupted content stays on the card: {card}"
        );
        assert!(
            !card
                .to_string()
                .contains(&format!("⏸ 已中断 {}", fmt_elapsed(83))),
            "an ended card shows no live phase timer: {card}"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|element| element["tag"] == "button"),
            "an Interrupted card renders its Continue button: {card}"
        );
    }

    /// The Lost contact ending (ADR-0120, #1242): grey 「📡 已失去联系」 — not
    /// the ❌ a genuine Turn failure wears — with no phase timer even when a
    /// progress read carries an elapsed value, and it renders the Continue
    /// button it is handed (a live run is re-attached from that click).
    #[test]
    fn lost_contact_card_is_grey_timerless_and_offers_continue() {
        let card = CardBuilder::new()
            .with_state(CardState::LostContact)
            .with_text("做到一半的内容…")
            .with_progress(HeaderProgress {
                awaiting: AwaitingAction::Permission,
                elapsed: Some(83),
                ..Default::default()
            })
            .with_recovery_buttons(vec![CardActionButton {
                text: "▶️ 继续".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "continue", "session_id": "ses_1" }),
            }])
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "grey");
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "📡 已失去联系"
        );
        assert!(
            card.to_string().contains("做到一半的内容…"),
            "the content stays on the card: {card}"
        );
        assert!(
            !card
                .to_string()
                .contains(&format!("📡 已失去联系 {}", fmt_elapsed(83))),
            "an ended card shows no live phase timer: {card}"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|element| element["tag"] == "button"),
            "a LostContact card renders its Continue button: {card}"
        );
    }

    /// The Unreceived ending's recovery (ADR-0062, #437): the card offers
    /// 「重新发起」 — `action: "resume"` carrying the session — while keeping
    /// whatever content the turn rendered. The button's own name and action are
    /// the card's contract; the accumulator is what decides when to supply it.
    #[test]
    fn unreceived_card_offers_the_resume_button() {
        let card = CardBuilder::new()
            .with_state(CardState::Unreceived)
            .with_text("📨 已收到，将并入当前运行")
            .with_recovery_buttons(vec![CardActionButton {
                text: "重新发起".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "resume", "session_id": "ses_1" }),
            }])
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "orange");
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "⚠️ 这条消息未被接收"
        );
        let button = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| element["tag"] == "button")
            .expect("the Unreceived card must offer the resume button");
        assert_eq!(button["text"]["content"].as_str().unwrap(), "重新发起");
        assert_eq!(button["value"]["action"].as_str().unwrap(), "resume");
        assert_eq!(button["value"]["session_id"].as_str().unwrap(), "ses_1");
    }

    /// The recovery buttons render on exactly the terminal cards that own an
    /// action (ADR-0120's Error and Interrupted Continue, #437's Unreceived
    /// 重新发起) and on no other state: a live, Done or collected card must never
    /// offer a re-run, even when a builder is handed buttons by mistake.
    #[test]
    fn recovery_buttons_render_only_on_the_cards_that_own_an_action() {
        for state in [
            CardState::Loading,
            CardState::Reasoning,
            CardState::Streaming,
            CardState::Continued,
            CardState::Done,
            CardState::FollowedUp,
            CardState::Stopped,
            CardState::Waiting,
            CardState::Resuming,
            CardState::Superseded,
            CardState::SwitchedAway,
            CardState::TakenOver,
            CardState::Restarted,
            CardState::Idle,
        ] {
            let card = CardBuilder::new()
                .with_state(state.clone())
                .with_recovery_buttons(vec![CardActionButton {
                    text: "重新发起".to_string(),
                    kind: "primary",
                    value: serde_json::json!({ "action": "resume", "session_id": "ses_1" }),
                }])
                .build();
            assert!(
                card["body"]["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|element| element["tag"] != "button"),
                "{state:?} must not render a recovery button: {card}"
            );
        }
        for state in [
            CardState::Error,
            CardState::Interrupted,
            CardState::LostContact,
            CardState::Unreceived,
        ] {
            let card = CardBuilder::new()
                .with_state(state.clone())
                .with_recovery_buttons(vec![CardActionButton {
                    text: "重新发起".to_string(),
                    kind: "primary",
                    value: serde_json::json!({ "action": "resume", "session_id": "ses_1" }),
                }])
                .build();
            assert!(
                card["body"]["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|element| element["tag"] == "button"),
                "{state:?} must render its recovery button: {card}"
            );
        }
    }

    #[test]
    fn fmt_elapsed_formats_durations() {
        assert_eq!(fmt_elapsed(0), "0s");
        assert_eq!(fmt_elapsed(42), "42s");
        assert_eq!(fmt_elapsed(83), "1m23s");
        assert_eq!(fmt_elapsed(3700), "1h1m");
        assert_eq!(fmt_elapsed(90_000), "1d1h");
    }

    #[test]
    fn loading_header_with_progress_shows_timer() {
        // Without progress inputs the header is the plain phase label (existing
        // builders/tests unchanged).
        let plain = CardBuilder::new().with_state(CardState::Loading).build();
        assert_eq!(
            plain["header"]["title"]["content"].as_str().unwrap(),
            &format!("⏳ {}", phase_token(Phase::Waiting))
        );
        // With a phase timer the active header counts up.
        let card = CardBuilder::new()
            .with_state(CardState::Loading)
            .with_progress(HeaderProgress {
                elapsed: Some(83),
                ..Default::default()
            })
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert!(header.contains(phase_token(Phase::Waiting)), "{}", header);
        assert!(header.contains("1m23s"), "timer missing: {}", header);
    }

    #[test]
    fn reasoning_header_shows_timer_and_length() {
        let card = CardBuilder::new()
            .with_state(CardState::Reasoning)
            .with_progress(HeaderProgress {
                elapsed: Some(83),
                reasoning_chars: 2100,
                ..Default::default()
            })
            .build();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert!(header.contains(phase_token(Phase::Reasoning)), "{}", header);
        assert!(header.contains("1m23s"), "timer missing: {}", header);
        assert!(header.contains("2.1k字"), "reasoning length missing: {}", header);
        assert_eq!(card["header"]["template"].as_str().unwrap(), "blue");
    }

    #[test]
    fn waiting_header_names_the_pending_request_kind() {
        // A pending permission/question pauses the turn: the header says the
        // truth — waiting for the authorization, for the answer, or both —
        // not stuck.
        let header_of = |awaiting| {
            CardBuilder::new()
                .with_state(CardState::Reasoning)
                .with_progress(HeaderProgress {
                    awaiting,
                    elapsed: Some(83),
                    ..Default::default()
                })
                .build()
        };
        for (awaiting, title) in [
            (AwaitingAction::Permission, AWAITING_PERMISSION_TITLE),
            (AwaitingAction::Question, AWAITING_QUESTION_TITLE),
            (AwaitingAction::Both, AWAITING_BOTH_TITLE),
        ] {
            let card = header_of(awaiting);
            assert_eq!(
                card["header"]["title"]["content"].as_str().unwrap(),
                title,
                "awaiting state {awaiting:?} must name itself"
            );
            assert_eq!(card["header"]["template"].as_str().unwrap(), "orange");
        }
        // Nothing pending: the phase label stays, with its own template.
        let card = header_of(AwaitingAction::None);
        assert!(
            card["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains(phase_token(Phase::Reasoning)),
            "no awaiting -> phase label: {card}"
        );
        assert_eq!(card["header"]["template"].as_str().unwrap(), "blue");
    }

    #[test]
    fn a_terminal_state_wins_over_a_pending_wait() {
        // A fallback Error (or a Done/Stopped) with a still-pending block must
        // show its own header: the card is no longer waiting for anyone (#386,
        // #394). A Waiting card yields for its Background Tasks, not for the
        // operator, so it must win too (ADR-0059) — and so do the collected
        // waiting states, whose wait is already over.
        for (state, title) in [
            (CardState::Error, "❌ 出错"),
            (CardState::Interrupted, "⏸ 已中断"),
            (CardState::LostContact, "📡 已失去联系"),
            (CardState::Done, "✅ 完成"),
            (CardState::Stopped, "⏹ 已停止"),
            (CardState::Waiting, vocab::WAITING_BACKGROUND_CHIP),
            (CardState::Unreceived, "⚠️ 这条消息未被接收"),
            (CardState::Superseded, "⏳ 部分完成 · 已由新消息接管"),
            (CardState::SwitchedAway, "⏳ 已切换会话 · 后台任务仍在运行"),
        ] {
            let card = CardBuilder::new()
                .with_state(state.clone())
                .with_progress(HeaderProgress {
                    awaiting: AwaitingAction::Permission,
                    elapsed: Some(83),
                    ..Default::default()
                })
                .build();
            assert_eq!(
                card["header"]["title"]["content"].as_str().unwrap(),
                title,
                "{state:?} must beat the awaiting override"
            );
        }
    }

    #[test]
    fn header_changes_with_progress_and_state() {
        // The render poll flushes when the header changes: the timer tick and a
        // state change must each yield distinct headers.
        let header_of = |state: CardState, progress: HeaderProgress| {
            CardBuilder::new()
                .with_state(state)
                .with_progress(progress)
                .build()["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let tick = |elapsed: Option<u64>| HeaderProgress {
            elapsed,
            ..Default::default()
        };
        assert_ne!(
            header_of(CardState::Streaming, tick(Some(0))),
            header_of(CardState::Streaming, tick(Some(1))),
            "timer tick must change the header"
        );
        assert_ne!(
            header_of(CardState::Resuming, tick(Some(0))),
            header_of(CardState::Resuming, tick(Some(1))),
            "the resuming card's timer must tick like any active state's"
        );
        assert_ne!(
            header_of(CardState::Streaming, tick(Some(1))),
            header_of(
                CardState::Streaming,
                HeaderProgress {
                    awaiting: AwaitingAction::Permission,
                    ..tick(Some(1))
                }
            ),
            "waiting must change the header"
        );
    }

    /// The idle Session Card is a one-shot read (ADR-0100): its header never
    /// appends the live phase timer, even when the progress read carries an
    /// elapsed value, and it beats a stale awaiting flag — the wait is over,
    /// because an unanswered request always lives on another card.
    #[test]
    fn the_idle_header_has_no_phase_timer() {
        let progress = HeaderProgress {
            awaiting: AwaitingAction::Permission,
            elapsed: Some(83),
            ..Default::default()
        };
        let (title, template) = header_title_and_template(&CardState::Idle, None, &progress);
        assert_eq!(title, "📄 会话");
        assert_eq!(template, "grey");
    }

    /// ADR-0044, kept by ADR-0100: an idle Session Card carries no Turn
    /// Footer — no Turn owns the read — while a Turn-owned card renders it as
    /// before.
    #[test]
    fn an_idle_card_never_renders_the_turn_footer() {
        let idle = CardBuilder::new()
            .with_state(CardState::Idle)
            .with_footer("📁 proj · main")
            .build()
            .to_string();
        assert!(
            !idle.contains("📁 proj"),
            "the idle card carries no footer: {idle}"
        );
        let done = CardBuilder::new()
            .with_state(CardState::Done)
            .with_footer("📁 proj · main")
            .build()
            .to_string();
        assert!(done.contains("📁 proj"), "a Turn card keeps its footer: {done}");
    }

    #[test]
    fn subtitle_shows_session_name_in_header() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_subtitle("proj-lib")
            .with_text("有 3 个文件。")
            .build();
        assert_eq!(
            card["header"]["subtitle"]["content"].as_str().unwrap(),
            "proj-lib"
        );
        // The header itself is state-only — the question is not echoed.
        assert_eq!(card["header"]["title"]["content"].as_str().unwrap(), "✅ 完成");
        // No "问:" body element (the reply context already shows the question).
        let text = card.to_string();
        assert!(!text.contains("**问**"), "question echoed: {}", text);
    }

    /// #183: the panel header carries its part's start time (`HH:MM`, local),
    /// so the time stays visible while the panel is collapsed. A part with no
    /// server time (a fallback key) shows no clock — never cola's.
    #[test]
    fn reasoning_panel_header_carries_the_start_time() {
        let at = crate::feishu::card::test_local_ms(2026, 9, 16, 14, 3);
        let card = CardBuilder::new()
            .with_state(CardState::Reasoning)
            .with_reasoning_at("Let me analyze this code...", Some(at), None)
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(
            elements[0]["header"]["title"]["content"].as_str().unwrap(),
            "💭 推理过程 · 14:03"
        );

        let untimed = CardBuilder::new()
            .with_state(CardState::Reasoning)
            .with_reasoning_at("synthetic", None, None)
            .build();
        let elements = untimed["body"]["elements"].as_array().unwrap();
        assert_eq!(
            elements[0]["header"]["title"]["content"].as_str().unwrap(),
            "💭 推理过程"
        );
    }

    /// #183: the header's date anchor is the turn's SERVER time, not "now",
    /// so it stays stable across flushes.
    #[test]
    fn header_date_joins_the_subtitle() {
        let card = CardBuilder::new()
            .with_state(CardState::Streaming)
            .with_subtitle("proj-lib")
            .with_date("09-16")
            .build();
        assert_eq!(
            card["header"]["subtitle"]["content"].as_str().unwrap(),
            "proj-lib · 09-16"
        );
        // A card with no subtitle still carries the date.
        let bare = CardBuilder::new()
            .with_state(CardState::Done)
            .with_date("09-16")
            .build();
        assert_eq!(bare["header"]["subtitle"]["content"].as_str().unwrap(), "09-16");
    }

    #[test]
    fn failed_tool_does_not_fail_whole_card() {
        // A failed tool call is a normal part of an agent run — the model
        // retries or works around it. The card stays "✅ 完成"; the failure is
        // shown only on the tool's own panel (❌ + reason).
        let tool = ToolPanel::for_test(
            "edit",
            ToolStatus::Error,
            Some(json!({"filePath": "src/main.rs"})),
            Some("❌ Could not find oldString..."),
        );
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_tool(tool)
            .build();
        assert_eq!(card["header"]["template"].as_str().unwrap(), "green");
        assert!(
            card["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("完成")
        );
    }

    #[test]
    fn tool_panels_are_all_rendered() {
        // All tool panels are shown; the streaming card splits into
        // continuation cards when the component estimate crosses the limit.
        let mut builder = CardBuilder::new().with_state(CardState::Done);
        for i in 0..25 {
            builder = builder.with_tool(ToolPanel::for_test(
                &format!("tool {}", i),
                ToolStatus::Completed,
                Some(json!("in")),
                Some("out"),
            ));
        }
        let card = builder.build();
        let elements = card["body"]["elements"].as_array().unwrap();
        let panels = elements
            .iter()
            .filter(|e| e["tag"].as_str() == Some("collapsible_panel"))
            .count();
        assert_eq!(panels, 25, "every tool panel must be rendered");
        assert!(
            !elements.iter().any(|e| e.to_string().contains("工具未显示")),
            "no hidden-tools note should appear"
        );
    }

    #[test]
    fn long_text_splits_across_multiple_elements() {
        let long = "x".repeat(budget::CARD_ELEMENT.max * 2 + 100);
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text(&long)
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        let text_els: Vec<_> = elements.iter().filter(|e| e["tag"] == "markdown").collect();
        assert!(
            text_els.len() >= 3,
            "long text must split into multiple elements, got {}: {}",
            text_els.len(),
            card
        );
        // No element exceeds cola's per-element budget, and NOTHING is
        // truncated — the full text is preserved across the elements.
        for el in &text_els {
            let content = el["content"].as_str().unwrap();
            assert!(
                content.chars().count() <= budget::CARD_ELEMENT.max,
                "element over cap: {} chars",
                content.chars().count()
            );
        }
        let joined: String = text_els.iter().map(|e| e["content"].as_str().unwrap()).collect();
        assert_eq!(joined, long, "all text must be preserved, none truncated");
    }

    #[test]
    fn short_text_is_not_truncated() {
        let card = CardBuilder::new()
            .with_state(CardState::Done)
            .with_text("short reply")
            .build();
        let elements = card["body"]["elements"].as_array().unwrap();
        let text_el = elements.iter().find(|e| e["tag"] == "markdown").unwrap();
        assert_eq!(text_el["content"].as_str().unwrap(), "short reply");
    }
}
