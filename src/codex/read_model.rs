//! The adapter-internal transcript projection (spec #860, ticket #879).
//!
//! ADR-0090's consequence is the shape of this module: cola's `Backend` is
//! poll-shaped, `codex app-server` is push-shaped. The adapter owns the
//! subscription ([`super::backend`]) and folds every `turn/*`, `item/*` and
//! usage notification into one [`ThreadProjection`] per thread; a
//! [`Backend::transcript`](crate::backend::Backend::transcript) read is then a
//! pure, non-blocking projection of that cache into the neutral
//! [`SessionTranscript`]. The wire names (`item/agentMessage/delta`,
//! `turn/diff/updated`, …) never leave this layer (and its subscriber).
//!
//! Three rules make the projection safe to read while a turn is running:
//!
//! - **Item ids are the server's.** Every modelled item type carries an `id` on
//!   the wire; the projection keys on it and never synthesises one. An item the
//!   server did not id is not projected at all, rather than invented.
//! - **Replay is idempotent.** `item/started` rebuilds a live item from the
//!   server's start payload, deltas append, and `item/completed` replaces the
//!   accumulated fields with the authoritative final item. Applying the same
//!   recorded sequence twice therefore yields the same transcript — the second
//!   pass resets each item at its start before re-applying its deltas.
//! - **A gap is stated, never hidden.** [`ThreadProjection::mark_incomplete`]
//!   (the subscription's `Lagged` signal) sets [`SessionTranscript::truncated`]
//!   until a `thread/read` resync rebuilds the projection from persisted turns.
//!
//! The read model is deliberately limited to what the card/session tickets
//! (#880/#881) consume. Approval DTOs are decision 7 of ADR-0090 and belong to
//! #882.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::{
    AgentRunRef, Compaction, CompactionReason, CompactionStatus, ContentBlock, DelegationEffect, FileAction,
    FileContent, FileEdit, FinishReason, MessageError, MessageId, MessageRole, MessageTime, ModelIdentity,
    OtherPart, Part, ReasoningPart, RunStatus, SearchScope, SessionTranscript, StepFinish, TextPart,
    TodoList, TodoStatus, TodoStep, TokenUsage, ToolCall, ToolDetail, ToolIdentity, ToolKind, ToolOutput,
    ToolStatus, TranscriptMessage, TurnDiff, TurnDiffFile, merge_file_edits,
};

use super::thread_settings::ObservedThreadSettings;

/// `item/started`: the server's opening payload for one item.
const ITEM_STARTED: &str = "item/started";
/// `item/completed`: the server's authoritative final payload for one item.
const ITEM_COMPLETED: &str = "item/completed";
/// Streaming deltas, in the order the adapter applies them.
const AGENT_DELTA: &str = "item/agentMessage/delta";
const REASONING_SUMMARY_DELTA: &str = "item/reasoning/summaryTextDelta";
const REASONING_TEXT_DELTA: &str = "item/reasoning/textDelta";
const COMMAND_OUTPUT_DELTA: &str = "item/commandExecution/outputDelta";
const FILE_CHANGE_PATCH_UPDATED: &str = "item/fileChange/patchUpdated";
const FILE_CHANGE_OUTPUT_DELTA: &str = "item/fileChange/outputDelta";
const MCP_PROGRESS: &str = "item/mcpToolCall/progress";
const PLAN_DELTA: &str = "item/plan/delta";
const TURN_STARTED: &str = "turn/started";
const TURN_COMPLETED: &str = "turn/completed";
const TURN_DIFF_UPDATED: &str = "turn/diff/updated";
const TURN_PLAN_UPDATED: &str = "turn/plan/updated";
const TOKEN_USAGE_UPDATED: &str = "thread/tokenUsage/updated";
const ERROR_NOTIFICATION: &str = "error";
/// The server's own thread-level settings broadcast (issue #910): `ThreadSettings
/// { model, modelProvider, effort, … }`. It is the server telling every
/// subscriber that the thread moved, so the projection can follow without a
/// read. The measured shape (0.163, unchanged at the 0.166 re-pin) does not send
/// it for a resume-over-provider to a connection that was just resubscribed;
/// consuming it is still correct, and the read-back after a switch never
/// depends on it.
pub(crate) const SETTINGS_UPDATED: &str = "thread/settings/updated";

/// The live-turn state a `thread/status/changed` broadcast reports. The
/// neutral [`crate::backend::types::SessionStatus`] is derived from it at the
/// `Backend` seam; this type keeps the wire's own vocabulary here, where it
/// belongs (ADR-0053).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadStatus {
    /// A turn is running on the thread (`{"type":"active", …}`).
    Active,
    /// No turn is running: `idle`, a thread the server unloaded
    /// (`notLoaded`), or one whose last run ended in a system error. All three
    /// mean "not live" to Session Sync; the run-state detail that matters to
    /// `cola doctor` is #883's.
    Idle,
}

/// Decode one `thread/status/changed` status value, tolerating both the tagged
/// object and a bare string spelling. An unknown type is no evidence — the
/// caller clears the cached status rather than guessing.
pub(crate) fn decode_thread_status(value: &Value) -> Option<ThreadStatus> {
    let kind = value
        .as_str()
        .or_else(|| value.get("type").and_then(Value::as_str))?;
    match kind {
        "active" => Some(ThreadStatus::Active),
        "idle" | "notLoaded" | "systemError" => Some(ThreadStatus::Idle),
        _ => None,
    }
}

/// The small Turn Diff facts a released thread keeps: the diff map and the
/// item→turn mapping a Turn anchor needs, without the transcript. Retaining
/// this is what lets a card's 「查看完整变化」 resolve after the projection is
/// evicted.
#[derive(Debug, Clone, Default)]
pub(crate) struct DiffSnapshot {
    pub(crate) diffs: HashMap<String, TurnDiff>,
    pub(crate) item_turn: HashMap<String, String>,
    pub(crate) completed_turns: std::collections::HashSet<String>,
    pub(crate) latest_turn: Option<String>,
}

impl DiffSnapshot {
    pub(crate) fn is_empty(&self) -> bool {
        self.diffs.is_empty() && self.completed_turns.is_empty() && self.latest_turn.is_none()
    }

    /// Resolve `from` exactly as [`ThreadProjection::diff_for`] does, over the
    /// snapshot's small maps.
    pub(crate) fn resolve(&self, from: Option<&str>) -> Option<TurnDiff> {
        let turn_id = from
            .and_then(|id| self.item_turn.get(id).cloned())
            .or_else(|| {
                from.filter(|id| self.completed_turns.contains(*id) || self.diffs.contains_key(*id))
                    .map(str::to_string)
            })
            .or_else(|| self.latest_turn.clone())?;
        if let Some(diff) = self.diffs.get(&turn_id) {
            return Some(diff.clone());
        }
        self.completed_turns.contains(&turn_id).then(TurnDiff::default)
    }
}

/// One thread's folded notifications. Construct with [`Self::new`]; apply
/// decoded events with [`Self::apply`] and read the neutral view with
/// [`Self::transcript`].
#[derive(Debug, Default)]
pub(crate) struct ThreadProjection {
    thread_id: String,
    /// Items in first-seen order. The server assigns every id; this vector is
    /// the transcript's message order.
    items: Vec<Item>,
    /// Item id → index in [`Self::items`]. The dedupe key the server owns.
    index: HashMap<String, usize>,
    /// Turns in first-seen order, keyed by the server's turn id.
    turns: HashMap<String, Turn>,
    turn_order: Vec<String>,
    /// The latest `turn/diff/updated` per turn.
    diffs: HashMap<String, TurnDiff>,
    /// The latest `turn/plan/updated` per turn. Each notification replaces the
    /// whole checklist; it is not a transcript item.
    plans: HashMap<String, TurnPlanUpdated>,
    /// The latest `thread/tokenUsage/updated` per turn, as the neutral shape.
    usage: HashMap<String, TokenUsage>,
    /// `tokenUsage.modelContextWindow`, once one arrived.
    context_window: Option<i64>,
    /// The turn between `turn/started` and `turn/completed`, if any.
    live_turn: Option<String>,
    /// The last explicit run state: a `thread/status/changed` broadcast (which
    /// arrives on this connection whether the thread is subscribed or not) or
    /// a turn boundary folded from the subscription. `None` means no status
    /// has been observed, so the read falls back to [`Self::is_live`].
    status: Option<ThreadStatus>,
    /// The receipt sequence of the event [`Self::status`] came from. The status
    /// watcher and the thread subscriber are different tasks, so one order
    /// (assigned in the connection's reader loop) decides which status is
    /// newer; a history page records its own boundary here so a status it
    /// supersedes can never write after it.
    status_seq: u64,
    /// The sequence a direct [`Self::apply`] feed (tests and replays) assigns to
    /// its own events when no connection receipt exists.
    #[cfg(test)]
    feed_seq: u64,
    /// Set when a subscription gap means the projection may be missing events;
    /// cleared only by a successful `thread/read` resync.
    incomplete: bool,
    /// A `/compact` this adapter requested, whose `contextCompaction` item has
    /// not arrived yet. The protocol's item carries no reason, so the request
    /// is the only evidence a compaction was manual (`/compact`) rather than
    /// automatic; the next compaction item consumes it.
    manual_compaction: bool,
    /// The model the **thread** runs with, learned from `thread/start`,
    /// `thread/resume`, `thread/read` or cola's own accepted `turn/start`
    /// (issue #904). Codex items carry no model of their own, so this is the
    /// only per-message model fact the adapter has; `None` until one was named.
    model: Option<ModelFact>,
    /// The server-owned approval/sandbox fact (ADR-0142), ordered against the
    /// connection's receipt sequence.
    thread_settings: Option<ThreadSettingsFact>,
}

/// One thread-settings observation and the receipt sequence it carries. A
/// broadcast at a sequence at or below the held one is stale; a response read
/// may supersede at its pre-request boundary.
#[derive(Debug, Clone)]
struct ThreadSettingsFact {
    settings: ObservedThreadSettings,
    seq: u64,
}

/// Where the projection learned the thread's model (issue #904). The two
/// sources age differently: a server **observation** is superseded by a later
/// observation that names nothing, while cola's own accepted pick is not
/// contradicted by a server that simply omits the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelSource {
    /// `thread/start`, `thread/resume` or `thread/read` reported it.
    Thread,
    /// cola's own `turn/start` sent it and the server accepted the turn.
    ColaSent,
}

/// The model a thread runs with, where that fact came from, and its stamp in
/// this process's learning order (issue #904). The stamp is taken **before** the
/// read that will learn the fact, or at the accepted `turn/start` of a pick, so
/// a read that was in flight across a newer fact cannot resurrect the older
/// name when its response finally lands.
#[derive(Debug, Clone)]
struct ModelFact {
    model: ModelIdentity,
    source: ModelSource,
    /// The fact's place in [`Projections::next_model_stamp`]'s order.
    stamp: u64,
}

impl ThreadProjection {
    pub(crate) fn new(thread_id: impl Into<String>) -> Self {
        Self {
            thread_id: thread_id.into(),
            ..Self::default()
        }
    }

    /// Whether a turn is currently between `turn/started` and `turn/completed`.
    /// The neutral transcript has no live flag of its own (a message's missing
    /// completion stamp and the session status carry that fact); this
    /// accessor is the adapter's own, for `session_status` and the tests.
    pub(crate) fn is_live(&self) -> bool {
        self.live_turn.is_some()
    }

    /// The live turn a cancelled `/stop` should interrupt. `None` when the
    /// session is idle: there is nothing to interrupt and an id from a
    /// finished turn would be a stale write.
    pub(crate) fn live_turn(&self) -> Option<&str> {
        self.live_turn.as_deref()
    }

    /// Apply what a thread read reported (issue #904): `thread/start`,
    /// `thread/resume` and `thread/read` carry the thread's model, and no item
    /// does. The transcript stamps it onto assistant messages, so the card
    /// footer and the `/model` current-model line can name what actually ran.
    ///
    /// A **reported** model wins over anything older. Silence (`None` — an
    /// absent or null field, indistinguishable on the wire) is not evidence the
    /// model changed, so it drops a name the server itself gave earlier — an old
    /// name would claim the wrong model answered — but never a model cola sent:
    /// a server that omits the field must not erase what cola just picked.
    /// `observed` is the stamp taken **before** the read that produced this
    /// answer, so a read the pick overtook cannot overwrite the pick.
    pub(crate) fn observe_thread_model(&mut self, model: Option<ModelIdentity>, observed: u64) {
        if self.model.as_ref().is_some_and(|fact| fact.stamp > observed) {
            return;
        }
        self.model = match (model, self.model.as_ref().map(|fact| fact.source)) {
            (Some(model), _) => Some(ModelFact {
                model,
                source: ModelSource::Thread,
                stamp: observed,
            }),
            (None, Some(ModelSource::Thread)) => None,
            (None, _) => self.model.take(),
        };
    }

    /// Record the model cola itself asked for on an accepted `turn/start`: the
    /// protocol's model is "for this turn and subsequent turns", so the thread
    /// now runs it (issue #904). `sent` is stamped at the acceptance; a read
    /// that started later still wins, because a peer's switch is a newer fact.
    pub(crate) fn record_sent_model(&mut self, model: ModelIdentity, sent: u64) {
        self.model = Some(ModelFact {
            model,
            source: ModelSource::ColaSent,
            stamp: sent,
        });
    }

    /// The model the projection holds, if any: the ordered view the footer and
    /// the `/model` line both read, so neither can report a stale answer a
    /// fresh read already superseded (issue #904).
    pub(crate) fn model(&self) -> Option<ModelIdentity> {
        self.model.as_ref().map(|fact| fact.model.clone())
    }

    /// The turn an item belongs to, for the authorship record: Codex assigns
    /// item ids itself, so the turn cola started is the finest authorship
    /// signal the protocol offers.
    pub(crate) fn turn_of_item(&self, item_id: &str) -> Option<&str> {
        self.index
            .get(item_id)
            .map(|index| self.items[*index].turn_id.as_str())
    }

    /// Whether `submission` was the id cola chose for an item. The chosen id
    /// rides the server's user item as `clientId`, so it is the precise
    /// authorship signal before the turn is bound (ADR-0092).
    pub(crate) fn submission_of_item(&self, item_id: &str) -> Option<&str> {
        self.index
            .get(item_id)
            .and_then(|index| self.items[*index].client_id.as_deref())
    }

    /// The last explicit run state, if one was observed.
    pub(crate) fn observed_status(&self) -> Option<ThreadStatus> {
        self.status
    }

    /// Apply a fresh status learned from `thread/read` at the connection's
    /// current receipt sequence; a later broadcast (higher sequence) wins.
    pub(crate) fn apply_read_status(&mut self, status: Option<ThreadStatus>, seq: u64) {
        if seq >= self.status_seq {
            self.status = status;
            self.status_seq = seq;
        }
    }

    /// Record a `thread/status/changed` broadcast for this thread from a
    /// direct feed (tests): it takes the next local sequence.
    #[cfg(test)]
    pub(crate) fn set_observed_status(&mut self, status: Option<ThreadStatus>) {
        self.feed_seq += 1;
        let seq = self.feed_seq;
        self.set_observed_status_at(status, seq);
    }

    /// Record a `thread/status/changed` broadcast received at `seq`. A status
    /// older than the one already recorded is stale (the watcher and the
    /// subscriber process the same boundary out of order) and is dropped.
    pub(crate) fn set_observed_status_at(&mut self, status: Option<ThreadStatus>, seq: u64) {
        if seq > self.status_seq {
            self.status = status;
            self.status_seq = seq;
        }
    }

    /// Forget the cached status at `seq` — a closed or lagged connection can no
    /// longer vouch for it. A status queued at or below the boundary is stale
    /// too, hence the inclusive comparison.
    pub(crate) fn clear_observed_status_at(&mut self, seq: u64) {
        if seq >= self.status_seq {
            self.status = None;
            self.status_seq = seq;
        }
    }

    /// Record a status derived from a received event, provided it is newer than
    /// the one already recorded.
    fn set_status(&mut self, status: ThreadStatus, seq: u64) {
        if seq > self.status_seq {
            self.status = Some(status);
            self.status_seq = seq;
        }
    }

    /// Mark the projection as having missed events. The subscriber then
    /// resyncs from `thread/read`; until that succeeds a read must not look
    /// complete.
    pub(crate) fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    /// Forget the thread's model fact (issue #910). Called when this
    /// connection's hold on the thread ended ambiguously: the server may have
    /// taken a peer's provider/model since, so keeping ours would let
    /// `thread_provider` classify a pick as per-turn against a stale channel.
    /// The next `thread/read` re-learns the fact.
    pub(crate) fn forget_model(&mut self) {
        self.model = None;
    }

    /// Fold a server-owned Thread Settings read reported at `seq` (the
    /// connection's receipt boundary taken before the request). A newer
    /// broadcast at a higher sequence still wins when it lands later.
    pub(crate) fn observe_thread_settings(&mut self, settings: ObservedThreadSettings, seq: u64) {
        self.observe_thread_settings_at(settings, seq, true);
    }

    fn observe_thread_settings_at(&mut self, settings: ObservedThreadSettings, seq: u64, is_read: bool) {
        if let Some(held) = &self.thread_settings {
            let stale = if is_read { seq < held.seq } else { seq <= held.seq };
            if stale {
                return;
            }
        }
        self.thread_settings = Some(ThreadSettingsFact { settings, seq });
    }

    /// The known Thread Settings fact, if this connection has observed one.
    pub(crate) fn thread_settings(&self) -> Option<ObservedThreadSettings> {
        self.thread_settings.as_ref().map(|fact| fact.settings)
    }

    /// Forget the cached Thread Settings when this connection can no longer
    /// observe `thread/settings/updated`; unknown is the honest answer.
    pub(crate) fn forget_thread_settings(&mut self) {
        self.thread_settings = None;
    }

    /// Clear a truncation that no longer applies (a thread resolved as
    /// never-run: an empty transcript is complete, not a prefix).
    pub(crate) fn clear_incomplete(&mut self) {
        self.incomplete = false;
    }

    /// Mark a bounded read truncated only while no page has seeded a turn. If
    /// adoption completed between the wait's timeout and this mark, the
    /// projection already has content and must not be called a prefix.
    pub(crate) fn mark_incomplete_if_unseeded(&mut self) {
        if self.turn_order.is_empty() {
            self.incomplete = true;
        }
    }

    /// Fold one notification into the projection. Returns whether the method
    /// was one this read model understands. A direct feed (tests, a replay)
    /// assigns its own monotonically increasing sequence; the live path uses
    /// [`Self::apply_at`] with the connection's receipt order.
    #[cfg(test)]
    pub(crate) fn apply(&mut self, method: &str, params: &Value) -> bool {
        self.feed_seq += 1;
        let seq = self.feed_seq;
        self.apply_at(seq, method, params)
    }

    /// Fold one notification received at `seq` into the projection. Returns
    /// whether the method was one this read model understands.
    ///
    /// A decode failure marks the projection incomplete instead of silently
    /// losing the event: a changed payload shape is visible on the read, never
    /// guessed around.
    pub(crate) fn apply_at(&mut self, seq: u64, method: &str, params: &Value) -> bool {
        if let Some(thread_id) = params.get("threadId").and_then(Value::as_str)
            && thread_id != self.thread_id
        {
            // The dispatcher routes by threadId; a direct feed (tests, a
            // future replay tool) must not pollute another thread's cache.
            return false;
        }
        match method {
            TURN_STARTED => self.decode(params, |this, n: TurnNotification| this.turn_started(n, seq)),
            TURN_COMPLETED => self.decode(params, |this, n: TurnNotification| this.turn_completed(n, seq)),
            ITEM_STARTED => self.decode(params, |this, n: ItemStarted| this.item_started(n)),
            ITEM_COMPLETED => self.decode(params, |this, n: ItemCompleted| this.item_completed(n)),
            AGENT_DELTA => self.decode(params, |this, n: Delta| this.agent_delta(n)),
            REASONING_SUMMARY_DELTA => self.decode(params, |this, n: Delta| this.reasoning_summary_delta(n)),
            REASONING_TEXT_DELTA => self.decode(params, |this, n: Delta| this.reasoning_text_delta(n)),
            COMMAND_OUTPUT_DELTA => self.decode(params, |this, n: Delta| this.command_output_delta(n)),
            FILE_CHANGE_PATCH_UPDATED => {
                self.decode(params, |this, n: PatchUpdated| this.file_change_updated(n))
            }
            FILE_CHANGE_OUTPUT_DELTA => {
                self.decode(params, |this, n: Delta| this.file_change_output_delta(n))
            }
            MCP_PROGRESS => self.decode(params, |this, n: Delta| this.mcp_progress(n)),
            PLAN_DELTA => self.decode(params, |this, n: Delta| this.plan_delta(n)),
            TURN_DIFF_UPDATED => self.decode(params, |this, n: TurnDiffUpdated| this.turn_diff(n)),
            TURN_PLAN_UPDATED => self.decode(params, |this, n: TurnPlanUpdated| this.turn_plan(n)),
            TOKEN_USAGE_UPDATED => self.decode(params, |this, n: TokenUsageUpdated| this.token_usage(n)),
            ERROR_NOTIFICATION => self.decode(params, |this, n: ErrorNotification| this.turn_error(n, seq)),
            SETTINGS_UPDATED => {
                let Some(settings) = params.get("threadSettings") else {
                    return false;
                };
                let merged = self
                    .thread_settings()
                    .unwrap_or_default()
                    .merge_notification(settings);
                self.observe_thread_settings_at(merged, seq, false);
                true
            }
            _ => false,
        }
    }

    fn decode<T: for<'de> Deserialize<'de>>(
        &mut self,
        params: &Value,
        apply: impl FnOnce(&mut Self, T),
    ) -> bool {
        match serde_json::from_value::<T>(params.clone()) {
            Ok(decoded) => {
                apply(self, decoded);
                true
            }
            Err(error) => {
                tracing::warn!(
                    thread = %self.thread_id,
                    "a codex notification did not decode into the read model: {error}"
                );
                self.incomplete = true;
                false
            }
        }
    }

    /// Rebuild the item and turn projection from persisted `thread/read` turns
    /// (the `Lagged` recovery path). Diff and token-usage facts survive: they
    /// are per-turn notifications that history does not carry. Each item's own
    /// start clock survives too: the page carries only the TURN's clock, and
    /// re-timing an already-rendered item would read as new content to the
    /// card (see the loop below). A completed MCP result this process already
    /// projected also survives a persisted truncation preview of the same call
    /// ([`preserve_live_mcp_result`], issue #1495).
    pub(crate) fn resync(&mut self, turns: &[Value], boundary_seq: u64) {
        // A resync rebuilds turns from history, which does not carry Thread
        // Settings. A dropped settings broadcast must not leave old values
        // presented as current; unknown is the honest recovery until a fresh
        // start/resume/broadcast reports them.
        self.forget_thread_settings();
        let previous: HashMap<String, Item> =
            self.items.drain(..).map(|item| (item.id.clone(), item)).collect();
        self.index.clear();
        self.turns.clear();
        self.turn_order.clear();
        self.live_turn = None;
        for turn in turns {
            self.seed_turn(turn);
        }
        for item in &mut self.items {
            let previous = previous.get(&item.id);
            item.set_pending_from(previous);
            // The turn page carries only the TURN's clock, so a rebuilt item
            // would otherwise take the turn's start as its own. The card
            // dedupes a Tool Panel by its whole revision — clock included — so
            // re-timing an item it already rendered reads as new content on
            // the next Session Sync and, on an ended chain, posts the neutral
            // residual Card for work that never happened. Keep the clock this
            // process observed; the page's turn start is the fallback for an
            // item it did not have.
            if let Some(previous) = previous {
                item.started_at_ms = previous.started_at_ms.or(item.started_at_ms);
                preserve_live_mcp_result(item, previous);
            }
        }
        // The replayed history is the authority on the turns it carries, at the
        // boundary of what this connection had received when it asked for the
        // page: a live turn is active, and no live turn proves a cached active
        // was the ending the gap dropped. A status received after the boundary
        // has a higher sequence and still applies.
        if boundary_seq >= self.status_seq {
            self.status_seq = boundary_seq;
            if self.live_turn.is_some() {
                self.status = Some(ThreadStatus::Active);
            } else if self.status == Some(ThreadStatus::Active) {
                self.status = Some(ThreadStatus::Idle);
            }
        }
        self.incomplete = false;
    }

    /// Seed a fresh projection from `thread/resume`'s turn history. Unlike
    /// [`Self::resync`], this never clears existing items: it runs before the
    /// subscriber's first event on a fresh projection.
    pub(crate) fn seed(&mut self, turns: &[Value], boundary_seq: u64) {
        let previous: std::collections::HashSet<String> =
            self.items.iter().map(|item| item.id.clone()).collect();
        for turn in turns {
            self.seed_turn(turn);
        }
        // The bounded fallback page is a snapshot too: queued deltas it already
        // contains must be consumed rather than appended.
        for item in &mut self.items {
            if !previous.contains(&item.id) {
                item.set_pending_from(None);
            }
        }
        // The page proves a live turn it carries; it cannot prove absence (the
        // resume page is bounded), so no live turn here clears nothing. The
        // boundary still advances, so a status received before this page can
        // never overwrite it once its watcher resumes.
        if boundary_seq >= self.status_seq {
            self.status_seq = boundary_seq;
            if self.live_turn.is_some() {
                self.status = Some(ThreadStatus::Active);
            }
        }
    }

    fn seed_turn(&mut self, turn: &Value) {
        let Some(id) = turn.get("id").and_then(Value::as_str) else {
            return;
        };
        let status = turn
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("inProgress")
            .to_string();
        let started = turn
            .get("startedAt")
            .and_then(Value::as_i64)
            .map(|seconds| seconds.saturating_mul(1000));
        let completed = turn
            .get("completedAt")
            .and_then(Value::as_i64)
            .map(|seconds| seconds.saturating_mul(1000));
        {
            let recorded = self.ensure_turn(id);
            recorded.started_ms = started.or(recorded.started_ms);
            recorded.completed_ms = completed.or(recorded.completed_ms);
            recorded.status = status.clone();
            recorded.error = turn_error(turn);
            recorded.live = status == "inProgress";
        }
        if status == "inProgress" {
            self.live_turn = Some(id.to_string());
        } else if self.live_turn.as_deref() == Some(id) {
            self.live_turn = None;
        }
        if let Some(items) = turn.get("items").and_then(Value::as_array) {
            for item in items {
                if status == "inProgress" {
                    // Only a completed turn's items are authoritative. An
                    // in-progress turn's persisted item is the state at the
                    // resume point; its queued item/started, deltas and
                    // item/completed still refine it. Seeding it as completed
                    // would freeze a statusless tool as finished and make the
                    // later start a no-op.
                    self.seed_live_item(id, item, started);
                } else {
                    self.item_completed(ItemCompleted {
                        thread_id: self.thread_id.clone(),
                        turn_id: id.to_string(),
                        item: item.clone(),
                        completed_at_ms: completed,
                    });
                }
            }
        }
    }

    /// Seed one item from an in-progress turn. Its content is the persisted
    /// snapshot (so the first read is useful), but it is not completed and its
    /// start has not been observed, so the queued lifecycle refines it in place.
    fn seed_live_item(&mut self, turn_id: &str, item: &Value, started_ms: Option<i64>) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        if self.index.contains_key(id) {
            return;
        }
        let id = id.to_string();
        let index = self.items.len();
        self.items.push(Item {
            id: id.clone(),
            turn_id: turn_id.to_string(),
            kind: ItemKind::from_wire(item),
            started_at_ms: started_ms,
            completed_at_ms: None,
            completed: false,
            started_seen: false,
            pending: None,
            client_id: item_client_id(item),
            manual_compaction: false,
        });
        self.index.insert(id, index);
    }

    /// The neutral read. A pure fold over the cached items: no lock is held
    /// across an await, so a mid-turn read cannot block on the subscription.
    pub(crate) fn transcript(&self) -> SessionTranscript {
        // The readable identity each child agent's own activity reported. A
        // collaboration call names its targets by thread id only, so the card
        // prefers this path when the same read carries one (issue #962,
        // acceptance 2) — no extra read is made for it.
        let labels = self.agent_labels();
        let mut messages: Vec<TranscriptMessage> = self
            .items
            .iter()
            .map(|item| self.message(item, &labels))
            .collect();

        // Turn-level facts attach to the turn's NEWEST assistant message: the
        // card footer reads token usage there, and `TurnView` reads a turn's
        // failure and completion from the same place.
        for (index, item) in self.items.iter().enumerate() {
            let Some(turn) = self.turns.get(&item.turn_id) else {
                continue;
            };
            if messages[index].role != MessageRole::Assistant {
                continue;
            }
            let is_newest_in_turn = !self.items[index + 1..]
                .iter()
                .any(|later| later.turn_id == item.turn_id && later.is_assistant());
            if !is_newest_in_turn {
                continue;
            }
            if let Some(usage) = self.usage.get(&item.turn_id) {
                messages[index].tokens = Some(usage.clone());
            }
            messages[index].error = turn_ending_error(turn);
            if !turn.live {
                let reason = match turn.status.as_str() {
                    "failed" => FinishReason::Error,
                    "interrupted" => FinishReason::Other("interrupted".to_string()),
                    _ => FinishReason::Stop,
                };
                if !messages[index]
                    .parts
                    .iter()
                    .any(|part| matches!(part, Part::StepFinish(_)))
                {
                    messages[index]
                        .parts
                        .push(Part::StepFinish(StepFinish { reason }));
                }
            }
        }

        // A turn that failed — or was interrupted — before producing any
        // assistant item still owes its ending to the neutral read: the card
        // reads a turn's error from its newest assistant message, so without one
        // the error would vanish and the card would settle with no text (an
        // interrupted turn would even read ✅). The message is synthetic but
        // stable (the server's turn id, never a fabricated item id), and it is
        // regenerated identically on every read, so the Rendered Cursor cannot
        // see a duplicate. It carries no display content — only the failure and
        // the terminal step finish that ends the turn.
        let assistant_turns: std::collections::HashSet<&str> = self
            .items
            .iter()
            .filter(|item| item.is_assistant())
            .map(|item| item.turn_id.as_str())
            .collect();
        for turn_id in &self.turn_order {
            let Some(turn) = self.turns.get(turn_id) else {
                continue;
            };
            let Some(error) = turn_ending_error(turn) else {
                continue;
            };
            if assistant_turns.contains(turn_id.as_str()) {
                continue;
            }
            // Place the failure at the turn's own start (the user message's
            // server time when it has one), so it belongs to the turn's window
            // even when `turn/started` carried no clock.
            let created = self
                .items
                .iter()
                .find(|item| item.turn_id == *turn_id && matches!(item.kind, ItemKind::UserMessage { .. }))
                .and_then(|item| item.started_at_ms)
                .or(turn.started_ms)
                .or(turn.completed_ms)
                .unwrap_or(0);
            messages.push(TranscriptMessage {
                id: MessageId::new(format!("cola:turn-error:{turn_id}")),
                role: MessageRole::Assistant,
                time: Some(MessageTime {
                    created,
                    completed: turn.completed_ms.or(Some(created)),
                }),
                model: None,
                tokens: None,
                error: Some(error),
                parts: vec![Part::StepFinish(StepFinish {
                    reason: FinishReason::Error,
                })],
            });
        }

        let mut transcript = SessionTranscript::new(messages);
        // The id cola submitted for a user message is not the item id Codex
        // assigned; the server echoes it as `userMessage.clientId`. Hand the
        // pair to the neutral read so the Turn's anchor lookup (by the id cola
        // chose) still finds the message.
        let submissions: HashMap<String, MessageId> = self
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .filter_map(|item| {
                item.client_id
                    .as_ref()
                    .map(|client_id| (client_id.clone(), MessageId::new(item.id.clone())))
            })
            .collect();
        transcript = transcript.with_submissions(submissions);
        for (turn_id, plan) in &self.plans {
            let Some(message_id) = self
                .items
                .iter()
                .find(|item| item.turn_id == *turn_id && matches!(item.kind, ItemKind::UserMessage { .. }))
                .map(|item| MessageId::new(item.id.clone()))
            else {
                continue;
            };
            transcript = transcript.with_todo_list(message_id, plan.todo_list());
        }
        transcript.truncated = self.incomplete;
        transcript
    }

    /// The cached Turn Diff for the turn `from` names. `from` is the neutral
    /// Turn anchor's user-message id (a Codex item id) or a turn id; `None`
    /// selects the newest turn. A completed turn with no diff notification is
    /// an empty diff — the endpoint exists, it simply had nothing to report —
    /// while an unknown or still-running turn is `None`.
    pub(crate) fn diff_for(&self, from: Option<&str>) -> Option<TurnDiff> {
        let turn_id = from
            .and_then(|id| self.index.get(id).map(|index| self.items[*index].turn_id.clone()))
            .or_else(|| from.filter(|id| self.turns.contains_key(*id)).map(str::to_string))
            .or_else(|| self.turn_order.last().cloned())?;
        if let Some(diff) = self.diffs.get(&turn_id) {
            return Some(diff.clone());
        }
        self.turns
            .get(&turn_id)
            .filter(|turn| !turn.live)
            .map(|_| TurnDiff::default())
    }

    /// The small Turn Diff state retained when the transcript is evicted.
    pub(crate) fn diff_snapshot(&self) -> DiffSnapshot {
        DiffSnapshot {
            diffs: self.diffs.clone(),
            item_turn: self
                .items
                .iter()
                .map(|item| (item.id.clone(), item.turn_id.clone()))
                .collect(),
            completed_turns: self
                .turns
                .iter()
                .filter(|(_, turn)| !turn.live)
                .map(|(id, _)| id.clone())
                .collect(),
            latest_turn: self.turn_order.last().cloned(),
        }
    }

    pub(crate) fn model_context_window(&self) -> Option<i64> {
        self.context_window
    }

    /// The readable agent path per child thread id, as the child's own
    /// `subAgentActivity` items report it (`agentPath`, e.g.
    /// `/root/spawn_smoke_test`). A later activity for the same agent wins; the
    /// path is stable for the agent's life.
    fn agent_labels(&self) -> HashMap<&str, &str> {
        let mut labels = HashMap::new();
        for item in &self.items {
            if let ItemKind::SubAgentActivity {
                agent_thread_id,
                agent_path,
                ..
            } = &item.kind
                && !agent_path.is_empty()
            {
                labels.insert(agent_thread_id.as_str(), agent_path.as_str());
            }
        }
        labels
    }

    fn message(&self, item: &Item, labels: &HashMap<&str, &str>) -> TranscriptMessage {
        let created = item
            .started_at_ms
            .or_else(|| self.turns.get(&item.turn_id).and_then(|turn| turn.started_ms))
            .unwrap_or(0);
        let (role, parts) = item.parts(labels);
        // Codex's items carry no model — the thread does (issue #904), and only
        // an assistant message can honestly name the model that produced it.
        let model = matches!(role, MessageRole::Assistant)
            .then(|| self.model.as_ref().map(|fact| fact.model.clone()))
            .flatten();
        TranscriptMessage {
            id: MessageId::new(item.id.clone()),
            role,
            time: Some(MessageTime {
                created,
                completed: item.completed_at_ms,
            }),
            model,
            tokens: None,
            error: None,
            parts,
        }
    }

    fn ensure_turn(&mut self, id: &str) -> &mut Turn {
        if !self.turns.contains_key(id) {
            self.turn_order.push(id.to_string());
            self.turns.insert(id.to_string(), Turn::default());
        }
        self.turns.get_mut(id).expect("turn inserted above")
    }

    fn item_index(&mut self, id: &str, turn_id: &str, kind: ItemKind) -> usize {
        if let Some(index) = self.index.get(id) {
            return *index;
        }
        let index = self.items.len();
        self.items.push(Item {
            id: id.to_string(),
            turn_id: turn_id.to_string(),
            kind,
            started_at_ms: None,
            completed_at_ms: None,
            completed: false,
            started_seen: false,
            pending: None,
            client_id: None,
            manual_compaction: false,
        });
        self.index.insert(id.to_string(), index);
        index
    }

    fn turn_started(&mut self, notification: TurnNotification, seq: u64) {
        let id = notification.turn.id.clone();
        let started = notification
            .turn
            .started_at
            .map(|seconds| seconds.saturating_mul(1000));
        let status = notification
            .turn
            .status
            .clone()
            .unwrap_or_else(|| "inProgress".to_string());
        let completed = notification
            .turn
            .completed_at
            .map(|seconds| seconds.saturating_mul(1000));
        self.set_status(
            if status == "inProgress" {
                ThreadStatus::Active
            } else {
                ThreadStatus::Idle
            },
            seq,
        );
        {
            let turn = self.ensure_turn(&id);
            turn.started_ms = started.or(turn.started_ms);
            turn.completed_ms = completed.or(turn.completed_ms);
            turn.status = status.clone();
            turn.error = turn_error_value(notification.turn.error.as_ref());
            turn.live = status == "inProgress";
            if turn.live {
                self.live_turn = Some(id.clone());
            }
        }
        if status != "inProgress" {
            if self.live_turn.as_deref() == Some(&id) {
                self.live_turn = None;
            }
            for item in notification.turn.items {
                self.item_completed(ItemCompleted {
                    thread_id: notification.thread_id.clone(),
                    turn_id: id.clone(),
                    item,
                    completed_at_ms: completed,
                });
            }
        }
    }

    fn turn_completed(&mut self, notification: TurnNotification, seq: u64) {
        let id = notification.turn.id.clone();
        let completed = notification
            .turn
            .completed_at
            .map(|seconds| seconds.saturating_mul(1000));
        let status = notification
            .turn
            .status
            .clone()
            .unwrap_or_else(|| "completed".to_string());
        self.set_status(ThreadStatus::Idle, seq);
        {
            let turn = self.ensure_turn(&id);
            turn.completed_ms = completed.or(turn.completed_ms);
            turn.status = status.clone();
            turn.error = turn_error_value(notification.turn.error.as_ref());
            turn.live = false;
        }
        if self.live_turn.as_deref() == Some(&id) {
            self.live_turn = None;
        }
        for item in notification.turn.items {
            self.item_completed(ItemCompleted {
                thread_id: notification.thread_id.clone(),
                turn_id: id.clone(),
                item,
                completed_at_ms: completed,
            });
        }
    }

    fn turn_error(&mut self, notification: ErrorNotification, seq: u64) {
        // A retrying error leaves the turn live (the server schedules another
        // attempt). Its text must NOT become the turn's failure while retries
        // continue — ADR-0090's credential error is exactly this shape — so
        // only a terminal error is recorded. A terminal one is the turn's
        // ending even when no `turn/completed` follows: settle it here so the
        // card can take its error text instead of hanging on a run that has
        // already failed.
        //
        // Checked before the turn is resolved: a retry settles nothing, and
        // that is equally true of the thread-scoped shape below.
        if notification.will_retry {
            return;
        }
        // A terminal error the server did not scope to a turn belongs to the
        // turn this projection has live — that is the run it abandoned, and
        // settling it is what stops the card hanging on it. With no live turn
        // there is no run to end: a thread-level error settles no turn, and a
        // phantom one must never be invented for it.
        let turn_id = match notification.turn_id {
            Some(turn_id) => turn_id,
            None => match self.live_turn.clone() {
                Some(turn_id) => turn_id,
                None => return,
            },
        };
        let message = notification.error.message;
        if !message.is_empty() {
            self.ensure_turn(&turn_id).error = Some(message);
        }
        {
            let turn = self.ensure_turn(&turn_id);
            turn.live = false;
            turn.status = "failed".to_string();
        }
        if self.live_turn.as_deref() == Some(turn_id.as_str()) {
            self.live_turn = None;
            self.set_status(ThreadStatus::Idle, seq);
        } else if self.live_turn.is_none() {
            // The error names a turn this projection never saw start: the
            // thread is still idle, unless another turn is live (then its own
            // status stands).
            self.set_status(ThreadStatus::Idle, seq);
        }
    }

    fn turn_diff(&mut self, notification: TurnDiffUpdated) {
        let diff = parse_unified_diff(&notification.diff);
        self.diffs.insert(notification.turn_id, diff);
    }

    fn turn_plan(&mut self, notification: TurnPlanUpdated) {
        self.plans.insert(notification.turn_id.clone(), notification);
    }

    fn token_usage(&mut self, notification: TokenUsageUpdated) {
        let usage = notification.token_usage;
        self.context_window = usage.model_context_window.or(self.context_window);
        let last = usage.last.neutral();
        let fallback = usage.total.neutral();
        let usage = if last == TokenUsage::default() {
            fallback
        } else {
            last
        };
        self.usage.insert(notification.turn_id, usage);
    }

    fn item_started(&mut self, notification: ItemStarted) {
        let Some(id) = notification.item_id() else {
            // The server did not id this item. Never invent one: the item is
            // not part of the neutral transcript.
            return;
        };
        let id = id.to_string();
        let kind = ItemKind::from_wire(&notification.item);
        let started = notification.started_at_ms;
        if let Some(index) = self.index.get(&id) {
            let index = *index;
            // A completed item is never downgraded by a late start.
            if self.items[index].completed {
                return;
            }
            if self.items[index].started_seen {
                // A replay of the sequence starts here again: rebuild from the
                // start payload so the deltas that follow re-apply without
                // doubling the first pass's text.
                let turn_id = self.items[index].turn_id.clone();
                self.items[index] = Item {
                    id,
                    turn_id,
                    kind,
                    started_at_ms: started,
                    completed_at_ms: None,
                    completed: false,
                    started_seen: true,
                    pending: None,
                    client_id: item_client_id(&notification.item),
                    manual_compaction: false,
                };
            } else {
                // Deltas created this item before its start. The start is
                // replay metadata now: fill fields the deltas did not (command,
                // cwd, status), but never overwrite accumulated text or output,
                // even when the start payload carries a non-empty value.
                self.items[index].kind.merge_start(&notification.item);
                self.items[index].started_at_ms = started.or(self.items[index].started_at_ms);
                self.items[index].started_seen = true;
            }
            self.consume_manual_compaction(index);
            return;
        }
        let index = self.items.len();
        self.items.push(Item {
            id: id.clone(),
            turn_id: notification.turn_id,
            kind,
            started_at_ms: started,
            completed_at_ms: None,
            completed: false,
            started_seen: true,
            pending: None,
            client_id: item_client_id(&notification.item),
            manual_compaction: false,
        });
        self.index.insert(id, index);
        self.consume_manual_compaction(index);
    }

    /// Mark a compaction item as the `/compact` this adapter asked for, and
    /// consume the request: the protocol's item names no reason, so the request
    /// is the only evidence (ADR-0092).
    fn consume_manual_compaction(&mut self, index: usize) {
        if self.manual_compaction && matches!(self.items[index].kind, ItemKind::Compaction) {
            self.items[index].manual_compaction = true;
            self.manual_compaction = false;
        }
    }

    /// Record that cola requested a manual compaction for this thread.
    pub(crate) fn mark_manual_compaction(&mut self) {
        self.manual_compaction = true;
    }

    /// Forget a manual-compaction request that never reached the server.
    pub(crate) fn clear_manual_compaction(&mut self) {
        self.manual_compaction = false;
    }

    /// Whether a `/compact` request is still waiting for its item (test-only:
    /// proves an ambiguous failure keeps the marker).
    #[cfg(test)]
    pub(crate) fn manual_compaction_pending(&self) -> bool {
        self.manual_compaction
    }

    fn item_completed(&mut self, notification: ItemCompleted) {
        let Some(id) = notification.item_id() else {
            return;
        };
        let id = id.to_string();
        let completed = notification.completed_at_ms;
        if let Some(index) = self.index.get(&id) {
            let index = *index;
            self.items[index].complete_with(&notification.item, completed);
            if let Some(client_id) = item_client_id(&notification.item) {
                self.items[index].client_id = Some(client_id);
            }
            self.consume_manual_compaction(index);
            return;
        }
        let index = self.items.len();
        let turn_started = self
            .turns
            .get(&notification.turn_id)
            .and_then(|turn| turn.started_ms);
        self.items.push(Item {
            id: id.clone(),
            turn_id: notification.turn_id,
            kind: ItemKind::from_completed(&notification.item),
            started_at_ms: turn_started,
            completed_at_ms: completed,
            completed: true,
            started_seen: true,
            pending: None,
            client_id: item_client_id(&notification.item),
            manual_compaction: false,
        });
        self.index.insert(id, index);
        self.consume_manual_compaction(index);
    }

    fn agent_delta(&mut self, delta: Delta) {
        let index = self.item_index(
            &delta.item_id,
            &delta.turn_id,
            ItemKind::AgentMessage { text: String::new() },
        );
        self.items[index].push_agent_delta(&delta.delta);
    }

    fn reasoning_summary_delta(&mut self, delta: Delta) {
        let index = self.item_index(&delta.item_id, &delta.turn_id, ItemKind::reasoning());
        self.items[index].push_reasoning_summary_delta(&delta.delta);
    }

    fn reasoning_text_delta(&mut self, delta: Delta) {
        let index = self.item_index(&delta.item_id, &delta.turn_id, ItemKind::reasoning());
        self.items[index].push_reasoning_text_delta(&delta.delta);
    }

    fn command_output_delta(&mut self, delta: Delta) {
        let index = self.item_index(&delta.item_id, &delta.turn_id, ItemKind::command());
        self.items[index].push_command_output_delta(&delta.delta);
    }

    fn file_change_output_delta(&mut self, delta: Delta) {
        let index = self.item_index(&delta.item_id, &delta.turn_id, ItemKind::file_change());
        self.items[index].push_file_output_delta(&delta.delta);
    }

    fn file_change_updated(&mut self, notification: PatchUpdated) {
        let index = self.item_index(
            &notification.item_id,
            &notification.turn_id,
            ItemKind::file_change(),
        );
        if let ItemKind::FileChange { changes, .. } = &mut self.items[index].kind {
            *changes = decode_changes(&Value::Array(notification.changes));
        }
    }

    fn mcp_progress(&mut self, delta: Delta) {
        let index = self.item_index(&delta.item_id, &delta.turn_id, ItemKind::mcp());
        self.items[index].push_mcp_output_delta(&delta.delta);
    }

    fn plan_delta(&mut self, delta: Delta) {
        let index = self.item_index(
            &delta.item_id,
            &delta.turn_id,
            ItemKind::Plan { text: String::new() },
        );
        self.items[index].push_plan_delta(&delta.delta);
    }
}

/// Delta text a page snapshot already contains beyond what the client had
/// applied before the resync. Each field is consumed in order by the queued
/// delta events, so an event the page already reflects is not applied twice.
#[derive(Debug, Clone, Default)]
struct PendingDeltas {
    agent: String,
    reasoning_summary: String,
    reasoning_text: String,
    command_output: String,
    file_output: String,
    mcp_output: String,
    plan: String,
}

impl PendingDeltas {
    fn is_empty(&self) -> bool {
        self.agent.is_empty()
            && self.reasoning_summary.is_empty()
            && self.reasoning_text.is_empty()
            && self.command_output.is_empty()
            && self.file_output.is_empty()
            && self.mcp_output.is_empty()
            && self.plan.is_empty()
    }

    fn agent_slot(&mut self) -> &mut String {
        &mut self.agent
    }
    fn reasoning_summary_slot(&mut self) -> &mut String {
        &mut self.reasoning_summary
    }
    fn reasoning_text_slot(&mut self) -> &mut String {
        &mut self.reasoning_text
    }
    fn command_output_slot(&mut self) -> &mut String {
        &mut self.command_output
    }
    fn file_output_slot(&mut self) -> &mut String {
        &mut self.file_output
    }
    fn mcp_output_slot(&mut self) -> &mut String {
        &mut self.mcp_output
    }
    fn plan_slot(&mut self) -> &mut String {
        &mut self.plan
    }
}

/// The id cola submitted for an item, when the server echoed it
/// (`userMessage.clientId`). Any other item type carries none.
fn item_client_id(item: &Value) -> Option<String> {
    item.get("clientId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// One projected item: the server's identity, its turn, and the typed payload.
#[derive(Debug, Clone)]
struct Item {
    id: String,
    turn_id: String,
    kind: ItemKind,
    started_at_ms: Option<i64>,
    completed_at_ms: Option<i64>,
    /// Whether `item/completed` has been folded in. The event is authoritative
    /// even when its optional timestamp is missing, so tool state reads this
    /// rather than inferring completion from the clock.
    completed: bool,
    /// Whether `item/started` has already been seen for this item. A delta can
    /// create the entry first (the server emits the start before its deltas,
    /// but a resumed stream is not guaranteed to replay that start), so the
    /// first start must merge into the accumulated deltas; a *replayed* start
    /// resets the item so replaying the same sequence cannot double its text.
    started_seen: bool,
    /// Content the page snapshot already contains beyond what the client had
    /// applied before the resync. Queued delta events that match this suffix
    /// are consumed without appending, so an event the page already reflects
    /// is applied exactly once.
    pending: Option<Box<PendingDeltas>>,
    /// The id cola submitted for this item, when the server echoes it back
    /// (`userMessage.clientId`). It is the only link from cola's chosen id to
    /// the id the server assigned, so the Turn's anchor lookup can answer for
    /// the id cola submitted (ADR-0026, ADR-0092).
    client_id: Option<String>,
    /// Whether this compaction was the one cola requested with `/compact`
    /// (the protocol carries no reason on the item).
    manual_compaction: bool,
}

impl Item {
    /// Record the page's content beyond what the previous projection had
    /// applied. A delta whose text matches the start of one of these suffixes
    /// is already in the page and must be consumed instead of appended.
    fn set_pending_from(&mut self, old: Option<&Item>) {
        let old_agent = old.map_or("", old_agent_text);
        let old_summary = old.map_or("", old_reasoning_summary);
        let old_reasoning = old.map_or("", old_reasoning_text);
        let old_command = old.map_or("", old_command_output);
        let old_file = old.map_or("", old_file_output);
        let old_mcp = old.map_or("", old_mcp_output);
        let old_plan = old.map_or("", old_plan_text);
        let mut pending = PendingDeltas::default();
        match &mut self.kind {
            ItemKind::AgentMessage { text } => {
                pending.agent = text_suffix(text, old_agent);
            }
            ItemKind::Reasoning { summary, text } => {
                pending.reasoning_summary = text_suffix(summary, old_summary);
                pending.reasoning_text = text_suffix(text, old_reasoning);
            }
            ItemKind::Command { output, .. } => {
                pending.command_output = text_suffix(output, old_command);
            }
            ItemKind::FileChange { output, .. } => {
                pending.file_output = text_suffix(output, old_file);
            }
            ItemKind::Mcp { output, .. } => {
                pending.mcp_output = text_suffix(output, old_mcp);
            }
            ItemKind::Plan { text } => {
                pending.plan = text_suffix(text, old_plan);
            }
            _ => {}
        }
        if !pending.is_empty() {
            self.pending = Some(Box::new(pending));
        }
    }

    /// Consume `delta` from one pending suffix, returning whether the page
    /// already contained it. A mismatch means the queued delta is new content;
    /// the page suffix it did not match is dropped (it is already in the text).
    fn consume_pending(&mut self, field: fn(&mut PendingDeltas) -> &mut String, delta: &str) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        let slot = field(pending);
        if slot.is_empty() {
            return false;
        }
        let matched = slot.starts_with(delta);
        if matched {
            slot.drain(..delta.len());
        } else {
            slot.clear();
        }
        let empty = pending.is_empty();
        if empty {
            self.pending = None;
        }
        matched
    }

    fn push_agent_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::agent_slot, delta) {
            return;
        }
        if let ItemKind::AgentMessage { text } = &mut self.kind {
            text.push_str(delta);
        }
    }

    fn push_reasoning_summary_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::reasoning_summary_slot, delta) {
            return;
        }
        if let ItemKind::Reasoning { summary, .. } = &mut self.kind {
            summary.push_str(delta);
        }
    }

    fn push_reasoning_text_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::reasoning_text_slot, delta) {
            return;
        }
        if let ItemKind::Reasoning { text, .. } = &mut self.kind {
            text.push_str(delta);
        }
    }

    fn push_command_output_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::command_output_slot, delta) {
            return;
        }
        if let ItemKind::Command { output, .. } = &mut self.kind {
            output.push_str(delta);
        }
    }

    fn push_file_output_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::file_output_slot, delta) {
            return;
        }
        if let ItemKind::FileChange { output, .. } = &mut self.kind {
            output.push_str(delta);
        }
    }

    fn push_mcp_output_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::mcp_output_slot, delta) {
            return;
        }
        if let ItemKind::Mcp { output, .. } = &mut self.kind {
            output.push_str(delta);
        }
    }

    fn push_plan_delta(&mut self, delta: &str) {
        if self.consume_pending(PendingDeltas::plan_slot, delta) {
            return;
        }
        if let ItemKind::Plan { text } = &mut self.kind {
            text.push_str(delta);
        }
    }

    fn is_assistant(&self) -> bool {
        // The neutral role's predicate: a user message and a compaction are
        // the two non-assistant items (a compaction is a session fact).
        !matches!(self.kind, ItemKind::UserMessage { .. } | ItemKind::Compaction)
    }

    /// The tool state of an item whose wire type carries no status field
    /// (`webSearch`, `image`, `contextCompaction`): live until its
    /// `item/completed` arrives, completed only then.
    fn tool_completion_status(&self) -> ToolStatus {
        if self.completed {
            ToolStatus::Completed
        } else {
            ToolStatus::Running
        }
    }

    /// One tool Part with the adapter's neutral semantics attached. Every tool
    /// arm goes through here, so the kind, the derived locations and the detail
    /// are written once rather than repeated per item kind (ADR-0105).
    fn tool_part(
        &self,
        name: String,
        status: ToolStatus,
        input: Option<Value>,
        metadata: Option<Value>,
        output: ToolOutput,
    ) -> Part {
        let (kind, detail) = self.kind.semantics();
        let locations = detail.locations();
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name,
                call_id: self.id.clone(),
            },
            kind,
            title: None,
            locations,
            status,
            started_at: self.started_at_ms,
            input,
            metadata,
            output,
            detail,
        })
    }

    /// The neutral role and parts of this item. One item becomes one message:
    /// Codex items are already atomic (a command, a message, a reasoning
    /// block), so no part assembly beyond the item's own content is needed.
    fn parts(&self, labels: &HashMap<&str, &str>) -> (MessageRole, Vec<Part>) {
        match &self.kind {
            ItemKind::UserMessage { parts } => (MessageRole::User, parts.clone()),
            ItemKind::AgentMessage { text } => (
                MessageRole::Assistant,
                vec![Part::Text(TextPart {
                    text: text.clone(),
                    started_at: self.started_at_ms,
                })],
            ),
            ItemKind::Reasoning { summary, text } => {
                let Some(text) = combine_reasoning(summary, text) else {
                    return (MessageRole::Assistant, Vec::new());
                };
                (
                    MessageRole::Assistant,
                    vec![Part::Reasoning(ReasoningPart {
                        text,
                        started_at: self.started_at_ms,
                    })],
                )
            }
            ItemKind::Command {
                command,
                cwd,
                status,
                output,
                exit_code,
            } => {
                let status = command_status(status, *exit_code);
                let output = tool_output(output, status.is_failure());
                (
                    MessageRole::Assistant,
                    vec![self.tool_part(
                        codex_tool_id("command_execution"),
                        status.clone(),
                        Some(json!({ "command": command, "cwd": cwd })),
                        Some(json!({
                            "exitCode": exit_code,
                            "cwd": cwd,
                            "status": status_label(&status),
                        })),
                        output,
                    )],
                )
            }
            ItemKind::FileChange {
                changes,
                status,
                output,
            } => {
                let status = patch_status(status);
                let diff = if output.is_empty() {
                    changes
                        .iter()
                        .map(|change| change.diff.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    output.clone()
                };
                (
                    MessageRole::Assistant,
                    vec![self.tool_part(
                        codex_tool_id("file_change"),
                        status.clone(),
                        Some(json!({
                            "changes": changes
                                .iter()
                                .map(|change| json!({
                                    "path": change.path,
                                    "kind": change.kind,
                                }))
                                .collect::<Vec<_>>(),
                        })),
                        Some(json!({
                            "changes": changes
                                .iter()
                                .map(|change| json!({
                                    "path": change.path,
                                    "kind": change.kind,
                                    "diff": change.diff,
                                }))
                                .collect::<Vec<_>>(),
                        })),
                        tool_output(&diff, status.is_failure()),
                    )],
                )
            }
            ItemKind::Mcp {
                server,
                tool,
                status,
                arguments,
                result,
                error,
                output,
            } => {
                let status = mcp_status(status);
                let text = mcp_text(result).or_else(|| {
                    if output.is_empty() {
                        None
                    } else {
                        Some(output.clone())
                    }
                });
                (
                    MessageRole::Assistant,
                    vec![
                        self.tool_part(
                            format!("{server}/{tool}"),
                            status.clone(),
                            Some(arguments.clone()),
                            Some(json!({ "server": server, "tool": tool })),
                            ToolOutput {
                                raw: result.clone(),
                                blocks: text
                                    .map(|text| vec![ContentBlock::Text(text)])
                                    .unwrap_or_default(),
                                error: error
                                    .as_ref()
                                    .and_then(|error| error.get("message"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            },
                        ),
                    ],
                )
            }
            ItemKind::WebSearch {
                query,
                action,
                results,
            } => (
                MessageRole::Assistant,
                vec![self.tool_part(
                    codex_tool_id("web_search"),
                    self.tool_completion_status(),
                    Some(json!({ "query": query, "action": action })),
                    Some(json!({ "results": results })),
                    ToolOutput {
                        raw: results.clone(),
                        blocks: Vec::new(),
                        error: None,
                    },
                )],
            ),
            ItemKind::Image { path, .. } => (
                MessageRole::Assistant,
                vec![self.tool_part(
                    codex_tool_id("image"),
                    self.tool_completion_status(),
                    Some(json!({ "path": path })),
                    Some(json!({ "path": path })),
                    ToolOutput::default(),
                )],
            ),
            // One collab call becomes one card's Tool Panel: the adapter writes
            // the whole shape its renderer is gated on (ADR-0042's amendment),
            // including the state rows in a deterministic order so an
            // unchanged call compares equal on the next poll.
            ItemKind::Collab {
                tool,
                status,
                sender,
                receivers,
                prompt,
                model,
                reasoning_effort,
                agents,
            } => (
                MessageRole::Assistant,
                vec![self.tool_part(
                    codex_tool_id("collab_agent"),
                    collab_status(tool, status, receivers, agents),
                    Some(json!({
                        "tool": tool,
                        "status": status,
                        "senderThreadId": sender,
                        "receiverThreadIds": receivers,
                        "prompt": prompt,
                        "model": model,
                        "reasoningEffort": reasoning_effort,
                        "agents": agents
                            .iter()
                            .map(|agent| json!({
                                "threadId": agent.thread_id,
                                "label": labels.get(agent.thread_id.as_str()),
                                "status": agent.status,
                                "message": agent.message,
                            }))
                            .collect::<Vec<_>>(),
                    })),
                    None,
                    ToolOutput::default(),
                )],
            ),
            // A child agent's activity is one line on the parent's card. It
            // carries no status field: like `webSearch`/`image`, it is live
            // until its `item/completed` arrives.
            ItemKind::SubAgentActivity {
                kind,
                agent_thread_id,
                agent_path,
                model,
                reasoning_effort,
            } => (
                MessageRole::Assistant,
                vec![self.tool_part(
                    codex_tool_id("sub_agent_activity"),
                    activity_status(kind),
                    Some(json!({
                        "kind": kind,
                        "agentThreadId": agent_thread_id,
                        "agentPath": agent_path,
                        "model": model,
                        "reasoningEffort": reasoning_effort,
                    })),
                    None,
                    ToolOutput::default(),
                )],
            ),
            ItemKind::Plan { text } => (
                MessageRole::Assistant,
                vec![Part::Text(TextPart {
                    text: text.clone(),
                    started_at: self.started_at_ms,
                })],
            ),
            ItemKind::Compaction => (
                // A compaction is a Session-scoped fact, not an assistant
                // answer (ADR-0082): the neutral role says so, so it neither
                // answers a Turn nor takes its newest-assistant error/step
                // finish. The card's compaction walk reads the part itself.
                MessageRole::Other("compaction".into()),
                vec![Part::Compaction(Compaction {
                    status: if self.completed {
                        CompactionStatus::Completed
                    } else {
                        CompactionStatus::Running
                    },
                    reason: if self.manual_compaction {
                        CompactionReason::Manual
                    } else {
                        CompactionReason::Auto
                    },
                    summary: String::new(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
            ItemKind::Other { kind, raw } => (
                MessageRole::Assistant,
                vec![Part::Other(OtherPart {
                    kind: kind.clone(),
                    raw: raw.clone(),
                })],
            ),
        }
    }

    /// Apply an `item/completed` payload over the accumulated item. The final
    /// payload is authoritative; a delta-filled field it does not carry is
    /// preserved rather than dropped.
    fn complete_with(&mut self, item: &Value, completed_at_ms: Option<i64>) {
        self.completed_at_ms = completed_at_ms.or(self.completed_at_ms);
        self.completed = true;
        self.started_seen = true;
        self.pending = None;
        self.kind.apply_completed(item);
    }
}

impl ItemKind {
    /// Apply an item payload over the accumulated kind. The completed payload
    /// is authoritative, but a field it does not carry is preserved rather
    /// than dropped; `item/started` uses the same rule to merge over deltas
    /// that arrived before the start.
    fn merge_start(&mut self, item: &Value) {
        match self {
            ItemKind::AgentMessage { .. }
            | ItemKind::Reasoning { .. }
            | ItemKind::Plan { .. }
            | ItemKind::Compaction
            | ItemKind::Other { .. }
            | ItemKind::UserMessage { .. } => {}
            ItemKind::Command {
                command,
                cwd,
                status,
                exit_code,
                ..
            } => {
                if let Some(value) = item.get("command").and_then(Value::as_str) {
                    *command = value.to_string();
                }
                if let Some(value) = item.get("cwd").and_then(Value::as_str) {
                    *cwd = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("exitCode").and_then(Value::as_i64) {
                    *exit_code = Some(value);
                }
            }
            ItemKind::FileChange { status, .. } => {
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
            }
            ItemKind::Mcp {
                server,
                tool,
                status,
                arguments,
                ..
            } => {
                if let Some(value) = item.get("server").and_then(Value::as_str) {
                    *server = value.to_string();
                }
                if let Some(value) = item.get("tool").and_then(Value::as_str) {
                    *tool = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("arguments") {
                    *arguments = value.clone();
                }
            }
            ItemKind::WebSearch { query, action, .. } => {
                if let Some(value) = item.get("query").and_then(Value::as_str) {
                    *query = value.to_string();
                }
                if let Some(value) = item.get("action") {
                    *action = Some(value.clone());
                }
            }
            ItemKind::Image { path, .. } => {
                if path.is_none()
                    && let Some(value) = item
                        .get("path")
                        .or_else(|| item.get("savedPath"))
                        .and_then(Value::as_str)
                {
                    *path = Some(value.to_string());
                }
            }
            // A collaboration item has no streaming delta, so a start merged
            // over accumulated state only fills what is missing: a field the
            // payload does not carry keeps what the item already had.
            ItemKind::Collab {
                tool,
                status,
                sender,
                receivers,
                prompt,
                model,
                reasoning_effort,
                agents,
            } => {
                if let Some(value) = item.get("tool").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *tool = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("senderThreadId").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *sender = value.to_string();
                }
                let started = string_list(item.get("receiverThreadIds"));
                if !started.is_empty() {
                    *receivers = started;
                }
                fill_optional(prompt, item.get("prompt"));
                fill_optional(model, item.get("model"));
                fill_optional(reasoning_effort, item.get("reasoningEffort"));
                let states = collab_agents(item);
                if !states.is_empty() {
                    *agents = states;
                }
            }
            ItemKind::SubAgentActivity {
                kind,
                agent_thread_id,
                agent_path,
                model,
                reasoning_effort,
            } => {
                if let Some(value) = item.get("kind").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *kind = value.to_string();
                }
                if let Some(value) = item.get("agentThreadId").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *agent_thread_id = value.to_string();
                }
                if let Some(value) = item.get("agentPath").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *agent_path = value.to_string();
                }
                fill_optional(model, item.get("model"));
                fill_optional(reasoning_effort, item.get("reasoningEffort"));
            }
        }
    }

    fn apply_completed(&mut self, item: &Value) {
        match self {
            ItemKind::AgentMessage { text } => {
                if let Some(final_text) = item.get("text").and_then(Value::as_str)
                    && !final_text.is_empty()
                {
                    *text = final_text.to_string();
                }
            }
            ItemKind::Reasoning { summary, text } => {
                let final_summary = string_array(item.get("summary"));
                let final_text = string_array(item.get("content"));
                if !final_summary.is_empty() {
                    *summary = final_summary;
                }
                if !final_text.is_empty() {
                    *text = final_text;
                }
            }
            ItemKind::Command {
                command,
                cwd,
                status,
                output,
                exit_code,
            } => {
                if let Some(value) = item.get("command").and_then(Value::as_str) {
                    *command = value.to_string();
                }
                if let Some(value) = item.get("cwd").and_then(Value::as_str) {
                    *cwd = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("aggregatedOutput").and_then(Value::as_str) {
                    *output = value.to_string();
                }
                if let Some(value) = item.get("exitCode").and_then(Value::as_i64) {
                    *exit_code = Some(value);
                }
            }
            ItemKind::FileChange {
                changes,
                status,
                output,
            } => {
                if let Some(value) = item.get("changes") {
                    *changes = decode_changes(value);
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("aggregatedOutput").and_then(Value::as_str) {
                    *output = value.to_string();
                }
            }
            ItemKind::Mcp {
                server,
                tool,
                status,
                arguments,
                result,
                error,
                ..
            } => {
                if let Some(value) = item.get("server").and_then(Value::as_str) {
                    *server = value.to_string();
                }
                if let Some(value) = item.get("tool").and_then(Value::as_str) {
                    *tool = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("arguments") {
                    *arguments = value.clone();
                }
                if let Some(value) = item.get("result") {
                    *result = Some(value.clone());
                }
                if let Some(value) = item.get("error") {
                    *error = Some(value.clone());
                }
            }
            ItemKind::WebSearch {
                query,
                action,
                results,
            } => {
                if let Some(value) = item.get("query").and_then(Value::as_str) {
                    *query = value.to_string();
                }
                if let Some(value) = item.get("action") {
                    *action = Some(value.clone());
                }
                if let Some(value) = item.get("results") {
                    *results = Some(value.clone());
                }
            }
            ItemKind::Image { path, .. } => {
                if let Some(value) = item
                    .get("path")
                    .or_else(|| item.get("savedPath"))
                    .and_then(Value::as_str)
                {
                    *path = Some(value.to_string());
                }
            }
            // The completion is authoritative where it speaks: a state map or
            // receiver list it carries replaces the start's (even when empty,
            // which is how a `spawnAgent` that created no thread reports), and
            // the optional scalars are taken only when present — the wire
            // writes them as `null` for the calls that have none.
            ItemKind::Collab {
                tool,
                status,
                sender,
                receivers,
                prompt,
                model,
                reasoning_effort,
                agents,
            } => {
                if let Some(value) = item.get("tool").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *tool = value.to_string();
                }
                if let Some(value) = item.get("status").and_then(Value::as_str) {
                    *status = Some(value.to_string());
                }
                if let Some(value) = item.get("senderThreadId").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *sender = value.to_string();
                }
                if item.get("receiverThreadIds").is_some() {
                    *receivers = string_list(item.get("receiverThreadIds"));
                }
                take_optional(prompt, item.get("prompt"));
                take_optional(model, item.get("model"));
                take_optional(reasoning_effort, item.get("reasoningEffort"));
                if item.get("agentsStates").is_some() || item.get("receiverThreadIds").is_some() {
                    *agents = collab_agents(item);
                }
            }
            ItemKind::SubAgentActivity {
                kind,
                agent_thread_id,
                agent_path,
                model,
                reasoning_effort,
            } => {
                if let Some(value) = item.get("kind").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *kind = value.to_string();
                }
                if let Some(value) = item.get("agentThreadId").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *agent_thread_id = value.to_string();
                }
                if let Some(value) = item.get("agentPath").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *agent_path = value.to_string();
                }
                take_optional(model, item.get("model"));
                take_optional(reasoning_effort, item.get("reasoningEffort"));
            }
            ItemKind::Plan { text } => {
                if let Some(value) = item.get("text").and_then(Value::as_str)
                    && !value.is_empty()
                {
                    *text = value.to_string();
                }
            }
            ItemKind::Compaction => {}
            ItemKind::Other { raw, .. } => *raw = item.clone(),
            // A completed user message replaces its parts; the wire carries
            // the full content both times.
            ItemKind::UserMessage { parts } => *parts = user_parts(item),
        }
    }
}

/// The typed payload of one item. Only the item kinds the ticket names are
/// modelled; anything else with a server id is preserved raw.
#[derive(Debug, Clone)]
enum ItemKind {
    UserMessage {
        parts: Vec<Part>,
    },
    AgentMessage {
        text: String,
    },
    Reasoning {
        summary: String,
        text: String,
    },
    Command {
        command: String,
        cwd: String,
        status: Option<String>,
        output: String,
        exit_code: Option<i64>,
    },
    FileChange {
        changes: Vec<FileUpdate>,
        status: Option<String>,
        output: String,
    },
    Mcp {
        server: String,
        tool: String,
        status: Option<String>,
        arguments: Value,
        result: Option<Value>,
        error: Option<Value>,
        output: String,
    },
    WebSearch {
        query: String,
        action: Option<Value>,
        results: Option<Value>,
    },
    /// `imageView` and `imageGeneration` both project into one `codex/image`
    /// item kind, so the source item type is kept here: an image view is a
    /// `Read`, an image generation is an opaque image-creating tool (spec
    /// #1057's Codex table).
    Image {
        path: Option<String>,
        generated: bool,
    },
    /// One `collabAgentToolCall` (issue #962): a V2 collaboration tool call —
    /// `spawnAgent`, `sendInput`, `wait`, `closeAgent`, … — as the parent
    /// thread records it. `tool` and `status` stay raw strings because the wire
    /// enum is upstream's to extend: an unknown value must still render a card
    /// instead of becoming `Other`.
    Collab {
        tool: String,
        status: Option<String>,
        sender: String,
        /// The wire's own receiver list, in order.
        receivers: Vec<String>,
        prompt: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        /// Every known target's last reported state, in row order: the
        /// receivers first, then any state the list did not name.
        agents: Vec<AgentState>,
    },
    /// One `subAgentActivity`: a child agent's lifecycle event (`started`,
    /// `interacted`, `interrupted`, `completed`) surfaced on the parent thread.
    SubAgentActivity {
        kind: String,
        agent_thread_id: String,
        agent_path: String,
        model: Option<String>,
        reasoning_effort: Option<String>,
    },
    Plan {
        text: String,
    },
    Compaction,
    Other {
        kind: String,
        raw: Value,
    },
}

/// One target agent's last reported state inside a [`ItemKind::Collab`] call
/// (`agentsStates` on the wire). The status stays raw for the same reason the
/// call's does: the card maps the known values and shows an unknown one as
/// itself rather than dropping the row.
#[derive(Debug, Clone)]
struct AgentState {
    thread_id: String,
    status: String,
    message: Option<String>,
}

impl ItemKind {
    fn from_wire(item: &Value) -> Self {
        match item.get("type").and_then(Value::as_str) {
            Some("userMessage") => Self::UserMessage {
                parts: user_parts(item),
            },
            Some("agentMessage") => Self::AgentMessage {
                text: item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            Some("reasoning") => Self::Reasoning {
                summary: string_array(item.get("summary")),
                text: string_array(item.get("content")),
            },
            Some("commandExecution") => Self::Command {
                command: item
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                cwd: item
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                status: item.get("status").and_then(Value::as_str).map(str::to_string),
                output: item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                exit_code: item.get("exitCode").and_then(Value::as_i64),
            },
            Some("fileChange") => Self::FileChange {
                changes: item.get("changes").map(decode_changes).unwrap_or_default(),
                status: item.get("status").and_then(Value::as_str).map(str::to_string),
                output: item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            Some("mcpToolCall") => Self::Mcp {
                server: item
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                tool: item
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                status: item.get("status").and_then(Value::as_str).map(str::to_string),
                arguments: item.get("arguments").cloned().unwrap_or(Value::Null),
                result: item.get("result").cloned(),
                error: item.get("error").cloned(),
                output: String::new(),
            },
            Some("webSearch") => Self::WebSearch {
                query: item
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                action: item.get("action").cloned(),
                results: item.get("results").cloned(),
            },
            Some("imageView") => Self::Image {
                path: item.get("path").and_then(Value::as_str).map(str::to_string),
                generated: false,
            },
            Some("imageGeneration") => Self::Image {
                path: item.get("savedPath").and_then(Value::as_str).map(str::to_string),
                generated: true,
            },
            Some("collabAgentToolCall") => Self::Collab {
                tool: item
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                status: item.get("status").and_then(Value::as_str).map(str::to_string),
                sender: item
                    .get("senderThreadId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                receivers: string_list(item.get("receiverThreadIds")),
                prompt: optional_string(item.get("prompt")),
                model: optional_string(item.get("model")),
                reasoning_effort: optional_string(item.get("reasoningEffort")),
                agents: collab_agents(item),
            },
            Some("subAgentActivity") => Self::SubAgentActivity {
                kind: item
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                agent_thread_id: item
                    .get("agentThreadId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                agent_path: item
                    .get("agentPath")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                model: optional_string(item.get("model")),
                reasoning_effort: optional_string(item.get("reasoningEffort")),
            },
            Some("plan") => Self::Plan {
                text: item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            Some("contextCompaction") => Self::Compaction,
            Some(kind) => Self::Other {
                kind: kind.to_string(),
                raw: item.clone(),
            },
            None => Self::Other {
                kind: String::new(),
                raw: item.clone(),
            },
        }
    }

    /// The neutral kind and shared detail this item declares (ADR-0105, spec
    /// #1057's Codex table). Only the tool item kinds reach this method; the
    /// message-shaped arms return the opaque fallback because they never
    /// become a [`ToolCall`].
    ///
    /// `imageView` and `imageGeneration` share the `codex/image` item kind, so
    /// the source type kept on [`ItemKind::Image`] decides here: a view reads a
    /// file, a generation creates one and stays opaque.
    fn semantics(&self) -> (ToolKind, ToolDetail) {
        match self {
            Self::Command {
                command,
                cwd,
                exit_code,
                ..
            } => (
                ToolKind::Execute,
                ToolDetail::Command {
                    command: display_string(command).unwrap_or_default().to_string(),
                    cwd: display_string(cwd).map(str::to_string),
                    // A `commandExecution` item carries no one-line description.
                    description: None,
                    exit: *exit_code,
                    // A `commandExecution` item records no timeout flag.
                    timeout: false,
                },
            ),
            Self::FileChange { changes, .. } => (
                ToolKind::Edit,
                ToolDetail::FileEdits(merge_file_edits(changes.iter().map(file_edit))),
            ),
            // An MCP tool is third-party: its payload is never sniffed.
            Self::Mcp { .. } => (ToolKind::Other, ToolDetail::Opaque),
            Self::WebSearch { query, results, .. } => (
                ToolKind::Search,
                ToolDetail::Search {
                    query: display_string(query).map(str::to_string),
                    // The recorded result rows are the match count the call
                    // actually reports (a null/absent list reports none).
                    matches: results
                        .as_ref()
                        .and_then(Value::as_array)
                        .map(|rows| rows.len() as u64),
                    scope: SearchScope::Web,
                },
            ),
            Self::Image {
                path,
                generated: false,
            } => (
                ToolKind::Read,
                ToolDetail::Read {
                    path: path.clone().filter(|path| !path.is_empty()),
                    preview: None,
                    directory: false,
                    // Codex's `imageView`: the image-view presentation, under
                    // the neutral detail, not the vendor id.
                    image: true,
                },
            ),
            Self::Image { generated: true, .. } => (ToolKind::Other, ToolDetail::Opaque),
            Self::Collab {
                tool,
                receivers,
                agents,
                ..
            } => (
                ToolKind::Other,
                ToolDetail::Delegation {
                    runs: collab_runs(receivers, agents),
                    effect: collab_effect(tool),
                },
            ),
            // A child's lifecycle observation is a report on its run.
            Self::SubAgentActivity { agent_thread_id, .. } => (
                ToolKind::Other,
                ToolDetail::Delegation {
                    runs: if agent_thread_id.is_empty() {
                        Vec::new()
                    } else {
                        vec![AgentRunRef {
                            run_id: agent_thread_id.clone(),
                            status: None,
                        }]
                    },
                    effect: DelegationEffect::Report,
                },
            ),
            // Not a tool call: the message, reasoning, plan and compaction
            // arms reach no ToolCall.
            Self::UserMessage { .. }
            | Self::AgentMessage { .. }
            | Self::Reasoning { .. }
            | Self::Plan { .. }
            | Self::Compaction
            | Self::Other { .. } => (ToolKind::Other, ToolDetail::Opaque),
        }
    }

    fn from_completed(item: &Value) -> Self {
        Self::from_wire(item)
    }

    fn reasoning() -> Self {
        Self::Reasoning {
            summary: String::new(),
            text: String::new(),
        }
    }

    fn command() -> Self {
        Self::Command {
            command: String::new(),
            cwd: String::new(),
            status: None,
            output: String::new(),
            exit_code: None,
        }
    }

    fn file_change() -> Self {
        Self::FileChange {
            changes: Vec::new(),
            status: None,
            output: String::new(),
        }
    }

    fn mcp() -> Self {
        Self::Mcp {
            server: String::new(),
            tool: String::new(),
            status: None,
            arguments: Value::Null,
            result: None,
            error: None,
            output: String::new(),
        }
    }
}

/// One file in a `fileChange` item / `patchUpdated` event.
#[derive(Debug, Clone)]
struct FileUpdate {
    path: String,
    kind: Value,
    diff: String,
}

fn decode_changes(value: &Value) -> Vec<FileUpdate> {
    value
        .as_array()
        .map(|changes| {
            changes
                .iter()
                .filter_map(|change| {
                    let path = change.get("path")?.as_str()?.to_string();
                    let diff = change
                        .get("diff")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    Some(FileUpdate {
                        path,
                        kind: change.get("kind").cloned().unwrap_or(Value::Null),
                        diff,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn text_suffix(new: &str, old: &str) -> String {
    if !old.is_empty() && new.starts_with(old) {
        new[old.len()..].to_string()
    } else {
        new.to_string()
    }
}

fn old_agent_text(item: &Item) -> &str {
    match &item.kind {
        ItemKind::AgentMessage { text } => text,
        _ => "",
    }
}

fn old_reasoning_summary(item: &Item) -> &str {
    match &item.kind {
        ItemKind::Reasoning { summary, .. } => summary,
        _ => "",
    }
}

fn old_reasoning_text(item: &Item) -> &str {
    match &item.kind {
        ItemKind::Reasoning { text, .. } => text,
        _ => "",
    }
}

fn old_command_output(item: &Item) -> &str {
    match &item.kind {
        ItemKind::Command { output, .. } => output,
        _ => "",
    }
}

fn old_file_output(item: &Item) -> &str {
    match &item.kind {
        ItemKind::FileChange { output, .. } => output,
        _ => "",
    }
}

fn old_mcp_output(item: &Item) -> &str {
    match &item.kind {
        ItemKind::Mcp { output, .. } => output,
        _ => "",
    }
}

fn old_plan_text(item: &Item) -> &str {
    match &item.kind {
        ItemKind::Plan { text } => text,
        _ => "",
    }
}

fn string_array(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// The string entries of a JSON array, in order. A non-array or a non-string
/// entry is dropped rather than failing the item: this is display data.
fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A wire string that may be absent, null, or empty. The empty string reads as
/// absent so an optional line (a prompt, a model) never renders blank.
fn optional_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Fill an absent optional field from the payload; never clear one the item
/// already has (a merge over accumulated state keeps what it knows).
fn fill_optional(slot: &mut Option<String>, value: Option<&Value>) {
    if slot.is_none()
        && let Some(value) = optional_string(value)
    {
        *slot = Some(value);
    }
}

/// Take the payload's optional value when it carries one: a completion is
/// authoritative where it speaks, so a different value replaces the start's —
/// including an empty string, which is a value the call reported — while only a
/// `null`/absent field leaves what the item already had.
fn take_optional(slot: &mut Option<String>, value: Option<&Value>) {
    if let Some(value) = value.and_then(Value::as_str) {
        *slot = Some(value.to_string());
    }
}

/// The target-agent rows a collaboration item reports: the wire's receiver
/// order first (so the card's rows follow the call, not a hash order), then any
/// state the receiver list did not name, sorted by thread id. Deterministic on
/// every replay, so an unchanged call's Tool Panel compares equal.
fn collab_agents(item: &Value) -> Vec<AgentState> {
    let mut states: Vec<AgentState> = item
        .get("agentsStates")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(thread_id, state)| AgentState {
                    thread_id: thread_id.clone(),
                    status: state
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    message: optional_string(state.get("message")),
                })
                .collect()
        })
        .unwrap_or_default();
    states.sort_by(|left, right| left.thread_id.cmp(&right.thread_id));

    let mut rows = Vec::with_capacity(states.len());
    let mut seen: Vec<String> = Vec::new();
    for thread_id in string_list(item.get("receiverThreadIds")) {
        if seen.contains(&thread_id) {
            continue;
        }
        if let Some(index) = states.iter().position(|state| state.thread_id == thread_id) {
            rows.push(states.remove(index));
        } else {
            // A receiver the state map has not named yet (a start payload):
            // still a row, with its state unknown.
            rows.push(AgentState {
                thread_id: thread_id.clone(),
                status: String::new(),
                message: None,
            });
        }
        seen.push(thread_id);
    }
    rows.extend(states);
    rows
}

/// A wire string as a display fact: empty reads as absent.
fn display_string(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// One `fileChange` entry as the neutral file edit. The action comes from the
/// wire's `kind` union; an update that names a destination is a rename (its
/// `movePath` names the file that now exists).
fn file_edit(change: &FileUpdate) -> FileEdit {
    let (action, rename_to) = match change.kind.get("type").and_then(Value::as_str) {
        Some("add") => (FileAction::Add, None),
        Some("delete") => (FileAction::Delete, None),
        Some("update") => match change
            .kind
            .get("movePath")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
        {
            Some(destination) => (FileAction::Rename, Some(destination.to_string())),
            None => (FileAction::Update, None),
        },
        _ => (FileAction::Update, None),
    };
    FileEdit {
        path: change.path.clone(),
        action,
        rename_to,
        diff: crate::backend::file_edit_hunks(&change.diff),
    }
}

/// How one `collabAgentToolCall` relates to the run it names: only
/// `spawnAgent` launches; every other verb (including one upstream adds) is a
/// receipt on an existing run (ADR-0106).
fn collab_effect(tool: &str) -> DelegationEffect {
    match tool {
        "spawnAgent" => DelegationEffect::Launch,
        _ => DelegationEffect::Address,
    }
}

/// The runs one collaboration call names: the wire's receiver list in order,
/// then any target its state map names that the receiver list did not (a start
/// payload may fill one before the other). A call naming none is a turn-level
/// receipt and creates no run (spec #1057).
fn collab_runs(receivers: &[String], agents: &[AgentState]) -> Vec<AgentRunRef> {
    let mut runs: Vec<AgentRunRef> = Vec::new();
    for id in receivers
        .iter()
        .chain(agents.iter().map(|agent| &agent.thread_id))
    {
        if id.is_empty() || runs.iter().any(|run| &run.run_id == id) {
            continue;
        }
        // The adapter's per-receiver statement: a multi-child launch can name
        // one completed and one running child in the same call. A row with no
        // state leaves `None`, so the call's status applies to that run.
        let status = agents
            .iter()
            .find(|agent| &agent.thread_id == id)
            .and_then(|agent| agent_run_status(&agent.status));
        runs.push(AgentRunRef {
            run_id: id.clone(),
            status,
        });
    }
    runs
}

/// One target agent's own state as a neutral [`RunStatus`]. `None` when the
/// row reported no state (the call's status then applies). Unknown states stay
/// live: [`RunStatus::Unknown`] is non-terminal, exactly like
/// [`agent_status_is_terminal`]'s unknown-is-live rule.
fn agent_run_status(status: &str) -> Option<RunStatus> {
    match status {
        "" => None,
        "pendingInit" | "running" => Some(RunStatus::Running),
        "completed" => Some(RunStatus::Completed),
        "errored" | "failed" => Some(RunStatus::Failed),
        "interrupted" | "cancelled" | "closed" | "shutdown" => Some(RunStatus::Cancelled),
        _ => Some(RunStatus::Unknown),
    }
}

fn combine_reasoning(summary: &str, text: &str) -> Option<String> {
    match (summary.is_empty(), text.is_empty()) {
        (true, true) => None,
        (false, true) => Some(summary.to_string()),
        (true, false) => Some(text.to_string()),
        (false, false) => Some(format!("{summary}\n\n{text}")),
    }
}

fn user_parts(item: &Value) -> Vec<Part> {
    let mut parts = Vec::new();
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return parts;
    };
    for entry in content {
        match entry.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = entry.get("text").and_then(Value::as_str) {
                    parts.push(Part::Text(TextPart {
                        text: text.to_string(),
                        started_at: None,
                    }));
                } else {
                    parts.push(Part::Other(OtherPart {
                        kind: "text".to_string(),
                        raw: entry.clone(),
                    }));
                }
            }
            Some("image") => {
                let url = entry.get("url").and_then(Value::as_str);
                match url.and_then(|url| FileContent::decode(url, None, None)) {
                    Some(content) => parts.push(Part::File(content)),
                    None => parts.push(Part::Other(OtherPart {
                        kind: "image".to_string(),
                        raw: entry.clone(),
                    })),
                }
            }
            Some(kind) => parts.push(Part::Other(OtherPart {
                kind: kind.to_string(),
                raw: entry.clone(),
            })),
            None => parts.push(Part::Other(OtherPart {
                kind: String::new(),
                raw: entry.clone(),
            })),
        }
    }
    parts
}

/// The tool id a Codex item kind carries into the neutral transcript.
///
/// The `codex/` namespace keeps the adapter's own vocabulary (`command_execution`
/// / `file_change` / `web_search` / `image`) from colliding with a third-party
/// tool's id, the way an MCP call is `server/tool` (ADR-0042's amendment). The
/// card maps these ids to its own words; a tool that merely shares the raw item
/// kind is untouched.
fn codex_tool_id(kind: &str) -> String {
    format!("codex/{kind}")
}

/// The shared shape a recognized Codex item declares, for the conformance
/// inventory (`NoTool`: the item is a message or a session fact, not a call).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemShape {
    NoTool,
    Command,
    FileEdits,
    Search,
    Read,
    Delegation,
    Opaque,
}

/// Every wire item type `ItemKind::from_wire` recognizes, with the Tool kind
/// and shared shape it declares. The cross-adapter conformance suite iterates
/// this table, so a recognized type with no expected shape fails there; keep it
/// in step with `from_wire`.
#[cfg(test)]
pub(crate) const RECOGNIZED_ITEM_TYPES: &[(&str, Option<ToolKind>, ItemShape)] = &[
    ("userMessage", None, ItemShape::NoTool),
    ("agentMessage", None, ItemShape::NoTool),
    ("reasoning", None, ItemShape::NoTool),
    ("commandExecution", Some(ToolKind::Execute), ItemShape::Command),
    ("fileChange", Some(ToolKind::Edit), ItemShape::FileEdits),
    ("mcpToolCall", Some(ToolKind::Other), ItemShape::Opaque),
    ("webSearch", Some(ToolKind::Search), ItemShape::Search),
    ("imageView", Some(ToolKind::Read), ItemShape::Read),
    ("imageGeneration", Some(ToolKind::Other), ItemShape::Opaque),
    (
        "collabAgentToolCall",
        Some(ToolKind::Other),
        ItemShape::Delegation,
    ),
    ("subAgentActivity", Some(ToolKind::Other), ItemShape::Delegation),
    ("plan", None, ItemShape::NoTool),
    ("contextCompaction", None, ItemShape::NoTool),
];

/// One raw Codex item projected through the real completion-event →
/// `Item::parts` path. `None` for an item that projects no Tool Call.
#[cfg(test)]
pub(crate) fn projected_item_for_conformance(item: &Value) -> Option<ToolCall> {
    let mut projection = ThreadProjection::new("thread-conformance");
    let event = json!({
        "method": ITEM_COMPLETED,
        "params": {
            "threadId": "thread-conformance",
            "turnId": "turn-1",
            "completedAtMs": 1_000,
            "item": item,
        }
    });
    assert!(
        projection.apply(ITEM_COMPLETED, &event["params"]),
        "the conformance item must apply"
    );
    projection
        .transcript()
        .messages
        .iter()
        .flat_map(|message| message.parts.iter())
        .find_map(|part| match part {
            Part::Tool(call) => Some(call.clone()),
            _ => None,
        })
}

/// One raw Codex item projected into its neutral Tool Call — the cross-adapter
/// conformance test's entry point, so the suite drives the real projection
/// path (where the semantics are attached), not a second copy of the mapping.
#[cfg(test)]
pub(crate) fn tool_for_conformance(item: &Value) -> ToolCall {
    projected_item_for_conformance(item).expect("the conformance item projects a tool call")
}

fn command_status(status: &Option<String>, exit_code: Option<i64>) -> ToolStatus {
    match status.as_deref() {
        Some("inProgress") => ToolStatus::Running,
        Some("completed") if exit_code.is_some_and(|code| code != 0) => ToolStatus::Error,
        Some("completed") => ToolStatus::Completed,
        Some("failed") => ToolStatus::Error,
        Some("declined") => ToolStatus::Other("declined".to_string()),
        Some(other) => ToolStatus::Other(other.to_string()),
        None => ToolStatus::Unknown,
    }
}

fn patch_status(status: &Option<String>) -> ToolStatus {
    match status.as_deref() {
        Some("inProgress") => ToolStatus::Running,
        Some("completed") => ToolStatus::Completed,
        Some("failed") => ToolStatus::Error,
        Some("declined") => ToolStatus::Other("declined".to_string()),
        Some(other) => ToolStatus::Other(other.to_string()),
        None => ToolStatus::Unknown,
    }
}

fn mcp_status(status: &Option<String>) -> ToolStatus {
    match status.as_deref() {
        Some("inProgress") => ToolStatus::Running,
        Some("completed") => ToolStatus::Completed,
        Some("failed") => ToolStatus::Error,
        Some(other) => ToolStatus::Other(other.to_string()),
        None => ToolStatus::Unknown,
    }
}

/// A collaboration call's status, as the honest statement about the RUN.
///
/// The call's own wire status is not the whole story: a `spawnAgent` call
/// completes as soon as it hands back the child handle while the child keeps
/// running, so a `completed` call would tell the neutral fold the run ended
/// before its first activity report — and the yielding Turn could close with
/// the child live. A launch therefore reads `Running` while any target agent
/// is not terminal (an empty/unknown state included: the start payload's row
/// names a child that has not reported yet). Every other verb keeps the wire
/// mapping; an `interrupted` call keeps the neutral `Other("interrupted")` the
/// run fold maps to `Cancelled` (the same state `agentsStates` declares), never
/// `Failed`.
fn collab_status(
    tool: &str,
    status: &Option<String>,
    receivers: &[String],
    agents: &[AgentState],
) -> ToolStatus {
    if tool == "spawnAgent" {
        let launch = match status.as_deref() {
            Some("inProgress") => Some(ToolStatus::Running),
            Some("failed") => Some(ToolStatus::Error),
            Some("interrupted") => Some(ToolStatus::Other("interrupted".to_string())),
            _ => None,
        };
        if let Some(status) = launch {
            return status;
        }
        // The named targets are exactly the ones `collab_runs` mints runs for:
        // the receiver list PLUS any target the state map names. Inspecting
        // only the receiver list would let a state-only launch read `Completed`
        // and be born terminal (the run exists but the call says it ended).
        let names = collab_runs(receivers, agents);
        if !names.is_empty() {
            // ANY live target keeps the run live; a named target with no state
            // row yet (the start payload) counts as live, never as ended.
            let mut rows = agents
                .iter()
                .filter(|agent| names.iter().any(|run| run.run_id == agent.thread_id))
                .peekable();
            let any_live =
                rows.peek().is_none() || rows.any(|agent| !agent_status_is_terminal(&agent.status));
            if any_live {
                return ToolStatus::Running;
            }
        }
    }
    match status.as_deref() {
        Some("inProgress") => ToolStatus::Running,
        Some("completed") => ToolStatus::Completed,
        Some("failed") => ToolStatus::Error,
        Some("interrupted") => ToolStatus::Other("interrupted".to_string()),
        Some(other) => ToolStatus::Other(other.to_string()),
        None => ToolStatus::Unknown,
    }
}

/// Whether one target agent's reported state is a terminal one. Unknown
/// values stay LIVE: an upstream state this build cannot name is not evidence
/// that the child ended.
fn agent_status_is_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "errored" | "failed" | "interrupted" | "cancelled" | "closed" | "shutdown"
    )
}

/// A child agent activity carries no status field: its `kind` IS the child's
/// state. The item's own start/completion events are transport (every activity
/// arrives as both), so they never settle the run — `started`/`interacted`/
/// `resumed` (and an upstream kind this build does not know) stay `Running`,
/// `completed` is `Completed`, and `interrupted` carries the same neutral
/// `Other("interrupted")` the `agentsStates` status uses, which
/// [`status_of`] maps to `Cancelled` — never `Failed`. This is the declaration
/// the neutral AgentRun fold reads (spec #1057's P4), which is why it must not
/// conflate "the item was delivered" with "the run ended".
fn activity_status(kind: &str) -> ToolStatus {
    match kind {
        "completed" => ToolStatus::Completed,
        "interrupted" => ToolStatus::Other("interrupted".to_string()),
        _ => ToolStatus::Running,
    }
}

fn status_label(status: &ToolStatus) -> String {
    match status {
        ToolStatus::Pending => "pending".to_string(),
        ToolStatus::Running => "inProgress".to_string(),
        ToolStatus::Completed => "completed".to_string(),
        ToolStatus::Error => "failed".to_string(),
        ToolStatus::Other(other) => other.clone(),
        ToolStatus::Unknown => String::new(),
    }
}

fn tool_output(text: &str, failed: bool) -> ToolOutput {
    ToolOutput {
        raw: if text.is_empty() {
            None
        } else {
            Some(Value::String(text.to_string()))
        },
        blocks: if text.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Text(text.to_string())]
        },
        error: failed.then(|| {
            if text.is_empty() {
                "the command failed".to_string()
            } else {
                text.to_string()
            }
        }),
    }
}

fn mcp_text(result: &Option<Value>) -> Option<String> {
    let result = result.as_ref()?;
    let content = result.get("content")?.as_array()?;
    let text = content
        .iter()
        .filter_map(|entry| entry.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

/// A completed MCP item whose persisted history is Codex's lossy preview of
/// the result keeps the live payload instead (issue #1495). Codex caps a
/// persisted MCP result at 64 KiB by replacing its content with one text block
/// holding the serialized result (truncated in the middle with a `…N chars
/// truncated…` marker, or reworded as plain output), while the live
/// `item/completed` the card already rendered carries the full rich result.
/// Rebuilding that item from the preview would change its `ToolCall` revision
/// and make the card treat already-rendered work as new content.
fn preserve_live_mcp_result(item: &mut Item, previous: &Item) {
    if !previous.completed {
        return;
    }
    let ItemKind::Mcp {
        result: Some(result), ..
    } = &item.kind
    else {
        return;
    };
    let ItemKind::Mcp { result: Some(_), .. } = &previous.kind else {
        return;
    };
    if !mcp_result_is_persisted_preview(result) {
        return;
    }
    item.kind = previous.kind.clone();
    item.completed = previous.completed;
    item.completed_at_ms = previous.completed_at_ms;
    item.started_seen = previous.started_seen;
    item.pending = previous.pending.clone();
}

/// Whether an MCP `result` is Codex's persisted truncation preview rather than
/// the live `CallToolResult`. The live event keeps `_meta` and structured
/// content and reports its real content blocks; the persisted preview drops
/// those fields and puts one text block first.
fn mcp_result_is_persisted_preview(result: &Value) -> bool {
    let Some(object) = result.as_object() else {
        return false;
    };
    if object.contains_key("_meta") || object.contains_key("structuredContent") {
        return false;
    }
    let Some(first) = object
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| content.first())
    else {
        return false;
    };
    if first.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    let Some(text) = first.get("text").and_then(Value::as_str) else {
        return false;
    };
    text.starts_with("Truncated tool output:") || has_chars_truncated_marker(text)
}

/// The marker Codex's `truncate_middle_chars` inserts into a persisted MCP
/// preview: `…N chars truncated…`.
fn has_chars_truncated_marker(text: &str) -> bool {
    const SUFFIX: &str = " chars truncated…";
    text.match_indices(SUFFIX).any(|(index, _)| {
        let before = &text[..index];
        let digits_start = before.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        digits_start < before.len() && before[..digits_start].ends_with('…')
    })
}

fn turn_error(turn: &Value) -> Option<String> {
    turn_error_value(turn.get("error"))
}

/// The ending a turn's own facts record on its newest assistant message
/// (ADR-0120): the server's error text when it reported one (an unclassified
/// failure — Codex carries no error type), else the neutral `Aborted` error for
/// a turn that ended `interrupted`. Codex states an interrupt as a turn status,
/// not an error, so without this the interrupted turn would read clean (✅)
/// instead of 已中断.
fn turn_ending_error(turn: &Turn) -> Option<MessageError> {
    if let Some(message) = &turn.error {
        return Some(MessageError::unclassified(message.clone()));
    }
    (!turn.live && turn.status == "interrupted").then(|| MessageError::aborted(turn.status.clone()))
}

fn turn_error_value(error: Option<&Value>) -> Option<String> {
    let error = error?.as_object()?;
    error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Wire payloads. All camelCase; a missing optional field is tolerated, a
// changed required one fails the decode above and marks the read incomplete.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnNotification {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    turn: RawTurn,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTurn {
    id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    started_at: Option<i64>,
    #[serde(default)]
    completed_at: Option<i64>,
    #[serde(default)]
    items: Vec<Value>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemStarted {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    #[serde(default)]
    turn_id: String,
    item: Value,
    #[serde(default)]
    started_at_ms: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    completed_at_ms: Option<i64>,
}

impl ItemStarted {
    fn item_id(&self) -> Option<&str> {
        self.item.get("id").and_then(Value::as_str)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemCompleted {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    #[serde(default)]
    turn_id: String,
    item: Value,
    #[serde(default)]
    completed_at_ms: Option<i64>,
}

impl ItemCompleted {
    fn item_id(&self) -> Option<&str> {
        self.item.get("id").and_then(Value::as_str)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Delta {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    #[serde(default)]
    turn_id: String,
    item_id: String,
    delta: String,
    #[serde(default)]
    #[allow(dead_code)]
    summary_index: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    content_index: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchUpdated {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    #[serde(default)]
    turn_id: String,
    item_id: String,
    #[serde(default)]
    changes: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnDiffUpdated {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    turn_id: String,
    diff: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnPlanUpdated {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    turn_id: String,
    #[serde(default)]
    explanation: Option<String>,
    plan: Vec<TurnPlanStep>,
}

impl TurnPlanUpdated {
    fn todo_list(&self) -> TodoList {
        TodoList {
            explanation: self.explanation.clone().filter(|text| !text.is_empty()),
            steps: self
                .plan
                .iter()
                .map(|step| TodoStep {
                    text: step.step.clone(),
                    // Only the three documented statuses are known here; any
                    // other spelling keeps its row and renders as pending
                    // (issue #961 acceptance 5).
                    status: match step.status.as_str() {
                        "pending" => TodoStatus::Pending,
                        "inProgress" => TodoStatus::InProgress,
                        "completed" => TodoStatus::Completed,
                        other => TodoStatus::Other(other.to_string()),
                    },
                })
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct TurnPlanStep {
    step: String,
    status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenUsageUpdated {
    #[serde(default)]
    #[allow(dead_code)]
    thread_id: String,
    turn_id: String,
    token_usage: ThreadTokenUsage,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadTokenUsage {
    #[serde(default)]
    total: TokenBreakdown,
    #[serde(default)]
    last: TokenBreakdown,
    #[serde(default)]
    model_context_window: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenBreakdown {
    #[serde(default)]
    total_tokens: i64,
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    cached_input_tokens: i64,
    #[serde(default)]
    cache_write_input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
}

impl TokenBreakdown {
    fn neutral(&self) -> TokenUsage {
        TokenUsage {
            input: self.input_tokens,
            output: self.output_tokens,
            total: self.total_tokens,
            cache_read: self.cached_input_tokens,
            cache_write: self.cache_write_input_tokens,
            ..Default::default()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorNotification {
    #[serde(default)]
    turn_id: Option<String>,
    error: WireError,
    /// Whether the server schedules another attempt. A missing field is read
    /// as terminal (the pinned surface carries it): a malformed error must
    /// never leave a card hanging on a run the server has abandoned.
    #[serde(default)]
    will_retry: bool,
}

#[derive(Debug, Deserialize)]
struct WireError {
    #[serde(default)]
    message: String,
}

/// One turn's boundary state.
#[derive(Debug, Default)]
struct Turn {
    started_ms: Option<i64>,
    completed_ms: Option<i64>,
    status: String,
    error: Option<String>,
    live: bool,
}

/// Parse the aggregated unified diff from `turn/diff/updated` into the neutral
/// per-file view. Only the `diff --git` shape Codex emits is split here; a
/// body that is not a git diff is one unnamed file so its patch is never
/// dropped.
pub(crate) fn parse_unified_diff(diff: &str) -> TurnDiff {
    let normalized = diff.replace("\r\n", "\n");
    let mut files = Vec::new();
    let mut current: Option<DiffFile> = None;

    for line in normalized.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(file) = current.take() {
                files.push(file.finish());
            }
            current = Some(DiffFile::new(git_diff_path(rest)));
            continue;
        }
        let Some(file) = current.as_mut() else {
            // A bare unified patch (`--- a/x` / `+++ b/x` with no git header):
            // start one file at the first `---`.
            if let Some(path) = line.strip_prefix("--- ") {
                current = Some(DiffFile::new(bare_diff_path(path)));
            }
            continue;
        };
        file.observe(line);
    }
    if let Some(file) = current {
        files.push(file.finish());
    }
    if files.is_empty() && !normalized.trim().is_empty() {
        // Not a git-diff-shaped body: keep it as one entry rather than losing
        // the change report.
        let mut file = DiffFile::new(String::new());
        for line in normalized.lines() {
            file.observe(line);
        }
        files.push(file.finish());
    }
    TurnDiff(files)
}

fn git_diff_path(rest: &str) -> String {
    rest.rsplit_once(" b/")
        .map(|(_, path)| path)
        .unwrap_or(rest)
        .trim_matches('"')
        .to_string()
}

fn bare_diff_path(path: &str) -> String {
    path.trim_start_matches("a/").trim_matches('"').to_string()
}

struct DiffFile {
    path: String,
    patch: Vec<String>,
    additions: usize,
    deletions: usize,
    added: bool,
    deleted: bool,
}

impl DiffFile {
    fn new(path: String) -> Self {
        Self {
            path,
            patch: Vec::new(),
            additions: 0,
            deletions: 0,
            added: false,
            deleted: false,
        }
    }

    fn observe(&mut self, line: &str) {
        if line.starts_with("new file mode") {
            self.added = true;
        } else if line.starts_with("deleted file mode") {
            self.deleted = true;
        } else if line.starts_with('+') && !line.starts_with("+++") {
            self.additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            self.deletions += 1;
        }
        self.patch.push(line.to_string());
    }

    fn finish(self) -> TurnDiffFile {
        let status = if self.added {
            "added"
        } else if self.deleted {
            "deleted"
        } else {
            "modified"
        };
        TurnDiffFile {
            path: self.path,
            patch: self.patch.join("\n").trim_end_matches('\n').to_string(),
            additions: self.additions,
            deletions: self.deletions,
            status: status.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Part, TurnDiffStats};

    /// The recorded fixture: one real-shaped turn covering every item kind the
    /// ticket names, both turn boundaries, a diff and token usage.
    const RECORDING: &str = include_str!("fixtures/turn-recording.json");

    fn recording() -> Vec<Value> {
        serde_json::from_str(RECORDING).expect("the recording is a JSON array")
    }

    fn replay(projection: &mut ThreadProjection, events: &[Value]) {
        for event in events {
            let method = event
                .get("method")
                .and_then(Value::as_str)
                .expect("a recorded method");
            let params = event.get("params").expect("recorded params");
            assert!(projection.apply(method, params), "{method} must apply");
        }
    }

    fn projected() -> ThreadProjection {
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, &recording());
        projection
    }

    /// Issue #961: `update_plan` is a checklist notification, not a transcript
    /// item. The projection must retain the latest whole list for its turn.
    #[test]
    fn a_plan_update_is_folded_into_the_projection() {
        let mut projection = projected();
        assert!(projection.apply(
            TURN_PLAN_UPDATED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "explanation": "Keep the boundary intact",
                "plan": [
                    { "step": "Inspect code", "status": "completed" },
                    { "step": "Implement fix", "status": "inProgress" },
                    { "step": "Carry the unknown", "status": "paused" }
                ]
            })
        ));

        let transcript = projection.transcript();
        let anchor = transcript
            .anchor_of_user("item-user")
            .expect("the recording's user message is the turn anchor");
        let todo = transcript
            .turn_for_user(&anchor)
            .todo
            .expect("the plan belongs to the turn");
        assert_eq!(todo.explanation.as_deref(), Some("Keep the boundary intact"));
        assert_eq!(todo.steps.len(), 3);
        assert_eq!(todo.steps[0].status, TodoStatus::Completed);
        assert_eq!(todo.steps[1].status, TodoStatus::InProgress);
        assert_eq!(todo.steps[2].status, TodoStatus::Other("paused".to_string()));

        assert!(projection.apply(
            TURN_PLAN_UPDATED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "plan": [
                    { "step": "Only the new step", "status": "pending" }
                ]
            })
        ));
        let transcript = projection.transcript();
        let todo = transcript
            .turn_for_user(&anchor)
            .todo
            .expect("the replacement remains attached");
        assert_eq!(todo.steps.len(), 1, "the whole list is replaced");
        assert_eq!(todo.steps[0].text, "Only the new step");
        assert_eq!(todo.explanation, None);

        assert!(projection.apply(
            TURN_PLAN_UPDATED,
            &json!({ "threadId": "thread-1", "turnId": "turn-1", "plan": [] })
        ));
        let transcript = projection.transcript();
        assert!(
            transcript
                .turn_for_user(&anchor)
                .todo
                .is_some_and(TodoList::is_empty),
            "an empty replacement is retained so the card can clear the old panel"
        );
    }

    /// Issue #961 acceptance 2: a malformed `turn/plan/updated` follows the
    /// shared decode rule — it marks the read incomplete rather than silently
    /// disappearing.
    #[test]
    fn a_malformed_plan_update_marks_the_read_incomplete() {
        let mut projection = projected();
        assert!(!projection.apply(
            TURN_PLAN_UPDATED,
            &json!({ "threadId": "thread-1", "turnId": "turn-1" })
        ));
        assert!(
            projection.transcript().truncated,
            "a decode failure must state the gap"
        );
    }

    /// Issue #904: Codex items carry no model — the thread does — so the
    /// projection stamps the thread's model onto the assistant messages the
    /// card footer reads. With no thread model the read invents none, and a
    /// user message never names one (it produced nothing).
    #[test]
    fn the_threads_model_stamps_assistant_messages_only() {
        let mut projection = projected();
        assert!(
            projection
                .transcript()
                .messages
                .iter()
                .all(|message| message.model.is_none()),
            "a projection that was told no model must not invent one"
        );

        projection.observe_thread_model(
            Some(ModelIdentity {
                provider_id: "opencode-go".into(),
                model_id: "gpt-6-luna".into(),
                variant: None,
            }),
            1,
        );
        let transcript = projection.transcript();
        let mut assistants = 0;
        for message in &transcript.messages {
            match message.role {
                crate::backend::MessageRole::Assistant => {
                    assistants += 1;
                    let model = message.model.as_ref().expect("the thread's model");
                    assert_eq!(model.model_id, "gpt-6-luna");
                    assert_eq!(model.provider_id, "opencode-go");
                }
                _ => assert!(
                    message.model.is_none(),
                    "only an assistant message names the model that produced it: {message:?}"
                ),
            }
        }
        assert!(assistants > 0, "the recording carries assistant messages");
    }

    /// Issue #904, review rounds 2–3: a model fact is judged by **where** and
    /// **when** it was learned. A name the server gave is dropped when a later
    /// read names none (a stale name would claim the wrong model answered); a
    /// model cola sent survives an omitted field; and a read that was already in
    /// flight when the pick was accepted cannot resurrect the older name.
    #[test]
    fn silence_drops_a_reported_model_but_never_a_picked_one() {
        fn model_of(projection: &ThreadProjection) -> Option<String> {
            projection
                .transcript()
                .messages
                .iter()
                .rev()
                .find(|message| message.role == crate::backend::MessageRole::Assistant)
                .and_then(|message| message.model.as_ref())
                .map(|model| model.model_id.clone())
        }
        let identity = |model_id: &str| ModelIdentity {
            provider_id: "opencode-go".into(),
            model_id: model_id.into(),
            variant: None,
        };

        let mut projection = projected();
        projection.observe_thread_model(Some(identity("gpt-6-luna")), 1);
        assert_eq!(model_of(&projection), Some("gpt-6-luna".into()));

        // A silent read drops the name the server itself gave.
        projection.observe_thread_model(None, 2);
        assert_eq!(model_of(&projection), None);

        // A picked model survives a silent read ...
        projection.record_sent_model(identity("gpt-5.5"), 3);
        projection.observe_thread_model(None, 4);
        assert_eq!(model_of(&projection), Some("gpt-5.5".into()));

        // ... and a read that was already in flight when the pick was accepted
        // (an older stamp) cannot resurrect the name it had read.
        projection.observe_thread_model(Some(identity("gpt-6-luna")), 2);
        assert_eq!(
            model_of(&projection),
            Some("gpt-5.5".into()),
            "a read the pick overtook must not overwrite it"
        );

        // A read started after the pick does win: a peer's switch is newer.
        projection.observe_thread_model(Some(identity("gpt-6-luna")), 5);
        assert_eq!(model_of(&projection), Some("gpt-6-luna".into()));
        // That reported name is again droppable, i.e. the source moved back.
        projection.observe_thread_model(None, 6);
        assert_eq!(model_of(&projection), None);
    }

    /// Ticket #879 acceptance 1: the same recording replayed twice yields the
    /// same transcript, with no duplicate item — keyed on the server's ids,
    /// never on a synthesised one.
    #[test]
    fn a_recorded_sequence_replays_into_the_same_duplicate_free_transcript() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, &recording());
        let first = projection.transcript();

        replay(&mut projection, &recording());
        let second = projection.transcript();

        assert_eq!(first.messages, second.messages, "a replay must be idempotent");
        assert_eq!(first.truncated, second.truncated);

        let ids: Vec<&str> = second
            .messages
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len(), "duplicate message ids: {ids:?}");
        assert_eq!(
            ids,
            [
                "item-user",
                "item-reasoning",
                "item-agent",
                "item-command",
                "item-file",
                "item-mcp",
                "item-web",
                "item-image",
                "item-plan",
                "item-compaction",
                "item-collab-spawn",
                "item-collab-wait",
                "item-subagent-activity",
            ],
            "one message per server-owned item, in first-seen order"
        );
    }

    /// The adapter's item kinds reach the card **namespaced** (ADR-0042's
    /// amendment), so the card's exact-id mapping cannot collide with a
    /// third-party tool. A bare id leaking out would silently lose the display
    /// mapping, and this is the only test that holds the adapter side of it.
    #[test]
    fn item_kinds_become_namespaced_tool_ids() {
        let transcript = projected().transcript();
        let names: Vec<&str> = transcript
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match part {
                Part::Tool(call) => Some(call.identity.name.as_str()),
                _ => None,
            })
            .collect();
        for expected in [
            "codex/command_execution",
            "codex/file_change",
            "codex/web_search",
            "codex/image",
            "codex/collab_agent",
            "codex/sub_agent_activity",
        ] {
            assert!(names.contains(&expected), "{expected} missing from {names:?}");
        }
        for bare in [
            "command_execution",
            "file_change",
            "web_search",
            "image",
            "collab_agent",
            "sub_agent_activity",
        ] {
            assert!(!names.contains(&bare), "bare id leaked: {names:?}");
        }
    }

    /// Issue #962: a `collabAgentToolCall` is one Tool Panel, and the start's
    /// fields survive the completion's nulls (the wire omits `prompt` on a call
    /// that has none rather than repeating it), while the completion's receiver
    /// list and state rows are authoritative.
    #[test]
    fn a_collab_call_merges_its_completion_without_dropping_the_start() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, &recording());

        let call = projected_tool(&projection, "item-collab-spawn");
        assert_eq!(call.identity.name, "codex/collab_agent");
        // The spawn call itself completed, but its target is still running:
        // the client's statement about the RUN is `Running` (spec #1057's P4).
        assert_eq!(call.status, ToolStatus::Running);
        let input = call.input.as_ref().expect("the adapter's shape");
        assert_eq!(input["tool"], "spawnAgent");
        assert_eq!(input["status"], "completed");
        assert_eq!(input["senderThreadId"], "thread-1");
        assert_eq!(
            input["receiverThreadIds"],
            json!(["0192f0aa-0000-7000-8000-000000000001"])
        );
        assert_eq!(
            input["prompt"],
            "Review the diff and report the blocking findings."
        );
        assert_eq!(input["model"], "gpt-5.1-codex");
        assert_eq!(input["reasoningEffort"], "high");
        assert_eq!(
            input["agents"][0]["threadId"],
            "0192f0aa-0000-7000-8000-000000000001"
        );
        assert_eq!(input["agents"][0]["status"], "running");
        assert_eq!(input["agents"][0]["message"], Value::Null);

        // The completion is authoritative where it SPEAKS: a different non-null
        // value replaces the start's, while a null field keeps what the start
        // said (the wire writes null for the calls that have none).
        let mut changed = ThreadProjection::new("thread-1");
        replay(
            &mut changed,
            &[
                json!({
                    "method": "item/started",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "startedAtMs": 1_700_000_000_100i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-changed",
                            "tool": "spawnAgent",
                            "status": "inProgress",
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": [],
                            "prompt": "the first prompt",
                            "model": "gpt-5.1-codex",
                            "reasoningEffort": "low",
                            "agentsStates": {}
                        }
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_200i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-changed",
                            "tool": "spawnAgent",
                            "status": "completed",
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": [],
                            "prompt": null,
                            "model": "gpt-5.2-codex",
                            "reasoningEffort": "high",
                            "agentsStates": {}
                        }
                    }
                }),
            ],
        );
        let call = projected_tool(&changed, "item-collab-changed");
        let input = call.input.as_ref().expect("the shape");
        assert_eq!(input["status"], "completed");
        assert_eq!(
            input["prompt"], "the first prompt",
            "a null completion field keeps the start's value"
        );
        assert_eq!(
            input["model"], "gpt-5.2-codex",
            "a changed completion value is authoritative"
        );
        assert_eq!(input["reasoningEffort"], "high");
    }

    /// Review round 3: an empty string is a VALUE the completion reported, not
    /// an absent field — it clears the start's prompt instead of resurrecting
    /// it (the card then shows no prompt line).
    #[test]
    fn an_empty_completion_prompt_is_a_value_not_an_absence() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[
                json!({
                    "method": "item/started",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "startedAtMs": 1_700_000_000_100i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-empty",
                            "tool": "spawnAgent",
                            "status": "inProgress",
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": [],
                            "prompt": "the first prompt",
                            "model": null,
                            "reasoningEffort": null,
                            "agentsStates": {}
                        }
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_200i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-empty",
                            "tool": "spawnAgent",
                            "status": "completed",
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": [],
                            "prompt": "",
                            "model": null,
                            "reasoningEffort": null,
                            "agentsStates": {}
                        }
                    }
                }),
            ],
        );
        let call = projected_tool(&projection, "item-collab-empty");
        assert_eq!(
            call.input.as_ref().expect("the shape")["prompt"],
            "",
            "an empty completion prompt clears the start's"
        );
    }

    /// Issue #962 acceptance 2's readable name: the collaboration item names
    /// its targets by thread id, and the same read carries each child's
    /// `agentPath` from its own activity — the card prefers it, with no extra
    /// read. Without such an activity the id head stays the label.
    #[test]
    fn a_collab_target_uses_the_childs_reported_agent_path() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_100i64,
                        "item": {
                            "type": "subAgentActivity",
                            "id": "item-activity-path",
                            "kind": "started",
                            "agentThreadId": "0192f0aa-0000-7000-8000-000000000001",
                            "agentPath": "/root/spawn_smoke_test",
                            "model": null,
                            "reasoningEffort": null
                        }
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_200i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-path",
                            "tool": "wait",
                            "status": "completed",
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": ["0192f0aa-0000-7000-8000-000000000001"],
                            "prompt": null,
                            "model": null,
                            "reasoningEffort": null,
                            "agentsStates": {
                                "0192f0aa-0000-7000-8000-000000000001": {
                                    "status": "completed",
                                    "message": null
                                }
                            }
                        }
                    }
                }),
            ],
        );
        let call = projected_tool(&projection, "item-collab-path");
        assert_eq!(
            call.input.as_ref().expect("the shape")["agents"][0]["label"],
            "/root/spawn_smoke_test"
        );
    }

    /// The activity's `kind` is the child's state (spec #1057's P4): the
    /// item's own start/completion events are transport, so a `started`
    /// activity stays `Running` across both, and a `completed` activity is
    /// `Completed`.
    #[test]
    fn a_sub_agent_activitys_kind_is_its_run_state() {
        let start = json!({
            "method": "item/started",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_100i64,
                "item": {
                    "type": "subAgentActivity",
                    "id": "item-activity-live",
                    "kind": "started",
                    "agentThreadId": "0192f0aa-0000-7000-8000-000000000001",
                    "agentPath": "/root/worker",
                    "model": "gpt-5.1-codex",
                    "reasoningEffort": "high"
                }
            }
        });
        let completed = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_000_200i64,
                "item": {
                    "type": "subAgentActivity",
                    "id": "item-activity-live",
                    "kind": "started",
                    "agentThreadId": "0192f0aa-0000-7000-8000-000000000001",
                    "agentPath": "/root/worker",
                    "model": "gpt-5.1-codex",
                    "reasoningEffort": "high"
                }
            }
        });
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, std::slice::from_ref(&start));
        assert_eq!(
            projected_tool(&projection, "item-activity-live").status,
            ToolStatus::Running,
            "an uncompleted activity is live"
        );
        replay(&mut projection, std::slice::from_ref(&completed));
        assert_eq!(
            projected_tool(&projection, "item-activity-live").status,
            ToolStatus::Running,
            "the item's delivery is not the child's end"
        );

        let ended = completed.clone();
        let mut ended = ended;
        ended["params"]["item"]["kind"] = json!("completed");
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, std::slice::from_ref(&ended));
        assert_eq!(
            projected_tool(&projection, "item-activity-live").status,
            ToolStatus::Completed,
            "a completed activity is the client's terminal statement"
        );
    }

    /// A spawn call is the honest statement about its RUN: a completed call
    /// with any live target reads `Running` (the child still runs), and only a
    /// spawn whose targets are all terminal reads `Completed`.
    #[test]
    fn a_spawn_call_reads_its_targets_states() {
        let mut mixed = ThreadProjection::new("thread-1");
        replay(
            &mut mixed,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-mixed",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": ["thread-a", "thread-b"],
                        "agentsStates": {
                            "thread-a": { "status": "completed", "message": null },
                            "thread-b": { "status": "running", "message": null }
                        }
                    }
                }
            })],
        );
        assert_eq!(
            projected_tool(&mixed, "item-mixed").status,
            ToolStatus::Running,
            "one live target keeps the run live"
        );

        let mut done = ThreadProjection::new("thread-1");
        replay(
            &mut done,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-done",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": ["thread-a"],
                        "agentsStates": {
                            "thread-a": { "status": "completed", "message": null }
                        }
                    }
                }
            })],
        );
        assert_eq!(
            projected_tool(&done, "item-done").status,
            ToolStatus::Completed,
            "every target terminal is a completed run"
        );

        // The state map may name the child before the receiver list does: the
        // run exists, so the call must read the target's live state.
        let mut state_only = ThreadProjection::new("thread-1");
        replay(
            &mut state_only,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-state-only",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": [],
                        "agentsStates": {
                            "thread-a": { "status": "running", "message": null }
                        }
                    }
                }
            })],
        );
        assert_eq!(
            projected_tool(&state_only, "item-state-only").status,
            ToolStatus::Running,
            "a state-map-only launch is live"
        );
    }

    /// The `wait` call carries two targets, one of which errored: both rows are
    /// in receiver order and the failure is the row's own state, not the call's.
    #[test]
    fn a_wait_collab_call_lists_every_target_with_its_own_state() {
        let projection = projected();
        let call = projected_tool(&projection, "item-collab-wait");
        assert_eq!(call.status, ToolStatus::Completed);

        let agents = call.input.as_ref().expect("the shape")["agents"]
            .as_array()
            .expect("the row list");
        let rows: Vec<(&str, &str, Option<&str>)> = agents
            .iter()
            .map(|agent| {
                (
                    agent["threadId"].as_str().expect("a thread id"),
                    agent["status"].as_str().expect("a state"),
                    agent["message"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("0192f0aa-0000-7000-8000-000000000001", "completed", None),
                (
                    "0192f0bb-0000-7000-8000-000000000002",
                    "errored",
                    Some("the worker hit a compile error")
                ),
            ]
        );
    }

    /// An unknown `tool` (or `status`) is upstream's to add: it keeps its raw
    /// string and still becomes a card rather than `Part::Other`.
    #[test]
    fn an_unknown_collab_tool_keeps_its_name_and_still_renders() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-collab-future",
                        "tool": "futureTool",
                        "status": "future",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": [],
                        "prompt": null,
                        "model": null,
                        "reasoningEffort": null,
                        "agentsStates": {}
                    }
                }
            })],
        );

        let call = projected_tool(&projection, "item-collab-future");
        assert_eq!(call.identity.name, "codex/collab_agent");
        assert_eq!(call.status, ToolStatus::Other("future".into()));
        assert_eq!(call.input.as_ref().unwrap()["tool"], "futureTool");
        assert!(
            call.input.as_ref().unwrap()["agents"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "no receivers writes no rows"
        );
    }

    /// Issue #962 acceptance 3: the call's own status drives the card's icon,
    /// and `failed`/`interrupted` are failures — a regression here would show a
    /// settled ✅ on a call that never succeeded.
    #[test]
    fn a_failed_or_interrupted_collab_call_is_a_failure() {
        for (status, expected) in [
            ("inProgress", ToolStatus::Running),
            ("completed", ToolStatus::Completed),
            ("failed", ToolStatus::Error),
            ("interrupted", ToolStatus::Other("interrupted".to_string())),
        ] {
            let mut projection = ThreadProjection::new("thread-1");
            replay(
                &mut projection,
                &[json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_100i64,
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "item-collab-status",
                            "tool": "spawnAgent",
                            "status": status,
                            "senderThreadId": "thread-1",
                            "receiverThreadIds": [],
                            "prompt": null,
                            "model": null,
                            "reasoningEffort": null,
                            "agentsStates": {}
                        }
                    }
                })],
            );
            let call = projected_tool(&projection, "item-collab-status");
            assert_eq!(call.status, expected, "status {status}");
        }
    }

    /// A `spawnAgent` item that reports `interrupted` with a named receiver is
    /// the cancelled state, not a failure: the run reads `Cancelled`, the same
    /// state `agentsStates`/`subAgentActivity` declare.
    #[test]
    fn an_interrupted_launch_is_cancelled() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-collab-interrupted",
                        "tool": "spawnAgent",
                        "status": "interrupted",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": ["thread-child"],
                        "prompt": null,
                        "model": null,
                        "reasoningEffort": null,
                        "agentsStates": {}
                    }
                }
            })],
        );
        let call = projected_tool(&projection, "item-collab-interrupted");
        assert_eq!(call.status, ToolStatus::Other("interrupted".into()));
        assert_eq!(
            projection.transcript().runs[0].status,
            RunStatus::Cancelled,
            "the launch's interrupted state reads Cancelled, not Failed"
        );
    }

    /// A `shutdown` target is terminal: a spawnAgent whose only target was shut
    /// down completes instead of leaving the card with a persistent ⏳.
    #[test]
    fn a_shutdown_target_ends_the_spawn_agent_call() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-collab-shutdown",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": ["thread-child"],
                        "prompt": null,
                        "model": null,
                        "reasoningEffort": null,
                        "agentsStates": {"thread-child": {"status": "shutdown"}}
                    }
                }
            })],
        );
        let call = projected_tool(&projection, "item-collab-shutdown");
        assert_eq!(
            call.status,
            ToolStatus::Other("interrupted".to_string()),
            "the launch settles with its cancelled run"
        );
        let ToolDetail::Delegation { runs, .. } = &call.detail else {
            panic!("a collaboration call is a delegation");
        };
        assert_eq!(runs[0].status, Some(RunStatus::Cancelled));
    }

    /// A named receiver with no state row is not terminal: a launch stays live
    /// until every named target reports a terminal state.
    #[test]
    fn a_named_receiver_with_no_state_row_keeps_the_launch_live() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-collab-missing",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-1",
                        "receiverThreadIds": ["thread-a", "thread-b"],
                        "prompt": null,
                        "model": null,
                        "reasoningEffort": null,
                        "agentsStates": {"thread-a": {"status": "completed"}}
                    }
                }
            })],
        );
        let call = projected_tool(&projection, "item-collab-missing");
        assert_eq!(
            call.status,
            ToolStatus::Running,
            "thread-b has no row yet, so the launch is still live"
        );
        let ToolDetail::Delegation { runs, .. } = &call.detail else {
            panic!("a collaboration call is a delegation");
        };
        assert_eq!(runs[0].status, Some(RunStatus::Completed));
        assert_eq!(runs[1].status, None, "the missing row has no per-run status");

        // Once every named target is terminal, the launch completes.
        let mut projection = ThreadProjection::new("thread-2");
        replay(
            &mut projection,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-2",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "item-collab-done",
                        "tool": "spawnAgent",
                        "status": "completed",
                        "senderThreadId": "thread-2",
                        "receiverThreadIds": ["thread-a", "thread-b"],
                        "prompt": null,
                        "model": null,
                        "reasoningEffort": null,
                        "agentsStates": {
                            "thread-a": {"status": "completed"},
                            "thread-b": {"status": "shutdown"}
                        }
                    }
                }
            })],
        );
        let call = projected_tool(&projection, "item-collab-done");
        assert_eq!(
            call.status,
            ToolStatus::Other("interrupted".to_string()),
            "every named target is terminal; a cancelled one names the launch's word"
        );
    }

    /// The row order is the wire's receiver order first, then any extra state,
    /// sorted by id — never a hash order, so replaying the same item yields an
    /// identical `ToolCall` and the card is not repainted for nothing.
    #[test]
    fn collab_rows_are_ordered_and_replay_identically() {
        let event = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thread-1",
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_000_100i64,
                "item": {
                    "type": "collabAgentToolCall",
                    "id": "item-collab-rows",
                    "tool": "wait",
                    "status": "completed",
                    "senderThreadId": "thread-1",
                    "receiverThreadIds": ["thread-b", "thread-a"],
                    "prompt": null,
                    "model": null,
                    "reasoningEffort": null,
                    "agentsStates": {
                        "thread-c": { "status": "running", "message": null },
                        "thread-a": { "status": "completed", "message": null },
                        "thread-b": { "status": "completed", "message": null }
                    }
                }
            }
        });
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, std::slice::from_ref(&event));

        let first = projected_tool(&projection, "item-collab-rows");
        let ids: Vec<&str> = first.input.as_ref().unwrap()["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|agent| agent["threadId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["thread-b", "thread-a", "thread-c"]);

        replay(&mut projection, std::slice::from_ref(&event));
        let again = projected_tool(&projection, "item-collab-rows");
        assert_eq!(again, first, "a replay must not reorder the rows");
    }

    /// Issue #962 / spec #1057's P4: a `subAgentActivity` is a REPORT carrying
    /// the child's path and the model it was started with — its kind is the
    /// run's state (a `started` activity is live), and an interrupted activity
    /// is a cancellation, the same state `agentsStates` declares. It is never a
    /// Tool Panel of its own.
    #[test]
    fn a_sub_agent_activity_is_a_report_with_its_path() {
        let projection = projected();
        let call = projected_tool(&projection, "item-subagent-activity");
        assert_eq!(call.identity.name, "codex/sub_agent_activity");
        assert_eq!(call.status, ToolStatus::Running);
        assert!(matches!(
            call.detail,
            ToolDetail::Delegation {
                effect: DelegationEffect::Report,
                ..
            }
        ));
        let input = call.input.as_ref().expect("the shape");
        assert_eq!(input["kind"], "started");
        assert_eq!(input["agentThreadId"], "0192f0aa-0000-7000-8000-000000000001");
        assert_eq!(input["agentPath"], "/root/worker");
        assert_eq!(input["model"], "gpt-5.1-codex");
        assert_eq!(input["reasoningEffort"], "high");

        let mut interrupted = ThreadProjection::new("thread-1");
        replay(
            &mut interrupted,
            &[json!({
                "method": "item/completed",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_100i64,
                    "item": {
                        "type": "subAgentActivity",
                        "id": "item-activity-interrupted",
                        "kind": "interrupted",
                        "agentThreadId": "0192f0aa-0000-7000-8000-000000000001",
                        "agentPath": "/root/worker",
                        "model": null,
                        "reasoningEffort": null
                    }
                }
            })],
        );
        let call = projected_tool(&interrupted, "item-activity-interrupted");
        assert_eq!(
            call.status,
            ToolStatus::Other("interrupted".into()),
            "the activity's interrupted state shares the agentsStates vocabulary"
        );
        assert_eq!(
            interrupted.transcript().runs[0].status,
            RunStatus::Cancelled,
            "and the run reads Cancelled, not Failed"
        );
    }

    /// Spec #1057 P1: `imageView` and `imageGeneration` both project into the
    /// one `codex/image` item kind, so the adapter keeps the source type on the
    /// item: a view is a `Read`, a generation stays opaque.
    #[test]
    fn an_image_view_reads_and_an_image_generation_stays_opaque() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_100i64,
                        "item": {"type": "imageView", "id": "item-view", "path": "/work/in.png"}
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_100i64,
                        "item": {"type": "imageGeneration", "id": "item-gen", "savedPath": "/work/out.png"}
                    }
                }),
            ],
        );

        let view = projected_tool(&projection, "item-view");
        assert_eq!(view.identity.name, "codex/image");
        assert_eq!(view.kind, ToolKind::Read);
        assert_eq!(
            view.detail,
            ToolDetail::Read {
                path: Some("/work/in.png".to_string()),
                preview: None,
                directory: false,
                image: true,
            }
        );
        assert_eq!(
            view.locations,
            vec![crate::backend::ToolLocation {
                path: "/work/in.png".to_string(),
                line: None,
            }]
        );

        let generation = projected_tool(&projection, "item-gen");
        assert_eq!(generation.identity.name, "codex/image");
        assert_eq!(generation.kind, ToolKind::Other);
        assert_eq!(generation.detail, ToolDetail::Opaque);
        assert!(generation.locations.is_empty());
    }

    /// The one Tool Panel a given item id projects, through the neutral read.
    fn projected_tool(projection: &ThreadProjection, item_id: &str) -> ToolCall {
        projection
            .transcript()
            .messages
            .iter()
            .find(|message| message.id.as_str() == item_id)
            .and_then(|message| {
                message.parts.iter().find_map(|part| match part {
                    Part::Tool(call) => Some(call.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| panic!("{item_id} projects a tool call"))
    }

    /// Acceptance 2: a mid-turn read is the cache's current state — the applied
    /// delta is there, the turn is live, and a later read keeps it.
    #[test]
    fn a_mid_turn_read_keeps_the_deltas_already_applied_and_reports_live() {
        let mut projection = ThreadProjection::new("thread-1");
        let events = recording();
        for event in &events {
            let method = event.get("method").and_then(Value::as_str).unwrap();
            let params = event.get("params").unwrap();
            projection.apply(method, params);
            if method == AGENT_DELTA {
                break;
            }
        }

        assert!(projection.is_live(), "the turn has not completed");
        let mid = projection.transcript();
        let agent = mid
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-agent")
            .expect("the streamed item is present");
        assert_eq!(agent.text(), "The");
        assert!(agent.time.is_some_and(|time| time.completed.is_none()));

        // A later delta must not erase what the read already saw.
        let delta = events
            .iter()
            .filter(|event| event["method"] == AGENT_DELTA)
            .nth(1)
            .expect("a second agent delta");
        projection.apply("item/agentMessage/delta", &delta["params"]);
        let later = projection.transcript();
        let agent = later
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-agent")
            .unwrap();
        assert_eq!(agent.text(), "The fix");
    }

    /// Acceptance 3: a tool's output survives the neutral mapping, with the
    /// exit status on the part, and a partial stream stays running.
    #[test]
    fn a_tool_stream_is_running_until_completed_and_keeps_its_exit_status() {
        let events = recording();
        let mut partial = ThreadProjection::new("thread-1");
        for event in &events {
            let method = event["method"].as_str().unwrap();
            let params = &event["params"];
            partial.apply(method, params);
            if method == COMMAND_OUTPUT_DELTA {
                break;
            }
        }
        let mid = partial.transcript();
        let Part::Tool(call) = mid
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-command")
            .and_then(|message| message.parts.first())
            .expect("the command part")
        else {
            panic!("the command maps to a tool part");
        };
        assert_eq!(
            call.status,
            ToolStatus::Running,
            "a partial stream is not a finished tool"
        );
        assert!(
            matches!(call.output.blocks.first(), Some(ContentBlock::Text(text)) if text.contains("Compiling"))
        );

        let full = projected().transcript();
        let Part::Tool(call) = full
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-command")
            .and_then(|message| message.parts.first())
            .expect("the command part")
        else {
            panic!("the command maps to a tool part");
        };
        assert_eq!(call.status, ToolStatus::Error, "exitCode 1 is a failed command");
        assert_eq!(call.metadata.as_ref().unwrap()["exitCode"], 1);
        assert!(
            matches!(call.output.blocks.first(), Some(ContentBlock::Text(text)) if text.contains("error[E0425]"))
        );
        assert!(call.output.error.is_some(), "the failure text survives");
    }

    /// The kinds whose wire item has no status field are live until their
    /// completion arrives: a started web search, image or compaction must not
    /// render as a finished tool.
    #[test]
    fn statusless_items_are_running_until_their_completion_arrives() {
        let events = recording();
        let mut projection = ThreadProjection::new("thread-1");
        for event in &events {
            let method = event["method"].as_str().unwrap();
            let params = &event["params"];
            let Some(item) = params.get("item") else {
                continue;
            };
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            if !["item-web", "item-image", "item-compaction"].contains(&id) {
                continue;
            }
            if method == ITEM_STARTED {
                projection.apply(method, params);
            }
        }

        let started = projection.transcript();
        let find = |id: &str| {
            started
                .messages
                .iter()
                .find(|message| message.id.as_str() == id)
                .and_then(|message| message.parts.first())
                .unwrap_or_else(|| panic!("{id} is projected"))
        };
        for id in ["item-web", "item-image"] {
            let Part::Tool(call) = find(id) else {
                panic!("{id} maps to a tool part");
            };
            assert_eq!(call.status, ToolStatus::Running, "{id} is still streaming");
        }
        let Part::Compaction(fact) = find("item-compaction") else {
            panic!("item-compaction maps to a compaction part");
        };
        assert_eq!(fact.status, CompactionStatus::Running);

        // The completions settle them.
        for event in &events {
            if event["method"] == ITEM_COMPLETED {
                let id = event["params"]["item"]["id"].as_str().unwrap_or("");
                if ["item-web", "item-image", "item-compaction"].contains(&id) {
                    projection.apply(ITEM_COMPLETED, &event["params"]);
                }
            }
        }
        let completed = projection.transcript();
        for (id, expected) in [
            ("item-web", ToolStatus::Completed),
            ("item-image", ToolStatus::Completed),
        ] {
            let Part::Tool(call) = completed
                .messages
                .iter()
                .find(|message| message.id.as_str() == id)
                .and_then(|message| message.parts.first())
                .unwrap()
            else {
                panic!("{id} maps to a tool part");
            };
            assert_eq!(call.status, expected, "{id} settles when completed");
        }
        let Part::Compaction(fact) = completed
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-compaction")
            .and_then(|message| message.parts.first())
            .unwrap()
        else {
            panic!("item-compaction maps to a compaction part");
        };
        assert_eq!(fact.status, CompactionStatus::Completed);
    }

    /// A delta may arrive before its `item/started` (a resumed stream need not
    /// replay the start). The start folds over the accumulated text instead of
    /// erasing what the server already streamed.
    #[test]
    fn a_start_after_a_delta_preserves_the_delta() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            AGENT_DELTA,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-agent",
                "delta": "Hello",
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                // A late start with non-empty text must still be replay
                // metadata only: the deltas already folded are authoritative.
                "item": { "type": "agentMessage", "id": "item-agent", "text": "FROM START" },
            }),
        );
        projection.apply(
            AGENT_DELTA,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-agent",
                "delta": " world",
            }),
        );
        let transcript = projection.transcript();
        assert_eq!(
            transcript
                .messages
                .iter()
                .find(|message| message.id.as_str() == "item-agent")
                .unwrap()
                .text(),
            "Hello world",
            "the start must not overwrite an already-applied delta"
        );

        // The same merge keeps command output that arrived before its start.
        projection.apply(
            COMMAND_OUTPUT_DELTA,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-command",
                "delta": "partial output\n",
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_100_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "item-command",
                    "command": "cargo test",
                    "cwd": "/work/cola",
                    "status": "inProgress",
                    "aggregatedOutput": null,
                    "exitCode": null,
                },
            }),
        );
        let transcript = projection.transcript();
        let Part::Tool(call) = transcript
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-command")
            .and_then(|message| message.parts.first())
            .unwrap()
        else {
            panic!("the command maps to a tool part");
        };
        assert!(
            matches!(call.output.blocks.first(), Some(ContentBlock::Text(text)) if text == "partial output\n"),
            "the start preserved the output delta"
        );
    }

    /// Acceptance 4: a turn that changed files has its Turn Diff and its token
    /// usage on the newest assistant message.
    #[test]
    fn turn_diff_and_token_usage_are_populated_for_a_changed_file_turn() {
        let projection = projected();
        let diff = projection.diff_for(Some("item-user")).expect("the turn's diff");
        assert_eq!(
            diff.stats(),
            TurnDiffStats {
                files: 1,
                additions: 1,
                deletions: 1,
            }
        );
        assert_eq!(diff.0[0].path, "src/lib.rs");
        assert_eq!(diff.0[0].status, "modified");
        assert!(diff.0[0].patch.contains("@@ -1 +1 @@"));

        let transcript = projection.transcript();
        let usage = transcript
            .messages
            .iter()
            .find_map(|message| message.tokens.clone())
            .expect("token usage rides the turn's newest assistant message");
        assert_eq!(usage.total, 12_345);
        assert_eq!(usage.cache_read, 8_000);
        assert_eq!(usage.output, 900);
        assert_eq!(
            projection.model_context_window(),
            Some(128_000),
            "the context window comes from the usage notification"
        );

        // The completed turn carries a terminal step finish, so the neutral
        // turn view can see it complete without a server-status read.
        let newest = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("an assistant message");
        assert!(
            newest
                .parts
                .iter()
                .any(|part| matches!(part, Part::StepFinish(finish) if finish.reason == FinishReason::Stop))
        );
    }

    /// A read after `turn/completed` is stable: the live flag clears and a
    /// second read is byte-identical.
    #[test]
    fn a_completed_projection_is_stable_and_not_live() {
        let projection = projected();
        assert!(!projection.is_live());
        assert_eq!(projection.transcript().messages, projection.transcript().messages);
        let transcript = projection.transcript();
        let agent = transcript
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-agent")
            .unwrap();
        assert!(agent.time.unwrap().completed.is_some());
    }

    /// A lagged subscription states the gap, and a successful `thread/read`
    /// resync clears it while dropping nothing: the rebuilt projection has one
    /// item per turn item, not the live items plus the history copies.
    #[test]
    fn a_lagged_projection_states_the_gap_and_a_resync_rebuilds_it() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(&mut projection, &recording());
        projection.mark_incomplete();
        assert!(projection.transcript().truncated, "the gap is visible");

        let history = json!([{
            "id": "turn-1",
            "status": "completed",
            "startedAt": 1_700_000_000,
            "completedAt": 1_700_000_002,
            "error": null,
            "items": [
                {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "Fix the build", "textElements": [] }]
                },
                { "type": "agentMessage", "id": "item-agent", "text": "Done." }
            ]
        }]);
        // The gap may have dropped the ending while a stale `active` stayed
        // cached; the replayed history proves the turn is over.
        projection.set_observed_status(Some(ThreadStatus::Active));
        projection.resync(history.as_array().unwrap(), projection.feed_seq + 1);
        assert!(!projection.transcript().truncated, "a resync clears the gap");
        assert_eq!(
            projection.observed_status(),
            Some(ThreadStatus::Idle),
            "the rebuilt history settles a stale active status"
        );

        let transcript = projection.transcript();
        assert_eq!(
            transcript
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["item-user", "item-agent"],
            "history rebuilds the projection, it does not append to it"
        );
        assert_eq!(transcript.messages[1].text(), "Done.");
    }

    /// A reconnect's resync rebuilds the projection from `thread/read`, whose
    /// turn page carries only the TURN's clock. The rebuild must not re-time an
    /// item this process already projected: the card dedupes a Tool Panel by
    /// its whole revision, clock included, so replacing a live `item/started`
    /// clock with the turn's start reads as new content on the next Session
    /// Sync — and on an ended chain that posts the one neutral residual Card
    /// (「📄 还有更新」) for work that never happened.
    #[test]
    fn a_resync_keeps_an_items_own_start_clock() {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[
                json!({
                    "method": "turn/started",
                    "params": {
                        "threadId": "thread-1",
                        "turn": {
                            "id": "turn-1",
                            "status": "inProgress",
                            "startedAt": 1_700_000_000,
                            "completedAt": null,
                            "error": null,
                            "items": []
                        }
                    }
                }),
                json!({
                    "method": "item/started",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "startedAtMs": 1_700_000_000_500i64,
                        "item": {
                            "type": "commandExecution",
                            "id": "item-command",
                            "command": "cargo test",
                            "cwd": "/workspace",
                            "status": "inProgress",
                            "aggregatedOutput": null,
                            "exitCode": null
                        }
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_700i64,
                        "item": {
                            "type": "commandExecution",
                            "id": "item-command",
                            "command": "cargo test",
                            "cwd": "/workspace",
                            "status": "completed",
                            "aggregatedOutput": "ok",
                            "exitCode": 0
                        }
                    }
                }),
            ],
        );
        let before = projected_tool(&projection, "item-command");
        assert_eq!(
            before.started_at,
            Some(1_700_000_000_500),
            "the live item/started clock is what the card rendered"
        );

        let history = json!([{
            "id": "turn-1",
            "status": "completed",
            "startedAt": 1_700_000_000,
            "completedAt": 1_700_000_001,
            "error": null,
            "items": [{
                "type": "commandExecution",
                "id": "item-command",
                "command": "cargo test",
                "cwd": "/workspace",
                "status": "completed",
                "aggregatedOutput": "ok",
                "exitCode": 0
            }]
        }]);
        projection.resync(history.as_array().unwrap(), projection.feed_seq + 1);

        let after = projected_tool(&projection, "item-command");
        assert_eq!(
            after, before,
            "a resync must leave the projected call — clock included — identical"
        );
    }

    /// A projection whose completed live MCP item rendered the full image
    /// result, for the issue #1495 resync tests.
    fn live_completed_mcp_projection(arguments: &Value, live_result: &Value) -> ThreadProjection {
        let mut projection = ThreadProjection::new("thread-1");
        replay(
            &mut projection,
            &[
                json!({
                    "method": "item/started",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "startedAtMs": 1_700_000_000_500i64,
                        "item": {
                            "type": "mcpToolCall",
                            "id": "item-mcp",
                            "server": "cua_repl",
                            "tool": "js",
                            "status": "inProgress",
                            "arguments": arguments,
                            "result": null,
                            "error": null
                        }
                    }
                }),
                json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": "thread-1",
                        "turnId": "turn-1",
                        "completedAtMs": 1_700_000_000_700i64,
                        "item": {
                            "type": "mcpToolCall",
                            "id": "item-mcp",
                            "server": "cua_repl",
                            "tool": "js",
                            "status": "completed",
                            "arguments": arguments,
                            "result": live_result,
                            "error": null
                        }
                    }
                }),
            ],
        );
        projection
    }

    /// One persisted turn carrying [`live_completed_mcp_projection`]'s item
    /// with the given truncation preview result, in the requested turn state.
    fn persisted_mcp_turn(status: &str, arguments: &Value, preview: &Value) -> Value {
        json!([{
            "id": "turn-1",
            "status": status,
            "startedAt": 1_700_000_000,
            "completedAt": (status != "inProgress").then_some(1_700_000_001),
            "error": null,
            "items": [{
                "type": "mcpToolCall",
                "id": "item-mcp",
                "server": "cua_repl",
                "tool": "js",
                "status": "completed",
                "arguments": arguments,
                "result": preview,
                "error": null
            }]
        }])
    }

    /// Issue #1495: Codex's rollout persistence caps a large MCP result by
    /// replacing it with one text preview block (the serialized result cut in
    /// the middle). A resync that rebuilt a completed live image result from
    /// that lossy history would change its ToolCall revision and make the card
    /// treat already-rendered work as new content. The live completed result
    /// must survive the resync unchanged.
    #[test]
    fn a_resync_keeps_a_completed_mcp_result_when_history_has_a_truncation_preview() {
        let arguments = json!({ "code": "await sky.get_window_state()" });
        let (live_result, preview) = crate::codex::test_server::large_mcp_result_fixture();
        let mut projection = live_completed_mcp_projection(&arguments, &live_result);
        let before = projected_tool(&projection, "item-mcp");
        assert_eq!(
            before.output.raw,
            Some(live_result),
            "the live result is what the card rendered"
        );

        let history = persisted_mcp_turn("completed", &arguments, &preview);
        projection.resync(history.as_array().unwrap(), projection.feed_seq + 1);

        let after = projected_tool(&projection, "item-mcp");
        assert_eq!(
            after, before,
            "a persisted truncation preview must not rewrite the already-rendered MCP result"
        );
    }

    /// The issue's long computer-use turn is still `inProgress` when the
    /// detached/Lagged resync runs: an earlier tool call in that live turn is
    /// already completed live, but history seeds every item of an in-progress
    /// turn as not-yet-completed. The live completed result still wins over
    /// the persisted preview and its completed state survives.
    #[test]
    fn a_resync_keeps_a_live_mcp_result_in_an_in_progress_turn() {
        let arguments = json!({ "code": "await sky.get_window_state()" });
        let (live_result, preview) = crate::codex::test_server::large_mcp_result_fixture();
        let mut projection = live_completed_mcp_projection(&arguments, &live_result);
        let before = projected_tool(&projection, "item-mcp");

        let history = persisted_mcp_turn("inProgress", &arguments, &preview);
        projection.resync(history.as_array().unwrap(), projection.feed_seq + 1);

        let after = projected_tool(&projection, "item-mcp");
        assert_eq!(
            after, before,
            "an in-progress turn's preview must not rewrite the live completed MCP result"
        );
        assert!(
            !projection.transcript().truncated,
            "the resync still completes while preserving the live result"
        );

        replay(
            &mut projection,
            &[json!({
                "method": "item/started",
                "params": {
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "startedAtMs": 1_700_000_000_400i64,
                    "item": {
                        "type": "mcpToolCall",
                        "id": "item-mcp",
                        "server": "cua_repl",
                        "tool": "js",
                        "status": "inProgress",
                        "arguments": arguments,
                        "result": null,
                        "error": null
                    }
                }
            })],
        );
        assert_eq!(
            projected_tool(&projection, "item-mcp"),
            before,
            "a late queued item/started must not downgrade the restored completed result"
        );
    }

    /// Codex's persisted preview has two shapes: the serialized JSON result
    /// truncated in the middle with a character marker, or a plain-output
    /// preview headed `Truncated tool output:`.
    #[test]
    fn persisted_mcp_preview_detection_matches_both_codex_shapes() {
        assert!(
            mcp_result_is_persisted_preview(&json!({
                "content": [{
                    "type": "text",
                    "text": "{\"content\":[{\"type\":\"image\",\"data\":\"AAAA…1127 chars truncated…AAAA\"}]}"
                }],
                "isError": false
            })),
            "the serialized middle-truncated preview is recognized"
        );
        assert!(
            mcp_result_is_persisted_preview(&json!({
                "content": [{ "type": "text", "text": "Truncated tool output:\nlarge output" }],
                "isError": true
            })),
            "the plain-output preview is recognized"
        );
    }

    /// A live result keeps its real blocks and `_meta`, so it must not be
    /// mistaken for a persisted truncation preview even when its text happens
    /// to mention the marker.
    #[test]
    fn a_live_mcp_result_is_not_a_persisted_preview() {
        assert!(
            !mcp_result_is_persisted_preview(&json!({
                "content": [{
                    "type": "text",
                    "text": "…1127 chars truncated… mention inside real output"
                }],
                "_meta": { "codex/nodeReplExecutionDurationMs": 1 }
            })),
            "a live result carrying `_meta` is not a preview"
        );
        assert!(
            !mcp_result_is_persisted_preview(&json!({
                "content": [{ "type": "image", "data": "AAAA", "mimeType": "image/jpeg" }],
                "isError": false
            })),
            "a live rich result with an image block is not a preview"
        );
        assert!(
            !mcp_result_is_persisted_preview(&json!({
                "content": [{
                    "type": "text",
                    "text": "…1127 chars truncated… mention inside real output"
                }],
                "structuredContent": { "count": 1 }
            })),
            "a live result carrying `structuredContent` is not a preview"
        );
    }

    /// Ticket #880 review finding: the status watcher and the thread subscriber
    /// are separate tasks over one broadcast. A status the watcher dequeued
    /// before a history resync must not write after it — the page's receipt
    /// boundary is recorded even when the page writes no status of its own.
    #[test]
    fn a_status_older_than_the_replayed_page_cannot_resurrect_a_live_run() {
        let mut projection = ThreadProjection::new("thread-1");
        let history = json!([{
            "id": "turn-1",
            "status": "completed",
            "startedAt": 1_700_000_000,
            "completedAt": 1_700_000_002,
            "error": null,
            "items": []
        }]);
        // The connection received `active` as notification 5, but its watcher
        // has not run yet. The page read at that boundary proves the turn over.
        projection.resync(history.as_array().unwrap(), 5);
        projection.set_observed_status_at(Some(ThreadStatus::Active), 5);
        assert_ne!(
            projection.observed_status(),
            Some(ThreadStatus::Active),
            "a status at the page's own boundary is stale"
        );

        // A status received after the page is newer and still applies.
        projection.set_observed_status_at(Some(ThreadStatus::Active), 6);
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Active));
    }

    /// A closed or lagged connection cannot vouch for its cached status, and a
    /// status that was already queued behind the boundary must not restore it.
    #[test]
    fn a_cleared_status_drops_queued_older_ones() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.set_observed_status_at(Some(ThreadStatus::Idle), 5);
        projection.clear_observed_status_at(7);
        assert_eq!(projection.observed_status(), None);
        projection.set_observed_status_at(Some(ThreadStatus::Active), 6);
        assert_eq!(
            projection.observed_status(),
            None,
            "a queued status older than the clear is dropped"
        );
        projection.set_observed_status_at(Some(ThreadStatus::Active), 8);
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Active));
    }

    /// The `item/*` wire vocabulary is this module's alone: no file outside the
    /// adapter may name a notification this read model consumes.
    #[test]
    fn the_item_wire_names_do_not_leak_outside_the_adapter() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for path in rust_sources(&root) {
            let relative = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if relative.starts_with("codex/") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read a source file");
            for method in [
                ITEM_STARTED,
                ITEM_COMPLETED,
                AGENT_DELTA,
                REASONING_SUMMARY_DELTA,
                REASONING_TEXT_DELTA,
                COMMAND_OUTPUT_DELTA,
                FILE_CHANGE_PATCH_UPDATED,
                FILE_CHANGE_OUTPUT_DELTA,
                MCP_PROGRESS,
                PLAN_DELTA,
                TURN_STARTED,
                TURN_COMPLETED,
                TURN_DIFF_UPDATED,
                TOKEN_USAGE_UPDATED,
            ] {
                assert!(
                    !source.contains(method),
                    "`{method}` leaked out of the adapter into src/{relative}"
                );
            }
        }
    }

    /// The id rule: an item the server did not id is not projected, and two
    /// completions of one server id replace rather than append.
    #[test]
    fn an_item_without_a_server_id_is_never_invented_and_a_repeat_replaces_it() {
        let mut projection = ThreadProjection::new("thread-1");
        assert!(projection.apply(
            ITEM_COMPLETED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "completedAtMs": 10,
                "item": { "type": "agentMessage", "text": "no id here" }
            })
        ));
        assert!(
            projection.transcript().messages.is_empty(),
            "an id-less item must not become a message"
        );

        for completed in [10, 20] {
            projection.apply(
                ITEM_COMPLETED,
                &json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": completed,
                    "item": { "type": "agentMessage", "id": "item-a", "text": "one" }
                }),
            );
        }
        let transcript = projection.transcript();
        assert_eq!(transcript.messages.len(), 1);
        assert_eq!(transcript.messages[0].id.as_str(), "item-a");
    }

    /// Ticket #880 acceptance 5: a terminal `error` notification is the turn's
    /// ending even when no `turn/completed` follows. The card reads the failure
    /// from the transcript's newest assistant message and settles instead of
    /// hanging on a run the server has abandoned.
    #[test]
    fn a_terminal_error_settles_the_live_turn_with_its_text() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": "item-agent", "text": "" }
            }),
        );
        projection.apply(
            AGENT_DELTA,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-agent",
                "delta": "partial"
            }),
        );
        assert!(projection.is_live());

        projection.apply(
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "error": { "message": "401 unauthorized" },
                "willRetry": false
            }),
        );

        assert!(!projection.is_live(), "a terminal error ends the turn");
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Idle));
        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("turn anchor");
        let turn = transcript.turn_for_user(&anchor);
        assert_eq!(
            turn.error.as_ref().map(|error| error.message.as_str()),
            Some("401 unauthorized")
        );
        assert!(turn.complete, "the failure is a terminal ending");
        assert_eq!(
            transcript.settle(Some(&anchor)),
            crate::backend::TurnSettle::Failed("401 unauthorized".into())
        );
    }

    /// Ticket #880 acceptance 5, the harder shape: a terminal error that lands
    /// before any assistant item still reaches the neutral read. The card reads
    /// a turn's failure from its newest assistant message, so the read model
    /// gives the failed turn a stable synthetic one (keyed by the server's turn
    /// id) rather than dropping the text.
    #[test]
    fn a_terminal_error_before_an_assistant_item_keeps_its_text() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply_at(
            7,
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "error": { "message": "401 unauthorized" },
                "willRetry": false
            }),
        );

        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("the turn anchor");
        let turn = transcript.turn_for_user(&anchor);
        assert_eq!(
            turn.error.as_ref().map(|error| error.message.as_str()),
            Some("401 unauthorized")
        );
        assert!(turn.complete, "the synthetic failure ends the turn");
        assert_eq!(
            transcript.settle(Some(&anchor)),
            crate::backend::TurnSettle::Failed("401 unauthorized".into())
        );

        // The synthetic message is a stable projection of the turn, never an
        // appended duplicate: two reads are identical.
        let synthetic = transcript
            .messages
            .iter()
            .find(|message| message.id.as_str() == "cola:turn-error:turn-1")
            .expect("the failure is exposed");
        assert!(synthetic.text().is_empty(), "it carries no invented content");
        let second = projection.transcript();
        assert_eq!(
            second
                .messages
                .iter()
                .map(|message| (message.id.clone(), message.error.clone()))
                .collect::<Vec<_>>(),
            transcript
                .messages
                .iter()
                .map(|message| (message.id.clone(), message.error.clone()))
                .collect::<Vec<_>>(),
            "a re-read reproduces the same synthetic message"
        );
    }

    /// AC3 (ADR-0120, #1239): Codex states an interruption as a TURN STATUS, not
    /// an error, so an `interrupted` turn with no error text would otherwise read
    /// clean and settle ✅. The read model maps the status onto the same neutral
    /// `Aborted` error the other clients' `aborted` step produces, so the ending
    /// table settles it Interrupted.
    #[test]
    fn an_interrupted_turn_maps_onto_the_neutral_aborted_error() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": "item-agent", "text": "halfway" }
            }),
        );
        // The server interrupts the turn: a status, and no `error` object at all.
        projection.apply(
            TURN_COMPLETED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "interrupted", "completedAt": 1_700_000_002_i64 }
            }),
        );

        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("turn anchor");
        let turn = transcript.turn_for_user(&anchor);
        let error = turn
            .error
            .expect("an interrupted turn records the neutral aborted error");
        assert_eq!(error.kind, crate::backend::MessageErrorKind::Aborted);
        assert!(
            turn.complete,
            "the interrupted turn takes the terminal step finish"
        );
        assert_eq!(
            transcript.settle(Some(&anchor)),
            crate::backend::TurnSettle::Failed(crate::backend::MessageError::aborted("interrupted")),
            "the turn ends on an Aborted failure, never the clean true end"
        );

        // A REAL Codex error keeps its own message and is not an interruption.
        let mut failed = ThreadProjection::new("thread-1");
        failed.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        failed.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        failed.apply(
            TURN_COMPLETED,
            &json!({
                "threadId": "thread-1",
                "turn": {
                    "id": "turn-1",
                    "status": "failed",
                    "completedAt": 1_700_000_002_i64,
                    "error": { "message": "401 unauthorized" }
                }
            }),
        );
        let transcript = failed.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("turn anchor");
        let error = transcript
            .turn_for_user(&anchor)
            .error
            .expect("a failed turn records its error");
        assert_eq!(
            error.kind,
            crate::backend::MessageErrorKind::Other("unknown".to_string()),
            "a Codex error has no type, so it is an unclassified failure"
        );
        assert_eq!(error.message, "401 unauthorized");
    }

    /// AC3 at the CARD seam (#1239): the transcript this projection produces for
    /// an interrupted turn is what the bridge actually renders, and it renders
    /// 已中断 with Continue — never ✅. The unit test above pins the neutral
    /// read; this one pins the ending the read produces.
    #[tokio::test]
    async fn an_interrupted_codex_turn_renders_the_interrupted_card() {
        use crate::bridge::tests::drain::{ctx, scripted_app, wait_for_card_header};
        use crate::bridge::turn::Turn;
        use crate::feishu::card::CardState;

        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "clientId": "msg_cola_anchor",
                    "content": [{ "type": "text", "text": "跑一下 CI" }]
                }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": "item-agent", "text": "做到一半的内容" }
            }),
        );
        projection.apply(
            TURN_COMPLETED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "interrupted", "completedAt": 1_700_000_002_i64 }
            }),
        );

        let (_dir, app, _backend, platform) = scripted_app(
            vec![projection.transcript()],
            Some(crate::backend::types::SessionStatus::Idle),
        )
        .await;
        Turn::run(&app.turn_handles(), ctx("ses_test", "跑一下 CI"))
            .await
            .unwrap();

        wait_for_card_header(&platform, "已中断").await;
        assert_eq!(
            Turn::card_state(&app.cards_handle(), "ses_test").await,
            Some(CardState::Interrupted),
            "an interrupted Codex turn ends Interrupted, not Done"
        );
        let card = platform.updated_cards().await.last().cloned().unwrap();
        assert_eq!(crate::bridge::test_support::card_header(&card), "⏸ 已中断");
        assert!(
            crate::bridge::test_support::card_buttons(&card)
                .iter()
                .any(|button| button["value"]["action"] == "continue"),
            "the interrupted card offers Continue: {card}"
        );
    }

    /// The retrying shape of the same notification is NOT an ending: the
    /// server schedules another attempt, so the turn stays live and its card
    /// keeps streaming.
    #[test]
    fn a_retrying_error_keeps_the_turn_live() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": "item-agent", "text": "working" }
            }),
        );
        projection.apply(
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "error": { "message": "stream disconnected" },
                "willRetry": true
            }),
        );
        assert!(projection.is_live(), "a retry keeps the run live");
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Active));
        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("the turn anchor");
        assert_eq!(
            transcript.turn_for_user(&anchor).error,
            None,
            "a retrying error is not the turn's failure"
        );
        assert!(
            !matches!(
                transcript.settle(Some(&anchor)),
                crate::backend::TurnSettle::Failed(_)
            ),
            "the card must not take the retry's text as a terminal failure"
        );
    }

    /// Ticket #880 re-review: an `error` notification mid-turn settles the card
    /// even when the server scoped it to the thread rather than the turn. The
    /// live run is the one it abandoned, so its text lands on that turn and the
    /// projection stops reporting a live run instead of hanging on one.
    #[test]
    fn a_thread_scoped_terminal_error_settles_the_live_turn() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_001_000_i64,
                "item": { "type": "agentMessage", "id": "item-agent", "text": "working" }
            }),
        );
        assert!(projection.is_live());

        projection.apply(
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "error": { "message": "401 unauthorized" },
                "willRetry": false
            }),
        );

        assert_eq!(
            projection.live_turn(),
            None,
            "the abandoned run is no longer live"
        );
        assert!(!projection.is_live());
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Idle));
        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("turn anchor");
        let turn = transcript.turn_for_user(&anchor);
        assert_eq!(
            turn.error.as_ref().map(|error| error.message.as_str()),
            Some("401 unauthorized")
        );
        assert!(turn.complete, "the failure is a terminal ending");
        assert_eq!(
            transcript.settle(Some(&anchor)),
            crate::backend::TurnSettle::Failed("401 unauthorized".into())
        );

        // A second read is the same settled turn, not a re-opened one.
        let second = projection.transcript();
        assert!(!projection.is_live());
        assert_eq!(
            second
                .turn_for_user(&anchor)
                .error
                .as_ref()
                .map(|error| error.message.as_str()),
            Some("401 unauthorized")
        );
    }

    /// The retrying shape of a thread-scoped error is not an ending either:
    /// the check comes before the turn is resolved, so the live turn stands.
    #[test]
    fn a_thread_scoped_retrying_error_keeps_the_turn_live() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_STARTED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "startedAtMs": 1_700_000_000_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-user",
                    "content": [{ "type": "text", "text": "go" }]
                }
            }),
        );
        projection.apply(
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "error": { "message": "stream disconnected" },
                "willRetry": true
            }),
        );

        assert_eq!(projection.live_turn(), Some("turn-1"));
        assert!(projection.is_live(), "a retry keeps the run live");
        assert_eq!(projection.observed_status(), Some(ThreadStatus::Active));
        let transcript = projection.transcript();
        let anchor = transcript
            .newest_user()
            .and_then(|user| user.anchor())
            .expect("the turn anchor");
        assert_eq!(
            transcript.turn_for_user(&anchor).error,
            None,
            "a retrying error is not the turn's failure"
        );
    }

    /// A terminal error with no turn at all is the thread's, not a run's: it
    /// settles no turn and invents no phantom one for the next read.
    #[test]
    fn a_thread_level_terminal_error_without_a_live_turn_invents_no_turn() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            ERROR_NOTIFICATION,
            &json!({
                "threadId": "thread-1",
                "error": { "message": "no credential" },
                "willRetry": false
            }),
        );

        assert!(!projection.is_live());
        assert_eq!(projection.live_turn(), None);
        let transcript = projection.transcript();
        assert!(
            transcript.messages.is_empty(),
            "a thread-level error is not a turn's failure"
        );
        assert!(
            projection.diff_for(None).is_none(),
            "no phantom turn was created for the thread-level error"
        );
    }

    /// The status family is not transcript content: a stray broadcast routed to
    /// a subscription is ignored rather than folded into the read.
    #[test]
    fn a_status_notification_does_not_pollute_the_transcript() {
        let mut projection = ThreadProjection::new("thread-1");
        assert!(!projection.apply(
            "thread/status/changed",
            &json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] }
            })
        ));
        assert!(projection.transcript().messages.is_empty());
    }

    /// Ticket #880 acceptance 3: the compaction's message identity and server
    /// time are what the Rendered Cursor remembers, so the projection must
    /// rebuild them identically from persisted history after a restart. The
    /// card then skips the position and the row renders once, on the card that
    /// owns it.
    #[test]
    fn a_compaction_keeps_its_position_across_a_restart_resync() {
        let mut projection = ThreadProjection::new("thread-1");
        projection.apply(
            TURN_STARTED,
            &json!({
                "threadId": "thread-1",
                "turn": { "id": "turn-1", "status": "inProgress", "startedAt": 1_700_000_000_i64 }
            }),
        );
        projection.apply(
            ITEM_COMPLETED,
            &json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_002_000_i64,
                "item": { "type": "contextCompaction", "id": "item-compaction" }
            }),
        );
        let before = projection.transcript();
        let carried = before
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-compaction")
            .expect("the live projection carries the compaction");
        assert_eq!(
            carried.role,
            MessageRole::Other("compaction".to_string()),
            "a compaction is a session fact, not an assistant answer"
        );
        assert!(matches!(
            carried.parts.first(),
            Some(Part::Compaction(fact)) if fact.status == CompactionStatus::Completed
        ));
        let created = carried.time.expect("the message's server time").created;

        // The restart path: rebuild from `thread/turns/list`'s persisted turns.
        projection.resync(
            &[json!({
                "id": "turn-1",
                "status": "completed",
                "startedAt": 1_700_000_000,
                "completedAt": 1_700_000_002,
                "error": null,
                "items": [{ "type": "contextCompaction", "id": "item-compaction" }]
            })],
            projection.feed_seq + 1,
        );

        let after = projection.transcript();
        let rebuilt = after
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-compaction")
            .expect("the resync rebuilds the same compaction identity");
        assert_eq!(
            rebuilt.time.expect("the rebuilt message's time").created,
            created,
            "the server time the Rendered Cursor keys on is stable"
        );
        assert!(matches!(
            rebuilt.parts.first(),
            Some(Part::Compaction(fact)) if fact.status == CompactionStatus::Completed
        ));

        // The compaction is not an answer: the turn's completion and error do
        // not ride it.
        let anchor = crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("item-compaction"),
            created_ms: created,
        };
        assert!(
            after.turn_for_user(&anchor).messages.is_empty(),
            "a compaction never joins the Turn's assistant window"
        );
    }

    fn rust_sources(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut sources = Vec::new();
        for entry in std::fs::read_dir(directory).expect("read src") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                sources.extend(rust_sources(&path));
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                sources.push(path);
            }
        }
        sources
    }

    #[test]
    fn a_parse_of_the_recorded_diff_splits_added_and_deleted_files() {
        let diff = "diff --git a/new.rs b/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n\
                    diff --git a/gone.rs b/gone.rs\ndeleted file mode 100644\n--- a/gone.rs\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n";
        let parsed = parse_unified_diff(diff);
        assert_eq!(parsed.0.len(), 2);
        assert_eq!(parsed.0[0].path, "new.rs");
        assert_eq!(parsed.0[0].status, "added");
        assert_eq!(parsed.0[0].additions, 2);
        assert_eq!(parsed.0[1].status, "deleted");
        assert_eq!(parsed.0[1].deletions, 1);
    }

    /// Codex's `fileChange` can repeat one path across `changes[]`; the read
    /// model merges them adapter-side (the card's re-merge is a safety net),
    /// so the detail and its `locations` carry one entry per file.
    #[test]
    fn a_repeated_file_change_path_is_merged_in_the_read_model() {
        let call = tool_for_conformance(&json!({
            "type": "fileChange",
            "id": "item-file-repeated",
            "changes": [
                {"path": "a.rs", "kind": {"type": "update"}, "diff": "@@ -1 +1 @@\n-a\n+b"},
                {"path": "a.rs", "kind": {"type": "update"}, "diff": "@@ -10 +10 @@\n-c\n+d"}
            ]
        }));
        let ToolDetail::FileEdits(edits) = &call.detail else {
            panic!("a fileChange is a FileEdits detail");
        };
        assert_eq!(edits.len(), 1, "one path, one merged edit");
        assert_eq!(call.locations.len(), 1, "and one location");
    }

    /// ADR-0142: `thread/settings/updated` folds into the ordered Thread
    /// Settings fact by receipt sequence; an older sequence cannot overwrite a
    /// newer one, and missing fields stay unknown.
    #[test]
    fn thread_settings_updates_are_ordered_by_receipt_sequence() {
        let mut projection = ThreadProjection::new("thread-1");
        let update = |approval: Option<&str>, sandbox: Option<Value>| {
            let mut settings = json!({});
            if let Some(approval) = approval {
                settings["approvalPolicy"] = json!(approval);
            }
            if let Some(sandbox) = sandbox {
                settings["sandboxPolicy"] = sandbox;
            }
            json!({ "threadId": "thread-1", "threadSettings": settings })
        };
        assert!(projection.apply_at(
            10,
            SETTINGS_UPDATED,
            &update(Some("on-request"), Some(json!({ "type": "workspaceWrite" }))),
        ));
        assert_eq!(
            projection.thread_settings(),
            Some(ObservedThreadSettings {
                approval_policy: Some("on-request"),
                sandbox: Some("workspace-write"),
            })
        );
        assert!(projection.apply_at(
            5,
            SETTINGS_UPDATED,
            &update(Some("untrusted"), Some(json!("read-only"))),
        ));
        assert_eq!(
            projection.thread_settings(),
            Some(ObservedThreadSettings {
                approval_policy: Some("on-request"),
                sandbox: Some("workspace-write"),
            }),
            "an older sequence is ignored"
        );
        assert!(projection.apply_at(
            11,
            SETTINGS_UPDATED,
            &update(Some("never"), Some(json!("danger-full-access"))),
        ));
        assert_eq!(
            projection.thread_settings(),
            Some(ObservedThreadSettings {
                approval_policy: Some("never"),
                sandbox: Some("danger-full-access"),
            }),
            "the later sequence wins"
        );
        // A model-only broadcast (neither setting key carried) preserves the
        // known settings instead of replacing them with unknown defaults.
        assert!(projection.apply_at(
            12,
            SETTINGS_UPDATED,
            &json!({
                "threadId": "thread-1",
                "threadSettings": { "model": "gpt-5", "modelProvider": "openai" },
            }),
        ));
        assert_eq!(
            projection.thread_settings(),
            Some(ObservedThreadSettings {
                approval_policy: Some("never"),
                sandbox: Some("danger-full-access"),
            }),
            "a model-only settings broadcast preserves the known mode"
        );
        // A field carried as null or with an unrecognised value becomes
        // unknown; the other absent field still preserves its value.
        assert!(projection.apply_at(
            13,
            SETTINGS_UPDATED,
            &json!({
                "threadId": "thread-1",
                "threadSettings": { "approvalPolicy": null, "sandboxPolicy": "future-mode" },
            }),
        ));
        assert_eq!(
            projection.thread_settings(),
            Some(ObservedThreadSettings::default()),
            "explicit null and unrecognised values stay unknown"
        );

        // A history resync does not carry settings: clear any cached fact so a
        // dropped settings broadcast cannot remain current after recovery.
        assert!(projection.apply_at(
            14,
            SETTINGS_UPDATED,
            &update(Some("never"), Some(json!({ "type": "dangerFullAccess" }))),
        ));
        projection.resync(&[], 15);
        assert_eq!(
            projection.thread_settings(),
            None,
            "resync clears the cached mode fact instead of keeping a stale value"
        );
    }
}
