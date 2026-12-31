use crate::bridge::handler::CardActionResult;
use crate::bridge::pollers::result_card;

/// One pending question request's whole in-flight state: what the AI asked,
/// where the request lives, the finalized answers and the live multi-select
/// toggles. One entry per request replaces the four parallel maps that had to
/// be mutated in lockstep — a missed map used to be a silent bug.
pub struct QuestionState {
    /// The full request, kept so its card can be rebuilt with partial answers.
    request: crate::backend::types::QuestionRequest,
    /// Owning directory, recorded where the poll loop knows it. The question
    /// card's `name` no longer carries the directory (Feishu caps `name` at
    /// 100 chars), so a value-less form-submit callback re-resolves it here
    /// (sub-task child sessions aren't in the Session Mapping — pitfall `child-session-permissions`).
    dir: String,
    /// FINAL answers: `answers[i]` is `None` until question `i` is finalized.
    /// A request is only submitted once every slot is filled (or the user
    /// clicks "submit/skip").
    answers: Vec<Option<Vec<String>>>,
    /// LIVE multi-select toggles, kept SEPARATE from `answers` so an
    /// in-progress multi-select (labels toggled but not yet confirmed) never
    /// counts as answered — the request can only auto-submit once every
    /// question is finalized (single-select clicked, multi-select confirmed).
    toggles: Vec<Option<Vec<String>>>,
    /// The question the reader last switched to (issue #917 part 3). The card
    /// renders exactly one question open at a time (ADR-0093), and the switch
    /// submit picks which — the first unanswered one until the reader chooses.
    /// Only honoured while that question is still unanswered, so answering it
    /// opens the next one instead of leaving a finalized question "open".
    open: usize,
    /// Each question's option-list page (zero-based), independent of the
    /// question page and the open question. Clamped by the renderer and
    /// `refresh`; cleared when a question is answered.
    option_pages: Vec<usize>,
    /// Bumped on every change this state makes. The snapshot wrapper asks "did
    /// THIS click change the state?" by comparing it before and after, which is
    /// precise where diffing the whole card's state is not: a concurrent click
    /// that changed another slot must not make a no-op look like a mutation.
    revision: u64,
    /// Unsubmitted text the reader typed into each question's custom-answer box
    /// before switching away. Feishu keeps an input's text in the client only —
    /// every repaint rebuilds `body.elements` — so a switch (a submit, so the
    /// text arrives with it) records it here and the next render seeds the box
    /// with `default_value`. Cleared when the question is answered, since a
    /// finalized question renders no input.
    drafts: Vec<String>,
}

/// The initial draft a typed field starts with from its schema default.
fn default_draft(question: &crate::backend::types::QuestionInfo) -> String {
    use crate::backend::types::FormFieldKind;
    if question.masked
        || !matches!(
            question.kind,
            FormFieldKind::String | FormFieldKind::Number | FormFieldKind::Integer
        )
    {
        return String::new();
    }
    question
        .default_value
        .as_ref()
        .map(crate::backend::types::FormValue::to_strings)
        .and_then(|mut values| (!values.is_empty()).then(|| values.remove(0)))
        .unwrap_or_default()
}

/// The most characters a question's draft may hold: the answer box's own
/// `max_length`, which only the CLIENT enforces — the bridge caps it again so a
/// stale or hand-made submit cannot seed a value every later repaint must render
/// (and cannot seed a numeric box past its shorter limit).
fn draft_max_chars(index: usize, request: &crate::backend::types::QuestionRequest) -> usize {
    use crate::backend::types::FormFieldKind;
    match request.questions.get(index).map(|q| q.kind) {
        Some(FormFieldKind::Number | FormFieldKind::Integer) => {
            crate::feishu::card::question::NUMERIC_INPUT_MAX_CHARS
        }
        _ => crate::feishu::card::question::CUSTOM_INPUT_MAX_CHARS,
    }
}

/// What a question block paints: the display selection per slot, which
/// questions are finalized, which one is open and the unsubmitted draft in its
/// box. The flow builds ONE of these per click and hands the same four facts to
/// every render seam (standalone card, inline block, the clicked card's ack).
///
/// The seams take the slices, not this type: `feishu` renders the card and must
/// not depend on `bridge` types (the dependency runs the other way), so the
/// bridge unpacks the paint at the boundary. Keep the field meanings here and
/// the card layer's own vocabulary in `feishu::card::question`.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct QuestionPaint {
    pub display: Vec<Option<Vec<String>>>,
    pub done: Vec<bool>,
    pub open: usize,
    pub drafts: Vec<String>,
    pub option_pages: Vec<usize>,
}

impl QuestionPaint {
    /// The state of a request nothing was remembered for (a restart, or a
    /// snapshot of a request whose state was never seeded): all open, first
    /// question shown.
    pub(crate) fn blank(n: usize) -> Self {
        Self {
            display: vec![None; n],
            done: vec![false; n],
            open: 0,
            drafts: vec![String::new(); n],
            option_pages: vec![0; n],
        }
    }
}

/// What a click on one question's option-page control did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OptionPageMove {
    /// The question now paints the requested option page.
    Opened,
    /// The question already paints that page (a double tap or same-page click).
    Unchanged,
    /// A finalized question, or an index/target no current card can name.
    Unavailable,
}

impl QuestionState {
    pub(crate) fn new(request: crate::backend::types::QuestionRequest, dir: String) -> Self {
        let slots = vec![None; request.questions.len()];
        let drafts = request.questions.iter().map(default_draft).collect::<Vec<_>>();
        let option_pages = vec![0; request.questions.len()];
        Self {
            request,
            dir,
            answers: slots.clone(),
            toggles: slots,
            open: 0,
            option_pages,
            drafts,
            revision: 0,
        }
    }

    /// Update the remembered request/dir in place, keeping recorded answers and
    /// toggles: a re-armed follow or a re-claim must not wipe what the user
    /// already selected.
    pub(crate) fn refresh(&mut self, request: &crate::backend::types::QuestionRequest, dir: &str) {
        self.request = request.clone();
        self.dir = dir.to_string();
        self.answers.resize(request.questions.len(), None);
        self.toggles.resize(request.questions.len(), None);
        self.drafts.resize(request.questions.len(), String::new());
        self.option_pages.resize(request.questions.len(), 0);
        for (index, page) in self.option_pages.iter_mut().enumerate() {
            let pages = request.questions.get(index).map_or(1, |q| {
                crate::feishu::card::question::option_page_count(q.options.len())
            });
            *page = (*page).min(pages - 1);
        }
        if self.open >= request.questions.len() {
            self.open = 0;
        }
    }

    /// The question the card renders open (ADR-0093, issue #917 part 3): the
    /// reader's chosen one while it is still unanswered, otherwise the first
    /// unanswered one. `None` when every question is finalized. Delegates to
    /// the renderer's own resolver ([`crate::feishu::card::question::open_index`])
    /// so the state, the card and the typed-answer freeze cannot disagree about
    /// which question is open.
    pub(crate) fn open(&self) -> Option<usize> {
        let done: Vec<bool> = self.answers.iter().map(Option::is_some).collect();
        crate::feishu::card::question::open_index(done.len(), &done, self.open)
    }

    /// Record the text a switch submit carried for question `index`. A draft
    /// for a finalized question is dropped: the reader cannot be typing into a
    /// field the card no longer renders. The text is capped at the box's own
    /// limit: the input's `max_length` is enforced by the CLIENT, so a stale or
    /// hand-made submit could otherwise park an arbitrarily large string here,
    /// and every later repaint would render it back into the card's JSON.
    pub(crate) fn record_draft(&mut self, index: usize, text: &str) {
        if index >= self.drafts.len()
            || self.answers[index].is_some()
            || self.request.questions.get(index).is_some_and(|q| q.masked)
        {
            return;
        }
        let cap = draft_max_chars(index, &self.request);
        let text: String = text.chars().take(cap).collect();
        if self.drafts[index] != text {
            self.drafts[index] = text;
            self.revision += 1;
        }
    }

    /// Open question `target` (the switch submit's destination). Refused — with
    /// no state change — for an out-of-range or already-finalized question,
    /// which only a stale card can name. Returns whether the card must repaint.
    pub(crate) fn switch_open(&mut self, target: usize) -> bool {
        if target >= self.answers.len() || self.answers[target].is_some() || self.open() == Some(target) {
            return false;
        }
        self.open = target;
        self.revision += 1;
        true
    }

    /// Turn one question's option list to `target`. An unchanged, out-of-range
    /// or finalized target is refused with no state change, like a stale
    /// question switch.
    pub(crate) fn switch_option_page(&mut self, index: usize, target: usize) -> OptionPageMove {
        let Some(question) = self.request.questions.get(index) else {
            return OptionPageMove::Unavailable;
        };
        if self.answers.get(index).is_some_and(|answer| answer.is_some()) {
            return OptionPageMove::Unavailable;
        }
        let pages = crate::feishu::card::question::option_page_count(question.options.len());
        if target >= pages {
            return OptionPageMove::Unavailable;
        }
        let Some(page) = self.option_pages.get_mut(index) else {
            return OptionPageMove::Unavailable;
        };
        if *page == target {
            return OptionPageMove::Unchanged;
        }
        *page = target;
        self.revision += 1;
        OptionPageMove::Opened
    }

    /// The full request, for rebuilding its card with partial answers.
    pub(crate) fn request(&self) -> &crate::backend::types::QuestionRequest {
        &self.request
    }

    /// The number of changes this state has made (see the field's doc).
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Everything the card paints, in one value (see [`QuestionPaint`]).
    pub(crate) fn paint(&self) -> QuestionPaint {
        let (_, display, done) = self.merge();
        let drafts = self
            .drafts
            .iter()
            .enumerate()
            .map(|(index, draft)| {
                if self.request.questions.get(index).is_some_and(|q| q.masked) {
                    String::new()
                } else {
                    draft.clone()
                }
            })
            .collect();
        QuestionPaint {
            display,
            done,
            open: self.open,
            drafts,
            option_pages: self.option_pages.clone(),
        }
    }

    /// Restore a persisted [`QuestionPaint`] without repainting the card. A
    /// Location Form's live card keeps its 已选 markers across a restart; this
    /// rebuilds the split the card's next confirm/submit reads, so the answer
    /// it sends agrees with what the Host sees (ADR-0103). A paint whose shape
    /// does not match this request is discarded wholesale rather than partially
    /// applied: a state built for another request must never become this one's.
    pub(crate) fn restore_paint(&mut self, paint: QuestionPaint) {
        let n = self.answers.len();
        if paint.display.len() != n || paint.done.len() != n {
            return;
        }
        for index in 0..n {
            if paint.done[index] {
                // A finalized slot: the displayed values ARE the final answer
                // (an empty list is a confirmed "不选").
                self.answers[index] = Some(paint.display[index].clone().unwrap_or_default());
                self.toggles[index] = None;
            } else {
                self.answers[index] = None;
                self.toggles[index] = paint.display[index].clone();
            }
        }
        self.open = paint.open.min(n.saturating_sub(1));
        self.drafts = (0..n)
            .map(|index| paint.drafts.get(index).cloned().unwrap_or_default())
            .collect();
        self.option_pages = (0..n)
            .map(|index| {
                let pages = self.request.questions.get(index).map_or(1, |q| {
                    crate::feishu::card::question::option_page_count(q.options.len())
                });
                paint.option_pages.get(index).copied().unwrap_or(0).min(pages - 1)
            })
            .collect();
        self.revision += 1;
    }

    /// The owning directory, used as the delivery fallback when a card
    /// callback carries none.
    pub(crate) fn dir(&self) -> &str {
        &self.dir
    }

    /// The FINAL answers, one slot per question (`None` = still open).
    pub(crate) fn answers(&self) -> &[Option<Vec<String>>] {
        &self.answers
    }

    pub(crate) fn len(&self) -> usize {
        self.request.questions.len()
    }

    pub(crate) fn is_multi(&self, index: usize) -> bool {
        self.request.questions.get(index).is_some_and(|q| q.is_multi())
    }

    /// Record a single-select answer (replaces any previous one). The revision
    /// moves only when the slot really changed: a duplicate click must not look
    /// like a mutation, or the snapshot would repaint for it and recreate every
    /// input on the card.
    pub(crate) fn record_answer(&mut self, index: usize, answer: &str) {
        if index < self.answers.len() {
            let next = vec![answer.to_string()];
            if self.answers[index].as_ref() == Some(&next) {
                return;
            }
            self.answers[index] = Some(next);
            // The typed text (if any) is now the answer: the card renders no
            // input for a finalized question, so a kept draft could only
            // resurface as a stale box.
            self.drafts[index].clear();
            if let Some(page) = self.option_pages.get_mut(index) {
                *page = 0;
            }
            self.revision += 1;
        }
    }

    /// Toggle a label in an open multi-select: add if absent, remove if
    /// present. Removing the last label reverts the slot to `None` (the
    /// question is open again).
    pub(crate) fn record_toggle(&mut self, index: usize, answer: &str) {
        // A finalized question renders no toggles: a late click landing on it
        // must not move a hidden slot (and must not count as a mutation, or the
        // snapshot would repaint and recreate an open box).
        if index >= self.toggles.len() || self.answers[index].is_some() {
            return;
        }
        let empty = {
            let set = self.toggles[index].get_or_insert_with(Vec::new);
            if let Some(pos) = set.iter().position(|l| l == answer) {
                set.remove(pos);
            } else {
                set.push(answer.to_string());
            }
            set.is_empty()
        };
        if empty {
            self.toggles[index] = None;
        }
        self.revision += 1;
    }

    /// Append a typed custom label to an open multi-select (never removes; a
    /// duplicate is a no-op). Removal has its own affordance: the rendered
    /// Custom Answer button re-enters as a normal toggle (`reply: "answer"`).
    pub(crate) fn record_append(&mut self, index: usize, answer: &str) {
        if index >= self.toggles.len() || self.answers[index].is_some() {
            return;
        }
        let set = self.toggles[index].get_or_insert_with(Vec::new);
        let added = !set.iter().any(|l| l == answer);
        if added {
            set.push(answer.to_string());
        }
        // The typed text is now a selected entry, so the box starts empty for
        // the next custom answer instead of re-offering what was just added.
        let cleared = self.drafts.get(index).is_some_and(|draft| !draft.is_empty());
        if let Some(draft) = self.drafts.get_mut(index) {
            draft.clear();
        }
        // A deduped add with nothing to clear changed nothing.
        if added || cleared {
            self.revision += 1;
        }
    }

    /// Lock the live toggles of question `index` into its final answer (empty
    /// allowed — "不选"). A stale confirm of an already-finalized question is a
    /// no-op, never overwriting the locked answer.
    pub(crate) fn confirm(&mut self, index: usize) {
        if index >= self.answers.len() || self.answers[index].is_some() {
            return;
        }
        self.answers[index] = Some(self.toggles[index].take().unwrap_or_default());
        if let Some(draft) = self.drafts.get_mut(index) {
            draft.clear();
        }
        if let Some(page) = self.option_pages.get_mut(index) {
            *page = 0;
        }
        self.revision += 1;
    }

    /// Whether `answer` is currently in the live toggles for one question.
    /// Read BEFORE recording so the caller can name the outcome in the toast.
    pub(crate) fn toggle_selected(&self, index: usize, answer: &str) -> bool {
        self.toggles
            .get(index)
            .and_then(|slot| slot.as_ref())
            .is_some_and(|labels| labels.iter().any(|l| l == answer))
    }

    /// What the card should display: `display[i]` is the locked answer for
    /// finalized questions or the live toggles of an open multi-select;
    /// `done[i]` marks finalized questions. Returns `(count, display, done)`
    /// where `count` counts FINAL answers only — in-progress toggles never
    /// drive auto-submit.
    pub(crate) fn merge(&self) -> (usize, Vec<Option<Vec<String>>>, Vec<bool>) {
        let n = self.answers.len();
        let mut display = vec![None; n];
        let mut done = vec![false; n];
        let mut count = 0;
        let display_labels = |index: usize, labels: &[String]| {
            if self.request.questions.get(index).is_some_and(|q| q.masked) {
                vec![crate::backend::types::MASKED_ANSWER_DISPLAY.to_string()]
            } else {
                labels.to_vec()
            }
        };
        for i in 0..n {
            if let Some(labels) = &self.answers[i] {
                display[i] = Some(display_labels(i, labels));
                done[i] = true;
                count += 1;
            } else if let Some(labels) = &self.toggles[i] {
                display[i] = Some(display_labels(i, labels));
            }
        }
        (count, display, done)
    }
}

/// What one multi-select interaction did to the selection: an option or Custom
/// Answer added, one removed, or a Custom Answer that was already selected
/// (append dedupes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MultiOutcome {
    Added,
    Removed,
    Duplicate,
}

/// Toast after a question-card interaction. A multi-select add, removal and
/// deduped custom each name what happened, so the user can tell "added" from
/// "was already there" without re-reading the card; 确定该题 reports how many
/// questions are still left, and a single-select answer reports how many remain.
pub(crate) fn action_toast(reply: &str, remaining: usize, outcome: Option<MultiOutcome>) -> String {
    if reply == "confirm" {
        return format!("已确定该题，还有 {} 题未答", remaining);
    }
    match outcome {
        Some(MultiOutcome::Duplicate) => "该选项已在已选中".to_string(),
        Some(MultiOutcome::Removed) => "已移除选项".to_string(),
        // A typed custom answer is its own kind of add; an option click is just
        // an option.
        Some(MultiOutcome::Added) if reply == "custom" => "已添加自定义答案".to_string(),
        Some(MultiOutcome::Added) => "已添加选项".to_string(),
        None => answer_recorded_toast(remaining),
    }
}

/// Toast after recording a single-select answer, with how many questions are
/// still open.
fn answer_recorded_toast(remaining: usize) -> String {
    format!("已记录答案，还有 {} 题未答", remaining)
}

/// The generic "already answered" replay a losing question click gets when the
/// winning click's result is not recorded yet (it is still in flight).
///
/// An inline replay keeps the streaming card (it re-renders itself on the next
/// poll), so the TOAST is the click's only feedback: an ack carrying neither a
/// card nor a toast reaches Feishu as an empty result, and the card looks dead.
pub(crate) fn question_replay_card(inline: bool) -> CardActionResult {
    let mut r = result_card("✅ 已回答", "green", "已提交 AI 的问题答案。");
    if inline {
        r.card = None;
        r.toast = Some("已提交 AI 的问题答案".to_string());
    }
    r
}

/// The truthful result for a click cola cannot classify: the state is gone and
/// the directory was never listed successfully (fresh process before the first
/// sweep, failing lists, unknown directory). The request may or may not be
/// resolved — the card must not claim either way.
pub(crate) fn stale_question_card(inline: bool) -> CardActionResult {
    let mut r = result_card("❓ 卡片已失效", "grey", "此问答卡片已失效，请使用最新卡片作答。");
    if inline {
        r.card = None;
    }
    r.toast = Some("此卡片已失效".to_string());
    r
}

/// Body of the completion card for a standalone question request: EVERY
/// question with the answer(s) the user gave, so the finished card keeps the
/// full Q&A instead of echoing only the last clicked answer (which used to be
/// mislabeled "AI 的问题是：<answer>"). Empty answer slots (skipped via
/// submit/skip) render as 未作答; option values render as their display labels.
pub(crate) fn qa_completion_body(
    questions: &[crate::backend::types::QuestionInfo],
    answers: &[Option<Vec<String>>],
) -> String {
    let mut lines: Vec<String> = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        let answer = answers.get(i).and_then(|slot| slot.as_ref());
        lines.push(format!("**{}. {}**", i + 1, q.title()));
        lines.push(match answer.filter(|a| !a.is_empty()) {
            Some(values) => format!("👉 {}", q.display_values(values).join("、")),
            None => "（未作答）".to_string(),
        });
    }
    if lines.is_empty() {
        "已提交 AI 的问题答案。".to_string()
    } else {
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A replay of an already-answered click must still carry feedback. The
    /// inline form once returned NEITHER a card nor a toast, so Feishu acked
    /// the callback with an empty result and the card did nothing at all — the
    /// shape that hid a dead question click for a whole request id (issue
    /// #896).
    #[test]
    fn the_already_answered_replay_is_never_an_empty_ack() {
        let inline = question_replay_card(true);
        assert!(
            inline.card.is_none(),
            "the streaming card stays in place and re-renders itself"
        );
        assert!(
            inline.toast.is_some(),
            "the toast is an inline replay's only feedback"
        );
        let standalone = question_replay_card(false);
        assert!(
            standalone.card.is_some(),
            "a standalone replay re-serves a result card"
        );
    }

    /// A state with one question per `multi` flag (other fields irrelevant to
    /// the transitions under test).
    fn state_with(multi: &[bool]) -> QuestionState {
        let questions = multi
            .iter()
            .enumerate()
            .map(|(i, m)| crate::backend::types::QuestionInfo {
                question: format!("q{i}"),
                header: String::new(),
                options: vec![],
                kind: if *m {
                    crate::backend::types::FormFieldKind::Multiselect
                } else {
                    crate::backend::types::FormFieldKind::String
                },
                custom: None,
                ..Default::default()
            })
            .collect();
        QuestionState::new(
            crate::backend::types::QuestionRequest {
                id: "q1".into(),
                session_id: "ses_1".into(),
                questions,
                ..Default::default()
            },
            "/work".into(),
        )
    }

    #[test]
    fn record_answer_starts_empty_and_fills_slots() {
        let mut state = state_with(&[false, false]);
        // First answer, index 0 of 2.
        state.record_answer(0, "main");
        assert_eq!(state.answers, vec![Some(vec!["main".to_string()]), None]);
        assert_eq!(state.merge().0, 1);
        // Second answer, index 1 → all filled.
        state.record_answer(1, "dev");
        assert_eq!(
            state.answers,
            vec![Some(vec!["main".to_string()]), Some(vec!["dev".to_string()])]
        );
        assert_eq!(state.merge().0, 2);
    }

    #[test]
    fn record_answer_replacing_a_slot_keeps_count_stable() {
        let mut state = state_with(&[false, false]);
        state.record_answer(0, "a");
        state.record_answer(1, "b");
        // Re-answering slot 0 replaces it without changing the count.
        state.record_answer(0, "c");
        assert_eq!(
            state.answers,
            vec![Some(vec!["c".to_string()]), Some(vec!["b".to_string()])]
        );
        assert_eq!(state.merge().0, 2);
    }

    #[test]
    fn record_answer_out_of_range_index_is_ignored() {
        let mut state = state_with(&[false, false]);
        state.record_answer(99, "x");
        assert_eq!(state.answers, vec![None, None]);
        assert_eq!(state.merge().0, 0);
    }

    /// A persisted paint whose shape does not match the request is discarded
    /// wholesale: a state built for another form must never partially become
    /// this one's.
    #[test]
    fn restore_paint_rejects_a_shape_mismatch() {
        let mut state = state_with(&[false, false]);
        state.record_answer(1, "kept");
        state.restore_paint(QuestionPaint {
            display: vec![Some(vec!["wrong".into()])],
            done: vec![true],
            open: 0,
            drafts: vec!["draft".into()],
            option_pages: vec![0, 0],
        });
        assert_eq!(
            state.answers,
            vec![None, Some(vec!["kept".to_string()])],
            "no slot is overwritten by a mismatched paint"
        );
        assert_eq!(state.toggles, vec![None, None]);
    }

    #[test]
    fn remember_refresh_keeps_recorded_answers() {
        // A re-armed follow or re-claim refreshes request/dir in place; the
        // user's recorded selection survives.
        let mut state = state_with(&[false]);
        state.record_answer(0, "a");
        state.refresh(&state.request.clone(), "/new");
        assert_eq!(state.dir, "/new");
        assert_eq!(state.answers, vec![Some(vec!["a".to_string()])]);
    }

    #[test]
    fn is_multi_reads_the_question_flag() {
        let state = state_with(&[false, true]);
        assert!(!state.is_multi(0));
        assert!(state.is_multi(1));
        assert!(!state.is_multi(99));
    }

    #[test]
    fn record_toggle_adds_then_removes_labels() {
        let mut state = state_with(&[true]);
        // First toggle adds the label.
        state.record_toggle(0, "a");
        assert_eq!(state.toggles, vec![Some(vec!["a".to_string()])]);
        // Second toggle accumulates a second label.
        state.record_toggle(0, "b");
        assert_eq!(state.toggles, vec![Some(vec!["a".to_string(), "b".to_string()])]);
        // Toggling one off keeps the other.
        state.record_toggle(0, "a");
        assert_eq!(state.toggles, vec![Some(vec!["b".to_string()])]);
        // Toggling the last off reverts the slot to None (question open again).
        state.record_toggle(0, "b");
        assert_eq!(state.toggles, vec![None]);
        // An unconfirmed toggle never counts as a final answer.
        assert_eq!(state.merge().0, 0);
    }

    #[test]
    fn record_toggle_out_of_range_index_is_ignored() {
        let mut state = state_with(&[true, true]);
        state.record_toggle(99, "x");
        assert_eq!(state.toggles, vec![None, None]);
    }

    #[test]
    fn record_append_adds_but_never_toggles_away() {
        let mut state = state_with(&[true]);
        // First custom answer adds the label.
        state.record_append(0, "自定");
        assert_eq!(state.toggles, vec![Some(vec!["自定".to_string()])]);
        // Re-adding the same custom label is a no-op (deduped).
        state.record_append(0, "自定");
        assert_eq!(state.toggles, vec![Some(vec!["自定".to_string()])]);
        // A second custom label accumulates.
        state.record_append(0, "另一个");
        assert_eq!(
            state.toggles,
            vec![Some(vec!["自定".to_string(), "另一个".to_string()])]
        );
    }

    #[test]
    fn record_append_out_of_range_index_is_ignored() {
        let mut state = state_with(&[true, true]);
        state.record_append(99, "x");
        assert_eq!(state.toggles, vec![None, None]);
    }

    #[test]
    fn merge_separates_done_from_in_progress_toggles() {
        // Q0 answered (single-select), Q1 toggled (multi, in progress).
        let mut state = state_with(&[false, true]);
        state.record_answer(0, "/a");
        state.record_toggle(1, "苹果");
        let (count, display, done) = state.merge();
        // Only the finalized question counts toward submit.
        assert_eq!(count, 1);
        assert_eq!(done, vec![true, false]);
        // Display shows the locked answer AND the live toggles.
        assert_eq!(
            display,
            vec![Some(vec!["/a".to_string()]), Some(vec!["苹果".to_string()])]
        );
    }

    #[test]
    fn merge_confirmed_multi_select_counts_as_done() {
        // A confirmed multi-select moves its toggles into the final answers.
        let mut state = state_with(&[true]);
        state.record_toggle(0, "苹果");
        state.record_toggle(0, "香蕉");
        state.confirm(0);
        assert_eq!(
            state.answers,
            vec![Some(vec!["苹果".to_string(), "香蕉".to_string()])]
        );
        assert_eq!(state.toggles, vec![None]);
        let (count, display, done) = state.merge();
        assert_eq!(count, 1);
        assert_eq!(done, vec![true]);
        assert_eq!(display, vec![Some(vec!["苹果".to_string(), "香蕉".to_string()])]);
    }

    #[test]
    fn confirm_locks_toggles_and_a_stale_confirm_is_a_no_op() {
        let mut state = state_with(&[true]);
        // Confirming with nothing toggled is the "不选" path: an empty answer.
        state.confirm(0);
        assert_eq!(state.answers, vec![Some(Vec::new())]);
        let revision = state.revision();
        // A finalized question's toggles are dead: a late click must not move a
        // hidden slot (that hidden move is what made a stale click look like a
        // mutation and repaint the card), and a stale confirm stays a no-op.
        state.record_toggle(0, "苹果");
        state.confirm(0);
        assert_eq!(state.answers, vec![Some(Vec::new())]);
        assert_eq!(state.toggles, vec![None], "a done question takes no toggles");
        assert_eq!(state.revision(), revision, "and nothing counts as a change");
    }

    #[test]
    fn toggle_selected_reads_the_live_toggles() {
        let mut state = state_with(&[true, true]);
        assert!(!state.toggle_selected(0, "a"));
        state.record_toggle(0, "a");
        assert!(state.toggle_selected(0, "a"));
        assert!(!state.toggle_selected(0, "b"));
        // A different question index is a different selection.
        assert!(!state.toggle_selected(1, "a"));
        // Exact match only — a custom answer with the same prefix is not it.
        state.record_append(1, "a b");
        assert!(state.toggle_selected(1, "a b"));
        assert!(!state.toggle_selected(1, "a"));
    }

    #[test]
    fn action_toast_names_each_outcome() {
        assert_eq!(
            action_toast("custom", 1, Some(MultiOutcome::Added)),
            "已添加自定义答案"
        );
        assert_eq!(action_toast("answer", 1, Some(MultiOutcome::Added)), "已添加选项");
        assert_eq!(
            action_toast("answer", 1, Some(MultiOutcome::Removed)),
            "已移除选项"
        );
        assert_eq!(
            action_toast("custom", 1, Some(MultiOutcome::Duplicate)),
            "该选项已在已选中"
        );
        assert_eq!(action_toast("confirm", 2, None), "已确定该题，还有 2 题未答");
        // A single-select click keeps its remaining-questions count.
        assert_eq!(action_toast("answer", 1, None), "已记录答案，还有 1 题未答");
    }

    /// Issue #917 part 3: the reader picks which question is open, and the
    /// card keeps the text typed into the one they switched away from.
    #[test]
    fn switching_moves_the_open_question_and_keeps_the_draft() {
        let mut state = state_with(&[false, false, false]);
        assert_eq!(state.open(), Some(0), "the first unanswered one opens");
        state.record_draft(0, "草稿一");
        assert!(state.switch_open(2), "a fold switches to its question");
        assert_eq!(state.open(), Some(2));
        assert_eq!(state.paint().drafts[0], "草稿一", "the draft survives");
        // Switching to the question already open changes nothing.
        assert!(!state.switch_open(2));
        // Answering the open one opens the next unanswered, not question 0.
        state.record_answer(2, "/a3");
        assert_eq!(state.open(), Some(0), "0 is still unanswered");
        state.record_answer(0, "/a1");
        assert_eq!(state.open(), Some(1), "the first unanswered one");
        state.record_answer(1, "/a2");
        assert_eq!(state.open(), None, "nothing left to open");
    }

    /// A stale card can name a finalized question, an index past the end, or
    /// the open one: every one of those is a no-op with no repaint.
    fn state_with_option_counts(counts: &[usize]) -> QuestionState {
        let questions = counts
            .iter()
            .enumerate()
            .map(|(q, &options)| crate::backend::types::QuestionInfo {
                question: format!("q{q}"),
                header: String::new(),
                options: (0..options)
                    .map(|i| crate::backend::types::QuestionOption {
                        label: format!("/a{i}"),
                        ..Default::default()
                    })
                    .collect(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            })
            .collect();
        QuestionState::new(
            crate::backend::types::QuestionRequest {
                id: "q1".into(),
                session_id: "ses_1".into(),
                questions,
                ..Default::default()
            },
            "/work".into(),
        )
    }

    #[test]
    fn switch_option_page_moves_and_refuses_bad_targets() {
        let mut state = state_with_option_counts(&[25]);
        let before = state.revision();
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Opened);
        assert_eq!(state.paint().option_pages, vec![2]);
        assert_eq!(state.revision(), before + 1);
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Unchanged);
        assert_eq!(state.revision(), before + 1);
        assert_eq!(state.switch_option_page(0, 3), OptionPageMove::Unavailable);
        assert_eq!(state.switch_option_page(9, 0), OptionPageMove::Unavailable);
        assert_eq!(state.paint().option_pages, vec![2]);
    }

    #[test]
    fn switch_option_page_refuses_a_finalized_question_and_resets_its_page() {
        let mut state = state_with_option_counts(&[25]);
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Opened);
        state.record_answer(0, "/a0");
        assert_eq!(state.paint().option_pages, vec![0], "the finalized page resets");
        assert_eq!(state.switch_option_page(0, 1), OptionPageMove::Unavailable);
    }

    #[test]
    fn refresh_clamps_option_page_to_the_shorter_list() {
        let mut state = state_with_option_counts(&[25]);
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Opened);
        let shorter = crate::backend::types::QuestionRequest {
            id: "q1".into(),
            session_id: "ses_1".into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "q0".into(),
                header: String::new(),
                options: (0..5)
                    .map(|i| crate::backend::types::QuestionOption {
                        label: format!("/a{i}"),
                        ..Default::default()
                    })
                    .collect(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        state.refresh(&shorter, "/work");
        assert_eq!(state.paint().option_pages, vec![0]);
    }

    #[test]
    fn switching_questions_preserves_each_questions_option_page() {
        let mut state = state_with_option_counts(&[25, 25]);
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Opened);
        assert!(state.switch_open(1));
        assert!(state.switch_open(0));
        assert_eq!(
            state.paint().option_pages,
            vec![2, 0],
            "each question keeps its own option page across switches"
        );
    }

    #[test]
    fn restore_paint_round_trips_option_pages_and_clamps_them() {
        let mut state = state_with_option_counts(&[25]);
        assert_eq!(state.switch_option_page(0, 2), OptionPageMove::Opened);
        let paint = state.paint();
        let request = state.request().clone();
        let mut restored = QuestionState::new(request, "/work".into());
        restored.restore_paint(paint);
        assert_eq!(restored.paint().option_pages, vec![2]);
        let mut clamped = QuestionState::new(state.request().clone(), "/work".into());
        clamped.restore_paint(QuestionPaint {
            display: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            option_pages: vec![99],
        });
        assert_eq!(clamped.paint().option_pages, vec![2]);
    }

    #[test]
    fn switch_open_refuses_a_done_out_of_range_or_current_target() {
        let mut state = state_with(&[false, false]);
        state.record_answer(1, "b");
        assert!(!state.switch_open(1), "an answered question cannot open");
        assert!(!state.switch_open(9), "an index past the end cannot open");
        assert!(!state.switch_open(0), "question 0 is already open");
        assert_eq!(state.open(), Some(0));
    }

    /// The draft cap: the box's `max_length` is client-side, so a stale or
    /// hand-made submit must not park an unbounded string that every later
    /// repaint renders back into the card.
    #[test]
    fn a_draft_is_capped_at_the_box_limit() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let cap = crate::feishu::card::question::CUSTOM_INPUT_MAX_CHARS;
        let mut state = state_with(&[false]);
        let long = "字".repeat(cap + 500);
        state.record_draft(0, &long);
        assert_eq!(
            state.paint().drafts[0].chars().count(),
            cap,
            "an oversized draft is clipped, not stored whole"
        );
        state.record_draft(0, "短的");
        assert_eq!(state.paint().drafts[0], "短的", "a normal draft is kept verbatim");

        // A numeric field's box is shorter, so its cap is too: a hand-made
        // submit must not seed a `default_value` past that limit.
        let numeric = QuestionState::new(
            crate::backend::types::QuestionRequest {
                id: "q".into(),
                session_id: "s".into(),
                questions: vec![QuestionInfo {
                    kind: FormFieldKind::Integer,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/w".into(),
        );
        let mut numeric = numeric;
        numeric.record_draft(0, &"7".repeat(cap));
        assert_eq!(
            numeric.paint().drafts[0].chars().count(),
            crate::feishu::card::question::NUMERIC_INPUT_MAX_CHARS,
            "a numeric draft is capped at its own box"
        );
    }

    /// The draft belongs to an UNANSWERED question: a stale submit for a
    /// finalized one must not seed a box the card no longer renders.
    #[test]
    fn a_draft_is_recorded_only_while_its_question_is_open() {
        let mut state = state_with(&[false, false]);
        state.record_draft(1, "草稿");
        assert_eq!(state.paint().drafts[1], "草稿");
        state.record_answer(1, "b");
        assert_eq!(
            state.paint().drafts[1],
            "",
            "answering clears the draft: the question renders no box"
        );
        state.record_draft(1, "迟到");
        assert_eq!(state.paint().drafts[1], "", "a done question takes no draft");
    }

    /// A typed custom answer is CONSUMED by its submit: single-select locks it
    /// as the answer, a multi-select adds it to the selection. Either way the
    /// box must come back empty rather than re-offering the text.
    #[test]
    fn a_submitted_typed_answer_clears_its_draft() {
        let mut state = state_with(&[false, true]);
        state.record_draft(0, "自定一");
        state.record_answer(0, "自定一");
        assert_eq!(state.paint().drafts[0], "");
        state.record_draft(1, "自定二");
        state.record_append(1, "自定二");
        assert_eq!(state.paint().drafts[1], "", "the added entry is the answer");
        // A toggle is not a submission: the box keeps what was typed.
        state.record_draft(1, "还在打");
        state.record_toggle(1, "苹果");
        assert_eq!(state.paint().drafts[1], "还在打");
        // Confirming locks the selection, so the unsubmitted text goes too.
        state.confirm(1);
        assert_eq!(state.paint().drafts[1], "");
    }

    /// Masked fields keep their raw value only in `answers` for backend
    /// submission; every paint snapshot/draft/completion view is redacted.
    #[test]
    fn masked_question_state_and_completion_redact_the_value() {
        use crate::backend::types::{FormFieldKind, QuestionInfo, QuestionRequest};
        let masked = QuestionInfo {
            key: "password".into(),
            question: "密码".into(),
            header: "密码".into(),
            kind: FormFieldKind::String,
            required: true,
            masked: true,
            default_value: Some(crate::backend::types::FormValue::Text("default-secret".into())),
            ..Default::default()
        };
        let request = QuestionRequest {
            id: "q_secret".into(),
            session_id: "ses_1".into(),
            questions: vec![masked.clone()],
            ..Default::default()
        };
        let mut state = QuestionState::new(request, "/work".into());
        assert_eq!(
            state.paint().drafts,
            vec![String::new()],
            "no masked default draft"
        );
        state.record_draft(0, "typed-secret");
        assert_eq!(
            state.paint().drafts,
            vec![String::new()],
            "no masked draft retained"
        );
        state.record_answer(0, "hunter2");
        assert_eq!(
            state.answers(),
            &[Some(vec!["hunter2".to_string()])],
            "the backend payload still sees the exact value"
        );
        let paint = state.paint();
        assert_eq!(
            paint.display,
            vec![Some(vec![
                crate::backend::types::MASKED_ANSWER_DISPLAY.to_string()
            ])],
            "rendered/cached display is redacted"
        );
        let body = qa_completion_body(&[masked], &[Some(vec!["hunter2".into()])]);
        assert!(!body.contains("hunter2"), "{body}");
        assert!(body.contains("已隐藏"), "{body}");
    }

    #[test]
    fn question_state_presees_schema_default_drafts_for_typed_fields() {
        use crate::backend::types::{FormFieldKind, FormValue, QuestionInfo, QuestionRequest};
        let request = QuestionRequest {
            id: "q_default".into(),
            session_id: "ses_1".into(),
            questions: vec![
                QuestionInfo {
                    key: "name".into(),
                    kind: FormFieldKind::String,
                    default_value: Some(FormValue::Text("default name".into())),
                    ..Default::default()
                },
                QuestionInfo {
                    key: "count".into(),
                    kind: FormFieldKind::Integer,
                    default_value: Some(FormValue::Integer(7)),
                    ..Default::default()
                },
                QuestionInfo {
                    key: "flag".into(),
                    kind: FormFieldKind::Boolean,
                    default_value: Some(FormValue::Bool(true)),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let state = QuestionState::new(request, "/work".into());
        let paint = state.paint();
        assert_eq!(
            paint.drafts,
            vec!["default name".to_string(), "7".to_string(), String::new()]
        );
    }
}
