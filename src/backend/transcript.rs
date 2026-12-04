//! The Session Transcript: the neutral read of one Session (spec #332).
//!
//! The Bridge and the Platform consume only these views; backend protocol
//! field names stay inside the adapter's decoders (ADR-0053). A message's
//! identity and its server time travel together ([`TurnAnchor`]), so no caller
//! reassembles an anchor from backend fields.
//!
//! A failed turn is transcript content: the server records the failure on its
//! assistant message, and the async-native Turn derives the turn's error from
//! that field ([`TurnView::error`]) instead of a blocking prompt response.
//!
//! The transcript also carries the current generation's own interaction facts
//! (ADR-0059): each **Execution**'s durable boundary and outcome, each
//! **Wake**, and the **Background Tasks** still live at the end of the read.
//! They are typed here and empty on a generation that records none (V1), so no
//! flow re-derives them from message kinds or timestamps.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::file_content::FileContent;

/// One Session's normalized read: every message the backend reports, decoded
/// into typed views, in the order the backend returned them, plus the current
/// generation's interaction facts.
#[derive(Debug, Clone, Default)]
pub struct SessionTranscript {
    pub messages: Vec<TranscriptMessage>,
    /// The Execution boundaries the backend recorded, in the read's order
    /// (V2 reads `order=asc`, so oldest first; the decoder never re-sorts).
    /// Empty on a generation that records none (V1) and when no boundary is
    /// present — a shutdown writes none, and absence is tolerated, never
    /// invented.
    pub executions: Vec<Execution>,
    /// The Wakes the backend recorded, in the read's order (V2 reads
    /// `order=asc`, so oldest first; the decoder never re-sorts). Empty on a
    /// generation without them (V1).
    pub wakes: Vec<Wake>,
    /// The **Agent Runs** this read names (ADR-0105, spec #1057's P4): one per
    /// child agent, derived from the transcript's delegation calls. A launch
    /// naming no receiver creates none; a later call-keyed run fills
    /// `child_id` without moving `run_id`. Empty on a Session with no child
    /// agent. The live `activity` is filled by the Bridge's child read, since
    /// it is not a fact of the parent transcript.
    pub runs: Vec<AgentRun>,
    /// The Background Tasks still live at the end of the read: derived from the
    /// assistant tool parts that started them, with every matching Wake
    /// applied. Empty on a generation without them (V1).
    pub background_tasks: Vec<BackgroundTask>,
    /// The sessions that own a **running** background job in this read
    /// (ADR-0118's job list; its `descendants=true` query is what makes a
    /// child's job visible here): such a child is provably working even while
    /// its session reads idle.
    pub busy_sessions: std::collections::HashSet<String>,
    /// The Background Tasks the read retired while no Wake retired them: a
    /// **runtime reconciliation** read that reported a terminal end or no
    /// longer knows the task, a child-evidence read that concluded the
    /// subagent's own transcript, or the user's own cleanup click — every one
    /// derived by the run lifecycle owner
    /// ([`crate::backend::runs::RunLifecycle::retire`], ADR-0111). They have
    /// already
    /// left [`Self::background_tasks`], so the settle decision treats them as
    /// ended; the ledger renders each as a completion entry. Empty unless a
    /// reconciliation read, an evidence read or a cleanup ran.
    pub task_retirements: Vec<TaskRetirement>,
    /// The call ids of live Background Tasks a reconciliation read could not
    /// confirm as running (a subagent child the runtime reports inactive) while
    /// no Wake retired them. The ledger renders those rows as 状态待确认; the
    /// settle rule is deliberately unchanged (only a Wake or a positive
    /// terminal verdict retires a task). The adapter's overlay re-applies the
    /// previous reconciles' markers to every read, so a read the shared
    /// throttle did not spend a verdict on keeps them; only a verdict resolves
    /// one — `Running` clears it, and a task that leaves the live list drops
    /// it with its row.
    pub unconfirmed_tasks: std::collections::HashSet<String>,
    /// Whether the backend's read stopped at its own page cap with more
    /// content behind it (spec #561, review #569): the V2 projected-message
    /// read pages to `MAX_MESSAGE_PAGES` and returns what it has, so the
    /// neutral view must say the read is a PREFIX — a cursor inside it cannot
    /// prove the tail beyond the cap absent, and an ended projection must not
    /// settle on it. V1 reads are unbounded and always `false`.
    pub truncated: bool,
    /// The live shells' output windows a shared reconcile read established
    /// (spec #588, ticket #592), keyed by shell id: the last bounded lines
    /// under each running shell's ledger row. A shell the read spent nothing
    /// on has no key — its row keeps rendering the window a previous cycle
    /// established (the accumulator's own cache) — while [`ShellOutputRead`]
    /// carries the read's own outcome for the shells it did spend on. Empty on
    /// V1 and on every path that does not reconcile.
    pub shell_outputs: std::collections::HashMap<String, ShellOutputRead>,
    /// The message the client actually landed for an id cola submitted
    /// (ADR-0026): chosen submission id → the transcript message's own id.
    /// Empty on a generation whose messages carry the id cola chose (every
    /// OpenCode one). A client that assigns its own message ids — Codex —
    /// reports the pairing here (ADR-0092), because the Turn's anchor is found
    /// by the id cola submitted and that id is not the message's.
    pub submissions: std::collections::HashMap<String, MessageId>,
    /// The latest whole TODO list each Turn's user message owns. A backend
    /// that reports the list outside its transcript items (Codex's
    /// `turn/plan/updated`) stores it here so the card can render it as a
    /// tail section without inventing a tool call or timeline item.
    todo_lists: std::collections::HashMap<MessageId, TodoList>,
}

impl SessionTranscript {
    pub fn new(mut messages: Vec<TranscriptMessage>) -> Self {
        let runs = crate::backend::runs::derive_runs(&messages);
        // A report is an update to its run, and the launch panel is the record
        // of the request: once the client reports every run it launched
        // terminal, the panel settles with them (ADR-0108 §10). The settle is
        // the run lifecycle's projection, not the fold's write (ADR-0111 §2).
        crate::backend::runs::settle_reported_panels(&mut messages, &runs);
        Self {
            messages,
            runs,
            executions: Vec::new(),
            wakes: Vec::new(),
            background_tasks: Vec::new(),
            busy_sessions: std::collections::HashSet::new(),
            task_retirements: Vec::new(),
            unconfirmed_tasks: std::collections::HashSet::new(),
            truncated: false,
            shell_outputs: std::collections::HashMap::new(),
            submissions: std::collections::HashMap::new(),
            todo_lists: std::collections::HashMap::new(),
        }
    }

    /// Attach the client's own record of which message an id cola submitted
    /// landed as (ADR-0026, ADR-0092). Only a client that assigns its own
    /// message ids needs it; every OpenCode read leaves the map empty.
    pub fn with_submissions(mut self, submissions: std::collections::HashMap<String, MessageId>) -> Self {
        self.submissions = submissions;
        self
    }

    /// Attach the latest whole TODO list for the Turn anchored on `message_id`.
    pub fn with_todo_list(mut self, message_id: MessageId, todo: TodoList) -> Self {
        self.todo_lists.insert(message_id, todo);
        self
    }

    /// Attach the Execution boundaries the backend recorded. The V2 decoder
    /// builds a read through these, and a scripted bridge test sets the facts
    /// directly (the transcript is the one seam every flow consumes).
    pub fn with_executions(mut self, executions: Vec<Execution>) -> Self {
        self.executions = executions;
        self
    }

    /// Mark the read as a prefix the backend stopped at its page cap (spec
    /// #561, review #569): the ended projection's truncation rule reads this.
    /// The V2 adapter sets the field directly; this builder is for fixtures.
    #[cfg(test)]
    pub fn with_truncated(mut self) -> Self {
        self.truncated = true;
        self
    }

    /// Attach the Wakes the backend recorded.
    pub fn with_wakes(mut self, wakes: Vec<Wake>) -> Self {
        self.wakes = wakes;
        self
    }

    /// Whether the child's LATEST notice says its work is still outstanding
    /// (`state="running"`) for the run that started at `started_at` — OpenCode
    /// 2.3+ reports a subagent on every idle, so the last notice is the child's
    /// newest word and a pre-launch notice belongs to an earlier run. Such a
    /// report outranks terminal child evidence (issue #599): the child will
    /// resume when its own background work finishes.
    pub fn child_notice_pending(&self, child_id: &str, started_at: Option<i64>) -> bool {
        self.wakes
            .iter()
            .rev()
            .find(|wake| wake.child_id.as_deref() == Some(child_id))
            .is_some_and(|wake| wake.reports_pending_work() && !wake.predates(started_at))
    }

    /// Attach the Background Tasks still live at the end of the read.
    pub fn with_background_tasks(mut self, background_tasks: Vec<BackgroundTask>) -> Self {
        self.background_tasks = background_tasks;
        self
    }

    /// Whether `run` still lies inside the newest Turn's scope: a live run
    /// always does (its exit is owed), a terminal one only when a KNOWN start
    /// precedes the cutoff. A run with no start cannot be placed — the window
    /// that read it may have dropped its clock — so it is not history: only a
    /// dated start proves the run belongs to an earlier Turn. A same-second
    /// start counts as inside (ADR-0108 accepts that ambiguity).
    pub(crate) fn run_in_turn(run: &AgentRun, cutoff: Option<i64>) -> bool {
        run.is_live() || cutoff.is_none_or(|cut| run.started_at.is_none_or(|start| start >= cut))
    }

    /// Whether a live run has outlived the in-flight window with its child
    /// evidence still not concluded: no machine can end it (a child that died
    /// before its first turn answers `Unfinished` forever), so the Cleanup
    /// click is its exit.
    pub fn live_run_stale(&self, key: &str, now_ms: i64) -> bool {
        self.runs.iter().any(|run| {
            // A launch dates the child; a run first seen by an address/report
            // has only the observation clock — but it still ages.
            run.is_live()
                && run.ids().any(|id| id == key)
                && run
                    .started_at
                    .or(run.observed_at)
                    .is_some_and(|at| now_ms.saturating_sub(at) > IN_FLIGHT_STALE_AFTER_MS)
        })
    }

    /// Settle the launch calls an ended run named: the panel is the record of
    /// the request, so it must not keep reading live beside a finished run. The
    /// run lifecycle owner is its caller (ADR-0111 §2).
    pub(crate) fn settle_launch_calls(&mut self, call_ids: &[String], status: ToolStatus) {
        for message in &mut self.messages {
            for part in &mut message.parts {
                if let Part::Tool(call) = part
                    && call.status.is_live()
                    && call_ids.iter().any(|id| id == &call.identity.call_id)
                {
                    call.status = status.clone();
                }
            }
        }
    }

    /// Settle the launch panels a retired run shared. One launch may name N
    /// children, and the fold's rule is that the panel settles only when every
    /// one of them has an ending, with a failure outranking a cancellation or a
    /// complete (`derive_runs`). A sibling still in `runs` keeps the panel live:
    /// evidence retires one child at a time.
    pub(crate) fn settle_run_launch_panels(
        &mut self,
        call_ids: &[String],
        retiring_child: Option<&str>,
        retiring: &TaskRetirementEnding,
    ) {
        for call_id in call_ids {
            let pending = self
                .runs
                .iter()
                .any(|run| run.launched_by.iter().any(|launch| &launch.call_id == call_id));
            if pending {
                continue;
            }
            let status = self.launch_status_after(call_id, retiring_child, retiring);
            self.settle_launch_calls(std::slice::from_ref(call_id), status);
        }
    }

    /// The launch panel's status once its last child has an ending: failure
    /// outranks a cancellation, which outranks a complete. The retiring run's
    /// own ending is passed in (it has just left `runs`); a sibling's comes
    /// from this read's retirements, or from the launch's per-receiver
    /// declaration when the sibling retired in an earlier read.
    fn launch_status_after(
        &self,
        call_id: &str,
        retiring_child: Option<&str>,
        retiring: &TaskRetirementEnding,
    ) -> ToolStatus {
        let mut failed = matches!(retiring, TaskRetirementEnding::ClientFailed);
        let mut cancelled = matches!(retiring, TaskRetirementEnding::ClientCancelled);
        for child in self.launch_children(call_id) {
            if Some(child.as_str()) == retiring_child {
                continue;
            }
            if let Some(retirement) = self.task_retirements.iter().find(|retirement| {
                retirement.task.child_id.as_deref() == Some(child.as_str())
                    || retirement.task.tool.call_id == child
            }) {
                failed |= matches!(retirement.ending, TaskRetirementEnding::ClientFailed);
                cancelled |= matches!(retirement.ending, TaskRetirementEnding::ClientCancelled);
                continue;
            }
            // A sibling that retired in an EARLIER read is pruned from `runs`
            // by the liveness overlay, and the durable evidence ending keeps no
            // client word. Its newest report/launch is still in the read's
            // messages, so the client's own statement survives the prune.
            if let Some(status) = self.reported_child_status(&child) {
                failed |= status == RunStatus::Failed;
                cancelled |= status == RunStatus::Cancelled;
                continue;
            }
            if let Some(status) = self.launch_child_status(call_id, &child) {
                failed |= status == RunStatus::Failed;
                cancelled |= status == RunStatus::Cancelled;
            }
        }
        if failed {
            ToolStatus::Error
        } else if cancelled {
            ToolStatus::Other("interrupted".to_string())
        } else {
            ToolStatus::Completed
        }
    }

    /// The newest client statement about `child` still in this read, from its
    /// own report or launch call (an address states nothing about its life).
    /// The fold applies reports in read order and refuses an older clock, so
    /// the same rule picks the winner here; a terminal statement needs a
    /// clock at or after the held one to win.
    fn reported_child_status(&self, child: &str) -> Option<RunStatus> {
        let mut newest: Option<(Option<i64>, RunStatus)> = None;
        for call in self
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::Tool(call) => Some(call),
                _ => None,
            })
        {
            let ToolDetail::Delegation { runs, effect } = &call.detail else {
                continue;
            };
            if matches!(effect, DelegationEffect::Address) {
                continue;
            }
            let Some(reference) = runs.iter().find(|run| run.run_id == child) else {
                continue;
            };
            let status = reference
                .status
                .unwrap_or_else(|| crate::backend::runs::status_of(call));
            let at = call.started_at;
            let wins = match (newest.as_ref(), at) {
                (None, _) => true,
                (Some((Some(held), _)), Some(at)) => at >= *held,
                // A clockless fact cannot prove it is newer: it only fills a
                // record that has no clock yet.
                (Some((None, _)), None) => true,
                (Some((Some(_), _)), None) => false,
                (Some((None, _)), Some(_)) => true,
            };
            if wins {
                newest = Some((at, status));
            }
        }
        newest.map(|(_, status)| status)
    }

    /// The child ids a launch call named, from its own delegation detail.
    fn launch_children(&self, call_id: &str) -> Vec<String> {
        self.messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call)
                    if call.identity.call_id == call_id
                        && let ToolDetail::Delegation { runs, .. } = &call.detail =>
                {
                    Some(runs.iter().map(|run| run.run_id.clone()).collect())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    /// One receiver's declared state on a launch call, when the adapter stated
    /// it (Codex's `agentsStates`).
    fn launch_child_status(&self, call_id: &str, child: &str) -> Option<RunStatus> {
        self.messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call)
                    if call.identity.call_id == call_id
                        && let ToolDetail::Delegation { runs, .. } = &call.detail =>
                {
                    runs.iter()
                        .find(|run| run.run_id == child)
                        .and_then(|run| run.status)
                }
                _ => None,
            })
    }

    /// Whether one run and one Background Task name the same live run: the
    /// launch call id, the durable key or the child id matches. The one rule
    /// the ledger's row join and the evidence-suspect exclusion share, so they
    /// cannot disagree about which rows a task already represents.
    pub fn run_is_task(&self, run: &AgentRun, task: &BackgroundTask) -> bool {
        task.tool.call_id == run.ending_key()
            || run.ids().any(|id| task.tool.call_id == id)
            || (task.child_id.is_some() && task.child_id == run.child_id)
    }

    /// The newest user message by server time, if any — the message a Turn's
    /// anchor comes from. A user message without a server time cannot be
    /// ordered and is ignored.
    pub fn newest_user(&self) -> Option<&TranscriptMessage> {
        self.messages
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .filter(|message| message.time.is_some())
            .max_by_key(|message| message.time.map(|time| time.created))
    }

    /// The newest user message in READ ORDER, timed or not. [`Self::newest_user`]
    /// deliberately skips untimed messages (their time is unknown), but a
    /// caller deciding whether the newest message can be anchored must see the
    /// actual last user message: falling back to an older timed one would scope
    /// a follow to the wrong run.
    pub fn newest_user_including_untimed(&self) -> Option<&TranscriptMessage> {
        self.messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User)
    }

    /// The input of the tool call `call_id`, joined over the WHOLE read: a
    /// Background Task can outlive the Turn that started it, so its part may
    /// sit anywhere in the transcript (ADR-0060's label join). `None` when no
    /// part carries that call's input. The one join the live ledger rows and a
    /// reconciliation retirement entry both read, so they cannot drift.
    pub fn tool_input(&self, call_id: &str) -> Option<&serde_json::Value> {
        self.messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call) if call.identity.call_id == call_id => call.input.as_ref(),
                _ => None,
            })
    }

    /// The tool call `call_id`, joined over the WHOLE read — not the Turn
    /// window, because a caller that owns a call identity (the seed's live
    /// set, spec #561) must still resolve its current status and output once
    /// the message it came from has gone stale. `None` when the read carries
    /// no such part; call ids are unique, so the first match is the call. The
    /// one join the live set's per-read reconciliation reads.
    pub fn tool_call(&self, call_id: &str) -> Option<&ToolCall> {
        self.messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call) if call.identity.call_id == call_id => Some(call),
                _ => None,
            })
    }

    /// The typed position of the part carrying the tool call `call_id` — its
    /// message identity and the part's ordinal in it — joined over the WHOLE
    /// read, like [`Self::tool_call`]. The seed's live-set entries carry it as
    /// their Rendered Cursor source (spec #561, review #569), so a call that
    /// settles after the restart can become the frontier instead of being
    /// re-rendered by a later restart. `None` when the read carries no such
    /// part.
    pub fn tool_call_position(&self, call_id: &str) -> Option<(MessageId, usize)> {
        self.messages.iter().find_map(|message| {
            message
                .parts
                .iter()
                .position(|part| matches!(part, Part::Tool(call) if call.identity.call_id == call_id))
                .map(|index| (message.id.clone(), index))
        })
    }

    /// The newest assistant text/reasoning part strictly before
    /// `(message_pos, part_index)` in this read — its `(message index, part
    /// ordinal)` and its character count. The part a tool-kind Rendered Cursor
    /// frontier's delivered extent belongs to (spec #561, review #569). User
    /// messages carry no renderable content and are skipped.
    pub fn newest_text_before(
        &self,
        message_pos: usize,
        part_index: usize,
    ) -> Option<((usize, usize), usize)> {
        for pos in (0..=message_pos).rev() {
            let message = &self.messages[pos];
            if message.role != MessageRole::Assistant {
                continue;
            }
            let limit = if pos == message_pos {
                part_index
            } else {
                message.parts.len()
            };
            for index in (0..limit).rev() {
                match &message.parts[index] {
                    Part::Text(text) => return Some(((pos, index), text.text.chars().count())),
                    Part::Reasoning(reasoning) => {
                        return Some(((pos, index), reasoning.text.chars().count()));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// The `running`/`pending` tool calls of the Turn anchored at `anchor` —
    /// the orphaned Turn's projection, membership rule included: only calls
    /// whose message [`belongs_to_turn`] may enter a successor's seed as its
    /// live-set fallback (spec #561; ADR-0068's carry retires into it for a
    /// cursorless record), so an older card's stale `running` part is never
    /// resurrected. In transcript order.
    pub fn turn_running_tools(&self, anchor: &TurnAnchor) -> Vec<ToolCall> {
        self.turn_for_user(anchor)
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                Part::Tool(call) if call.status.is_live() => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    /// The Turn anchor the user message `message_id` carries: the message's
    /// identity together with its server time, one fact (ADR-0026's
    /// `msg_cola_` id is how the Turn knows which message is its own). `None`
    /// when the read has no such user message or it carries no server time.
    /// The one derivation the renderer's anchor capture and the Turn's failure
    /// read both use, so they cannot drift.
    pub fn anchor_of_user(&self, message_id: &str) -> Option<TurnAnchor> {
        // The anchor is found by the id cola SUBMITTED (ADR-0026, ADR-0092). A client
        // that assigns its own message ids reports which message that id
        // landed as ([`Self::submissions`]); on a generation whose messages
        // carry cola's id the map is empty and the id is the message's.
        let landed = self
            .submissions
            .get(message_id)
            .map(MessageId::as_str)
            .unwrap_or(message_id);
        self.messages
            .iter()
            .find(|message| message.role == MessageRole::User && message.id.as_str() == landed)
            .and_then(TranscriptMessage::anchor)
    }

    /// The nearest user message at or before `anchor` — the message a Turn Diff
    /// read can be scoped at when `anchor` itself is not a user message (#1210,
    /// ADR-0087's amendment). A Wake continuation is anchored at the Wake, whose
    /// message is the Backend's synthetic notice, and `session.diff` rejects a
    /// non-user `from`; this is the user message that Wake continues.
    ///
    /// **Read order decides, not the clock.** While the anchor is in the read,
    /// a user message before it IS the one it continues even when its clock
    /// reads later (the decoder preserves the Backend's order, and clocks can
    /// be out of order or skewed) or it carries no time at all — the read needs
    /// only its id. Only a truncated read that omits the anchor leaves the
    /// clock as the one available bound, and there an untimed message cannot be
    /// placed. An anchor that is itself a user message answers itself. `None`
    /// when the read carries no qualifying user message.
    pub fn user_message_at_or_before(&self, anchor: &TurnAnchor) -> Option<&TranscriptMessage> {
        let anchor_position = self
            .messages
            .iter()
            .position(|message| message.id == anchor.message_id);
        let window = match anchor_position {
            Some(index) => &self.messages[..=index],
            None => &self.messages[..],
        };
        window
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .rfind(|message| {
                // In-read: read order alone bounds the scan. Absent: the clock is
                // the only bound a truncated read leaves.
                anchor_position.is_some()
                    || message.time.is_some_and(|time| time.created <= anchor.created_ms)
            })
    }

    /// The Turn anchored on the user message `anchor` names: the assistant
    /// messages that belong to it, in transcript order, plus whether it has
    /// finished.
    ///
    /// Membership follows the streaming rule: a message created within the
    /// Turn always belongs; a message still in flight (no completion stamp)
    /// that predates the anchor belongs while it is recent — the previous run
    /// may still be streaming as this Turn begins — but an orphaned one (no
    /// server activity for [`IN_FLIGHT_STALE_AFTER_MS`]) stops belonging, so a
    /// run the server was killed in cannot replay its parts into every later
    /// Turn. A completed message belongs only when it was created within the
    /// Turn or was still being produced as the Turn began. A message with no
    /// server time at all cannot be placed and stays out.
    ///
    /// The Turn is complete when an assistant message that started within it
    /// carries a terminal step-finish reason (every reason except a pause to
    /// run tools). `error` carries the failure recorded on the Turn's newest
    /// assistant message, if any — a recovered earlier step is not a failure.
    pub fn turn_for_user(&self, anchor: &TurnAnchor) -> TurnView<'_> {
        let mut messages = Vec::new();
        let mut complete = false;
        for message in &self.messages {
            if message.role != MessageRole::Assistant {
                continue;
            }
            let Some(time) = &message.time else { continue };
            if !belongs_to_turn(message, anchor) {
                continue;
            }
            if time.created >= anchor.created_ms && message.finishes_turn() {
                complete = true;
            }
            messages.push(message);
        }
        // The failure is the NEWEST assistant message's: a recovered step (an
        // earlier error the turn went on from) must not fail a turn whose final
        // state is clean, and a turn that failed leaves its error on the
        // message it settled on.
        let error = messages.last().and_then(|message| message.error.clone());
        TurnView {
            messages,
            complete,
            error,
            todo: self.todo_lists.get(&anchor.message_id),
        }
    }

    /// The single settle decision every Turn ending uses (ADR-0059, ADR-0062):
    /// the drain, the out-of-turn follow, the unreceived watch and the Wake
    /// continuation all read a Turn's ending from here.
    ///
    /// `anchor` is the Turn's scope: the submitted user message's identity
    /// together with its server time, once a read has carried the message.
    /// `None` means the submitted message never reached the transcript — a
    /// steered admit no runner promoted. The caller owns the liveness read: it
    /// asks for a decision only once the Session reads non-busy, so an
    /// anchorless ask is the Unreceived ending ([`TurnSettle::Unreceived`]):
    /// nobody will ever answer the message. A read whose Wakes are not yet
    /// answered still holds every decision back (including Unreceived): a
    /// Wake's resumed run is exactly what can promote the queued message.
    ///
    /// The decision never reads a terminal step. A Turn spans every Execution
    /// its chain opened — including ones a Wake opened after the Backend went
    /// idle — so its ending is decidable only at an idle read whose newest
    /// Execution boundary answers every [placeable](Wake::created_ms) Wake:
    /// the Wake's own content (an assistant step with a terminal finish)
    /// landing inside a finalization window can no longer declare the Turn
    /// complete. [`TurnSettle::Running`] therefore means the read's own
    /// boundary rule is unsatisfied — never "the session is busy".
    ///
    /// At an answered read the ending is, in decision order:
    ///
    /// - no anchor — [`TurnSettle::Unreceived`]: the submitted message is not
    ///   in the transcript and the Session is idle, so the card ends
    ///   「⚠️ 这条消息未被接收」 — never ✅;
    /// - [`TurnSettle::Failed`] — the Turn's settled failure (its newest
    ///   assistant message's error, kind included). A failure dominates: a
    ///   failed Turn never yields waiting, even with live Background Tasks; an
    ///   `Aborted` kind is how the ending table knows the step was interrupted
    ///   rather than a failure (ADR-0120);
    /// - [`TurnSettle::Waiting`] — Background Tasks are live: the card yields
    ///   「⏳ 等待后台任务」, neither ✅ nor a terminal, and sends no Completion
    ///   Notice;
    /// - [`TurnSettle::Complete`] — the true end: idle with no live Background
    ///   Task.
    ///
    /// A read with no Executions, Wakes, Background Tasks or live runs (V1,
    /// or a session with nothing running) decides exactly as before: idle with
    /// no live run is complete.
    #[cfg(test)]
    pub fn settle(&self, anchor: Option<&TurnAnchor>) -> TurnSettle {
        self.settle_with(anchor, false)
    }

    /// [`Self::settle`] with the attachment's ability to retire a child run:
    /// only a client that can actually read child evidence keeps a terminal
    /// child-id run owing the Turn. The wrapper defaults to `false` — an
    /// unknown caller does not claim retirement support, so it cannot wedge a
    /// client that has none. A client with child evidence (Codex, OpenCode V2)
    /// passes `true`; OpenCode V1 lets the completed run settle, exactly as
    /// before the child-id clause existed.
    pub fn settle_with(&self, anchor: Option<&TurnAnchor>, retires_runs: bool) -> TurnSettle {
        if !self.wakes_answered() {
            return TurnSettle::Running;
        }
        let Some(anchor) = anchor else {
            // No anchor: `anchor_of_user` never found the submitted message.
            // Background Tasks read here belong to an earlier Turn — a Turn
            // whose run started has an anchor — so they cannot make this one
            // wait.
            return TurnSettle::Unreceived;
        };
        if let Some(error) = self.turn_for_user(anchor).error {
            return TurnSettle::Failed(error);
        }
        if !self.background_tasks.is_empty() {
            return TurnSettle::Waiting;
        }
        // A Turn that ends with live runs yields (spec #1057's P4): a child
        // agent the client still reports running is an exit owed, and the
        // completion entry on the same card follows its evidence or cleanup. A
        // run with no child id still counts — it is a run with an exit owed,
        // not an empty identity.
        //
        // A CLIENT-TERMINAL run is not the true end either: its own status is
        // not the durable ending. The child evidence read (or a Cleanup) still
        // owes the entry, so a run that names a child keeps the Turn waiting
        // even after the client reports Failed/Cancelled. This applies only
        // when the attachment can retire the run (`retires_runs`): a client
        // with no child-evidence read and no live-run surface (OpenCode V1)
        // lets the terminal run settle as before, rather than waiting forever
        // on an ending no surface can produce.
        //
        // A run with NO child id has no evidence read at all: the client
        // reported an agent cola cannot name a child for. Its only exit is a
        // Cleanup, so it keeps the Turn waiting (the ⚠️ row and its button are
        // the wait's own affordance) whatever its own status, and it is not
        // scoped to its Turn — an orphan from an earlier Turn still owes the
        // ending and must stay clearable.
        //
        // The wait for a child-bearing run is scoped to the run's OWN Turn, the
        // same cut the run lifecycle's `evidence_waits` reads: a DATED terminal
        // run
        // from an earlier Turn is history, and no read will ever mint its
        // ending. Waiting on it would wedge the newest Turn forever (and every
        // restart, since the lingering run is durable state). A run with no
        // start cannot be placed, so it stays in scope (its read still owes the
        // ending). A live run blocks regardless — its exit is still owed.
        //
        // A live LAUNCH does not exempt it: a Codex `spawnAgent` call stays
        // `Running` while its child runs (the adapter states the targets'
        // states), and the whole point is that the Turn yields instead of
        // stamping ✅ over a live child. The card's live tool panel is no
        // failure in that case — the drain yields on the waiting decision
        // (see the two settle loops).
        // Only a client that can retire a run waits on one: a V1 live run has
        // no evidence read and no ledger cleanup, so it must settle as before
        // (its live launch panel still takes the panel grace).
        // The Turn's own anchor is the scope: the newest user message may be a
        // Supplement, which does not begin a new Turn (ADR-0043).
        let cutoff = Some(anchor.created_ms);
        if retires_runs
            && self.runs.iter().any(|run| match run.child_id {
                None => true,
                Some(_) => Self::run_in_turn(run, cutoff),
            })
        {
            return TurnSettle::Waiting;
        }
        TurnSettle::Complete
    }

    /// Whether the read is idle-bounded after its Wakes: every Wake the read
    /// can place is answered by an Execution boundary at/after it (a Wake
    /// opens an Execution, and the Execution's durable `idle` closes it). A
    /// read with no placeable Wake is bounded — V1 carries none and neither
    /// does the session's first read — and a Wake without a server time is
    /// durable evidence that never blocks an ending, exactly like
    /// [`Wake::retires`]' own tolerance: it cannot be ordered against the
    /// boundary.
    fn wakes_answered(&self) -> bool {
        let Some(newest_wake) = self.wakes.iter().filter_map(|wake| wake.created_ms).max() else {
            return true;
        };
        self.executions
            .iter()
            .filter_map(|execution| execution.ended_ms)
            .max()
            .is_some_and(|boundary| boundary >= newest_wake)
    }

    /// The recent-conversation tail: the last (at most four) conversation
    /// messages, newest last, with the Compactions that happened inside that
    /// window interleaved between them at their server positions (ADR-0082).
    /// A message is conversation when it carries at least one non-empty text
    /// part OR a File Content — a files-only user message is kept so its record
    /// line reaches wherever the message's body is shown (ADR-0076).
    /// Reasoning/tool/step parts are inner monologue, not conversation, and are
    /// excluded. Messages without a created time cannot be ordered and are
    /// dropped.
    ///
    /// A Compaction is a marker, not a message: it never consumes one of the
    /// four message slots, so the conversation the tail carries does not shrink
    /// just because the session was compacted nearby. The window is the server
    /// span from the oldest KEPT message onward, so a compaction that preceded
    /// the visible conversation stays out of it — and a transcript with no
    /// compaction in that window projects exactly the entries it always did.
    /// With no kept message at all the window opens at the transcript's start,
    /// so the markers are still carried: the tail's compaction shows "either
    /// way", alongside kept messages or alone.
    /// A marker takes its position from the message that carried it, so one on
    /// a timeless message is dropped exactly as a timeless message is.
    pub fn transcript_tail(&self) -> Vec<TailEntry> {
        const TAIL_LIMIT: usize = 4;
        // The message's own server position travels with it: it is the window's
        // cut (a position, not a time two messages can share) and the tie-break
        // the interleave sorts by.
        let mut messages: Vec<(usize, TailEntry)> = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, message)| matches!(message.role, MessageRole::User | MessageRole::Assistant))
            .filter_map(|(position, message)| {
                let text = message.text();
                let files = message.files();
                if text.trim().is_empty() && files.is_empty() {
                    return None;
                }
                Some((
                    position,
                    TailEntry::Message(TailMessage {
                        role: message.role.clone(),
                        created_ms: message.time?.created,
                        text,
                        files,
                    }),
                ))
            })
            .collect();
        // Oldest → newest, then keep only the newest `TAIL_LIMIT` so the tail
        // is the last four messages, newest last.
        messages.sort_by_key(|(position, entry)| (entry.created_ms(), *position));
        let start = messages.len().saturating_sub(TAIL_LIMIT);
        messages.drain(..start);
        // The window opens at the oldest KEPT message, so a compaction that
        // preceded the visible conversation stays out of it. With no kept message
        // there is no conversation to open the window inside, so it opens at the
        // transcript's own start and the tail is the markers alone: a session
        // whose only readable fact IS the compaction still says so, while one
        // carrying neither messages nor a compaction projects the empty tail it
        // always did.
        let cut = messages.iter().map(|(position, _)| *position).min().unwrap_or(0);
        let mut out = messages;
        for (position, message) in self.messages.iter().enumerate().skip(cut) {
            let Some(created_ms) = message.time.map(|time| time.created) else {
                continue;
            };
            for part in &message.parts {
                if let Part::Compaction(compaction) = part {
                    out.push((
                        position,
                        TailEntry::Compaction(TailMarker {
                            created_ms,
                            compaction: compaction.clone(),
                        }),
                    ));
                }
            }
        }
        out.sort_by_key(|(position, entry)| (entry.created_ms(), *position));
        out.into_iter().map(|(_, entry)| entry).collect()
    }
}

/// Whether an assistant message belongs to the Turn `anchor` scopes: the
/// membership rule proper. A message still in flight (no completion stamp)
/// belongs when it was created within the Turn, or while its newest server
/// activity is recent enough — the previous run may still be streaming when
/// this Turn's user message lands — while an orphaned one (no activity for
/// [`IN_FLIGHT_STALE_AFTER_MS`]) stops belonging, so a run the server was
/// killed in cannot replay its parts into every later Turn. A completed
/// message belongs only when it was created within the Turn or was still
/// being produced as the Turn began.
///
/// The arms are [`TurnAnchor::may_still_belong`]'s; the wrapper adds the ONE
/// input the two readings take differently: a message with no server time
/// cannot be placed, so it never BELONGS to a projection — while it is no
/// evidence about older messages either, so `may_still_belong` answers `true`
/// for it. The `time.is_some()` guard is therefore the membership rule's
/// alone, and it lives here, once.
fn belongs_to_turn(message: &TranscriptMessage, anchor: &TurnAnchor) -> bool {
    message.time.is_some() && anchor.may_still_belong(message)
}

/// How long a message created before a Turn's anchor may go without a
/// completion stamp and still belong to the Turn. An in-flight message's
/// newest server activity is its creation time or its latest part start; once
/// the anchor is this far past it, the message cannot be producing anymore —
/// the server was killed mid-run and no later read settles the orphan
/// (verified: a restart leaves the message and its `running` tool part as they
/// were), so rendering it would replay its parts on every later Turn. Ten
/// minutes matches the bridge's default turn drain/follow bound; retune the
/// two together.
const IN_FLIGHT_STALE_AFTER_MS: i64 = 10 * 60 * 1000;

/// What kind of failure the server recorded on a message (ADR-0120).
///
/// The wire's own type is a fact, not a verdict: an `aborted` step — another
/// client's interrupt, a declined permission, a dismissed question — is how a
/// Turn is *interrupted*, while every other type is a genuine failure. The
/// Bridge classifies on this kind and nothing else, so a provider error can
/// never read as an interruption and an interruption never as a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageErrorKind {
    /// The step was interrupted rather than failing: V2's `aborted`, V1's
    /// `MessageAbortedError`, Codex's `interrupted` turn status.
    Aborted,
    /// Every other server type, carried verbatim rather than interpreted — V2
    /// keeps its own `error.type` (`provider.auth`, `provider.quota`,
    /// `provider.rate-limit`, `unknown`, …) and V1 keeps the neutral V2 type its
    /// `error.name` migrates to (the upstream V1→V2 table). A caller that only
    /// knows a message says `unknown`. Per-provider copy reads this string; it
    /// is why the original is never flattened away.
    Other(String),
}

impl MessageErrorKind {
    /// Whether this kind is an interrupted step — the one classifier the
    /// ending table reads to decide `Interrupted` over `Error`.
    pub fn is_aborted(&self) -> bool {
        *self == Self::Aborted
    }

    /// The neutral kind for a server-reported session-error type: `aborted` is
    /// an interrupted step, every other type is carried verbatim, and a missing
    /// one is `unknown`. The vocabulary is V2's `SessionError.Error.type`
    /// (`packages/schema/src/session-error.ts`), which V1's names migrate onto
    /// and Codex's turn status maps into, so one classifier serves all three
    /// decoders.
    pub fn of_type(type_name: Option<&str>) -> Self {
        match type_name {
            Some("aborted") => Self::Aborted,
            Some(other) => Self::Other(other.to_string()),
            None => Self::Other("unknown".to_string()),
        }
    }
}

/// The failure a message records, as the neutral read: the classified kind and
/// the server's own message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageError {
    pub kind: MessageErrorKind,
    /// The server's message, verbatim. An interrupted step still carries one
    /// (V2's `Step interrupted`); it is never rendered as a failure line.
    pub message: String,
}

impl MessageError {
    pub fn new(kind: MessageErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// An interrupted step, with the server's own text (or none).
    pub fn aborted(message: impl Into<String>) -> Self {
        Self::new(MessageErrorKind::Aborted, message)
    }

    /// A failure of an unclassified kind: what a caller that only has a message
    /// (a transport error, a fixture) can say. Never an interruption.
    pub fn unclassified(message: impl Into<String>) -> Self {
        Self::new(MessageErrorKind::Other("unknown".to_string()), message)
    }
}

impl From<&str> for MessageError {
    fn from(message: &str) -> Self {
        Self::unclassified(message)
    }
}

impl From<String> for MessageError {
    fn from(message: String) -> Self {
        Self::unclassified(message)
    }
}

/// One message of a [`SessionTranscript`]: identity, role, server time, model
/// identity and token usage are typed; the body is typed parts.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptMessage {
    pub id: MessageId,
    pub role: MessageRole,
    /// Server time the message was created and, for an assistant message,
    /// finished producing. `None` when the payload carried no time at all.
    pub time: Option<MessageTime>,
    /// The model that produced an assistant message, when the payload names
    /// one.
    pub model: Option<ModelIdentity>,
    /// Token usage the message reports, when it reports any.
    pub tokens: Option<TokenUsage>,
    /// The failure the server recorded on this message, when it recorded one
    /// (a model error, an abort, a context overflow), classified by kind so an
    /// interrupted step is distinguishable from a failure (ADR-0120). The
    /// async-native Turn reads a turn's failure from here instead of a blocking
    /// prompt response.
    pub error: Option<MessageError>,
    pub parts: Vec<Part>,
}

impl TranscriptMessage {
    /// This message as a Turn anchor: its identity together with its server
    /// time, one fact. `None` when the payload carried no server time.
    pub fn anchor(&self) -> Option<TurnAnchor> {
        self.time.map(|time| TurnAnchor {
            message_id: self.id.clone(),
            created_ms: time.created,
        })
    }

    /// The message's conversational text: its text parts verbatim,
    /// newline-joined. Empty when it carries no text part.
    pub fn text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The File Contents the message carries, in part order (a user message's
    /// file attachments; ADR-0076). Empty when it carries none.
    pub fn files(&self) -> Vec<FileContent> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::File(content) => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    /// The newest server activity this message reports: its creation time and
    /// the latest part start it carries. The neutral read carries no part end
    /// time, so a part contributes its start only; boundary kinds contribute
    /// nothing. `pub` for the membership tests, which must read exactly the
    /// rule [`TurnAnchor::may_still_belong`] applies.
    pub fn newest_activity_ms(&self, created: i64) -> i64 {
        self.parts
            .iter()
            .filter_map(Part::started_at)
            .fold(created, i64::max)
    }

    /// Whether one of this message's parts finished its Turn (a terminal
    /// `step-finish`).
    fn finishes_turn(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, Part::StepFinish(finish) if finish.reason.is_terminal()))
    }
}

/// A message's opaque server identity. Serializes as the bare id string (a
/// newtype), so a durable record that names a message stays readable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MessageId(String);

impl MessageId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for MessageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for MessageId {
    fn from(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl From<String> for MessageId {
    fn from(id: String) -> Self {
        Self(id)
    }
}

/// What a message is: the two conversation roles cola renders, plus tolerant
/// arms for anything else a newer backend may report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
    System,
    /// A role this build does not know, kept verbatim.
    Other(String),
    /// The payload carried no role.
    Unknown,
}

/// A message's server time (epoch ms). `completed` is absent while the
/// message is still being produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageTime {
    pub created: i64,
    pub completed: Option<i64>,
}

/// The model that produced a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelIdentity {
    pub provider_id: String,
    pub model_id: String,
    pub variant: Option<String>,
}

/// Token usage a message reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: i64,
    pub output: i64,
    pub total: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

impl TokenUsage {
    /// The context the model actually consumed: `total` when the server
    /// reports it, else the cached prefix plus the fresh input. (`input` alone
    /// is only the per-message delta — mostly cache reads — so it understates
    /// context a lot.)
    pub fn context_used(&self) -> i64 {
        let fallback = self.input + self.cache_read;
        if self.total > 0 { self.total } else { fallback }
    }
}

/// A Turn's anchor: the identity of the user message it answers together with
/// that message's server time. The two travel as one fact, so no caller can
/// reassemble the anchor from backend fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAnchor {
    pub message_id: MessageId,
    pub created_ms: i64,
}

impl TurnAnchor {
    /// The oldest server activity an UNFINISHED message (no completion stamp)
    /// may carry and still belong to this Turn's projection (see
    /// [`TurnAnchor::may_still_belong`]): the anchor minus the in-flight
    /// window. A completed message is measured against `created_ms` alone.
    pub fn in_flight_boundary_ms(&self) -> i64 {
        self.created_ms.saturating_sub(IN_FLIGHT_STALE_AFTER_MS)
    }

    /// Whether `message` may STILL belong to this Turn's projection: the
    /// membership rule's arms and nothing else — a message created at/after
    /// the anchor may always belong; a completed one may when it completed
    /// at/after the anchor; an unfinished one may while its newest activity is
    /// inside the in-flight window ([`Self::in_flight_boundary_ms`]).
    ///
    /// Deliberately DISTINCT from [`belongs_to_turn`], which the projection
    /// uses, on the one input they read differently: a message with no server
    /// time cannot be placed, so it never belongs there — but it is no
    /// evidence about older messages either, so this answers `true` for it.
    /// [`belongs_to_turn`] owns the `time.is_some()` guard.
    pub fn may_still_belong(&self, message: &TranscriptMessage) -> bool {
        let Some(time) = message.time else { return true };
        if time.created >= self.created_ms {
            return true;
        }
        match time.completed {
            Some(completed) => completed >= self.created_ms,
            None => message.newest_activity_ms(time.created) >= self.in_flight_boundary_ms(),
        }
    }
}

/// One Turn as read from a transcript: the assistant messages that belong to
/// it (in-flight ones included), whether it has finished, and the failure its
/// newest assistant message recorded.
#[derive(Debug)]
pub struct TurnView<'a> {
    pub messages: Vec<&'a TranscriptMessage>,
    pub complete: bool,
    /// The failure recorded on the Turn's NEWEST assistant message, if any — a
    /// recovered earlier step is not a failure. Carries the classified kind, so
    /// an interrupted step (`Aborted`) is not read as a failure (ADR-0120).
    pub error: Option<MessageError>,
    /// The Turn's latest whole TODO list, when the backend reports one outside
    /// the transcript items.
    pub todo: Option<&'a TodoList>,
}

/// One whole TODO list for a Turn. Each source update replaces the complete
/// list; the status vocabulary is neutral, and an unknown status keeps its
/// original spelling.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TodoList {
    pub explanation: Option<String>,
    pub steps: Vec<TodoStep>,
}

impl TodoList {
    /// An empty list renders no panel.
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// One step in a [`TodoList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoStep {
    pub text: String,
    pub status: TodoStatus,
}

/// A TODO step's neutral status. `Other` is retained so an unseen wire status
/// renders the step instead of dropping it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
    Other(String),
}

impl TodoStatus {
    /// The wire spelling shared by OpenCode's `todowrite` and Codex's
    /// `update_plan` after normalization.
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Other(status) => status,
        }
    }
}

/// How a Turn ends, as [`SessionTranscript::settle`] decides it (ADR-0059,
/// ADR-0062). The one ending decision the drain, the out-of-turn follow, the
/// unreceived watch and the Wake continuation share; the sticky `/stop`
/// marker dominates it in the callers that know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnSettle {
    /// The ending is not decided: a Wake's Execution has not reached its
    /// boundary yet, or the read carries no boundary to lean on. Keep
    /// observing; the caller's own liveness read already filtered "busy".
    Running,
    /// The true end with the Turn's settled failure — the newest assistant
    /// message's error, kind included. A failure dominates [`Self::Waiting`].
    /// The kind is the whole classification the ending table needs: an
    /// `Aborted` step ends `Interrupted`, every other kind ends `Error`
    /// (ADR-0120).
    Failed(MessageError),
    /// The Execution ended but Background Tasks are still live: the card
    /// yields 「⏳ 等待后台任务」 — not ✅, not a terminal, no Completion
    /// Notice — and the next Wake continues the chain on a new card.
    Waiting,
    /// The Turn's submitted message never reached the transcript and the
    /// Session is not live (ADR-0062): a steered admit no runner promoted, so
    /// nobody will answer it. The card ends 「⚠️ 这条消息未被接收」 — never ✅ —
    /// with the 重新发起 action. The caller reaches this only from an
    /// idle-bounded read with no anchor: the message's own user message was
    /// never found (`anchor_of_user` absent).
    Unreceived,
    /// The true end: idle with no live Background Task.
    Complete,
}

/// One Execution boundary, as the backend records it: the durable marker that
/// a busy period ended, its server time when one was recorded, and the outcome
/// it recorded. A shutdown records none, so absence is a normal read — never
/// invented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Execution {
    /// The marker message's identity.
    pub id: MessageId,
    /// When the Execution ended (the marker's server time). `None` when the
    /// payload carried no usable time: the outcome is still a fact, it just
    /// cannot be placed in time.
    pub ended_ms: Option<i64>,
    pub outcome: ExecutionOutcome,
}

/// How an Execution ended, as the backend recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionOutcome {
    Succeeded,
    Failed,
    Interrupted,
    /// An outcome this build does not know, kept verbatim.
    Other(String),
    /// The payload reported no outcome at all.
    Unknown,
}

/// One Wake: a backend-generated message that resumed a Session with no user
/// message — a Background Task finishing, a subagent completing, the server
/// continuing after an interruption or restart (ADR-0059). The correlation
/// keys are what retire the Background Task it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wake {
    /// The message's identity.
    pub id: MessageId,
    /// The message's server time. `None` when the payload carried no usable
    /// time: the Wake is still durable evidence that its task finished — it
    /// just cannot be ordered.
    pub created_ms: Option<i64>,
    /// What woke the Session.
    pub source: WakeSource,
    /// The shell a shell Wake completed, when it named one.
    pub shell_id: Option<String>,
    /// The background job a shell Wake completed, when it named one.
    pub job_id: Option<String>,
    /// The child session a subagent Wake completed, when it named one.
    pub child_id: Option<String>,
    /// The finished task's state as the Wake reported it (`completed`,
    /// `cancelled`, `error`), when it reported one. The notice's own tag wins
    /// over `metadata.state` (the job's status): a subagent report written
    /// while the child still has background work says `running` in the tag
    /// even though the job that delivered it completed
    /// ([`Self::reports_pending_work`]).
    pub state: Option<String>,
    /// The finished work's label as the Wake's OWN facts named it: the shell
    /// command from `<shell … command="…">`, the subagent's task description
    /// from `<subagent … description="…">`, or the saved path an image/video
    /// generation's notice names (`Saved image/video: …`, else the notice's
    /// `metadata.path`). A `codemode` notice carries arbitrary script output
    /// and names none. `None` when the payload carried none — the label is
    /// never invented from the Wake's prose, and a receipt then claims only
    /// that something finished.
    pub label: Option<String>,
}

impl Wake {
    /// Whether the notice says the run's work is still outstanding
    /// (`state="running"`): OpenCode 2.3+ reports a subagent on every idle, so
    /// this is a progress notice, not a completion — it retires nothing and
    /// owes no entry.
    pub fn reports_pending_work(&self) -> bool {
        self.state.as_deref() == Some("running")
    }

    /// Whether this Wake was written before the run that started at
    /// `started_at`: such a notice belongs to an earlier run on the same id
    /// and cannot retire — or speak for — the new one. An untimed record is
    /// never stale (the same tolerance [`Self::retires`] documents).
    fn predates(&self, started_at: Option<i64>) -> bool {
        matches!(
            (self.created_ms, started_at),
            (Some(created), Some(started)) if created < started
        )
    }

    /// This Wake as a Turn anchor: the message's identity together with its
    /// server time, one fact. `None` when the payload carried no usable time —
    /// the Wake cannot be ordered, so no scope can be built from it.
    pub fn anchor(&self) -> Option<TurnAnchor> {
        Some(TurnAnchor {
            message_id: self.id.clone(),
            created_ms: self.created_ms?,
        })
    }

    /// Whether this Wake retires `task` — the backend's own completion
    /// correlation: a shell Wake names the task's shell id or the tool call
    /// that started it, and a subagent Wake names the task's child session. A
    /// Wake that names nothing retires nothing, and a Wake written before the
    /// task started cannot have completed it — but only when both times are
    /// known: an untimed record is durable evidence, never a reason to keep a
    /// phantom task live.
    ///
    /// A notice that reports **pending work** (`state="running"`, OpenCode
    /// 2.3+ reporting a subagent on every idle) retires nothing: the child
    /// still has background work outstanding, so the run is not over.
    pub fn retires(&self, task: &BackgroundTask) -> bool {
        if self.reports_pending_work() || self.predates(task.started_at) {
            return false;
        }
        let names_shell_or_call = |id: &str| {
            task.shell_id.as_deref() == Some(id)
                || task.tool.call_id == id
                || task.job_id.as_deref() == Some(id)
        };
        self.shell_id.as_deref().is_some_and(names_shell_or_call)
            || self.job_id.as_deref().is_some_and(names_shell_or_call)
            || self
                .child_id
                .as_deref()
                .is_some_and(|child| task.child_id.as_deref() == Some(child))
    }
}

/// What kind of event woke the Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeSource {
    /// A backgrounded shell command finished.
    Shell,
    /// A subagent finished.
    Subagent,
    /// The server restarted while the Session was working.
    Restart,
    /// The backend resumed an interrupted response.
    Interrupt,
    /// A source this build does not know, kept verbatim.
    Other(String),
    /// The payload named no source at all (OpenCode 2.0.x's interruption
    /// continuation carries no marker).
    Unknown,
}

impl WakeSource {
    /// Whether this Wake is a genuine resumption (spec #602): the Backend
    /// resumed work the Turn had left — a finished background shell or
    /// subagent, a server restart, an interrupted response. Only these may
    /// open a Wake continuation Card; a source this build cannot classify (an
    /// `Other(_)` marker, or [`Self::Unknown`] on a payload that named none)
    /// never does, so a Wake-less content diff and a mislabelled event both
    /// stay off the 「已恢复执行」 path.
    pub fn is_genuine_resumption(&self) -> bool {
        matches!(
            self,
            Self::Shell | Self::Subagent | Self::Restart | Self::Interrupt
        )
    }

    /// Whether this Wake reports a Background Task's **completion**: the one
    /// source class whose resumed work a card takes over by rendering it where
    /// the task lived (ADR-0066, issue #1087). Restart and interrupt Wakes are
    /// resumptions too, but they keep their own 承接 split — a server restart
    /// and an interrupted response are not a task completing on the card that
    /// hosted it.
    pub fn is_completion(&self) -> bool {
        matches!(self, Self::Shell | Self::Subagent)
    }
}

/// Work the agent left running in the background: derived from the assistant
/// tool part that started it, live until its Wake retires it (ADR-0059). While
/// one is live its Turn is not complete.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundTask {
    /// The tool call that started the task — the part's own identity, or a
    /// job's identity (the job id as the call id, the kind as the name) for a
    /// job-sourced task (ADR-0118).
    pub tool: ToolIdentity,
    /// The shell the task runs in, when the part or job reported one.
    pub shell_id: Option<String>,
    /// The child session a subagent runs in, when the part or job reported one.
    pub child_id: Option<String>,
    /// When the tool call started the task, when the payload reported a time.
    pub started_at: Option<i64>,
    /// The running job that represents this run, when known (ADR-0118): the
    /// job a transcript-derived task was deduped against, or the job this task
    /// itself was discovered from. A tool-part task carries upstream 2.4's own
    /// alias from decode time — a shell job's id is its `shellID`, a subagent
    /// job's its `childSessionID` — so a Wake naming only the job retires it.
    /// This is the association key only — whether the row IS the job is
    /// [`Self::job_sourced`].
    pub job_id: Option<String>,
    /// Whether this task exists only because of the job list (ADR-0118). A
    /// job-sourced row keeps the job's identity and has no launch part; a
    /// tool-part task the job list merely corroborates keeps `job_id` for the
    /// Wake association but stays `false`, so the runtime/Cleanup lifecycle
    /// still treats it as a tool task.
    pub job_sourced: bool,
    /// The task's own neutral label, when the fact that named it carried one:
    /// a shell's command, a subagent's description, a job's kind-specific
    /// label (a Code Mode script's first line, an image/video path, a shell
    /// job's command, a subagent job's description). Presentation decides how
    /// to show it; the model never guesses one (ADR-0118).
    pub label: Option<String>,
    /// For a **Child Job** — a job owned by a descendant session — the owning
    /// subagent row's label, when a task in the same read names that child.
    /// `None` renders the neutral `↳ 子会话` fallback (ADR-0118).
    pub owner_label: Option<String>,
    /// Whether this task is a **Child Job**: a job whose owner session is not
    /// the session whose transcript named it (ADR-0118). Set by the job merge
    /// from the job's `sessionID`; a tool-part task is always the session's
    /// own work, so it stays `false`. The presentation layer reads this — never
    /// `owner_label` alone, which is `None` for both an own-session job and a
    /// child job no row in the read names.
    pub child_job: bool,
}

impl BackgroundTask {
    /// Whether this row is **job-sourced**: it exists only because the job
    /// list named it (its own row). A tool-part task the job list merely
    /// corroborates carries a `job_id` too, but is not job-sourced — it keeps
    /// its launch identity/kind and still takes the normal runtime verdicts
    /// and Cleanup treatment (ADR-0118). An explicit fact, never derived from
    /// id equality: a job whose id happens to equal a tool task's call id must
    /// not turn that tool task into the job's row. The one home for the
    /// predicate, so its call sites cannot drift.
    pub fn is_job_sourced(&self) -> bool {
        self.job_sourced
    }
}

/// How a shell Background Task ended, as the runtime reports it (V2's
/// `/api/shell/{id}` terminal statuses). A status this build does not know
/// stays verbatim, like every other tolerant arm of the read model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEnd {
    Exited,
    Timeout,
    Killed,
    /// A status this build does not know, kept verbatim.
    Other(String),
}

impl ShellEnd {
    /// The known terminal statuses with the variant each names, in ONE table
    /// both directions read (ADR-0080): [`Self::as_str`] looks the variant up
    /// and [`Self::from_status`] the status, so a wire spelling is written once
    /// and the two can never drift. Only [`Self::Other`] can lie outside it,
    /// and it stays verbatim.
    const KNOWN: &'static [(&'static str, ShellEnd)] = &[
        ("exited", ShellEnd::Exited),
        ("timeout", ShellEnd::Timeout),
        ("killed", ShellEnd::Killed),
    ];

    /// The status string the runtime reported, as a durable ending records it
    /// (ADR-0080): the reverse of [`ShellEnd::from_status`], so a recorded
    /// evidence ending round-trips the verdict verbatim.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Other(status) => status,
            known => Self::KNOWN
                .iter()
                .find_map(|(status, end)| (end == known).then_some(*status))
                .expect("every non-Other ShellEnd is in KNOWN"),
        }
    }

    /// The [`ShellEnd`] a recorded status names — the tolerant reverse of
    /// [`ShellEnd::as_str`], so a status this build does not know stays
    /// verbatim in [`ShellEnd::Other`].
    pub fn from_status(status: &str) -> Self {
        Self::KNOWN
            .iter()
            .find_map(|(known, end)| (*known == status).then(|| end.clone()))
            .unwrap_or_else(|| Self::Other(status.to_string()))
    }
}

/// One shell's runtime verdict from a reconciliation read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellRuntime {
    /// The runtime reports the shell running.
    Running,
    /// The runtime knows the shell and reports a terminal end.
    Ended {
        end: ShellEnd,
        completed_at: Option<i64>,
    },
    /// The runtime has no record of the shell: the record was removed, or the
    /// process that hosted it is gone. The task is not running under the
    /// attached server.
    Missing,
}

/// The bytes one shell output window reads (spec #588, ticket #592): the
/// server's own tail idiom asks for the record's last slice, so the window is
/// bounded whatever the command printed. Four KiB matches the completion
/// entry's own tail bound (#593).
pub const SHELL_OUTPUT_WINDOW_BYTES: usize = 4 * 1024;

/// The lines one shell output window shows (spec #588, ticket #592): the last
/// ones of the byte window, so "it is actually alive" reads at a glance. The
/// card's copy names the actual count when the window clipped.
pub const SHELL_OUTPUT_WINDOW_LINES: usize = 15;

/// One live shell's captured output window as an output read established it
/// (spec #588, ticket #592): the record's last bounded bytes, decoded and
/// clipped to the last bounded lines. The Bridge renders it under the shell's
/// ledger row; the completion entry reuses the same read for its fold body
/// (#593). Display-only: it never prompts, retires or settles anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutputWindow {
    /// The window's text: the last [`SHELL_OUTPUT_WINDOW_LINES`] lines of the
    /// record's last [`SHELL_OUTPUT_WINDOW_BYTES`] bytes, decoded UTF-8, with
    /// no trailing newline. Empty when the record exists but captured nothing
    /// (a successful read with nothing to show): a readable-empty window that
    /// the row and the entry omit, never an error and never 「输出已不可用」.
    pub text: String,
    /// Whether the record held more output than the window shows — the byte
    /// slice clipped it, or whole lines were dropped at its head. The card
    /// appends 「仅最后 N 行 · 已截断」; `false` means the window is the whole
    /// capture.
    pub clipped: bool,
    /// When the window was captured (cola's clock, ms): the 「截至于 HH:MM」
    /// label's own clock, stamped at the read that established it.
    pub captured_ms: i64,
}

/// One shell's output as a shared reconcile read established it (spec #588,
/// #592), keyed by shell id on the read: the window the row renders, or the
/// read spent with nothing to show. An absent key means no output read was
/// spent this cycle (the shared throttle), so a previously rendered window
/// stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellOutputRead {
    /// The record answered: output to show, or a readable-empty capture (an
    /// empty window) — both are successes, and [`Self::window`] tells apart
    /// what renders.
    Window(ShellOutputWindow),
    /// The read was spent and answered no record at all — a failed read or a
    /// vanished record. The window is omitted entirely, never rendered as an
    /// empty panel; the completion entry's own read says 「输出已不可用」 for
    /// this outcome (and only for it).
    Unavailable,
}

impl ShellOutputRead {
    /// The window this read renders, when it established one: `None` for an
    /// empty capture and for an unavailable record — the row omits both —
    /// while the completion entry's own read keeps the two apart: an empty
    /// capture leaves the entry identity-only and only a vanished or
    /// unreadable record says 「输出已不可用」 (spec #588, review).
    pub fn window(&self) -> Option<&ShellOutputWindow> {
        match self {
            Self::Window(window) if !window.text.is_empty() => Some(window),
            _ => None,
        }
    }
}

/// One subagent child session's runtime verdict: whether the server owns a live
/// drain for it. Only the live/inactive bit is read — the child's own transcript
/// is a separate, heavier read no reconciliation path needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildRuntime {
    /// The runtime reports the child session's drain active.
    Running,
    /// The runtime does not report the child active.
    Inactive,
}

/// The runtime evidence one reconciliation read carries, in the order asked.
/// An id with no verdict is no evidence at all — the caller must leave its task
/// exactly as the transcript read it, never guess.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskRuntime {
    pub shells: Vec<(String, ShellRuntime)>,
    pub children: Vec<(String, ChildRuntime)>,
}

impl TaskRuntime {
    /// The verdict for one shell id, when the read produced one.
    pub fn shell(&self, shell_id: &str) -> Option<&ShellRuntime> {
        self.shells
            .iter()
            .find(|(id, _)| id == shell_id)
            .map(|(_, verdict)| verdict)
    }

    /// The verdict for one child session id, when the read produced one.
    pub fn child(&self, child_id: &str) -> Option<ChildRuntime> {
        self.children
            .iter()
            .find(|(id, _)| id == child_id)
            .map(|(_, verdict)| *verdict)
    }
}

/// The evidence one child session's newest assistant message carries about its
/// Background Task's run (#591, issue #464): the shared reconcile step's
/// second, lighter read — one page, newest assistant first — spent on a
/// suspect the runtime no longer reports active. Positive evidence only: a
/// terminal step finish with the message's completion stamp, or a child
/// session the server no longer knows; anything else is no evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildEvidence {
    /// The newest assistant message finished its run with a terminal step
    /// finish and the server's completion stamp. `started_at` is the turn's own
    /// start when the producer reports one (Codex's persisted turn does): the
    /// stale guard uses it to tell this run's turn from a previous turn that
    /// merely completed after the run's start. `None` falls back to
    /// `completed_at`.
    Terminal {
        completed_at: i64,
        started_at: Option<i64>,
    },
    /// The child session does not exist at the attached server (a 404 read):
    /// the run cannot still be hosted there. The retirement is identity-only,
    /// like a shell the runtime has no record of.
    Gone,
    /// No evidence: the newest assistant message is not terminal (or no
    /// assistant message was read at all). The task stays exactly as the
    /// runtime marked it — never guessed dead.
    Unfinished,
}

/// A Background Task a runtime reconciliation retired while no Wake retired it
/// (issue #454): the completion record was lost, and the runtime either
/// reported a terminal end or no longer knows the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRetirement {
    pub task: BackgroundTask,
    pub ending: TaskRetirementEnding,
    /// When the run ended, when the runtime reported a completion time; the
    /// `Lost` ending carries none (the runtime had nothing to report).
    pub finished_at: Option<i64>,
    /// The run's own label when the retirement came from an [`AgentRun`]
    /// (spec #1057's P4): the completion entry names the run it belongs to,
    /// not a re-join through the launch payload (which a multi-child launch or
    /// a compacted read may not carry). `None` for a Background Task, whose
    /// label is still joined from its originating input.
    pub label: Option<String>,
}

/// What took a task out of the live list, as its [`TaskRetirement`] records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRetirementEnding {
    /// The runtime reported a terminal end for the shell.
    Ended(ShellEnd),
    /// The runtime has no record of the task.
    Lost,
    /// The child session's own newest assistant message reported a terminal
    /// run (#591, issue #464): the runtime no longer lists the child active,
    /// and the child transcript's terminal step finish (with its completion
    /// stamp) ends the task without a Wake. Only a subagent carries it; the
    /// ledger renders it as the runtime's own 结束 ending.
    ChildEnded,
    /// The child session's terminal evidence ended a run the client itself
    /// had already reported `Failed`: the entry keeps the client's own 失败
    /// word rather than the runtime's generic 结束.
    ClientFailed,
    /// The child session's terminal evidence ended a run the client itself
    /// had already reported `Cancelled`: the entry keeps 已取消.
    ClientCancelled,
    /// The user's cleanup click retired the task (spec #588, ticket #590):
    /// never produced by a read, only by
    /// [`RunLifecycle::cleanup`](crate::backend::runs::RunLifecycle::cleanup),
    /// and recorded in the process-local overlay like every other retirement.
    Cleaned,
}

/// One item of the recent-conversation tail (ADR-0082): a conversation message,
/// or a **Compaction** marker interleaved at its own server position. A marker
/// is not a message — it never consumes one of the tail's four message slots.
#[derive(Debug, Clone, PartialEq)]
pub enum TailEntry {
    /// A conversation message, with the File Contents it carried.
    Message(TailMessage),
    /// A Compaction that happened inside the tail's window.
    Compaction(TailMarker),
}

impl TailEntry {
    /// The server time this entry sits at — the key the tail interleaves by.
    pub fn created_ms(&self) -> i64 {
        match self {
            TailEntry::Message(message) => message.created_ms,
            TailEntry::Compaction(marker) => marker.created_ms,
        }
    }

    /// This entry as a conversation message — `None` for a Compaction marker,
    /// which is a marker rather than a message. Test-only now that the live
    /// lead keeps markers and iterates the entries themselves.
    #[cfg(test)]
    pub fn message(&self) -> Option<&TailMessage> {
        match self {
            TailEntry::Message(message) => Some(message),
            TailEntry::Compaction(_) => None,
        }
    }
}

/// One conversation message's tail entry: its role, created time, verbatim text,
/// and the File Contents it carries (a files-only message has an empty `text`
/// and at least one file; ADR-0076).
#[derive(Debug, Clone, PartialEq)]
pub struct TailMessage {
    pub role: MessageRole,
    pub created_ms: i64,
    pub text: String,
    /// The message's File Contents, in part order — recorded as lines wherever
    /// the message's body is shown, never re-delivered as a File Message.
    pub files: Vec<FileContent>,
}

impl TailMessage {
    /// The entry's body as it is shown where the message's body is shown: its
    /// verbatim text, then one record line per File Content (`📎 name · mime ·
    /// size`) newline-joined. A text-only entry is byte-for-byte its own text.
    pub fn body_text(&self) -> String {
        let records = FileContent::record_lines(&self.files);
        FileContent::join_records(&self.text, &records)
    }
}

/// One **Compaction** inside the tail's window (ADR-0082): the fact itself,
/// plus the server time of the message that carried it (a part carries none),
/// so the marker takes its place among the kept messages.
#[derive(Debug, Clone, PartialEq)]
pub struct TailMarker {
    pub created_ms: i64,
    pub compaction: Compaction,
}

/// A message part, typed. Unknown kinds decode into [`Part::Other`] with their
/// raw payload, so a newer backend never breaks the read.
///
/// A tool call stays inline. ADR-0105's semantic fields make `ToolCall` the
/// largest variant and trip `large_enum_variant`; boxing it (`Part::Tool(Box<
/// ToolCall>)`) would add a deref to every renderer, adapter and bridge site
/// that reads a call — a hot, transient per-read value — for no measured win,
/// so the variant stays inline deliberately.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(TextPart),
    Reasoning(ReasoningPart),
    Tool(ToolCall),
    StepStart(StepStart),
    StepFinish(StepFinish),
    Patch(Patch),
    /// A user message's file attachment, decoded into the typed
    /// [`FileContent`] view (ADR-0076). A `file` part that inlines no payload
    /// is not a File Content and stays [`Part::Other`].
    File(FileContent),
    /// One **Compaction** (ADR-0082): a generation-neutral fact stating how it
    /// ended, why it ran, the summary it wrote and the usage of its own
    /// request. V2 states it as a message of its own; V1 states it as a
    /// `CompactionPart` plus a paired assistant summary message. It is
    /// renderable content, so a card cannot settle on the read that delivered
    /// it.
    Compaction(Compaction),
    /// A part kind this build does not model, kept raw.
    Other(OtherPart),
}

impl Part {
    /// The server time the part started producing, when it reports one: text,
    /// reasoning and tool parts carry a start; boundary kinds carry none. The
    /// one place the part-kind-to-time mapping lives, so liveness reads cannot
    /// drift.
    ///
    /// A Compaction reports none: its server time is its MESSAGE's
    /// (`time.created`), which a part cannot see — the renderer reads the
    /// message, one level up.
    pub fn started_at(&self) -> Option<i64> {
        match self {
            Part::Text(text) => text.started_at,
            Part::Reasoning(reasoning) => reasoning.started_at,
            Part::Tool(call) => call.started_at,
            Part::StepStart(_)
            | Part::StepFinish(_)
            | Part::Patch(_)
            | Part::File(_)
            | Part::Compaction(_)
            | Part::Other(_) => None,
        }
    }
}

/// An assistant's (or user's) text part.
#[derive(Debug, Clone, PartialEq)]
pub struct TextPart {
    pub text: String,
    /// Server time the part started producing, when reported.
    pub started_at: Option<i64>,
}

/// An assistant's reasoning part.
#[derive(Debug, Clone, PartialEq)]
pub struct ReasoningPart {
    pub text: String,
    /// Server time the part started producing, when reported.
    pub started_at: Option<i64>,
}

/// A step boundary that carries no renderable content.
#[derive(Debug, Clone, PartialEq)]
pub struct StepStart;

/// A step's finish. Its reason declares the Turn's completion state.
#[derive(Debug, Clone, PartialEq)]
pub struct StepFinish {
    pub reason: FinishReason,
}

/// Why a step finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    /// The model paused to run tools; the Turn is NOT complete.
    ToolCalls,
    Stop,
    Length,
    ContentFilter,
    Error,
    /// A reason this build does not know — terminal, like every reason except
    /// a pause to run tools.
    Other(String),
    /// No reason was reported at all: NOT terminal. Completion is only ever
    /// declared by a reason the server spelled out.
    Unknown,
}

impl FinishReason {
    /// Whether this reason ends the Turn: every reason except a pause to run
    /// tools and a missing one.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::ToolCalls | Self::Unknown)
    }
}

/// A snapshot patch part: the files a step changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patch {
    pub hash: Option<String>,
    pub files: Vec<String>,
}

/// A part kind this build does not model, kept raw.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherPart {
    /// The backend's kind name, empty when the payload named none.
    pub kind: String,
    pub raw: Value,
}

/// One **Compaction** (ADR-0082): the Backend summarized the Session's older
/// conversation to free its context window. A Session-scoped fact — it answers
/// no prompt, is never a Turn anchor, and may happen between Turns — carrying
/// how it ended, why it ran, the summary it wrote, and the usage of its own
/// request (never the size of the context it produced).
#[derive(Debug, Clone, PartialEq)]
pub struct Compaction {
    pub status: CompactionStatus,
    pub reason: CompactionReason,
    /// The summary this compaction wrote. Empty while it is still running (the
    /// Backend writes the text only at the end) and on a failure.
    pub summary: String,
    /// The usage of the compaction request itself: it rides this fact alone and
    /// is never the Turn's context figure (ADR-0044).
    pub usage: Option<TokenUsage>,
    /// The Backend's failure message, on a failed compaction. `None` for every
    /// other status.
    pub error: Option<String>,
    /// The verbatim recent tail V2 keeps beside the summary. Decoded as part of
    /// the protocol fact and never rendered (ADR-0082): it is history the
    /// reader already has.
    pub recent: String,
}

/// How a compaction ended. A payload that reports no `status` (V1's shape,
/// which has no such field) is [completed](CompactionStatus::Completed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    /// Still summarizing. No summary is readable yet.
    Running,
    Completed,
    Failed,
}

/// Why a compaction ran: on its own because the window filled
/// ([`Auto`](CompactionReason::Auto), V1's `overflow` included), or because the
/// user asked ([`Manual`](CompactionReason::Manual)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionReason {
    Auto,
    Manual,
}

/// One tool call: who it is, what it means, how it is doing, and its raw
/// payloads. The identity, raw payloads and output belong to the vendor; the
/// semantics ([`ToolKind`], [`ToolDetail`], the client's title and the
/// locations it touched) are the adapter's declaration (ADR-0105). The card
/// selects a renderer from `(kind, detail)` — the `Execute` family does so today;
/// the remaining name arms move one migration ticket at a time.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub identity: ToolIdentity,
    /// The coarse kind of work the call does, in ACP's vocabulary.
    pub kind: ToolKind,
    /// The client's own human title for the call, when it reported one.
    pub title: Option<String>,
    /// The files (or paths) the call touched, when the adapter can name them.
    pub locations: Vec<ToolLocation>,
    pub status: ToolStatus,
    /// Server time the call started, when reported.
    pub started_at: Option<i64>,
    /// The raw structured input, verbatim.
    pub input: Option<Value>,
    /// The raw metadata, verbatim — an edit's unified diff lives here.
    pub metadata: Option<Value>,
    pub output: ToolOutput,
    /// The shared shape the call carries, when the adapter recognises one.
    pub detail: ToolDetail,
}

/// Test-only: every adapter sets all four semantic fields explicitly through
/// `ToolCall::declared`; this is for fixtures that exercise only the raw
/// payloads and complete their literal with `..ToolCall::default()`.
#[cfg(test)]
impl Default for ToolCall {
    /// A neutral, semantics-free starting point: no identity, `Other`/`Opaque`,
    /// no title or locations.
    fn default() -> Self {
        Self {
            identity: ToolIdentity {
                name: String::new(),
                call_id: String::new(),
            },
            kind: ToolKind::Other,
            title: None,
            locations: Vec::new(),
            status: ToolStatus::Unknown,
            started_at: None,
            input: None,
            metadata: None,
            output: ToolOutput::default(),
            detail: ToolDetail::Opaque,
        }
    }
}

/// A tool call's coarse category — ACP's `ToolKind` exactly, declared by the
/// adapter rather than sniffed from the payload (ADR-0105). [`Other`] is the
/// default only for an id the adapter does not recognise; a shared id without
/// a mapping fails the adapter's conformance test.
///
/// [`Other`]: ToolKind::Other
// ACP's complete vocabulary: the variants no adapter produces yet (a delete,
// a move, a reasoning tool, a mode switch) are still declared, so a third
// adapter answers the same enum instead of extending it.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

/// One location a tool call touched: a path and, when reported, a line in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLocation {
    pub path: String,
    pub line: Option<u32>,
}

/// The shared shape a tool call carries. Typed only where two adapters agree
/// on the semantics; a vendor tool with no shared shape is [`Opaque`] and one
/// with nothing extra to say is [`None`] (ADR-0105).
///
/// [`None`]: ToolDetail::None
/// [`Opaque`]: ToolDetail::Opaque
#[derive(Debug, Clone, PartialEq)]
pub enum ToolDetail {
    /// A known shared tool with nothing extra to declare.
    None,
    /// The call is the plan surface's carrier: a tool whose payload carries the
    /// plan's own list (`todowrite` today). Additive to spec #1057's canonical
    /// shape: it is the neutral fact that lets the card render the plan without
    /// reading either a vendor id or an arbitrary payload — an adapter maps its
    /// plan tool here, and a call the adapter leaves `Opaque`/`None` is never
    /// sniffed for a todo list.
    Plan,
    /// The call carries a loaded **skill** (`skill` today): the card's
    /// skill-envelope presentation is chosen by this fact, never by the id.
    Skill,
    /// The call carries a **question** (`question` today): the card's question
    /// summary is chosen by this fact, never by the id.
    Ask,
    /// A shell-like command: the command line, its working directory, the
    /// client's own one-line description of it, the exit code it recorded, and
    /// whether it timed out.
    ///
    /// `description` is additive to spec #1057's canonical shape: V1's `bash`
    /// input carries one and the panel has always rendered it (`📝 …`), so the
    /// shape keeps the fact rather than dropping a line the reader had. A
    /// client whose wire has no such field leaves it `None`.
    Command {
        command: String,
        cwd: Option<String>,
        description: Option<String>,
        exit: Option<i64>,
        timeout: bool,
    },
    /// A Code Mode program: its source, language, and the nested calls it made.
    /// The nested rows are the client's `toolCalls`, not transcript calls of
    /// their own.
    ///
    /// `error` is additive to spec #1057's canonical shape: Code Mode's own
    /// failure (a syntax error, an empty program, a runtime diagnostic) is a
    /// recorded fact — the wire's `metadata.error` — that no nested call has to
    /// show, so without it a failed program with clean nested calls would render
    /// as a success.
    ///
    /// It is a FLAG, not a message: the wire writes the key only on a failure
    /// and always as `true` (upstream's `ExecuteOutput` spreads
    /// `...(result.ok ? {} : { error: true })`), and the official client tests
    /// `metadata.error === true` for exactly that reason. A non-boolean value is
    /// therefore not a failure this build can name, and the API takes no message
    /// it would have to invent one for; the program's diagnostic reaches the
    /// reader through its output text.
    Program {
        source: String,
        language: Option<String>,
        calls: Vec<NestedCall>,
        error: bool,
    },
    /// The files a call edited, each with its action and diff.
    FileEdits(Vec<FileEdit>),
    /// A search: its query, its match count when reported, and its scope.
    ///
    /// `matches` is the count the client recorded: a real match count where its
    /// wire reports one (`grep`'s `matches`, `glob`'s `count`), else the number
    /// of result rows Codex's `webSearch` records — that wire carries no count
    /// field, so its rows are the only count available.
    Search {
        query: Option<String>,
        matches: Option<u64>,
        scope: SearchScope,
    },
    /// A file (or directory) read. An empty path in a read is
    /// `Read { path: None }` — it is still a read.
    Read {
        path: Option<String>,
        preview: Option<String>,
        directory: bool,
        /// Whether the call's presentation is an IMAGE view, not a text
        /// preview. The adapter declares it (Codex's `imageView` is true); the
        /// card selects the image panel by this neutral fact, never the vendor
        /// name.
        image: bool,
    },
    /// A call that launches, addresses or reports on an agent run. The `runs`
    /// are filled by the AgentRun ticket; P1 only lands the variant.
    Delegation {
        runs: Vec<AgentRunRef>,
        effect: DelegationEffect,
    },
    /// A vendor tool with no shared shape: render raw (ADR-0042).
    Opaque,
}

impl ToolDetail {
    /// The paths this detail names, in the order it lists them: a read's file,
    /// or every edited file. The adapter writes the same list into
    /// [`ToolCall::locations`], so the two cannot disagree.
    pub fn locations(&self) -> Vec<ToolLocation> {
        match self {
            Self::Read { path: Some(path), .. } if !path.is_empty() => vec![ToolLocation {
                path: path.clone(),
                line: None,
            }],
            Self::FileEdits(edits) => edits
                .iter()
                .filter(|edit| !edit.path.is_empty())
                .map(|edit| ToolLocation {
                    path: edit.path.clone(),
                    line: None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// One file a [`ToolDetail::FileEdits`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEdit {
    pub path: String,
    pub action: FileAction,
    /// A rename's destination.
    pub rename_to: Option<String>,
    /// The unified diff, none for a no-hunk rename.
    pub diff: Option<String>,
}

/// What happened to a file in a [`FileEdit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileAction {
    Add,
    Update,
    Delete,
    Rename,
}

/// The hunk body of a unified diff: everything from the first `@@` line on.
/// The [`FileEdit`] already names the path and action, so the header block
/// (`Index:`, `diff --git`, `---`/`+++`) is not part of the body the card
/// renders — and its `---`/`+++` lines must not be counted as a deletion and an
/// addition. A value with no hunk (a binary change's message) is kept whole.
///
/// This is the read model's normalisation, shared by every adapter that
/// declares a [`ToolDetail::FileEdits`] (ADR-0105): a producer never hands the
/// card a diff framing it would have to parse again.
pub fn file_edit_hunks(diff: &str) -> Option<String> {
    let lines: Vec<&str> = diff.lines().collect();
    if let Some(start) = lines.iter().position(|line| line.starts_with("@@")) {
        let body = lines[start..].join("\n");
        return (!body.trim().is_empty()).then_some(body);
    }
    // A body with no hunk: strip the framing lines and keep whatever else the
    // producer wrote (a binary change's `Binary files … differ`, a mode or
    // rename explanation). Only framing left means the FileEdit's action and
    // rename_to already say everything there is.
    let kept: Vec<&str> = diff
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.trim().is_empty() && !is_diff_framing_line(line))
        .collect();
    (!kept.is_empty()).then(|| kept.join("\n"))
}

/// One line of a unified diff's framing (`Index:`, `---`, `+++`, git's
/// `diff --git`/`rename`/mode lines): present only before the first hunk.
fn is_diff_framing_line(line: &str) -> bool {
    line.starts_with("Index: ")
        || line.starts_with("diff --git ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("index ")
        || line.starts_with("===")
        || line.starts_with("similarity index ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
}

/// One [`FileEdit`] recovered from a unified diff whose payload does not state
/// the path separately (V1's patch metadata, a bare `metadata.diff`). The
/// header block supplies the action and the names: `/dev/null` on the old side
/// is an Add, on the new side a Delete, two different names a Rename; anything
/// else is an Update on `path_hint`, the index line, or the new side.
pub fn file_edit_from_diff(path_hint: Option<&str>, diff: &str) -> Option<FileEdit> {
    let hunks = file_edit_hunks(diff);
    let mut index = None;
    let mut old = DiffSide::default();
    let mut new = DiffSide::default();
    let mut rename_from = None;
    let mut rename_to = None;
    let mut git_old = None;
    let mut git_new = None;
    for line in diff.lines() {
        if line.starts_with("@@") {
            break;
        }
        if let Some(path) = line.strip_prefix("Index: ") {
            index = Some(path.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((a, b)) = rest.split_once(" b/") {
                git_old = Some(a.trim_start_matches("a/").to_string());
                git_new = Some(b.trim().to_string());
            }
        } else if let Some(path) = line.strip_prefix("rename from ") {
            rename_from = Some(path.trim().to_string());
        } else if let Some(path) = line.strip_prefix("rename to ") {
            rename_to = Some(path.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("--- ") {
            old = DiffSide::parse(rest);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            new = DiffSide::parse(rest);
        }
    }
    let header_old = rename_from.or(old.path.clone()).or(git_old);
    let header_new = rename_to.or(new.path.clone()).or(git_new);
    let (action, path, rename_to) = if old.null && new.path.is_some() {
        (FileAction::Add, new.path.clone(), None)
    } else if new.null && old.path.is_some() {
        (FileAction::Delete, old.path.clone(), None)
    } else if old.path.is_some() && new.path.is_some() && old.path != new.path {
        (FileAction::Rename, old.path.clone(), new.path.clone())
    } else if header_old.is_some() && header_new.is_some() && header_old != header_new {
        (FileAction::Rename, header_old.clone(), header_new.clone())
    } else {
        (
            FileAction::Update,
            path_hint
                .map(str::to_string)
                .or(index)
                .or(header_new)
                .or(header_old),
            None,
        )
    };
    Some(FileEdit {
        path: path?,
        action,
        rename_to,
        diff: hunks,
    })
}

/// One side of a `---`/`+++` header: its path (`a/`/`b/` dropped) or the
/// `/dev/null` marker.
#[derive(Default)]
struct DiffSide {
    path: Option<String>,
    null: bool,
}

impl DiffSide {
    fn parse(rest: &str) -> Self {
        let path = rest.split('\t').next().unwrap_or(rest).trim();
        if path == "/dev/null" {
            return Self {
                path: None,
                null: true,
            };
        }
        let path = path
            .strip_prefix("a/")
            .or_else(|| path.strip_prefix("b/"))
            .unwrap_or(path);
        Self {
            path: (!path.is_empty()).then(|| path.to_string()),
            null: false,
        }
    }
}

/// Merge edits that name the same path, in first-seen order: a patch that
/// updates one file twice is one file (the `+A −D` totals and the open button
/// must not see two), and a rename/add/delete later in the patch wins the
/// action while every hunk stays.
pub fn merge_file_edits(edits: impl IntoIterator<Item = FileEdit>) -> Vec<FileEdit> {
    let mut merged: Vec<FileEdit> = Vec::new();
    for mut edit in edits {
        if let Some(existing) = merged.iter_mut().find(|existing| existing.path == edit.path) {
            existing.action = edit.action;
            if edit.rename_to.is_some() {
                existing.rename_to = edit.rename_to.take();
            }
            if let Some(diff) = edit.diff.take() {
                existing.diff = Some(match existing.diff.take() {
                    Some(previous) => format!("{previous}\n{diff}"),
                    None => diff,
                });
            }
        } else {
            merged.push(edit);
        }
    }
    merged
}

/// A Code Mode program's nested tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedCall {
    pub name: String,
    pub status: ToolStatus,
    pub input: Option<Value>,
}

/// The scope a [`ToolDetail::Search`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchScope {
    /// Filenames: `glob`.
    FileName,
    /// File contents: `grep`.
    Content,
    /// The web: `websearch`.
    Web,
}

/// How a delegation call relates to the run it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DelegationEffect {
    Launch,
    Address,
    Report,
}

/// A reference to an agent run, keyed by the run's stable identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRunRef {
    pub run_id: String,
    /// The adapter's declaration for THIS receiver, when one call names several
    /// runs that do not share a state (Codex's `agentsStates`). `None` means
    /// the call's own status applies to this run (spec #1057's multi-child
    /// launch).
    pub status: Option<RunStatus>,
}

/// A reference to one tool call, used by an [`AgentRun`]'s relations.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolCallRef {
    pub call_id: String,
}

/// One **Agent Run**: a child agent a Turn set running (ADR-0105, spec #1057's
/// canonical shapes). OpenCode's `task`/`subagent` child session and Codex's
/// collaboration child are the same fact, so the liveness line, the ledger,
/// the completion entry and `/sub` read one record instead of four display
/// paths.
///
/// A launch keeps its Tool Panel (the record of the request); a call that only
/// addresses the run is a receipt on it; a report updates the run and is never
/// a panel.
///
/// The reached shape is one identity for a child-bearing run:
/// `run_id == child_id == task_run_id`, because a fact names a child to create
/// it. The three fields stay for their ROLES, not for three values: `run_id` is
/// the live identity a relation/`AgentRunRef` keys on, `child_id` is the
/// client's session/thread the liveness gather reads, and `task_run_id` is
/// ADR-0080's durable key the ledger writes an ending under. A report that
/// names no child is the call-keyed case (ADR-0108 §1): `run_id` is the
/// creating call's id, `child_id` is filled by a later sighting, and
/// `task_run_id` moves to the child id with it. A call-keyed run has no
/// evidence read, so its only exit is a Cleanup.
///
/// [`Self::status`] is the client's statement about the run; cola's
/// `TaskEnding` is a separate, durable fact and is never folded into it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRun {
    /// The live run's identity — the child id. Never re-keyed by a later
    /// sighting.
    pub run_id: String,
    /// ADR-0080's durable key (amended for runs by #1061): the run's **child
    /// id**, the one id every fact and every read window names the run by.
    /// Never re-minted; later ids are aliases.
    pub task_run_id: Option<String>,
    /// The client's child session/thread id — the identity the liveness gather
    /// reads. Equal to `run_id` for every derived run except a call-keyed one
    /// waiting for its child id, whose `run_id` is the creating call's.
    pub child_id: Option<String>,
    /// The label the client gave the child (a description, a prompt, an agent
    /// path), or the run id when it named none.
    pub label: String,
    /// The subagent type / agent path / model, when reported.
    pub agent: Option<String>,
    pub started_at: Option<i64>,
    /// The client's own statement only; the durable ending is cola's.
    pub status: RunStatus,
    /// What the run is doing now, when the read established it (ADR-0054).
    pub activity: Option<RunActivity>,
    /// The newest client observation's clock — a launch or a report — when one
    /// was given. It orders observations: an older report must not revive a run
    /// a later report ended, and a resume whose clock is at or after the
    /// newest observation becomes the current statement.
    pub observed_at: Option<i64>,
    /// Every call that launched or resumed this run — a set, because a resumed
    /// `task` launches the same child again.
    pub launched_by: Vec<ToolCallRef>,
    /// Every call that addressed this run, any addressing verb.
    pub addressed_by: Vec<ToolCallRef>,
    /// The `subAgentActivity` observations of this run, one entry per call.
    pub reported_by: Vec<ToolCallRef>,
}

impl AgentRun {
    /// Whether the client still reports this run as live. `Unknown` is not
    /// terminal (spec #1057's "a run always has an exit"), so it counts as
    /// live until evidence or a cleanup retires it.
    pub fn is_live(&self) -> bool {
        !self.status.is_terminal()
    }

    /// Every id the run is known by, the live identity first — what a durable
    /// ending, a liveness-tier record or an unconfirmed marker matches
    /// against. The `launched_by` call ids are part of that set: the runtime's
    /// `⚠️ 状态待确认` marker is keyed by the LAUNCH call id even though the
    /// run's durable key is the child id, so a row that asked only the latter
    /// lost the marker (and with it #590's only cleanup exit).
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.run_id.as_str())
            .chain(self.task_run_id.as_deref())
            .chain(self.child_id.as_deref())
            .chain(self.launched_by.iter().map(|call| call.call_id.as_str()))
    }

    /// The `Task Ending` key this run's durable records use (ADR-0080): the
    /// task run id when minted, else the live identity — never an invented id.
    pub fn ending_key(&self) -> &str {
        self.task_run_id.as_deref().unwrap_or(self.run_id.as_str())
    }
}

/// The client's statement about an [`AgentRun`]. Never terminal-by-assumption:
/// see [`AgentRun::is_live`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

impl RunStatus {
    /// Whether the client's statement is a terminal one. `Unknown` is NOT
    /// terminal: a run with no client statement still has an exit owed (its
    /// evidence or a cleanup), and `Running` obviously is not. This is the one
    /// predicate the fold, the render gather and the ledger read, so no surface
    /// can disagree about whether a run is still live.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        )
    }
}

/// What a live [`AgentRun`] is doing, in neutral semantics (ADR-0054/0105).
/// The card renders the tool token from [`Self::call`] and counts
/// [`Self::since`]; both waits may be live at once.
#[derive(Debug, Clone, PartialEq)]
pub struct RunActivity {
    /// The newest live call, in neutral semantics.
    pub call: Option<CallView>,
    /// Otherwise the phase the run's newest part implies.
    pub phase: Option<Phase>,
    /// A pending permission and/or question on the run.
    pub awaiting: Option<RunWaits>,
    /// The live call's server start when `call` is set (so a shell's elapsed
    /// counts from the call), else the newest phase activity's time.
    pub since: Option<i64>,
}

impl RunActivity {
    /// The time the rendered age counts from.
    pub fn clock_ms(&self) -> Option<i64> {
        self.call.as_ref().and_then(|call| call.started_at).or(self.since)
    }
}

/// The part a [`RunActivity`] renders when no call is live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    Waiting,
    Reasoning,
    Responding,
}

/// A live call, reduced to what the liveness line needs: the token
/// (`identity`, `kind`, `detail`) and its own server clock.
#[derive(Debug, Clone, PartialEq)]
pub struct CallView {
    pub identity: ToolIdentity,
    pub kind: ToolKind,
    pub detail: ToolDetail,
    /// The call's server start, when reported.
    pub started_at: Option<i64>,
}

/// The waits a run may be blocked on. Both can be live at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RunWaits {
    pub permission: bool,
    pub question: bool,
}

impl RunWaits {
    /// Whether either wait is live.
    pub fn any(&self) -> bool {
        self.permission || self.question
    }
}

/// A run a settled tool call moved to the background: which tool launched it
/// and the identity that tool's metadata carries for it. The call's own
/// durable record — the Background Task's live membership is separate
/// ([`BackgroundTask`], which a retiring Wake drops). The generation decoder
/// that owns the launch marker produces it (`ToolCall::background_launch`,
/// implemented beside the V2 decoders).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundLaunch {
    /// A backgrounded shell command: the shell it runs in, when the metadata
    /// named one.
    Shell { shell_id: Option<String> },
    /// A backgrounded subagent: the child session it runs in, when the
    /// metadata named one.
    Subagent { child_id: Option<String> },
}

/// A tool call's identity: the tool's name plus the call's opaque correlation
/// id. `Default` is the empty identity a [`BackgroundTask`] built
/// field-by-field starts from: a call id is always set by the fact that names
/// the run, so the model never carries a half identity into a comparison.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolIdentity {
    pub name: String,
    pub call_id: String,
}

/// A tool call's lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    Running,
    Completed,
    Error,
    /// A status this build does not know, kept verbatim.
    Other(String),
    /// The payload reported no status at all.
    Unknown,
}

impl ToolStatus {
    /// Whether the call is still live: pending or running, i.e. not settled.
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }

    /// Whether the call settled as a FAILURE: the typed `Error`, or a status this
    /// build does not model that the server named `failed`. One rule, so the
    /// card's status icon, its error body and its panels' content cannot
    /// disagree about whether a call failed.
    pub fn is_failure(&self) -> bool {
        match self {
            Self::Error => true,
            Self::Other(status) => status == "failed",
            _ => false,
        }
    }
}

/// A tool call's output: the raw payload, its content blocks, and the
/// failure message when it errored. There is deliberately no `String` output
/// field — presentation assembles the panel from these typed pieces
/// (ADR-0042).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolOutput {
    /// The tool's output payload as the server reported it, verbatim.
    /// `None` when the state carried no output.
    pub raw: Option<Value>,
    /// The output's content blocks: one text block with the output text the
    /// Bridge has always rendered, any `file` block that inlines its payload as
    /// the typed [`FileContent`], and any other non-text blocks kept raw.
    /// The decoder owns the source precedence, so a payload that carries more
    /// than one text source never renders twice.
    pub blocks: Vec<ContentBlock>,
    /// The failure message when the call errored. It is output-side data: the
    /// decoder normalizes the server's error shapes, while how a failure
    /// renders stays in the Platform.
    pub error: Option<String>,
}

impl ToolOutput {
    /// The plain text this output carries, concatenated in block order — the
    /// same view the card renders. `None` when it carries no text block.
    pub fn text(&self) -> Option<String> {
        let mut out = String::new();
        let mut has_text = false;
        for block in &self.blocks {
            if let ContentBlock::Text(text) = block {
                has_text = true;
                out.push_str(text);
            }
        }
        has_text.then_some(out)
    }
}

/// V1's `read` output marks a DIRECTORY listing with this tag line in its XML
/// envelope, where a file's carries `<type>file</type>`.
pub const V1_DIRECTORY_TYPE_TAG: &str = "<type>directory</type>";

/// V2's `read` output opens a DIRECTORY listing's header line with this prefix,
/// where a file's opens `Read file `.
pub const V2_DIRECTORY_HEADER_PREFIX: &str = "Read directory ";

/// Whether a read call's raw output is a DIRECTORY listing, by output shape
/// (ADR-0083 §8 amendment, #770): V1's XML envelope marks it
/// [`V1_DIRECTORY_TYPE_TAG`] where a file's marks `<type>file</type>`, and V2's
/// header line opens [`V2_DIRECTORY_HEADER_PREFIX`] where a file's opens
/// `Read file `. The adapters derive a read's `directory` fact with this same
/// rule, and the card's parsers read the markers from here, so the verdict and
/// the envelope parsers cannot drift.
///
/// Each generation is read in its own envelope: the V1 tag only counts ABOVE
/// `<content>`, so a file whose own text spells the tag is still a file, and
/// the V2 prefix only on the first line, where its header lives.
pub fn read_output_is_directory(output: &str) -> bool {
    if output.contains("<path>") {
        return output
            .lines()
            .take_while(|line| line.trim() != "<content>")
            .any(|line| line.trim() == V1_DIRECTORY_TYPE_TAG);
    }
    output
        .lines()
        .next()
        .is_some_and(|first| first.starts_with(V2_DIRECTORY_HEADER_PREFIX))
}

/// One output content block. Text blocks carry their text; a `file` block that
/// inlines its payload is decoded into the typed [`FileContent`] view; any
/// other kind stays raw.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text(String),
    /// A `file` content block's inline payload (ADR-0076).
    File(FileContent),
    /// A content block kind this build does not model, kept raw.
    Other(Value),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::runs::{RetireCause, RetireRead, RunLifecycle};

    fn message(
        id: &str,
        role: MessageRole,
        time: Option<MessageTime>,
        parts: Vec<Part>,
    ) -> TranscriptMessage {
        TranscriptMessage {
            id: MessageId::new(id),
            role,
            time,
            model: None,
            tokens: None,
            error: None,
            parts,
        }
    }

    fn text_part(text: &str) -> Part {
        Part::Text(TextPart {
            text: text.to_string(),
            started_at: None,
        })
    }

    /// A tail's MESSAGE entries, in order — a Compaction marker is not one.
    fn tail_messages(tail: &[TailEntry]) -> Vec<&TailMessage> {
        tail.iter().filter_map(TailEntry::message).collect()
    }

    fn finish(reason: FinishReason) -> Part {
        Part::StepFinish(StepFinish { reason })
    }

    /// One tool part with the given server start time and lifecycle status.
    fn tool(name: &str, started_at: Option<i64>, status: ToolStatus) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: name.into(),
                call_id: name.into(),
            },
            status,
            started_at,
            input: None,
            metadata: None,
            output: ToolOutput::default(),
            ..ToolCall::default()
        })
    }

    fn anchored(id: &str, created_ms: i64) -> (TranscriptMessage, TurnAnchor) {
        let message = message(
            id,
            MessageRole::User,
            Some(MessageTime {
                created: created_ms,
                completed: Some(created_ms),
            }),
            vec![text_part("问题")],
        );
        let anchor = message.anchor().expect("timed message has an anchor");
        (message, anchor)
    }

    #[test]
    fn newest_user_takes_the_latest_server_time_and_ignores_missing_times() {
        let (first, _) = anchored("msg_u1", 1_000);
        let (second, _) = anchored("msg_u2", 2_000);
        let no_time = message("msg_u3", MessageRole::User, None, vec![text_part("无时间")]);
        let transcript = SessionTranscript::new(vec![
            first,
            message(
                "msg_a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 1_500,
                    completed: Some(1_500),
                }),
                vec![],
            ),
            second,
            no_time,
        ]);

        let newest = transcript.newest_user().expect("a timed user message exists");
        assert_eq!(newest.id.as_str(), "msg_u2");
        assert_eq!(newest.time.unwrap().created, 2_000);

        // No user message at all → no newest.
        let only_assistant = SessionTranscript::new(vec![message(
            "msg_a1",
            MessageRole::Assistant,
            Some(MessageTime {
                created: 1_000,
                completed: Some(1_000),
            }),
            vec![],
        )]);
        assert!(only_assistant.newest_user().is_none());
    }

    fn timely(created: i64) -> MessageTime {
        MessageTime {
            created,
            completed: Some(created),
        }
    }

    fn assistant_at(id: &str, created: i64, parts: Vec<Part>) -> TranscriptMessage {
        message(id, MessageRole::Assistant, Some(timely(created)), parts)
    }

    /// A supplement is a user message the Turn absorbed, not a new Turn: the
    /// anchor stays current until a turn-ending assistant message.
    #[test]
    fn an_absorbed_supplement_keeps_the_anchor_current() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            assistant_at("msg_a1", 1_100, vec![finish(FinishReason::ToolCalls)]),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(1_200)),
                vec![text_part("补充")],
            ),
            message(
                "msg_u3",
                MessageRole::User,
                Some(timely(1_300)),
                vec![text_part("再补充")],
            ),
            {
                let mut failed = assistant_at("msg_a2", 1_400, vec![text_part("失败")]);
                failed.error = Some(MessageError::new(
                    MessageErrorKind::Other("provider.error".into()),
                    "boom",
                ));
                failed
            },
        ]);
        assert!(
            crate::backend::freshness::anchor_still_current(
                &transcript,
                &anchor,
                Some(1_400),
                Some("msg_a2"),
                &[]
            ),
            "supplements before the recorded end belong to the same Turn"
        );
    }

    /// A recovered mid-turn error is not the Turn's end: a later Supplement is
    /// still part of the Turn.
    #[test]
    fn a_recovered_error_does_not_end_the_turn() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            {
                let mut recovered = assistant_at("msg_a1", 1_100, vec![text_part("第一步")]);
                recovered.error = Some(MessageError::new(
                    MessageErrorKind::Other("provider.error".into()),
                    "recovered",
                ));
                recovered
            },
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(1_200)),
                vec![text_part("补充")],
            ),
            assistant_at("msg_a2", 1_400, vec![finish(FinishReason::Stop)]),
        ]);
        assert!(
            crate::backend::freshness::anchor_still_current(
                &transcript,
                &anchor,
                Some(1_400),
                Some("msg_a2"),
                &[]
            ),
            "the final settle, not the recovered step, is the Turn end"
        );
    }

    /// A user message after the Turn's ending starts a new Turn: the old card
    /// is stale.
    #[test]
    fn a_user_message_after_the_turn_ending_is_stale() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            assistant_at("msg_a1", 1_100, vec![finish(FinishReason::Stop)]),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(1_200)),
                vec![text_part("新问题")],
            ),
        ]);
        assert!(
            !crate::backend::freshness::anchor_still_current(
                &transcript,
                &anchor,
                Some(1_100),
                Some("msg_a1"),
                &[]
            ),
            "a message after the recorded end is a new Turn"
        );
    }

    /// A killed Turn leaves no transcript end marker. A newer user message then
    /// cannot be proven a Supplement, so the click stays stale — never
    /// accepting a later Turn's ending as the anchor's own.
    #[test]
    fn a_new_turn_with_no_recorded_end_is_stale() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            assistant_at("msg_a1", 1_100, vec![text_part("步骤")]),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(2_000)),
                vec![text_part("新问题")],
            ),
            assistant_at("msg_a2", 2_100, vec![finish(FinishReason::Stop)]),
        ]);
        assert!(
            !crate::backend::freshness::anchor_still_current(&transcript, &anchor, None, None, &[]),
            "no proven Turn end cannot accept the later Turn's marker"
        );
    }

    /// A truncated read cannot prove freshness, so the predicate keeps the safe
    /// direction: stale.
    #[test]
    fn a_truncated_read_is_not_current() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let mut truncated = SessionTranscript::new(vec![anchor_message]);
        truncated.truncated = true;
        assert!(
            !crate::backend::freshness::anchor_still_current(&truncated, &anchor, Some(1_000), None, &[]),
            "a truncated read proves nothing"
        );
    }

    /// An anchor absent from the read cannot prove freshness either.
    #[test]
    fn an_absent_anchor_is_not_current() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        assert!(
            !crate::backend::freshness::anchor_still_current(
                &SessionTranscript::new(vec![]),
                &anchor,
                Some(1_000),
                None,
                &[]
            ),
            "an absent anchor proves nothing"
        );
    }

    /// A Supplement can arrive while the ending assistant is still streaming:
    /// the assistant message is read before the Supplement but completes after
    /// it. The recorded Supplement id keeps the click fresh; read order alone
    /// would refuse it.
    #[test]
    fn a_supplement_created_before_the_ending_assistant_completed_is_fresh() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            message(
                "msg_a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 1_100,
                    completed: Some(2_000),
                }),
                vec![finish(FinishReason::Stop)],
            ),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(1_500)),
                vec![text_part("补充")],
            ),
        ]);
        assert!(
            crate::backend::freshness::anchor_still_current(
                &transcript,
                &anchor,
                Some(2_000),
                Some("msg_a1"),
                &["msg_u2".to_string()],
            ),
            "the recorded Supplement is inside the Turn"
        );
    }

    /// The timestamp fallback (the ending message was compacted out of the
    /// read) keeps the same decision: a message before the end was absorbed, a
    /// message after it is a new Turn.
    #[test]
    fn the_timestamp_fallback_uses_the_recorded_end() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let absorbed = SessionTranscript::new(vec![
            anchor_message.clone(),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(1_500)),
                vec![text_part("补充")],
            ),
        ]);
        assert!(
            crate::backend::freshness::anchor_still_current(&absorbed, &anchor, Some(2_000), None, &[]),
            "a message before the recorded end was absorbed"
        );
        let after = SessionTranscript::new(vec![
            anchor_message,
            message(
                "msg_u3",
                MessageRole::User,
                Some(timely(3_000)),
                vec![text_part("新 Turn")],
            ),
        ]);
        assert!(
            !crate::backend::freshness::anchor_still_current(&after, &anchor, Some(2_000), None, &[]),
            "a message after the recorded end is a new Turn"
        );
    }

    /// The timestamp fallback refuses an equal-millisecond message: a new Turn
    /// can share the ending's millisecond when the ending id is absent.
    #[test]
    fn the_timestamp_fallback_refuses_an_equal_millisecond_message() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(2_000)),
                vec![text_part("新 Turn")],
            ),
        ]);
        assert!(
            !crate::backend::freshness::anchor_still_current(&transcript, &anchor, Some(2_000), None, &[]),
            "an equal-millisecond message with no ending id is stale"
        );
    }

    /// Read order wins over a skewed clock: a post-ending message that carries
    /// an earlier millisecond is still a new Turn.
    #[test]
    fn a_skewed_post_ending_message_is_stale_by_read_order() {
        let (anchor_message, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            anchor_message,
            assistant_at("msg_a1", 2_000, vec![finish(FinishReason::Stop)]),
            message(
                "msg_u2",
                MessageRole::User,
                Some(timely(900)),
                vec![text_part("新 Turn")],
            ),
        ]);
        assert!(
            !crate::backend::freshness::anchor_still_current(
                &transcript,
                &anchor,
                Some(2_000),
                Some("msg_a1"),
                &[]
            ),
            "read order, not the skewed clock, decides"
        );
    }

    /// #1210: a Turn Diff read accepts only a user message as `from`, so a
    /// synthetic Wake anchor resolves to the nearest user message before it in
    /// READ ORDER — never a later message on a shared or skewed millisecond.
    #[test]
    fn the_scope_is_the_nearest_user_message_before_the_wake() {
        let (first, _) = anchored("msg_u1", 1_000);
        let (second, _) = anchored("msg_u2", 1_500);
        let wake = message(
            "msg_wake",
            MessageRole::Other("synthetic".into()),
            Some(MessageTime {
                created: 2_000,
                completed: Some(2_000),
            }),
            vec![],
        );
        let wake_anchor = wake.anchor().expect("the wake carries its server time");
        // A user message at an EARLIER server time but placed after the Wake in
        // the read: read order, not the clock, decides.
        let (late, _) = anchored("msg_late", 1_900);
        let transcript = SessionTranscript::new(vec![first, second, wake, late]);

        assert_eq!(
            transcript
                .user_message_at_or_before(&wake_anchor)
                .map(|message| message.id.as_str()),
            Some("msg_u2")
        );
    }

    /// #1210's trap (the gate's finding): the message immediately before the
    /// Wake in the read may carry a LATER clock — the decoder preserves the
    /// Backend's order, and a clock is not an order. Read order still scopes the
    /// Wake at that message; a timestamp filter here would silently pick the
    /// older turn's message and measure the wrong window.
    #[test]
    fn a_later_clock_before_the_wake_in_read_order_still_scopes_the_wake() {
        let (older, _) = anchored("msg_u1", 1_000);
        let (out_of_time, _) = anchored("msg_u2", 3_000);
        let wake = message(
            "msg_wake",
            MessageRole::Other("synthetic".into()),
            Some(MessageTime {
                created: 2_000,
                completed: Some(2_000),
            }),
            vec![],
        );
        let wake_anchor = wake.anchor().expect("the wake carries its server time");
        let transcript = SessionTranscript::new(vec![older, out_of_time, wake]);

        assert_eq!(
            transcript
                .user_message_at_or_before(&wake_anchor)
                .map(|message| message.id.as_str()),
            Some("msg_u2")
        );
    }

    /// #1210's second trap: the nearest user message before the Wake may carry
    /// NO time at all — the V2 decoder permits it, and the diff read needs only
    /// its id. Skipping it would scope the index at an older turn.
    #[test]
    fn an_untimed_user_message_before_the_wake_still_scopes_the_wake() {
        let (older, _) = anchored("msg_u1", 1_000);
        let untimed = message("msg_u2", MessageRole::User, None, vec![text_part("无时间")]);
        let wake = message(
            "msg_wake",
            MessageRole::Other("synthetic".into()),
            Some(MessageTime {
                created: 2_000,
                completed: Some(2_000),
            }),
            vec![],
        );
        let wake_anchor = wake.anchor().expect("the wake carries its server time");
        let transcript = SessionTranscript::new(vec![older, untimed, wake]);

        assert_eq!(
            transcript
                .user_message_at_or_before(&wake_anchor)
                .map(|message| message.id.as_str()),
            Some("msg_u2")
        );
    }

    /// #1210: an anchor that IS a user message is already a valid `from`, so it
    /// answers itself.
    #[test]
    fn a_user_anchor_is_its_own_scope() {
        let (message, anchor) = anchored("msg_u1", 1_000);
        let (later, _) = anchored("msg_u2", 2_000);
        let transcript = SessionTranscript::new(vec![message, later]);

        assert_eq!(
            transcript
                .user_message_at_or_before(&anchor)
                .map(|message| message.id.as_str()),
            Some("msg_u1")
        );
    }

    /// #1210: no user message before the Wake is no scope at all — never the
    /// synthetic anchor.
    #[test]
    fn no_user_message_before_the_wake_is_no_scope() {
        let wake = message(
            "msg_wake",
            MessageRole::Other("synthetic".into()),
            Some(MessageTime {
                created: 2_000,
                completed: Some(2_000),
            }),
            vec![],
        );
        let wake_anchor = wake.anchor().expect("the wake carries its server time");
        let transcript = SessionTranscript::new(vec![wake]);

        assert!(transcript.user_message_at_or_before(&wake_anchor).is_none());
    }

    #[test]
    fn turn_for_user_includes_in_flight_and_ignores_pre_anchor_messages() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let transcript = SessionTranscript::new(vec![
            // The previous Turn's completed message: finished before the anchor.
            message(
                "msg_old",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 700,
                    completed: Some(800),
                }),
                vec![finish(FinishReason::Stop)],
            ),
            // Still being produced as this Turn began (created before the
            // anchor, completed after): this Turn's content.
            message(
                "msg_straddle",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 900,
                    completed: Some(1_100),
                }),
                vec![text_part("接着上一个回合")],
            ),
            // In flight but created within the Turn: always this Turn's.
            message(
                "msg_inflight",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 1_200,
                    completed: None,
                }),
                vec![text_part("正在写")],
            ),
            // Started within the Turn.
            message(
                "msg_new",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 2_000,
                    completed: Some(2_100),
                }),
                vec![text_part("答案")],
            ),
            // A message with no server time cannot be placed.
            message("msg_timeless", MessageRole::Assistant, None, vec![text_part("?")]),
            // Non-assistant roles never render into the Turn.
            message(
                "msg_user_late",
                MessageRole::User,
                Some(MessageTime {
                    created: 2_500,
                    completed: Some(2_500),
                }),
                vec![text_part("追问")],
            ),
        ]);

        let turn = transcript.turn_for_user(&anchor);
        let ids: Vec<_> = turn.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["msg_straddle", "msg_inflight", "msg_new"]);
        assert!(!turn.complete, "an in-flight tail is not a completed Turn");
    }

    /// #378: the server can be killed mid-run, leaving an assistant message
    /// without a completion stamp that no later read settles (verified on
    /// 2.0.18: a restart leaves the message and its `running` tool part as
    /// they were). Once its newest server activity is older than the
    /// staleness window it cannot be producing anymore, so it stops belonging
    /// — otherwise its parts (e.g. a stuck or errored tool panel) re-render on
    /// every later Turn.
    #[test]
    fn an_orphaned_in_flight_message_stops_belonging() {
        let (_, anchor) = anchored("msg_u1", 10_000_000);
        let mut zombie = message(
            "msg_zombie",
            MessageRole::Assistant,
            Some(MessageTime {
                created: anchor.created_ms - 1_500_000,
                completed: None,
            }),
            vec![tool(
                "bash",
                Some(anchor.created_ms - 1_490_000),
                ToolStatus::Running,
            )],
        );
        zombie.error = Some("被杀的运行".into());

        let transcript = SessionTranscript::new(vec![zombie]);
        let turn = transcript.turn_for_user(&anchor);
        assert!(
            turn.messages.is_empty(),
            "an orphan with 24 minutes of silence must not belong: {:?}",
            turn.messages
        );
        assert!(
            turn.error.is_none(),
            "an orphan's recorded error must not leak into the Turn"
        );
    }

    /// A pre-anchor in-flight message whose newest activity is inside the
    /// window is the legitimate straddle (#310: the previous run was still
    /// streaming as this Turn began) and keeps belonging.
    #[test]
    fn a_recent_pre_anchor_in_flight_message_belongs() {
        let (_, anchor) = anchored("msg_u1", 10_000_000);
        // Created just under 9 minutes before the anchor, last part a minute
        // later: inside the 10-minute window.
        let transcript = SessionTranscript::new(vec![message(
            "msg_straddle",
            MessageRole::Assistant,
            Some(MessageTime {
                created: anchor.created_ms - 540_000,
                completed: None,
            }),
            vec![tool(
                "task",
                Some(anchor.created_ms - 480_000),
                ToolStatus::Running,
            )],
        )]);

        let turn = transcript.turn_for_user(&anchor);
        let ids: Vec<_> = turn.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["msg_straddle"]);
    }

    /// A part that started at/after the anchor is activity within this Turn,
    /// so the message keeps belonging even when its creation is old.
    #[test]
    fn a_pre_anchor_in_flight_message_with_activity_after_the_anchor_belongs() {
        let (_, anchor) = anchored("msg_u1", 10_000_000);
        let transcript = SessionTranscript::new(vec![message(
            "msg_straddle",
            MessageRole::Assistant,
            Some(MessageTime {
                created: anchor.created_ms - 1_500_000,
                completed: None,
            }),
            vec![tool("task", Some(anchor.created_ms + 500), ToolStatus::Running)],
        )]);

        let turn = transcript.turn_for_user(&anchor);
        let ids: Vec<_> = turn.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["msg_straddle"]);
    }

    /// A message created within the Turn always belongs — a live Turn sitting
    /// on a settled errored tool while the model continues must keep
    /// rendering.
    #[test]
    fn an_in_turn_in_flight_message_belongs_however_settled() {
        let (_, anchor) = anchored("msg_u1", 10_000_000);
        let transcript = SessionTranscript::new(vec![message(
            "msg_live",
            MessageRole::Assistant,
            Some(MessageTime {
                created: anchor.created_ms + 100,
                completed: None,
            }),
            vec![tool("bash", Some(anchor.created_ms + 200), ToolStatus::Error)],
        )]);

        let turn = transcript.turn_for_user(&anchor);
        let ids: Vec<_> = turn.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["msg_live"]);
    }

    /// The completed-message rule is untouched by the staleness window: a
    /// message created long before the anchor but completed at/after it was
    /// still being produced as this Turn began and belongs (#190/#310).
    #[test]
    fn a_completed_straddler_belongs_however_old() {
        let (_, anchor) = anchored("msg_u1", 10_000_000);
        let transcript = SessionTranscript::new(vec![message(
            "msg_straddle",
            MessageRole::Assistant,
            Some(MessageTime {
                created: anchor.created_ms - 3_600_000,
                completed: Some(anchor.created_ms + 100),
            }),
            vec![text_part("接着上一个回合")],
        )]);

        let turn = transcript.turn_for_user(&anchor);
        let ids: Vec<_> = turn.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["msg_straddle"]);
    }

    #[test]
    fn turn_for_user_completes_on_terminal_finish_but_not_on_tool_calls() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let assistant = |id: &str, created: i64, reason: FinishReason| {
            message(
                id,
                MessageRole::Assistant,
                Some(MessageTime {
                    created,
                    completed: Some(created + 100),
                }),
                vec![finish(reason)],
            )
        };

        // A pause to run tools is not completion.
        let transcript = SessionTranscript::new(vec![assistant("msg_a1", 1_100, FinishReason::ToolCalls)]);
        assert!(!transcript.turn_for_user(&anchor).complete);

        // Every other spelled-out reason is terminal.
        for reason in [
            FinishReason::Stop,
            FinishReason::Length,
            FinishReason::ContentFilter,
            FinishReason::Error,
            FinishReason::Other("new-reason".to_string()),
        ] {
            let transcript = SessionTranscript::new(vec![assistant("msg_a1", 1_100, reason.clone())]);
            assert!(
                transcript.turn_for_user(&anchor).complete,
                "reason {reason:?} must be terminal"
            );
        }

        // A missing reason never declares completion.
        let transcript = SessionTranscript::new(vec![assistant("msg_a1", 1_100, FinishReason::Unknown)]);
        assert!(!transcript.turn_for_user(&anchor).complete);

        // A finish BEFORE the anchor belongs to the previous Turn.
        let transcript = SessionTranscript::new(vec![assistant("msg_old", 500, FinishReason::Stop)]);
        assert!(!transcript.turn_for_user(&anchor).complete);
    }

    /// A Turn's failure is its newest assistant message's: an error outside the
    /// Turn (completed before the anchor) never leaks in, a recovered earlier
    /// step does not fail a turn whose final message is clean, and a newer
    /// failure supersedes an older one.
    #[test]
    fn turn_for_user_takes_the_newest_messages_error_only() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let assistant = |id: &str, created: i64, completed: i64, error: Option<&str>| {
            let mut message = message(
                id,
                MessageRole::Assistant,
                Some(MessageTime {
                    created,
                    completed: Some(completed),
                }),
                vec![text_part("回答")],
            );
            message.error = error.map(MessageError::from);
            message
        };

        // An error from the previous Turn (completed before the anchor) is out;
        // a failed first step and a failed final step: the newest wins.
        let previous = assistant("msg_old", 500, 800, Some("上一个回合的错误"));
        let failed_step = assistant("msg_a1", 1_100, 1_200, Some("第一步失败但恢复了"));
        let fatal = assistant("msg_a2", 1_300, 1_400, Some("最后失败"));
        let transcript = SessionTranscript::new(vec![previous.clone(), failed_step.clone(), fatal]);
        assert_eq!(
            transcript
                .turn_for_user(&anchor)
                .error
                .as_ref()
                .map(|error| error.message.as_str()),
            Some("最后失败")
        );

        // A recovered earlier error with a clean final message is NOT a failure
        // (the error-card retry's shape: the retried step succeeds).
        let clean = assistant("msg_a2", 1_300, 1_400, None);
        let transcript = SessionTranscript::new(vec![previous, failed_step, clean]);
        assert!(transcript.turn_for_user(&anchor).error.is_none());
    }

    /// One Execution boundary with the given end time. The read-model tests
    /// keep their own fixtures on purpose: this layer must not depend on the
    /// Bridge's test support (`src/bridge/test_support.rs`), which mirrors
    /// these in its scripting fixtures for bridge tests.
    fn boundary(ended_ms: i64) -> Execution {
        Execution {
            id: MessageId::new(format!("msg_idle_{ended_ms}")),
            ended_ms: Some(ended_ms),
            outcome: ExecutionOutcome::Succeeded,
        }
    }

    /// One shell Wake carrying the live task's correlation key.
    fn shell_wake(created_ms: i64) -> Wake {
        Wake {
            id: MessageId::new(format!("msg_wake_{created_ms}")),
            created_ms: Some(created_ms),
            source: WakeSource::Shell,
            shell_id: Some("sh_bg".into()),
            job_id: Some("sh_bg".into()),
            child_id: None,
            state: Some("completed".into()),
            label: Some("gh run watch".into()),
        }
    }

    /// The one live Background Task [`shell_wake`] retires.
    fn background_shell(started_at: i64) -> BackgroundTask {
        BackgroundTask {
            tool: ToolIdentity {
                name: "shell".into(),
                call_id: "call_bg".into(),
            },
            shell_id: Some("sh_bg".into()),
            child_id: None,
            started_at: Some(started_at),
            ..Default::default()
        }
    }

    /// A terminal assistant step at `created`, optionally failed.
    fn assistant_step(id: &str, created: i64, error: Option<&str>) -> TranscriptMessage {
        let mut message = message(
            id,
            MessageRole::Assistant,
            Some(MessageTime {
                created,
                completed: Some(created + 100),
            }),
            vec![finish(FinishReason::Stop)],
        );
        message.error = error.map(MessageError::from);
        message
    }

    /// Idle with no live Background Task is the true end — on a V2 read with a
    /// boundary and on a V1 read that carries no interaction facts at all.
    #[test]
    fn settle_completes_an_idle_read_with_no_live_background_task() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let v2 = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_wakes(vec![shell_wake(1_050)]);
        assert_eq!(v2.settle(Some(&anchor)), TurnSettle::Complete);

        let v1 = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)]);
        assert_eq!(v1.settle(Some(&anchor)), TurnSettle::Complete);
    }

    /// A live run on a client that cannot retire it must not wedge the Turn:
    /// V1 has no child-evidence read, so its run settles as before.
    #[test]
    fn a_v1_live_run_does_not_block_the_settle() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let mut transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)]);
        transcript.runs = vec![AgentRun {
            run_id: "ses_child".into(),
            task_run_id: Some("ses_child".into()),
            child_id: Some("ses_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_000),
            status: RunStatus::Unknown,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        }];
        assert_eq!(
            transcript.settle_with(Some(&anchor), false),
            TurnSettle::Complete,
            "V1 has no exit path for the run, so the Turn settles"
        );
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "a retirable client still waits for the child's evidence"
        );
    }

    /// A client-terminal run is not the true end: the child evidence (or a
    /// Cleanup) still owes its entry, so the Turn keeps waiting until the read
    /// concludes. The ending then carries the client's own word.
    #[test]
    fn a_client_terminal_run_waits_for_its_child_evidence() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let run = |status| AgentRun {
            run_id: "thread_child".into(),
            task_run_id: Some("thread_child".into()),
            child_id: Some("thread_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_000),
            status,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        };
        let mut failed = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)]);
        failed.runs = vec![run(RunStatus::Failed)];
        assert_eq!(
            failed.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "a client-terminal run still owes its evidence"
        );
        assert!(
            !RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut failed),
                    "thread_child",
                    RetireCause::RunChildEvidence(ChildEvidence::Unfinished),
                )
                .is_some()
        );
        assert_eq!(
            failed.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "Unfinished evidence is no exit"
        );
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut failed),
                    "thread_child",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 1_500,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(
            failed.task_retirements[0].ending,
            TaskRetirementEnding::ClientFailed
        );
        assert_eq!(failed.settle_with(Some(&anchor), true), TurnSettle::Complete);

        let mut cancelled = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)]);
        cancelled.runs = vec![run(RunStatus::Cancelled)];
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut cancelled),
                    "thread_child",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 1_500,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(
            cancelled.task_retirements[0].ending,
            TaskRetirementEnding::ClientCancelled
        );

        let mut runtime_end = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)]);
        runtime_end.runs = vec![run(RunStatus::Running)];
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut runtime_end),
                    "thread_child",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 1_500,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(
            runtime_end.task_retirements[0].ending,
            TaskRetirementEnding::ChildEnded
        );
    }

    /// The Turn scope is a cutoff, not a blanket exemption: a client-terminal
    /// run that started INSIDE the newest Turn still owes its evidence and
    /// keeps that Turn waiting.
    #[test]
    fn a_terminal_run_inside_its_own_turn_still_waits() {
        let (user, anchor) = anchored("msg_u1", 1_000);
        let mut transcript = SessionTranscript::new(vec![user, assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)]);
        transcript.runs = vec![AgentRun {
            run_id: "ses_child".into(),
            task_run_id: Some("ses_child".into()),
            child_id: Some("ses_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_100),
            status: RunStatus::Completed,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        }];
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "a run started after the anchor still owes this Turn its ending"
        );
    }

    /// A childless call-keyed run has no evidence read at all: its only exit is
    /// the Cleanup, so it keeps the Turn waiting whatever its own status or
    /// which Turn started it, and the click retires it with the 🧹 ending.
    #[test]
    fn a_childless_run_waits_for_its_cleanup() {
        let (user, anchor) = anchored("msg_u1", 1_000);
        let childless = |status| AgentRun {
            run_id: "call_activity".into(),
            task_run_id: Some("call_activity".into()),
            child_id: None,
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_100),
            status,
            activity: None,
            observed_at: Some(1_100),
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        };
        for status in [RunStatus::Running, RunStatus::Completed] {
            let mut transcript =
                SessionTranscript::new(vec![user.clone(), assistant_step("msg_a1", 1_100, None)])
                    .with_executions(vec![boundary(1_200)]);
            transcript.runs = vec![childless(status)];
            assert_eq!(
                transcript.settle_with(Some(&anchor), true),
                TurnSettle::Waiting,
                "a childless run has no read to end it: only a Cleanup can"
            );
            crate::backend::runs::RunLifecycle::new().mark_cleanup_exits(&mut transcript);
            assert!(
                transcript.unconfirmed_tasks.contains("call_activity"),
                "the ⚠️ row and its button are the wait's affordance"
            );
            RunLifecycle::new().cleanup("", &mut transcript, &["call_activity".to_string()], 2_000);
            assert!(transcript.runs.is_empty(), "the click retires the run");
            assert_eq!(
                transcript.task_retirements[0].ending,
                TaskRetirementEnding::Cleaned
            );
            // The synthesized row is the `subagent` shape the ledger renders:
            // a childless subagent must not read as a shell cleanup.
            assert_eq!(transcript.task_retirements[0].task.tool.name, "subagent");
            assert_eq!(transcript.task_retirements[0].task.child_id, None);
            assert_eq!(
                transcript.settle_with(Some(&anchor), true),
                TurnSettle::Complete,
                "the cleanup is the run's own exit"
            );
        }

        // An orphan from an earlier Turn still owes its Cleanup: unlike a
        // child-bearing run it has no evidence read that history can drop.
        let (user_b, anchor_b) = anchored("msg_u2", 5_000);
        let mut history = SessionTranscript::new(vec![user, assistant_step("msg_a1", 1_100, None), user_b])
            .with_executions(vec![boundary(1_200)]);
        history.runs = vec![childless(RunStatus::Completed)];
        assert_eq!(history.settle_with(Some(&anchor_b), true), TurnSettle::Waiting);
    }

    /// One launch may name several children: a finished child's evidence must
    /// not stamp a verdict on the shared panel while its sibling still runs,
    /// and the eventual status keeps failure precedence (the fold's rule).
    #[test]
    fn a_shared_launch_settles_only_when_every_child_ends() {
        let multi_launch = |a_state: Option<RunStatus>| {
            Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "task".into(),
                    call_id: "call_spawn".into(),
                },
                status: ToolStatus::Running,
                started_at: Some(1_100),
                detail: ToolDetail::Delegation {
                    runs: vec![
                        AgentRunRef {
                            run_id: "thread_a".into(),
                            status: a_state,
                        },
                        AgentRunRef {
                            run_id: "thread_b".into(),
                            status: None,
                        },
                    ],
                    effect: DelegationEffect::Launch,
                },
                ..ToolCall::default()
            })
        };
        let launch_status = |transcript: &SessionTranscript| {
            transcript
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .find_map(|part| match part {
                    Part::Tool(call) if call.identity.call_id == "call_spawn" => Some(call.status.clone()),
                    _ => None,
                })
                .expect("the launch call")
        };
        let read = |a_state| {
            SessionTranscript::new(vec![message(
                "msg_a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 1_100,
                    completed: None,
                }),
                vec![multi_launch(a_state)],
            )])
        };

        // Both children complete: the panel settles only with the last one.
        let mut transcript = read(None);
        assert_eq!(transcript.runs.len(), 2, "one run per named child");
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut transcript),
                    "thread_a",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 2_000,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(
            launch_status(&transcript),
            ToolStatus::Running,
            "the sibling still runs: no ✅ beside a live child"
        );
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut transcript),
                    "thread_b",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 3_000,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(launch_status(&transcript), ToolStatus::Completed);

        // A failed child outranks its completed sibling, even though the
        // failure retired first.
        let mut failed = read(Some(RunStatus::Failed));
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut failed),
                    "thread_a",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 2_000,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(launch_status(&failed), ToolStatus::Running);
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut failed),
                    "thread_b",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 3_000,
                        started_at: None
                    }),
                )
                .is_some()
        );
        assert_eq!(
            launch_status(&failed),
            ToolStatus::Error,
            "the earlier failure still wins"
        );
    }

    /// A sibling that retired in an EARLIER read is pruned from `runs` by the
    /// liveness overlay, and the durable evidence ending carries no client
    /// word. Its report is still in the read's messages, so the shared launch
    /// must still settle on the failure once the last sibling ends.
    #[test]
    fn a_pruned_siblings_report_still_fails_the_shared_launch() {
        let launch = || {
            Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "task".into(),
                    call_id: "call_spawn".into(),
                },
                status: ToolStatus::Running,
                started_at: Some(1_100),
                detail: ToolDetail::Delegation {
                    runs: vec![
                        AgentRunRef {
                            run_id: "thread_a".into(),
                            status: None,
                        },
                        AgentRunRef {
                            run_id: "thread_b".into(),
                            status: None,
                        },
                    ],
                    effect: DelegationEffect::Launch,
                },
                ..ToolCall::default()
            })
        };
        let report = || {
            Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "codex/sub_agent_activity".into(),
                    call_id: "call_activity_a".into(),
                },
                status: ToolStatus::Error,
                started_at: Some(2_000),
                input: Some(serde_json::json!({"kind": "failed"})),
                detail: ToolDetail::Delegation {
                    runs: vec![AgentRunRef {
                        run_id: "thread_a".into(),
                        status: None,
                    }],
                    effect: DelegationEffect::Report,
                },
                ..ToolCall::default()
            })
        };
        // The later read: A's run was pruned by the liveness overlay (its
        // durable ending exists); its report is still in the transcript.
        let mut transcript = SessionTranscript::new(vec![message(
            "msg_a1",
            MessageRole::Assistant,
            Some(MessageTime {
                created: 1_100,
                completed: None,
            }),
            vec![launch(), report()],
        )]);
        transcript
            .runs
            .retain(|run| run.child_id.as_deref() != Some("thread_a"));
        assert_eq!(transcript.runs.len(), 1, "only B is left in the live list");
        assert!(
            RunLifecycle::new()
                .retire(
                    "",
                    RetireRead::Observed(&mut transcript),
                    "thread_b",
                    RetireCause::RunChildEvidence(ChildEvidence::Terminal {
                        completed_at: 3_000,
                        started_at: None
                    }),
                )
                .is_some()
        );
        let status = transcript
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call) if call.identity.call_id == "call_spawn" => Some(call.status.clone()),
                _ => None,
            })
            .expect("the launch call");
        assert_eq!(
            status,
            ToolStatus::Error,
            "A's report still outranks B's completion"
        );
    }

    /// A Supplement is a user message, not a new Turn (ADR-0043): a terminal
    /// run launched before it still owes its evidence inside the SAME Turn, so
    /// the Turn's own anchor — never the newest user message — is the cutoff.
    #[test]
    fn a_supplement_does_not_cut_off_the_turns_child_evidence() {
        let (prompt, anchor) = anchored("msg_u1", 1_000);
        let (supplement, _) = anchored("msg_supplement", 10_000);
        let mut transcript =
            SessionTranscript::new(vec![prompt, assistant_step("msg_a1", 2_000, None), supplement]);
        transcript.runs = vec![AgentRun {
            run_id: "ses_child".into(),
            task_run_id: Some("ses_child".into()),
            child_id: Some("ses_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(2_000),
            status: RunStatus::Completed,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        }];
        assert_eq!(
            run_suspects(&transcript, Some(&anchor)),
            vec![("ses_child".to_string(), "ses_child".to_string())],
            "the Turn's anchor, not the supplement, is the boundary"
        );
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "the run still owes the Turn its evidence"
        );
    }

    /// A Background Task with neither a shell nor a child id has no transcript
    /// to read and no Wake that can name it: the Cleanup is its only exit, and
    /// it must not leave the Turn waiting without a button.
    #[test]
    fn an_identityless_task_waits_for_its_cleanup() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let mut transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![BackgroundTask {
                tool: ToolIdentity {
                    name: "subagent".into(),
                    call_id: "call_sub".into(),
                },
                shell_id: None,
                child_id: None,
                started_at: Some(1_100),
                ..Default::default()
            }]);
        assert!(crate::backend::runs::RunLifecycle::new().needs_cleanup_marking(&transcript));
        assert_eq!(transcript.settle_with(Some(&anchor), true), TurnSettle::Waiting);
        crate::backend::runs::RunLifecycle::new().mark_cleanup_exits(&mut transcript);
        assert!(
            transcript.unconfirmed_tasks.contains("call_sub"),
            "the ⚠️ row and its button are the wait's affordance"
        );
        RunLifecycle::new().cleanup("", &mut transcript, &["call_sub".to_string()], 2_000);
        assert!(
            transcript.background_tasks.is_empty(),
            "the click retires the task"
        );
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Complete,
            "the cleanup is the task's own exit"
        );
    }

    /// AC1 (spec #1220, ticket #1223): a job-sourced row holds the Turn exactly
    /// like a tool-part Background Task — `Waiting` — and once the job list no
    /// longer reports it, nothing is live and the Turn is `Complete`. The job
    /// row is the shape the read model produces: the job id as both the call
    /// identity and [`BackgroundTask::job_id`], no shell and no child.
    #[test]
    fn a_live_job_row_holds_the_turn_until_it_is_gone() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let row = BackgroundTask {
            tool: ToolIdentity {
                name: "codemode".into(),
                call_id: "job_cc".into(),
            },
            job_id: Some("job_cc".into()),
            job_sourced: true,
            started_at: Some(1_100),
            ..Default::default()
        };
        let mut transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![row]);
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Waiting,
            "a live job is a Background Task: the Turn waits on it"
        );
        transcript.background_tasks.clear();
        assert_eq!(
            transcript.settle_with(Some(&anchor), true),
            TurnSettle::Complete,
            "the job list stopped reporting it: nothing is live"
        );
    }

    /// Cleaning a run settles its launch panel too: the panel must not keep
    /// reading `Running` beside the 🧹 entry (ADR-0108 §10), and a shared
    /// launch with a live sibling keeps the panel running.
    #[test]
    fn a_cleanup_settles_the_runs_launch_panel() {
        let launch = |runs: &[&str]| {
            Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "task".into(),
                    call_id: "call_spawn".into(),
                },
                status: ToolStatus::Running,
                started_at: Some(1_100),
                detail: ToolDetail::Delegation {
                    runs: runs
                        .iter()
                        .map(|run| AgentRunRef {
                            run_id: (*run).into(),
                            status: None,
                        })
                        .collect(),
                    effect: DelegationEffect::Launch,
                },
                ..ToolCall::default()
            })
        };
        let status = |transcript: &SessionTranscript| {
            transcript
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .find_map(|part| match part {
                    Part::Tool(call) if call.identity.call_id == "call_spawn" => Some(call.status.clone()),
                    _ => None,
                })
                .expect("the launch call")
        };
        let transcript_at = |runs: &[&str]| {
            SessionTranscript::new(vec![message(
                "msg_a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 1_100,
                    completed: None,
                }),
                vec![launch(runs)],
            )])
        };

        // The only child is cleaned: the panel settles with it.
        let mut transcript = transcript_at(&["ses_child"]);
        transcript.unconfirmed_tasks.insert("ses_child".into());
        RunLifecycle::new().cleanup("", &mut transcript, &["ses_child".to_string()], 2_000);
        assert!(transcript.runs.is_empty());
        assert_eq!(status(&transcript), ToolStatus::Completed);

        // A shared launch keeps reading live while its sibling still runs.
        let mut shared = transcript_at(&["ses_a", "ses_b"]);
        shared.unconfirmed_tasks.insert("ses_a".into());
        RunLifecycle::new().cleanup("", &mut shared, &["ses_a".to_string()], 2_000);
        assert_eq!(
            status(&shared),
            ToolStatus::Running,
            "the sibling keeps the panel live"
        );
    }

    /// A live Background Task turns the idle ending into Waiting; a settled
    /// failure dominates it — a failed Turn never yields waiting.
    #[test]
    fn settle_yields_waiting_and_a_settled_failure_dominates_it() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let waiting = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![background_shell(1_100)]);
        assert_eq!(waiting.settle(Some(&anchor)), TurnSettle::Waiting);

        let failed = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, Some("provider 503"))])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![background_shell(1_100)]);
        assert_eq!(
            failed.settle(Some(&anchor)),
            TurnSettle::Failed("provider 503".into())
        );
    }

    /// The runtime reconciliation (issue #454): a shell the runtime reports
    /// ended — or no longer knows — leaves the live list as a retirement (with
    /// the runtime's completion time when it has one), so an idle read whose
    /// last task is gone settles complete; a running shell and a child the
    /// runtime reports inactive stay live (the child marked unconfirmed); a
    /// task with no verdict and an empty read are untouched.
    #[test]
    fn a_runtime_read_retires_ended_shells_and_marks_inactive_children() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let shell_task = |call_id: &str, shell_id: &str| BackgroundTask {
            tool: ToolIdentity {
                name: "shell".into(),
                call_id: call_id.into(),
            },
            shell_id: Some(shell_id.into()),
            child_id: None,
            started_at: Some(1_100),
            ..Default::default()
        };
        let child_task = BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: Some(1_100),
            ..Default::default()
        };

        // An ended shell retires with the runtime's own completion time; a
        // running shell and an inactive child stay live (the child marked).
        let mut transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![
                shell_task("call_done", "sh_done"),
                shell_task("call_run", "sh_run"),
                child_task.clone(),
            ]);
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut transcript,
            &TaskRuntime {
                shells: vec![
                    (
                        "sh_done".into(),
                        ShellRuntime::Ended {
                            end: ShellEnd::Exited,
                            completed_at: Some(2_000),
                        },
                    ),
                    ("sh_run".into(), ShellRuntime::Running),
                ],
                children: vec![("ses_child".into(), ChildRuntime::Inactive)],
            },
        );
        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_run", "call_sub"],
            "only the ended shell left the live list"
        );
        assert!(transcript.unconfirmed_tasks.contains("call_sub"));
        assert_eq!(
            transcript.task_retirements,
            vec![TaskRetirement {
                task: shell_task("call_done", "sh_done"),
                ending: TaskRetirementEnding::Ended(ShellEnd::Exited),
                finished_at: Some(2_000),
                label: None,
            }]
        );
        assert_eq!(
            transcript.settle(Some(&anchor)),
            TurnSettle::Waiting,
            "an unconfirmed child still holds the wait"
        );

        // A missing record retires as Lost with no completion time, so the
        // last task's retirement is the true end.
        let mut lost = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![shell_task("call_lost", "sh_lost")]);
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut lost,
            &TaskRuntime {
                shells: vec![("sh_lost".into(), ShellRuntime::Missing)],
                children: vec![],
            },
        );
        assert_eq!(
            lost.task_retirements[0].ending,
            TaskRetirementEnding::Lost,
            "a runtime without the record is the Lost ending"
        );
        assert_eq!(lost.task_retirements[0].finished_at, None);
        assert!(lost.background_tasks.is_empty());
        assert_eq!(
            lost.settle(Some(&anchor)),
            TurnSettle::Complete,
            "a lost completion record no longer holds the wait"
        );

        // No verdict for an id (a failed per-shell read) and an empty read
        // leave the transcript exactly as read.
        let mut untouched = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![shell_task("call_bg", "sh_bg")]);
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut untouched,
            &TaskRuntime {
                shells: vec![("sh_other".into(), ShellRuntime::Missing)],
                children: vec![],
            },
        );
        RunLifecycle::new().apply_task_runtime("", &mut untouched, &TaskRuntime::default());
        assert_eq!(untouched.background_tasks.len(), 1);
        assert!(untouched.task_retirements.is_empty());
        assert_eq!(untouched.settle(Some(&anchor)), TurnSettle::Waiting);
    }

    /// Spec #588 / #590: the manual cleanup ends exactly the named live tasks —
    /// each moves to the retirement list with the Cleaned ending and the click's
    /// own clock, an unnamed live task stays live, and the settle rule follows
    /// (the last task's cleanup is the true end). An id that is not live invents
    /// no retirement.
    #[test]
    fn a_manual_cleanup_retires_only_the_named_live_tasks() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let shell_task = |call_id: &str, shell_id: &str| BackgroundTask {
            tool: ToolIdentity {
                name: "shell".into(),
                call_id: call_id.into(),
            },
            shell_id: Some(shell_id.into()),
            child_id: None,
            started_at: Some(1_100),
            ..Default::default()
        };
        let mut transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![
                shell_task("call_clear", "sh_clear"),
                shell_task("call_keep", "sh_keep"),
            ]);
        transcript.unconfirmed_tasks.insert("call_clear".into());
        transcript.unconfirmed_tasks.insert("call_keep".into());

        RunLifecycle::new().cleanup("", &mut transcript, &["call_clear".to_string()], 3_000);

        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_keep"],
            "only the named task left the live list"
        );
        assert_eq!(
            transcript.task_retirements,
            vec![TaskRetirement {
                task: shell_task("call_clear", "sh_clear"),
                ending: TaskRetirementEnding::Cleaned,
                finished_at: Some(3_000),
                label: None,
            }],
            "the cleaned task keeps its identity, the click's clock, and the manual ending"
        );
        assert!(
            !transcript.unconfirmed_tasks.contains("call_clear"),
            "the cleared task leaves the unconfirmed set too"
        );
        assert!(
            transcript.unconfirmed_tasks.contains("call_keep"),
            "an unnamed id stays exactly as the read left it"
        );
        assert_eq!(
            transcript.settle(Some(&anchor)),
            TurnSettle::Waiting,
            "a live task still holds the wait"
        );

        // An id with no live task invents no retirement.
        RunLifecycle::new().cleanup("", &mut transcript, &["call_absent".to_string()], 4_000);
        assert_eq!(transcript.task_retirements.len(), 1);

        // The last live task's cleanup is the true end.
        RunLifecycle::new().cleanup("", &mut transcript, &["call_keep".to_string()], 4_000);
        assert!(transcript.background_tasks.is_empty());
        assert_eq!(transcript.task_retirements.len(), 2);
        assert_eq!(transcript.settle(Some(&anchor)), TurnSettle::Complete);
    }

    /// A task-owned run cleans with its task: one ending, and no live run left
    /// for the next ledger pass to resurrect.
    #[test]
    fn cleanup_removes_the_task_owned_run_without_a_second_ending() {
        let task = BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: Some(1_000),
            ..Default::default()
        };
        let mut transcript = SessionTranscript::default().with_background_tasks(vec![task]);
        transcript.runs = vec![AgentRun {
            run_id: "ses_child".into(),
            task_run_id: Some("ses_child".into()),
            child_id: Some("ses_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_000),
            status: RunStatus::Running,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        }];
        transcript.unconfirmed_tasks.insert("call_sub".into());

        RunLifecycle::new().cleanup("", &mut transcript, &["call_sub".to_string()], 2_000);

        assert!(transcript.background_tasks.is_empty());
        assert!(
            transcript.runs.is_empty(),
            "the task-owned run leaves with its task"
        );
        assert_eq!(
            transcript.task_retirements.len(),
            1,
            "one run, one cleaned ending"
        );
        assert_eq!(
            transcript.task_retirements[0].ending,
            TaskRetirementEnding::Cleaned
        );
        assert!(!transcript.unconfirmed_tasks.contains("call_sub"));
    }

    /// Spec #588 / #591: a subagent the runtime reports inactive is retirable
    /// on its own child session's evidence — a terminal finish retires it with
    /// the child's own completion clock (the ChildEnded ending), a gone child
    /// session retires it as Lost with no clock, and any other evidence leaves
    /// the row exactly as the runtime marked it. Positive evidence only: the
    /// settle follows (the last task's evidence is the true end), and an id
    /// with no live task invents no retirement.
    #[test]
    fn child_evidence_retires_a_suspect_on_terminal_or_gone_and_keeps_the_rest() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let child_task = |call_id: &str, child_id: &str| BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            shell_id: None,
            child_id: Some(child_id.into()),
            started_at: Some(1_100),
            ..Default::default()
        };

        // The runtime marked the child inactive; its own terminal message ends
        // it with the message's completion clock.
        let mut terminal = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![child_task("call_sub", "ses_child")]);
        terminal.unconfirmed_tasks.insert("call_sub".into());
        let _ = RunLifecycle::new().retire(
            "",
            RetireRead::Observed(&mut terminal),
            "call_sub",
            RetireCause::ChildEvidence(ChildEvidence::Terminal {
                completed_at: 2_000,
                started_at: None,
            }),
        );
        assert!(
            terminal.background_tasks.is_empty(),
            "a terminal child leaves the live list"
        );
        assert!(
            !terminal.unconfirmed_tasks.contains("call_sub"),
            "a retired suspect leaves the unconfirmed set"
        );
        assert_eq!(
            terminal.task_retirements,
            vec![TaskRetirement {
                task: child_task("call_sub", "ses_child"),
                ending: TaskRetirementEnding::ChildEnded,
                finished_at: Some(2_000),
                label: None,
            }],
            "the child's own ending carries its completion clock"
        );
        assert_eq!(
            terminal.settle(Some(&anchor)),
            TurnSettle::Complete,
            "the last task's evidence is the true end"
        );

        // A child session that is gone retires as Lost, identity-only.
        let mut gone = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![child_task("call_sub", "ses_child")]);
        gone.unconfirmed_tasks.insert("call_sub".into());
        let _ = RunLifecycle::new().retire(
            "",
            RetireRead::Observed(&mut gone),
            "call_sub",
            RetireCause::ChildEvidence(ChildEvidence::Gone),
        );
        assert_eq!(
            gone.task_retirements,
            vec![TaskRetirement {
                task: child_task("call_sub", "ses_child"),
                ending: TaskRetirementEnding::Lost,
                finished_at: None,
                label: None,
            }],
            "a gone child is the Lost ending with no invented clock"
        );
        assert_eq!(gone.settle(Some(&anchor)), TurnSettle::Complete);

        // No evidence (a non-terminal read) leaves the task exactly as the
        // runtime marked it.
        let mut unfinished = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![child_task("call_sub", "ses_child")]);
        unfinished.unconfirmed_tasks.insert("call_sub".into());
        let _ = RunLifecycle::new().retire(
            "",
            RetireRead::Observed(&mut unfinished),
            "call_sub",
            RetireCause::ChildEvidence(ChildEvidence::Unfinished),
        );
        assert_eq!(unfinished.background_tasks.len(), 1);
        assert!(unfinished.unconfirmed_tasks.contains("call_sub"));
        assert!(
            unfinished.task_retirements.is_empty(),
            "nothing settles on no evidence"
        );
        assert_eq!(unfinished.settle(Some(&anchor)), TurnSettle::Waiting);

        // An id with no live task invents no retirement.
        let _ = RunLifecycle::new().retire(
            "",
            RetireRead::Observed(&mut unfinished),
            "call_absent",
            RetireCause::ChildEvidence(ChildEvidence::Terminal {
                completed_at: 3_000,
                started_at: None,
            }),
        );
        assert_eq!(unfinished.background_tasks.len(), 1);
        assert!(unfinished.task_retirements.is_empty());
    }

    /// The child-only runs the owner's one suspect list names, as the tests
    /// assert them.
    fn run_suspects(read: &SessionTranscript, anchor: Option<&TurnAnchor>) -> Vec<(String, String)> {
        crate::backend::runs::RunLifecycle::new()
            .evidence_waits(read, anchor)
            .into_iter()
            .filter(|wait| !wait.task)
            .map(|wait| (wait.key, wait.child_id))
            .collect()
    }

    /// Spec #588 / #591: the suspects one reconcile cycle may read — only the
    /// live children the runtime marked unconfirmed; a running child, a shell,
    /// and an unmarked child are never suspects.
    #[test]
    fn unconfirmed_children_names_only_the_marked_live_children() {
        let child = |call_id: &str, child_id: &str| BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            shell_id: None,
            child_id: Some(child_id.into()),
            started_at: Some(1_100),
            ..Default::default()
        };
        let task = child("call_sub", "ses_child");
        let mut transcript = SessionTranscript::new(vec![]).with_background_tasks(vec![
            child("call_run", "ses_run"),
            task.clone(),
            background_shell(1_100),
        ]);
        let task_waits = |read: &SessionTranscript| -> Vec<(String, String)> {
            crate::backend::runs::RunLifecycle::new()
                .evidence_waits(read, None)
                .into_iter()
                .filter(|wait| wait.task)
                .map(|wait| (wait.key, wait.child_id))
                .collect()
        };
        assert!(task_waits(&transcript).is_empty(), "no marker means no suspect");

        transcript.unconfirmed_tasks.insert("call_sub".into());
        assert_eq!(
            task_waits(&transcript),
            vec![("call_sub".to_string(), "ses_child".to_string())],
            "only the marked live child is a suspect"
        );
    }

    /// The process-local Background Task overlay's retirement half (issue #454
    /// review): a recorded call id leaves every later read of that session's
    /// live list, other sessions and other call ids stay untouched, and the
    /// live list's own facts (the retirement entries) are not what it filters.
    #[test]
    fn recorded_retirements_leave_later_reads_of_the_live_list() {
        let overlay = RunLifecycle::default();
        let live = || SessionTranscript::new(vec![]).with_background_tasks(vec![background_shell(1_100)]);
        let mut transcript = live();
        overlay.observe(
            "ses_a",
            &mut transcript,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "nothing recorded yet leaves the read as decoded"
        );

        overlay.record("ses_a", &["call_bg".to_string()]);
        let mut filtered = live();
        overlay.observe(
            "ses_a",
            &mut filtered,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert!(
            filtered.background_tasks.is_empty(),
            "the recorded task leaves the live list"
        );

        let mut other_session = live();
        overlay.observe(
            "ses_b",
            &mut other_session,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert_eq!(
            other_session.background_tasks.len(),
            1,
            "another session is untouched"
        );

        let mut other_id = SessionTranscript::new(vec![]).with_background_tasks(vec![BackgroundTask {
            tool: ToolIdentity {
                name: "shell".into(),
                call_id: "call_other".into(),
            },
            shell_id: Some("sh_other".into()),
            child_id: None,
            started_at: Some(1_100),
            ..Default::default()
        }]);
        overlay.observe(
            "ses_a",
            &mut other_id,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert_eq!(other_id.background_tasks.len(), 1, "another call id is untouched");
    }

    /// Review (spec #588, #590): the overlay carries the unconfirmed markers
    /// too — a recorded marker is re-applied to every later read's live task,
    /// replacing the set (the reconcile's post-verdict write) is how a verdict
    /// stops it riding reads, and a task the retirement half removed never gets
    /// its marker back: a marker only ever surfaces for live state.
    #[test]
    fn recorded_unconfirmed_markers_ride_later_reads_of_live_tasks_only() {
        let child_task = || BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: Some(1_100),
            ..Default::default()
        };
        let overlay = RunLifecycle::default();
        let live = || SessionTranscript::new(vec![]).with_background_tasks(vec![child_task()]);

        let mut untouched = live();
        overlay.observe(
            "ses_a",
            &mut untouched,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert!(
            untouched.unconfirmed_tasks.is_empty(),
            "nothing recorded yet marks nothing"
        );

        overlay.set_unconfirmed("ses_a", &["call_sub".to_string()]);
        let mut marked = live();
        overlay.observe("ses_a", &mut marked, crate::backend::runs::LiveRunSurface::full());
        assert!(
            marked.unconfirmed_tasks.contains("call_sub"),
            "the recorded marker rides every later read"
        );

        let mut other_session = live();
        overlay.observe(
            "ses_b",
            &mut other_session,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert!(
            other_session.unconfirmed_tasks.is_empty(),
            "another session is untouched"
        );

        // The reconcile's replace write is how a verdict resolves a marker.
        overlay.set_unconfirmed("ses_a", &[]);
        let mut resolved = live();
        overlay.observe(
            "ses_a",
            &mut resolved,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert!(
            resolved.unconfirmed_tasks.is_empty(),
            "a resolved verdict's replacement stops the marker riding reads"
        );

        // A retired task is not live state: its marker must not come back.
        overlay.set_unconfirmed("ses_a", &["call_sub".to_string()]);
        overlay.record("ses_a", &["call_sub".to_string()]);
        let mut retired = live();
        overlay.observe(
            "ses_a",
            &mut retired,
            crate::backend::runs::LiveRunSurface::full(),
        );
        assert!(
            retired.background_tasks.is_empty(),
            "the retirement removes the task"
        );
        assert!(
            retired.unconfirmed_tasks.is_empty(),
            "a retired task's marker does not survive as live state"
        );
    }

    /// Review (spec #588): a runtime verdict resolves the carried unconfirmed
    /// marker only on evidence — the child RUNNING clears it, INACTIVE
    /// (re)sets it, and a verdict that does not answer for the child keeps
    /// exactly what the read carried.
    #[test]
    fn a_runtime_read_resolves_the_carried_unconfirmed_marker_only_on_evidence() {
        let child_task = || BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: Some(1_100),
            ..Default::default()
        };

        // A Running verdict resolves the carried marker; the task stays live.
        let mut running = SessionTranscript::new(vec![]).with_background_tasks(vec![child_task()]);
        running.unconfirmed_tasks.insert("call_sub".into());
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut running,
            &TaskRuntime {
                shells: vec![],
                children: vec![("ses_child".into(), ChildRuntime::Running)],
            },
        );
        assert!(
            running.unconfirmed_tasks.is_empty(),
            "positive evidence resolves the marker"
        );
        assert_eq!(running.background_tasks.len(), 1, "a running child stays live");

        // An Inactive verdict (re)sets it, carried or not.
        let mut inactive = SessionTranscript::new(vec![]).with_background_tasks(vec![child_task()]);
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut inactive,
            &TaskRuntime {
                shells: vec![],
                children: vec![("ses_child".into(), ChildRuntime::Inactive)],
            },
        );
        assert!(inactive.unconfirmed_tasks.contains("call_sub"));
        let mut re_marked = SessionTranscript::new(vec![]).with_background_tasks(vec![child_task()]);
        re_marked.unconfirmed_tasks.insert("call_sub".into());
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut re_marked,
            &TaskRuntime {
                shells: vec![],
                children: vec![("ses_child".into(), ChildRuntime::Inactive)],
            },
        );
        assert!(
            re_marked.unconfirmed_tasks.contains("call_sub"),
            "an inactive child keeps its marker"
        );

        // A verdict that does not answer for the child keeps the carried
        // marker; a shell verdict elsewhere does not touch it either.
        let mut unanswered = SessionTranscript::new(vec![]).with_background_tasks(vec![child_task()]);
        unanswered.unconfirmed_tasks.insert("call_sub".into());
        RunLifecycle::new().apply_task_runtime(
            "",
            &mut unanswered,
            &TaskRuntime {
                shells: vec![("sh_other".into(), ShellRuntime::Running)],
                children: vec![],
            },
        );
        assert!(
            unanswered.unconfirmed_tasks.contains("call_sub"),
            "a verdict with no answer for the child changes nothing"
        );
    }

    /// A Wake opens an Execution, so its content landing before that
    /// Execution's boundary cannot declare the Turn complete (or waiting): the
    /// decision stays Running until a boundary answers the Wake — and a read
    /// with no boundary at all cannot decide either. Retiring the Background
    /// Task alone does not end the Turn.
    #[test]
    fn an_unanswered_wake_keeps_the_turn_running() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let no_boundary = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_wakes(vec![shell_wake(1_300)]);
        assert_eq!(no_boundary.settle(Some(&anchor)), TurnSettle::Running);

        let woke = SessionTranscript::new(vec![
            assistant_step("msg_a1", 1_100, None),
            assistant_step("msg_wake_reply", 1_400, None),
        ])
        .with_executions(vec![boundary(1_200)])
        .with_wakes(vec![shell_wake(1_300)]);
        assert_eq!(woke.settle(Some(&anchor)), TurnSettle::Running);

        // The Wake's Execution ends: the boundary after the Wake answers it.
        let answered = SessionTranscript::new(vec![
            assistant_step("msg_a1", 1_100, None),
            assistant_step("msg_wake_reply", 1_400, None),
        ])
        .with_executions(vec![boundary(1_200), boundary(1_500)])
        .with_wakes(vec![shell_wake(1_300)]);
        assert_eq!(answered.settle(Some(&anchor)), TurnSettle::Complete);
    }

    /// A Wake without a server time cannot be ordered against a boundary, so
    /// — like its retirement rule — it never blocks an ending.
    #[test]
    fn an_untimed_wake_never_blocks_an_ending() {
        let (_, anchor) = anchored("msg_u1", 1_000);
        let mut untimed = shell_wake(1_300);
        untimed.created_ms = None;
        let transcript = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_wakes(vec![untimed]);

        assert_eq!(transcript.settle(Some(&anchor)), TurnSettle::Complete);
    }

    /// No anchor: the submitted message never reached the transcript. At an
    /// idle read (the caller owns the liveness read) nobody will answer it —
    /// the Unreceived ending (ADR-0062), even when the read carries other
    /// content and live Background Tasks (which belong to an earlier Turn: a
    /// Turn whose run started has an anchor). An unanswered Wake still holds
    /// the decision back — its resumed run is exactly what can promote the
    /// queued message.
    #[test]
    fn settle_ends_unreceived_when_the_submitted_message_never_landed() {
        let never_landed = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_executions(vec![boundary(1_200)])
            .with_background_tasks(vec![background_shell(1_100)]);
        assert_eq!(never_landed.settle(None), TurnSettle::Unreceived);

        let unanswered_wake = SessionTranscript::new(vec![assistant_step("msg_a1", 1_100, None)])
            .with_wakes(vec![shell_wake(1_300)]);
        assert_eq!(unanswered_wake.settle(None), TurnSettle::Running);
    }

    #[test]
    fn projections_tolerate_unknown_parts_and_statuses() {
        let (user, anchor) = anchored("msg_u1", 1_000);
        let assistant = message(
            "msg_a1",
            MessageRole::Assistant,
            Some(MessageTime {
                created: 1_100,
                completed: Some(1_200),
            }),
            vec![
                // A part kind a newer backend invented.
                Part::Other(OtherPart {
                    kind: "mystery".into(),
                    raw: serde_json::json!({"type": "mystery", "payload": 42}),
                }),
                // A tool whose status this build does not know.
                Part::Tool(ToolCall {
                    identity: ToolIdentity {
                        name: "mystery".into(),
                        call_id: "call_1".into(),
                    },
                    status: ToolStatus::Other("weird".into()),
                    started_at: None,
                    input: None,
                    metadata: None,
                    output: ToolOutput::default(),
                    ..ToolCall::default()
                }),
                // A tool whose payload reported no status at all.
                Part::Tool(ToolCall {
                    identity: ToolIdentity {
                        name: "unknown".into(),
                        call_id: "call_2".into(),
                    },
                    status: ToolStatus::Unknown,
                    started_at: None,
                    input: None,
                    metadata: None,
                    output: ToolOutput::default(),
                    ..ToolCall::default()
                }),
            ],
        );
        let transcript = SessionTranscript::new(vec![user, assistant]);

        // Unknown arms are not completion and do not disturb the projections.
        let turn = transcript.turn_for_user(&anchor);
        assert_eq!(turn.messages.len(), 1);
        assert!(!turn.complete);
        assert_eq!(transcript.newest_user().unwrap().id.as_str(), "msg_u1");
        let tail = transcript.transcript_tail();
        let messages = tail_messages(&tail);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "问题");
    }

    /// A user message's file part is payload, not conversation: it joins no
    /// text and carries no server start, so it neither anchors a Turn on its
    /// own (ADR-0076; the record line and delivery are the Platform's, tickets
    /// #647/#648) — but a file-bearing message IS kept in the tail (below).
    #[test]
    fn a_file_part_joins_no_text_and_has_no_start() {
        let content = FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some("shot.png"))
            .expect("an inline payload is a File Content");
        let message = message(
            "u1",
            MessageRole::User,
            Some(MessageTime {
                created: 1_000,
                completed: Some(1_000),
            }),
            vec![text_part("看看"), Part::File(content)],
        );

        assert_eq!(message.text(), "看看");
        assert!(message.parts[1].started_at().is_none());
    }

    /// A message that carries a File Content is kept in the tail even with no
    /// text of its own — its file must be recorded where the message's body is
    /// shown — and its files travel with the entry, in part order (ADR-0076).
    /// A text-bearing entry keeps its text and gains its files; a message with
    /// neither text nor files is still dropped.
    #[test]
    fn tail_keeps_a_file_bearing_message_and_carries_its_files() {
        let file = |name: &str| {
            Part::File(
                FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some(name))
                    .expect("an inline payload is a File Content"),
            )
        };
        let timed = |created: i64| MessageTime {
            created,
            completed: Some(created),
        };
        let transcript = SessionTranscript::new(vec![
            message(
                "u1",
                MessageRole::User,
                Some(timed(1_000)),
                vec![file("only.png")],
            ),
            message(
                "u2",
                MessageRole::User,
                Some(timed(2_000)),
                vec![text_part("看看"), file("and.png")],
            ),
            message(
                "a1",
                MessageRole::Assistant,
                Some(timed(3_000)),
                vec![Part::Reasoning(ReasoningPart {
                    text: "想想".into(),
                    started_at: None,
                })],
            ),
        ]);

        let tail = transcript.transcript_tail();
        let messages = tail_messages(&tail);
        assert_eq!(
            messages.len(),
            2,
            "file-bearing and text-bearing entries survive, reasoning-only does not"
        );
        assert_eq!(messages[0].text, "", "a files-only message has no text");
        assert_eq!(messages[0].files.len(), 1);
        assert_eq!(messages[0].files[0].name, "only.png");
        assert_eq!(messages[1].text, "看看");
        assert_eq!(messages[1].files.len(), 1);
        assert_eq!(messages[1].files[0].name, "and.png");
    }

    #[test]
    fn tail_is_newest_last_text_bearing_only_and_caps_at_four() {
        let user = |id: &str, created: i64, text: &str| {
            message(
                id,
                MessageRole::User,
                Some(MessageTime {
                    created,
                    completed: Some(created),
                }),
                vec![text_part(text)],
            )
        };
        let mut messages = vec![
            user("u1", 1_000, "问题一"),
            // Reasoning/tool-only assistant: excluded.
            message(
                "a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 2_000,
                    completed: Some(2_000),
                }),
                vec![Part::Reasoning(ReasoningPart {
                    text: "想想".into(),
                    started_at: None,
                })],
            ),
            // A file part that inlines no payload is not a File Content (it
            // stays raw Other): still excluded.
            message(
                "u2",
                MessageRole::User,
                Some(MessageTime {
                    created: 3_000,
                    completed: Some(3_000),
                }),
                vec![Part::Other(OtherPart {
                    kind: "file".into(),
                    raw: serde_json::json!({"type": "file"}),
                })],
            ),
            // A system message: excluded.
            message(
                "s1",
                MessageRole::System,
                Some(MessageTime {
                    created: 3_500,
                    completed: Some(3_500),
                }),
                vec![text_part("系统提示")],
            ),
        ];
        for i in 4..=8 {
            messages.push(user(&format!("u{i}"), i * 1_000, &format!("m{i}")));
        }
        // A message without a created time cannot be ordered: dropped.
        messages.push(message(
            "u_none",
            MessageRole::User,
            None,
            vec![text_part("无时间")],
        ));

        let tail = SessionTranscript::new(messages).transcript_tail();
        let messages = tail_messages(&tail);
        let texts: Vec<_> = messages.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["m5", "m6", "m7", "m8"],
            "tail must cap at 4, newest last"
        );
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[3].created_ms, 8_000);
    }

    /// The tail interleaves a Compaction inside its window at its server time,
    /// between the messages it happened between, and the marker rides the whole
    /// fact (ADR-0082, ticket #723).
    #[test]
    fn tail_interleaves_an_in_window_compaction_at_its_server_time() {
        let compaction = Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let transcript = SessionTranscript::new(vec![
            message(
                "u1",
                MessageRole::User,
                Some(MessageTime {
                    created: 1_000,
                    completed: Some(1_000),
                }),
                vec![text_part("问题一")],
            ),
            message(
                "c1",
                MessageRole::Other("compaction".into()),
                Some(MessageTime {
                    created: 2_000,
                    completed: Some(2_000),
                }),
                vec![Part::Compaction(compaction.clone())],
            ),
            message(
                "u2",
                MessageRole::User,
                Some(MessageTime {
                    created: 3_000,
                    completed: Some(3_000),
                }),
                vec![text_part("问题二")],
            ),
        ]);

        let tail = transcript.transcript_tail();
        assert_eq!(tail.len(), 3, "the marker joins the two messages: {tail:#?}");
        assert_eq!(tail[0].message().expect("a message entry").text, "问题一");
        assert_eq!(tail[1].created_ms(), 2_000);
        assert_eq!(
            tail[1],
            TailEntry::Compaction(TailMarker {
                created_ms: 2_000,
                compaction
            }),
            "the marker carries the whole typed fact"
        );
        assert_eq!(tail[2].message().expect("a message entry").text, "问题二");
    }

    /// A compaction that happened BEFORE the window's oldest kept message stays
    /// out of the tail: the window is the span the kept messages cover, so a
    /// marker from the summarized past — history the reader is no longer shown —
    /// adds nothing, and a transcript with no compaction inside that window
    /// projects exactly the entries it always did (ADR-0082, ticket #723).
    #[test]
    fn a_compaction_outside_the_tail_window_leaves_the_tail_unchanged() {
        let user_at = |i: i64| {
            message(
                &format!("u{i}"),
                MessageRole::User,
                Some(MessageTime {
                    created: i * 1_000,
                    completed: Some(i * 1_000),
                }),
                vec![text_part(&format!("m{i}"))],
            )
        };
        let summarized = message(
            "c_old",
            MessageRole::Other("compaction".into()),
            Some(MessageTime {
                created: 500,
                completed: Some(500),
            }),
            vec![Part::Compaction(Compaction {
                status: CompactionStatus::Completed,
                reason: CompactionReason::Auto,
                summary: "更早的对话已被压缩。".into(),
                usage: None,
                error: None,
                recent: String::new(),
            })],
        );

        let mut messages: Vec<_> = (1..=5).map(user_at).collect();
        let plain = SessionTranscript::new(messages.clone()).transcript_tail();
        assert_eq!(plain.len(), 4, "the four-message budget: {plain:#?}");
        messages.insert(0, summarized);
        let with_older_marker = SessionTranscript::new(messages).transcript_tail();
        assert_eq!(
            with_older_marker, plain,
            "a compaction outside the window leaves the tail byte-for-byte unchanged"
        );
    }

    /// A transcript that kept no conversation message at all still carries its
    /// Compaction markers: with nothing to open the window inside, it opens at
    /// the transcript's own start (ADR-0082, ticket #723) — while a transcript
    /// with neither a kept message nor a compaction stays the empty tail it
    /// always was.
    #[test]
    fn tail_carries_a_compaction_with_no_conversation_message() {
        let compaction_fact = Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Manual,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let carrier = |id: &str, created: i64| {
            message(
                id,
                MessageRole::Other("compaction".into()),
                Some(MessageTime {
                    created,
                    completed: Some(created),
                }),
                vec![Part::Compaction(compaction_fact.clone())],
            )
        };
        // Only inner monologue besides the markers: nothing is a conversation
        // message, so nothing is kept.
        let reasoning_only = message(
            "a1",
            MessageRole::Assistant,
            Some(MessageTime {
                created: 1_500,
                completed: Some(1_500),
            }),
            vec![Part::Reasoning(ReasoningPart {
                text: "想想".into(),
                started_at: None,
            })],
        );

        let tail = SessionTranscript::new(vec![
            carrier("c1", 1_000),
            reasoning_only.clone(),
            carrier("c2", 2_000),
        ])
        .transcript_tail();
        assert_eq!(
            tail.len(),
            2,
            "both markers are carried, in server order: {tail:#?}"
        );
        assert!(matches!(tail[0], TailEntry::Compaction(_)));
        assert_eq!(tail[0].created_ms(), 1_000);
        assert_eq!(tail[1].created_ms(), 2_000);
        assert!(
            tail_messages(&tail).is_empty(),
            "no conversation message was kept: {tail:#?}"
        );

        assert!(
            SessionTranscript::new(vec![reasoning_only])
                .transcript_tail()
                .is_empty(),
            "no kept message and no compaction is still no tail at all"
        );
    }

    /// A compaction that is NEWER than every kept message — the auto-compaction
    /// that ran while the session was idle, which is exactly the case when an
    /// adopted session's history looks oddly short — is inside the window too,
    /// and lands last, at its own server time (ADR-0082, ticket #723).
    #[test]
    fn tail_carries_a_compaction_newer_than_every_message() {
        let transcript = SessionTranscript::new(vec![
            message(
                "u1",
                MessageRole::User,
                Some(MessageTime {
                    created: 1_000,
                    completed: Some(1_000),
                }),
                vec![text_part("问题")],
            ),
            message(
                "a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 2_000,
                    completed: Some(2_000),
                }),
                vec![text_part("回答")],
            ),
            message(
                "c1",
                MessageRole::Other("compaction".into()),
                Some(MessageTime {
                    created: 3_000,
                    completed: Some(3_000),
                }),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Completed,
                    reason: CompactionReason::Manual,
                    summary: "保留了结论。".into(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
        ]);

        let tail = transcript.transcript_tail();
        assert_eq!(
            tail.last().and_then(TailEntry::message).map(|m| m.text.as_str()),
            None,
            "the marker is the newest entry: {tail:#?}"
        );
        assert_eq!(tail.last().expect("a marker").created_ms(), 3_000);
        assert!(
            matches!(tail.last(), Some(TailEntry::Compaction(_))),
            "the compaction that ended the session's visible life is carried: {tail:#?}"
        );
    }

    #[test]
    fn tail_joins_multiple_text_parts_and_keeps_roles() {
        let parts = vec![text_part("第一段"), text_part("第二段")];
        let transcript = SessionTranscript::new(vec![
            message(
                "u1",
                MessageRole::User,
                Some(MessageTime {
                    created: 1_000,
                    completed: Some(1_000),
                }),
                parts,
            ),
            message(
                "a1",
                MessageRole::Assistant,
                Some(MessageTime {
                    created: 2_000,
                    completed: Some(2_000),
                }),
                vec![text_part("回答")],
            ),
        ]);
        let tail = transcript.transcript_tail();
        let messages = tail_messages(&tail);
        let roles: Vec<_> = messages.iter().map(|entry| entry.role.clone()).collect();
        assert_eq!(roles, vec![MessageRole::User, MessageRole::Assistant]);
        assert_eq!(messages[0].text, "第一段\n第二段");
        assert_eq!(messages[1].text, "回答");
        assert!(messages[0].files.is_empty(), "a text-only entry carries no files");
        assert!(messages[1].files.is_empty(), "a text-only entry carries no files");
    }

    #[test]
    fn a_message_without_time_has_no_anchor() {
        let timeless = message("msg_x", MessageRole::User, None, vec![text_part("你好")]);
        assert!(timeless.anchor().is_none());
        assert_eq!(timeless.text(), "你好");

        let timed = message(
            "msg_y",
            MessageRole::User,
            Some(MessageTime {
                created: 42,
                completed: None,
            }),
            vec![],
        );
        let anchor = timed.anchor().expect("a timed message anchors");
        assert_eq!(anchor.message_id.as_str(), "msg_y");
        assert_eq!(anchor.created_ms, 42);
    }

    #[test]
    fn tool_view_keeps_payloads_raw_and_status_typed() {
        // The model carries raw tool payloads and a typed status; it must not
        // grow a `String` output field (ADR-0042's presentation stays in the
        // Platform).
        let call = ToolCall {
            identity: ToolIdentity {
                name: "edit".into(),
                call_id: "call_1".into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(1_000),
            input: Some(serde_json::json!({"filePath": "src/a.rs"})),
            metadata: Some(serde_json::json!({"diff": "@@ -1 +1 @@"})),
            output: ToolOutput {
                raw: Some(serde_json::json!("Edit applied successfully.")),
                blocks: vec![ContentBlock::Text("Edit applied successfully.".into())],
                error: None,
            },
            ..ToolCall::default()
        };
        assert!(!call.status.is_live());
        assert_eq!(
            call.output.raw.as_ref().unwrap().as_str().unwrap(),
            "Edit applied successfully."
        );
        assert_eq!(call.metadata.as_ref().unwrap()["diff"], "@@ -1 +1 @@");
    }

    #[test]
    fn context_used_prefers_total_over_input_delta() {
        // Real shape: `input` is only the per-message delta; the cached prefix
        // is the bulk of the context. Using `input` alone understates usage.
        let tokens = TokenUsage {
            input: 263,
            output: 308,
            total: 612_920,
            cache_read: 612_096,
            cache_write: 0,
        };
        assert_eq!(tokens.context_used(), 612_920);

        // No `total` (older server): input + cache.read.
        let tokens = TokenUsage {
            input: 263,
            total: 0,
            cache_read: 612_096,
            ..Default::default()
        };
        assert_eq!(tokens.context_used(), 612_359);

        // Degenerate: neither present.
        assert_eq!(TokenUsage::default().context_used(), 0);
    }

    /// ADR-0080: a durable evidence ending records the runtime's status
    /// verbatim and re-reads it, so `as_str` and `from_status` must name the
    /// SAME status↔variant pairs (they derive from one table). A known status
    /// round-trips to its variant, and an unknown one stays verbatim.
    #[test]
    fn shell_end_status_round_trips_both_directions() {
        for (status, end) in [
            ("exited", ShellEnd::Exited),
            ("timeout", ShellEnd::Timeout),
            ("killed", ShellEnd::Killed),
            ("weird", ShellEnd::Other("weird".into())),
        ] {
            assert_eq!(end.as_str(), status, "the variant names its status");
            assert_eq!(
                ShellEnd::from_status(status),
                end,
                "the status names its variant back"
            );
        }
        // An empty and an unrecognised status stay verbatim, never misread.
        assert_eq!(ShellEnd::from_status(""), ShellEnd::Other(String::new()));
        assert_eq!(ShellEnd::Other("gone".into()).as_str(), "gone");
    }
}
