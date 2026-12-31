//! Narrow handles (spec #298, tickets A1/B): per-concern views over the state
//! the coordinator owns.
//!
//! [`SharedCore`](crate::bridge::core::SharedCore) stays the aggregate root and
//! the one construction point; a flow receives only the handles it uses, so its
//! dependencies — and the locks it may take — are visible at its interface.
//! Handles delegate to the existing stores ([`SessionStore`], the card-handle
//! registry, the request flows); they never duplicate state.
//!
//! Each handle documents the locks it owns and the ordering those locks obey
//! (see the type-level docs below); a bundle is just a named combination of
//! handles plus the two adapters, and carries no locks of its own.
//!
//! Bundles in use:
//!
//! - [`FlowHandles`] — the four per-concern handles plus the backend and the
//!   platform: the request flow and the external-message flow run on it.
//! - [`SnapshotHandles`] — the read-side subset a Session Snapshot gather
//!   needs.
//! - [`TopicHandles`] — [`FlowHandles`] plus the external flow the topic
//!   opening settles an adopted snapshot through.
//! - [`CommandHandles`] — [`FlowHandles`] plus the question flow (the `/mcp`
//!   Location Form reads), the turn config (the default session directory) and
//!   the external flow the adoption tails settle through.
//! - [`TurnHandles`] — the Turn's bundle (A1).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use indexmap::IndexMap;
use tokio::sync::Mutex;

use crate::bridge::card_handles::CardHandles;
pub(crate) mod card_map;
use crate::bridge::core::{CoverTitle, SESSION_INFO_TIMEOUT, SETTLING_CLAIM_TTL, SessionListCache};
use crate::bridge::message_pins::MessagePins;
use crate::bridge::reminder::ReminderState;
use crate::bridge::request::flow::RequestFlow;
use crate::bridge::request::kind::InteractionKind;
use crate::bridge::session::{PendingEntry, SessionSettings, SessionStore, WorktreeAdjust};
use crate::bridge::turn::{CollectReason, Turn};
use crate::config::{SessionEntry, ThreadKey};
use crate::feishu;

/// The session map, the session-list cache its write paths invalidate, and the
/// settings/model resolution the conversation reads.
///
/// The store and cache travel together because a create/remove/activate changes
/// what `/switch` must show; a caller that only reads sessions still
/// goes through the same handle. The settings ladder lives here too because
/// every rung (a persisted override, the server-recorded model) is read from
/// the same store.
///
/// **Locks owned:** the `store` mutex (the persisted [`SessionStore`]) and the
/// private list-cache mutex. The two are never held at once — a write takes the
/// store lock, drops it, then clears the cache — so no ordering between them
/// can invert. Every accessor clones what it needs out of the store and
/// releases it before returning.
/// The refusal shown when a Pending Session declaration arrives while a
/// Client switch froze declarations.
pub(crate) const PENDING_DECLARATION_FROZEN_TEXT: &str =
    "♻️ 正在切换 Agent Client，暂不能声明新的待建会话，请稍后再试。";

#[derive(Clone)]
pub(crate) struct SessionsHandle {
    pub(crate) store: Arc<Mutex<SessionStore>>,
    /// The Client-switch declaration freeze flag (ADR-0145): Pending
    /// declarations are refused while it is set, so none can land between a
    /// switch's clear_pendings and the process restart. `/restart-runtime`
    /// leaves it clear.
    declarations_frozen: Arc<std::sync::atomic::AtomicBool>,
    /// The per-session model/thinking-level serialization points (issue #910):
    /// the `/model` and `/think` writes take their session's gate and re-read
    /// before writing, so a delayed pick cannot overwrite a switch's model.
    pub(crate) session_gates: crate::bridge::session_gates::SessionGates,
    /// The 30 s query-keyed session-list cache (`/switch`/`/attach`/`/sub`),
    /// invalidated by the write paths below. Private:
    /// [`Self::cached_session_list`] and [`Self::invalidate_cache`] are the
    /// accessors.
    cache: Arc<Mutex<HashMap<crate::backend::types::SessionListQuery, SessionListCache>>>,
    /// `[bridge] default_auto_accept` (#513): the Auto-Accept flag every
    /// session cola CREATES starts with. Adoption paths never read it — an
    /// existing session keeps its own state.
    default_auto_accept: bool,
}

/// The result of applying a settings pick (`/model`, `/think`, `/agent`): one
/// code path mirrors it locally and — on a generation whose selection is
/// durable (V2) — switches the session server-side, so the two can never
/// half-land differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickOutcome {
    /// The pick landed.
    Applied {
        /// The `/think` variant a model pick cleared (ADR-0020), if any.
        cleared_variant: Option<String>,
    },
    /// The conversation has no target session (no mapping, no Pending Session).
    NoTarget,
    /// A durable session has no resolvable model, so a variant pick cannot be
    /// attached; nothing was written (the pick could never apply).
    NoModel,
    /// A durable session's agent reset found no default agent to switch to;
    /// nothing was written.
    NoDefaultAgent,
    /// The write was refused because the target moved under the read: a newer
    /// pick, a materialising session, a remapped chat or a pending that
    /// vanished (issue #910). Nothing was written; the surface must say so and
    /// never claim the pick.
    StateChanged,
}

/// A pick result turned into what a surface renders: the applied payload, or
/// the one failure phrasing every surface shares (text reply and card toast).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickReply {
    Applied { cleared_variant: Option<String> },
    Failed(String),
}

/// Classify a pick result for its surface. `noun` names the switched thing in
/// the failure line ("模型" / "思考等级" / "Agent"), `thread_label` decorates
/// the no-session case. All six pick sites (three text commands, three card
/// actions) go through here, so their phrasing cannot drift.
pub(crate) fn classify_pick(
    result: crate::error::Result<PickOutcome>,
    noun: &str,
    thread_label: &str,
) -> PickReply {
    match result {
        Ok(PickOutcome::Applied { cleared_variant }) => PickReply::Applied { cleared_variant },
        Ok(PickOutcome::NoTarget) => PickReply::Failed(format!(
            "⚠️ {thread_label}还没有会话，先用 `/new` 或 `/dir` 创建。"
        )),
        Ok(PickOutcome::NoModel) => {
            PickReply::Failed("⚠️ 无法确定当前模型，请先用 `/model` 选择模型。".to_string())
        }
        Ok(PickOutcome::NoDefaultAgent) => {
            PickReply::Failed("⚠️ 无法确定服务器默认 Agent；请用 `/agent <名字>` 从列表中选择。".to_string())
        }
        Ok(PickOutcome::StateChanged) => PickReply::Failed(
            "⚠️ 会话状态已变化（可能刚切换/创建或有了新的选择），这次操作没有生效，请重试。".to_string(),
        ),
        Err(error) => PickReply::Failed(format!("⚠️ 切换{noun}失败：{error}")),
    }
}

/// What a failed durable switch actually left on the server (issue #910).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchOutcome {
    /// The server holds the attempted selection: the switch landed, only its
    /// answer was lost. Record it as applied.
    Applied,
    /// The server still holds the selection read before the attempt: the
    /// failure is the whole truth.
    Unchanged,
    /// Neither the attempt nor the previous selection (another client moved it,
    /// or the read failed): nothing can be claimed as truth.
    Unknown,
}

/// What a bounded read of the server's own selection established (issue #910):
/// "the server has no model" and "the server did not answer" are different
/// facts, and conflating them would let a lost read pass for an unchanged
/// selection.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ObservedSelection {
    /// The server answered: this is its selection (`None` = no model).
    Observed(Option<crate::backend::types::ModelInfo>),
    /// The read failed or timed out: nothing was established.
    Unknown,
}

impl ObservedSelection {
    fn model(&self) -> Option<&crate::backend::types::ModelInfo> {
        match self {
            ObservedSelection::Observed(model) => model.as_ref(),
            ObservedSelection::Unknown => None,
        }
    }
}

/// Whether two selections name the same provider/model/`/think` level;
/// `None` is "no selection" and equals only itself.
fn same_selection(
    left: Option<&crate::backend::types::ModelInfo>,
    right: Option<&crate::backend::types::ModelInfo>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.provider_id == right.provider_id && left.id == right.id && left.variant == right.variant
        }
        (None, None) => true,
        _ => false,
    }
}

/// A mirror write's outcome as the surface's pick result (issue #910): only an
/// applied write is a pick; every refused arm says the state moved.
fn mirror_verdict(written: crate::bridge::session::MirrorVerdict) -> PickOutcome {
    match written {
        crate::bridge::session::MirrorVerdict::Applied { cleared_variant, .. } => {
            PickOutcome::Applied { cleared_variant }
        }
        crate::bridge::session::MirrorVerdict::Creating
        | crate::bridge::session::MirrorVerdict::Moved
        | crate::bridge::session::MirrorVerdict::Changed => PickOutcome::StateChanged,
    }
}

/// Settle a mirror write's deferred receipt inside the card click's budget
/// (ADR-0089), reported exactly like [`SessionsHandle::declare_pending_until`]
/// reports its own: a failed write is the caller's "保存失败", and a write that
/// outlived the deadline **still lands** — the mutation is already in memory, so
/// the pick answers normally and only a warning records the slow save (never a
/// claimed durable save; the writer settles it, or retries nothing is lost).
async fn settle_mirror(
    outcome: crate::bridge::session::MirrorWriteOutcome,
    deadline: Option<tokio::time::Instant>,
) -> crate::error::Result<crate::bridge::session::MirrorVerdict> {
    if let (Some(receipt), Some(deadline)) = (outcome.deferred, deadline) {
        match receipt.settle_until(deadline).await {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(error.into()),
            None => {
                // The write outlived the callback's bound; it still lands. The
                // model is already in memory, so the next message uses it even
                // though the click's confirmation raced the file.
                tracing::warn!("mirror write still in flight at the card deadline");
            }
        }
    }
    Ok(outcome.written)
}

/// What a `/model` pick's write must still find (issue #910). The decision
/// classifies a target once; the write re-verifies it, so a `/switch` or a
/// `/new` between the two is an honest refusal instead of a record on a target
/// the pick was never classified against.
pub(crate) enum PickTarget {
    /// The thread's live session, by id.
    Live(String),
    /// The thread's Pending Session, identified by the store's pending epoch
    /// ([`crate::bridge::session::SessionStore::pending_epoch_for`]): a pick
    /// there records the **model only**, and the write refuses if `/new`
    /// replaced the pending in the meantime.
    Pending(u64),
}

/// The refusal a pick naming a provider other than the current channel gets
/// (spec #930): a provider is a config fact, changed only by editing the
/// daemon's config and restarting it. Both the card toast and the text
/// `/model` reply use this message.
const PROVIDER_IS_A_CONFIG_FACT: &str = "provider 是配置事实：由 Codex daemon 的 `$CODEX_HOME/config.toml`（`model_provider`）决定，改配置并重启 daemon 才能更换；`/model` 只换当前 provider 下的模型。";

/// Name both sides of a refused provider pick, so the user can see which
/// channel the daemon really runs.
fn provider_refusal(current: &str, picked: &str) -> String {
    format!(
        "{PROVIDER_IS_A_CONFIG_FACT}\n当前 provider：`{current}`；`{picked}` 只能改配置并重启 daemon 后使用。"
    )
}

/// Keep only the model id when the provider fact used during validation has
/// expired. The neutral bucket is accepted by the adapter regardless of the
/// daemon's current channel; the next turn resolves the actual provider.
fn model_spec_for_current_provider_generation(
    backend: &Arc<dyn crate::backend::Backend>,
    provider_fact: Option<&crate::backend::types::ProviderFactSnapshot>,
    model_spec: &str,
) -> (String, bool) {
    crate::backend::parsing::model_spec_for_provider_generation(
        model_spec,
        provider_fact.map(|fact| fact.generation),
        backend.provider_fact_generation(),
        backend.neutral_provider_id(),
        provider_fact.and_then(|fact| fact.provider_id.as_deref()),
    )
}

/// What a `/model` pick needs before it is recorded (spec #930): the card form
/// and the text form (`/model <provider>/<model>`) obey one rule.
pub(crate) enum ModelPickDecision {
    /// A model-only pick (the provider names the current channel, the neutral
    /// `codex` bucket, or is simply unknown): record it for `target`,
    /// re-verified at the write.
    Record {
        target: PickTarget,
        /// The provider and its generation used for prefix validation. When it
        /// is stale at the write, the model is stored through the neutral bucket.
        provider_fact: Option<crate::backend::types::ProviderFactSnapshot>,
    },
    /// The named provider differs from a determinable current channel: say why,
    /// record nothing and send nothing.
    Refuse(String),
}

impl SessionsHandle {
    pub(crate) fn new(
        store: Arc<Mutex<SessionStore>>,
        cache: Arc<Mutex<HashMap<crate::backend::types::SessionListQuery, SessionListCache>>>,
        default_auto_accept: bool,
        session_gates: crate::bridge::session_gates::SessionGates,
        declarations_frozen: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            store,
            declarations_frozen,
            cache,
            default_auto_accept,
            session_gates,
        }
    }

    /// Whether Pending Session declarations are frozen by an in-flight Client
    /// switch claim (ADR-0145). Checked under the store lock immediately
    /// before any declaration mutation: a declaration that wins the lock
    /// first is cleared by `clear_pendings` after it, and one that arrives
    /// after refuses here.
    fn pending_declarations_frozen(&self) -> bool {
        self.declarations_frozen.load(Ordering::SeqCst)
    }

    /// The configured create-time Auto-Accept default (#513), for the paths
    /// that build a session directly instead of through a Pending Session.
    pub(crate) fn default_auto_accept(&self) -> bool {
        self.default_auto_accept
    }

    /// The sequence key a pick uses: its session id, or a thread-scoped key for
    /// a Pending Session (which has no session yet). The key only orders picks;
    /// it never addresses the store.
    fn pick_target_key(thread_key: &ThreadKey, session_id: Option<&str>) -> String {
        match session_id {
            Some(session_id) => session_id.to_string(),
            None => format!("pending:{}:{}", thread_key.chat_id, thread_key.thread_id),
        }
    }

    /// Make the effort an accepted turn actually applied the current mirror
    /// fact. Compare-and-set against the model read here, so a newer pick that
    /// moved the mirror wins. Returns whether the record may be removed: a
    /// store/persist failure keeps it for the next turn's retry. A missing
    /// mapping is terminal (nothing to write), so it also returns `true`.
    pub(crate) async fn apply_applied_effort(
        &self,
        thread_key: &ThreadKey,
        session_id: &str,
        effort: Option<String>,
    ) -> bool {
        let Some(entry) = self.entry_for_session(session_id).await else {
            return true;
        };
        let outcome = {
            let mut store = self.store.lock().await;
            store.set_mirror_live(
                thread_key,
                session_id,
                entry.model.as_deref(),
                entry.variant.as_deref(),
                crate::bridge::session::MirrorWrite::Variant(effort.as_deref()),
                None,
            )
        };
        match outcome {
            Ok(outcome) => match settle_mirror(outcome, None).await {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(
                        "accepted /think level for {session_id} could not be persisted; it will be retried: {error}"
                    );
                    false
                }
            },
            Err(error) => {
                tracing::warn!(
                    "accepted /think level for {session_id} could not be applied to the mirror; it will be retried: {error}"
                );
                false
            }
        }
    }

    /// The mapped entry for `session_id`, cloned out of the store.
    pub(crate) async fn entry_for_session(&self, session_id: &str) -> Option<SessionEntry> {
        self.store.lock().await.entry_for_session(session_id).cloned()
    }

    /// The active entry of `thread_key`, cloned out of the store.
    pub(crate) async fn active_entry(&self, thread_key: &ThreadKey) -> Option<SessionEntry> {
        self.store.lock().await.get_active(thread_key).cloned()
    }

    /// The Pending Session of `thread_key`, cloned out of the store.
    pub(crate) async fn pending_for(&self, thread_key: &ThreadKey) -> Option<PendingEntry> {
        self.store.lock().await.pending_for(thread_key).cloned()
    }

    /// The active session's id for `thread_key`, if mapped.
    pub(crate) async fn get_session_id(&self, thread_key: &ThreadKey) -> Option<String> {
        self.store
            .lock()
            .await
            .get_active(thread_key)
            .map(|e| e.session_id.clone())
    }

    /// The Chat/Topic a session is mapped to, if any.
    pub(crate) async fn thread_for_session(&self, session_id: &str) -> Option<ThreadKey> {
        self.store.lock().await.thread_for_session(session_id)
    }

    /// The working directory recorded for a session, if any.
    pub(crate) async fn directory_for_session(&self, session_id: &str) -> Option<String> {
        self.store.lock().await.directory_for_session(session_id)
    }

    /// The per-session `/think` variant override (ADR-0020).
    pub(crate) async fn variant_override(&self, session_id: &str) -> Option<String> {
        self.store
            .lock()
            .await
            .entry_for_session(session_id)
            .and_then(|e| e.variant.clone())
    }

    /// The per-session model override set by `/model`, parsed from the persisted
    /// "provider/model" string.
    pub(crate) async fn model_override(&self, session_id: &str) -> Option<crate::backend::types::ModelInfo> {
        self.store
            .lock()
            .await
            .entry_for_session(session_id)
            .and_then(|e| e.model.as_deref())
            .and_then(crate::backend::parsing::parse_model)
    }

    /// The per-session agent override set by `/agent`.
    pub(crate) async fn agent_override(&self, session_id: &str) -> Option<String> {
        self.store
            .lock()
            .await
            .entry_for_session(session_id)
            .and_then(|e| e.agent.clone())
    }

    /// The settings the conversation's next prompt will use (ADR-0041): the
    /// Pending Session's when one exists, else the active session's. `None`
    /// when the thread has neither.
    pub(crate) async fn session_settings(&self, thread_key: &ThreadKey) -> Option<SessionSettings> {
        self.store.lock().await.settings(thread_key)
    }

    /// Write a [`SessionSettings`] snapshot back to its target and persist.
    /// `false` when the target is gone.
    /// Mutate the mapped session in place and persist, returning the updated
    /// entry (`None` when `session_id` is not mapped). The session-list cache
    /// is untouched: per-session overrides are not server-list state.
    pub(crate) async fn update<F>(&self, session_id: &str, f: F) -> crate::error::Result<Option<SessionEntry>>
    where
        F: FnOnce(&mut SessionEntry),
    {
        self.store.lock().await.update(session_id, f)
    }

    /// Follow the mapped Sessions' server-reported locations in ONE store
    /// view (#433): see [`SessionStore::follow_locations`]. Returns the
    /// pre-follow directory of every moved session. The session-list cache is
    /// untouched: the list the read came from already carries the new
    /// directories.
    pub(crate) async fn follow_locations(
        &self,
        locations: &[(String, String)],
    ) -> crate::error::Result<Vec<(String, String)>> {
        let result = self.store.lock().await.follow_locations(locations);
        if result.as_ref().is_ok_and(|moved| !moved.is_empty()) {
            // The cached list rows still carry the pre-move directories; drop
            // the snapshot so the next discovery read sees the new location
            // (issue #1392).
            self.invalidate_cache().await;
        }
        result
    }

    /// Mutate the conversation's Pending Session and persist (ADR-0041).
    /// `false` when the thread has none.
    pub(crate) async fn update_pending<F>(&self, thread_key: &ThreadKey, f: F) -> crate::error::Result<bool>
    where
        F: FnOnce(&mut PendingEntry),
    {
        self.store.lock().await.update_pending(thread_key, f)
    }

    /// Atomically rewrite a pending's worktree intent (ADR-0095): refused
    /// while a materialisation owns it, and once the checkout exists.
    pub(crate) async fn adjust_pending_worktree(
        &self,
        thread_key: &ThreadKey,
        expected_epoch: u64,
        updated: crate::bridge::session::WorktreeIntent,
    ) -> crate::error::Result<WorktreeAdjust> {
        self.store
            .lock()
            .await
            .adjust_worktree(thread_key, expected_epoch, updated)
    }

    /// Record the path a materialisation created, only while it still owns
    /// this exact pending (ADR-0095).
    pub(crate) async fn record_worktree_path(
        &self,
        thread_key: &ThreadKey,
        generation: u64,
        path: &str,
        branch: &str,
    ) -> crate::error::Result<bool> {
        self.store
            .lock()
            .await
            .record_worktree_path(thread_key, generation, path, branch)
    }

    /// Declare (or replace) the conversation's Pending Session and persist
    /// (ADR-0041). The session-list cache is untouched: a pending is not a
    /// server session, so `/switch` has nothing new to show.
    pub(crate) async fn set_pending(&self, pending: PendingEntry) -> crate::error::Result<()> {
        let mut store = self.store.lock().await;
        if self.pending_declarations_frozen() {
            return Err(crate::error::BridgeError::PendingFrozen);
        }
        store.set_pending(pending)
    }

    /// Declare (or replace) a Pending Session rooted at an explicit `directory`
    /// (ADR-0041) — the shape `/dir`, its card pick and the other
    /// explicit-directory forms share. Replacing a topic's pending keeps its
    /// `topic_root`/`topic_anchor` (ADR-0023): they are properties of the
    /// Feishu topic, not of the abandoned directory intent.
    pub(crate) async fn declare_pending(
        &self,
        thread_key: &ThreadKey,
        directory: impl Into<String>,
        title: Option<String>,
    ) -> crate::error::Result<PendingEntry> {
        self.declare_pending_with(thread_key, directory, title).await
    }

    /// The conversation's pending identity (issue #910), read before a command
    /// does Git work it will later need to confirm against.
    pub(crate) async fn pending_epoch_for(&self, thread_key: &ThreadKey) -> u64 {
        self.store.lock().await.pending_epoch_for(thread_key)
    }

    /// Declare a worktree pending only while the conversation's pending is
    /// still the one the command read (ADR-0095). `None` means a `/dir`,
    /// `/new` or `/topic` landed during the command's Git work; the caller
    /// must not overwrite it.
    pub(crate) async fn declare_pending_worktree_if_unchanged(
        &self,
        thread_key: &ThreadKey,
        expected_epoch: u64,
        directory: impl Into<String>,
        title: Option<String>,
        worktree: crate::bridge::session::WorktreeIntent,
    ) -> crate::error::Result<Option<PendingEntry>> {
        let mut pending = self.new_pending(thread_key, directory, title);
        pending.worktree = Some(worktree);
        let mut store = self.store.lock().await;
        if self.pending_declarations_frozen() {
            return Err(crate::error::BridgeError::PendingFrozen);
        }
        store.set_pending_if_epoch(pending, expected_epoch)
    }

    /// The one pending-declaration body both public forms share.
    async fn declare_pending_with(
        &self,
        thread_key: &ThreadKey,
        directory: impl Into<String>,
        title: Option<String>,
    ) -> crate::error::Result<PendingEntry> {
        let mut pending = self.new_pending(thread_key, directory, title);
        let mut store = self.store.lock().await;
        if self.pending_declarations_frozen() {
            return Err(crate::error::BridgeError::PendingFrozen);
        }
        if let Some(replaced) = store.pending_for(thread_key) {
            pending.topic_anchor = replaced.topic_anchor.clone();
            pending.topic_root = replaced.topic_root.clone();
            pending.cover_root = replaced.cover_root.clone();
        }
        store.set_pending(pending.clone())?;
        Ok(pending)
    }

    /// [`Self::declare_pending`] for a **card callback**, which runs on a
    /// deadline (ADR-0089): the pending is mutated in memory under the store
    /// lock, the write is deferred to the store's writer thread, and only the
    /// wait for the file is bounded by `deadline`.
    ///
    /// `Ok(None)` means the store lock was still held at `deadline`, so nothing
    /// was mutated and the callback must not claim the pending was declared.
    /// `Err` means the pending IS declared in memory and only the save failed.
    /// Running out of time while the write is in flight is not an error: the
    /// write still lands, in order, after the callback has answered.
    pub(crate) async fn declare_pending_until(
        &self,
        thread_key: &ThreadKey,
        directory: impl Into<String>,
        title: Option<String>,
        deadline: tokio::time::Instant,
    ) -> crate::error::Result<Option<PendingEntry>> {
        let mut pending = self.new_pending(thread_key, directory, title);
        let Ok(mut store) = tokio::time::timeout_at(deadline, self.store.lock()).await else {
            return Ok(None);
        };
        // `timeout_at` polls its future first, so a lock released a moment
        // after the deadline is still acquired. Mutating then would commit a
        // click whose answer Feishu has already given up on, so the deadline is
        // hard HERE — the one place a mutation could still slip through.
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        if self.pending_declarations_frozen() {
            return Err(crate::error::BridgeError::PendingFrozen);
        }
        if let Some(replaced) = store.pending_for(thread_key) {
            pending.topic_anchor = replaced.topic_anchor.clone();
            pending.topic_root = replaced.topic_root.clone();
            pending.cover_root = replaced.cover_root.clone();
        }
        let Some(receipt) = store.set_pending_deferred(pending.clone(), deadline)? else {
            // The mutation overran the deadline and was rolled back: the click
            // is answered as "nothing changed".
            return Ok(None);
        };
        drop(store);
        match receipt.settle_until(deadline).await {
            Some(Ok(())) => Ok(Some(pending)),
            Some(Err(error)) => Err(error.into()),
            None => {
                // The write outlived the callback's bound; it still lands. The
                // pending is already in memory, so the next message routes to
                // it even though the user's confirmation raced the file.
                tracing::warn!("pending write still in flight at the card deadline");
                Ok(Some(pending))
            }
        }
    }

    /// The Pending Session a conversation's next prompt will materialise,
    /// carrying the configured `default_auto_accept` (#513). Every production
    /// declaration path (`/new`, `/dir`, `/topic`, the switch card's 新建)
    /// builds through here, so a create path cannot forget the default; an
    /// adoption builds its [`SessionEntry`] directly and stays exempt.
    pub(crate) fn new_pending(
        &self,
        thread_key: &ThreadKey,
        directory: impl Into<String>,
        title: Option<String>,
    ) -> PendingEntry {
        let mut pending = PendingEntry::new(thread_key.clone(), directory);
        pending.title = title;
        pending.auto_accept = self.default_auto_accept;
        pending
    }

    /// The conversation's current directory: the Pending Session's when one is
    /// declared, else the active session's.
    pub(crate) async fn current_directory(&self, thread_key: &ThreadKey) -> Option<String> {
        self.store.lock().await.current_directory(thread_key)
    }

    /// Persist `entry` as its thread's active session and drop the session-list
    /// cache: creating or adopting a session changes what `/switch` should
    /// offer. The cache is dropped even when the save fails, because the
    /// in-memory mapping already changed.
    ///
    /// Reads the card-collect displacements in the same store critical section
    /// as the write (see [`SessionStore::activate_with_displacements`]), so a
    /// concurrent switch cannot slip its own activation between the read and
    /// the write.
    ///
    /// **Raw mutator — module-private on purpose.** Every activation a caller
    /// outside this module performs goes through [`FlowHandles::activate`],
    /// which collects the displaced Session's waiting card first (ADR-0059,
    /// spec #405); keeping this private is what makes that collect an
    /// invariant instead of a rule each call site must remember.
    pub(in crate::bridge::handles) async fn activate_with_displacements(
        &self,
        entry: SessionEntry,
    ) -> crate::error::Result<(Option<String>, bool)> {
        let result = self.store.lock().await.activate_with_displacements(entry);
        self.cache.lock().await.clear();
        result
    }

    /// [`Self::activate_with_displacements`] for an adoption, takeover or
    /// re-activation: the Thread Origin is resolved under the same store lock
    /// as the displacement reads and the write (#1474), never from a caller
    /// snapshot.
    pub(in crate::bridge::handles) async fn activate_adopted_with_displacements(
        &self,
        entry: SessionEntry,
    ) -> crate::error::Result<(Option<String>, bool)> {
        let result = self.store.lock().await.activate_adopted_with_displacements(entry);
        self.cache.lock().await.clear();
        result
    }

    /// Remove a mapping and persist, dropping the session-list cache (the
    /// `/switch` view may no longer mention it).
    ///
    /// **Raw mutator — module-private on purpose.** Callers outside this module
    /// use [`FlowHandles::unmap`] / [`FlowHandles::unmap_thread`], which collect
    /// the removed Session's waiting card (ADR-0059, spec #405).
    pub(in crate::bridge::handles) async fn remove_session(
        &self,
        session_id: &str,
    ) -> crate::error::Result<Option<SessionEntry>> {
        let result = self.store.lock().await.remove_persist(session_id);
        self.cache.lock().await.clear();
        result
    }

    /// Remove every mapping of a thread and persist, dropping the session-list
    /// cache (`/switch forget`).
    ///
    /// **Raw mutator — module-private on purpose.** See [`Self::remove_session`].
    pub(in crate::bridge::handles) async fn remove_thread_sessions(
        &self,
        key: &ThreadKey,
    ) -> crate::error::Result<Vec<SessionEntry>> {
        let result = self.store.lock().await.remove_thread_persist(key);
        self.cache.lock().await.clear();
        result
    }

    /// The session ids mapped to `thread_key`, in the store's order (the active
    /// entry first) — the Turn's supersede collect reads every mapped session,
    /// so no waiting card a new Turn displaces is left behind (ADR-0059, spec
    /// #405).
    pub(crate) async fn session_ids_for_thread(&self, thread_key: &ThreadKey) -> Vec<String> {
        self.store
            .lock()
            .await
            .list_thread(thread_key)
            .into_iter()
            .map(|entry| entry.session_id.clone())
            .collect()
    }

    /// Drop every session-list cache entry. Called whenever cola creates,
    /// adopts, forgets, renames or moves a session, so the next discovery read
    /// is fresh for every query.
    pub(crate) async fn invalidate_cache(&self) {
        self.cache.lock().await.clear();
    }

    /// A session row already present in a fresh cached query entry, without
    /// touching the backend. A card callback uses this first: the card was
    /// rendered from a warmed list, so its row answers off the cache even when
    /// the click's deadline cannot fit another network read.
    pub(crate) async fn cached_session_by_id(
        &self,
        session_id: &str,
    ) -> Option<crate::backend::types::SessionListInfo> {
        let mut cache = self.cache.lock().await;
        cache.retain(|_, cached| cached.fresh());
        cache
            .values()
            .flat_map(|cached| cached.sessions.iter())
            .find(|session| session.id == session_id)
            .cloned()
    }

    /// The current session-list snapshot for `query`, fetching (and caching for
    /// 30 s per structural query) when missing or stale. Keyword filtering
    /// stays outside the cache key and operates on the cached result.
    pub(crate) async fn cached_session_list(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        query: crate::backend::types::SessionListQuery,
    ) -> crate::error::Result<crate::backend::types::SessionList> {
        let now = std::time::Instant::now();
        {
            let mut cache = self.cache.lock().await;
            cache.retain(|_, cached| cached.fresh());
            if let Some(cached) = cache.get(&query) {
                return Ok(crate::backend::types::SessionList::new(
                    cached.sessions.clone(),
                    cached.truncated,
                ));
            }
        }
        let list = backend.list_sessions(query.clone()).await?;
        self.cache.lock().await.insert(
            query,
            SessionListCache {
                fetched_at: now,
                sessions: list.sessions.clone(),
                truncated: list.truncated,
            },
        );
        Ok(list)
    }

    /// The model the NEXT turn will actually run, resolved generation-natively.
    ///
    /// On a generation that keeps the selection server-side (V2), the session's
    /// durable selection IS the answer — what the next prompt will use, shared
    /// state another client may have changed. A failed read says "unknown", so
    /// it yields `None`: cola's local mirror is never presented as if the
    /// server had it (one rule for one fact, ADR-0055). When the server
    /// recorded no model, the configured default (`[opencode] model`) is what
    /// the server's own resolver would fall back to — and when even that is
    /// unset, the model the session last ran with (the newest assistant
    /// message) names its effective model.
    ///
    /// On V1 (and for a Pending Session, which has no server identity yet,
    /// ADR-0041) the `/model` mirror is the selection cola sends per prompt,
    /// so the ladder is mirror → configured default → server-recorded model.
    /// Every remote rung is bounded: a hung server degrades the ladder (no
    /// current-model line / a `/think` "pick a model" prompt), never the card
    /// send.
    pub(crate) async fn effective_selection(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        settings: &SessionSettings,
    ) -> Option<crate::backend::types::ModelInfo> {
        if let Some(session_id) = settings.session_id.as_deref()
            && backend.keeps_session_selection()
        {
            return match self
                .durable_selection(backend, session_id, Some(&settings.directory))
                .await
            {
                Ok(Some(selection)) => match selection.model.or_else(|| backend.configured_default_model()) {
                    Some(model) => Some(model),
                    // A durable session records a model only after an explicit
                    // switch, so a session started from the server default has
                    // no selection to show — but it names the model it ran in
                    // the message history. Fall back to that (what the
                    // server's own next-turn resolution keeps using) instead
                    // of asking for `/model` on a working session; V1 parity:
                    // its ladder's last rung is the server-recorded model.
                    None => {
                        self.last_run_model(backend, session_id, &settings.directory)
                            .await
                    }
                },
                // V2 always reports a selection; a failed read is unknown.
                Ok(None) | Err(_) => None,
            };
        }
        // A live Codex thread carries the selection its accepted turns actually
        // run, so the thread fact outranks the `/model` mirror: after a pending
        // pick is accepted the mirror is committed separately and can lag. The
        // bounded read falls through to the ladder below when it fails or names
        // no model (spec #922). The accepted `/think` level stays on the
        // settings, so attach it here.
        if let Some(session_id) = settings.session_id.as_deref()
            && backend.tracks_thread_provider()
            && let Ok(Ok(info)) = tokio::time::timeout(
                SESSION_INFO_TIMEOUT,
                backend.session_info(
                    session_id,
                    (!settings.directory.is_empty()).then_some(settings.directory.as_str()),
                ),
            )
            .await
            && let Some(model) = info.model
        {
            return Some(crate::backend::types::ModelInfo {
                id: model.id,
                provider_id: model.provider_id,
                variant: settings.variant.clone(),
            });
        }
        // The `/model` mirror. Its variant is the separate `/think` field on
        // the settings, so the model ref is assembled here.
        if let Some(mut model) = settings
            .model
            .as_deref()
            .and_then(crate::backend::parsing::parse_model)
        {
            model.variant = settings.variant.clone();
            return Some(model);
        }
        // The configured default (`[opencode] model`).
        if let Some(mut model) = backend.configured_default_model() {
            model.variant = settings.variant.clone();
            return Some(model);
        }
        // What the server actually recorded for the session. Bounded: a
        // hung server degrades the ladder, never the card send.
        let session_id = settings.session_id.as_deref()?;
        if !settings.directory.is_empty()
            && let Ok(Ok(info)) = tokio::time::timeout(
                SESSION_INFO_TIMEOUT,
                backend.session_info(session_id, Some(&settings.directory)),
            )
            .await
            && let Some(model) = info.model
        {
            return Some(crate::backend::types::ModelInfo {
                id: model.id,
                provider_id: model.provider_id,
                variant: settings.variant.clone(),
            });
        }
        None
    }

    /// The model the NEXT turn will actually run, as `(provider, model)`.
    /// [`Self::effective_selection`]'s variant-blind view for the callers that
    /// only need the provider/model pair.
    pub(crate) async fn effective_model(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        settings: &SessionSettings,
    ) -> Option<(String, String)> {
        self.effective_selection(backend, settings)
            .await
            .map(|model| (model.provider_id, model.id))
    }

    /// The variant the next prompt will actually use. On a generation with a
    /// durable selection (V2) it is the session's own — possibly set by another
    /// client — and a failed read says unknown (`None`), never the mirror: the
    /// footer then falls back to the transcript, which carries what ran. On V1
    /// it is the `/think` mirror, which is what the next prompt sends.
    pub(crate) async fn effective_variant(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        directory: Option<&str>,
    ) -> Option<String> {
        if !backend.keeps_session_selection() {
            return self.variant_override(session_id).await;
        }
        match self.durable_selection(backend, session_id, directory).await {
            Ok(Some(selection)) => selection.model.and_then(|model| model.variant),
            Ok(None) | Err(_) => None,
        }
    }

    /// Read the session's durable selection (V2). A failed or timed-out read is
    /// an error the caller must decide about — never a silent `None` that reads
    /// like "this generation has no selection". Every failure is logged at WARN
    /// (the adapter's "errors are visible, never silent" rule).
    async fn durable_selection(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::SessionSelection>> {
        match tokio::time::timeout(
            SESSION_INFO_TIMEOUT,
            backend.session_selection(session_id, directory),
        )
        .await
        {
            Ok(result) => {
                if let Err(error) = &result {
                    tracing::warn!("session {session_id}: durable selection read failed: {error}");
                }
                result
            }
            Err(_) => {
                let error = crate::error::BridgeError::OpenCode(format!(
                    "session {session_id} selection read timed out"
                ));
                tracing::warn!("{error}");
                Err(error)
            }
        }
    }

    /// The durable-generation ladder's last rung: the model the session last
    /// actually ran with (its newest assistant message). Bounded like every
    /// other remote rung — a hung or failing server degrades the ladder to "no
    /// current model", never the card send — with every failure logged at WARN
    /// (the adapter's "errors are visible, never silent" rule).
    async fn last_run_model(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        directory: &str,
    ) -> Option<crate::backend::types::ModelInfo> {
        match tokio::time::timeout(
            SESSION_INFO_TIMEOUT,
            backend.session_last_run_model(session_id, Some(directory)),
        )
        .await
        {
            Ok(Ok(model)) => model,
            Ok(Err(error)) => {
                tracing::warn!("session {session_id}: last-run model read failed: {error}");
                None
            }
            Err(_) => {
                tracing::warn!("session {session_id}: last-run model read timed out");
                None
            }
        }
    }

    /// The declared variants of a provider/model, read from the client's
    /// model surface. Codex's flat catalog is the **root** model page, while
    /// OpenCode's model page is provider-scoped; the scope follows the client
    /// shape. Best-effort: `None` when the model can't be found in the
    /// advertised catalog (callers then leave a stored variant in place rather
    /// than destroying it on an unknown).
    pub(crate) async fn model_variants(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        provider: &str,
        model: &str,
    ) -> Option<Vec<String>> {
        let (scope, selected) = if backend.tracks_thread_provider() {
            (None, None)
        } else {
            (Some("provider"), Some(provider))
        };
        let materialized = match backend
            .try_model_surface(crate::backend::types::ModelSurfaceQuery {
                scope,
                selected,
                // This lookup runs on a card callback's short ack budget and
                // needs only the advertised variants: no config read, no
                // provider probe, no session context.
                catalog_only: true,
                // A **validation** read, not a card render: a truncated
                // catalog would return `None` for a model on a later page and
                // the caller would silently keep a `/think` variant the model
                // does not declare, failing the next turn. A full read that
                // overruns only forfeits the toast — the handler keeps running
                // and still records the pick — and the adapter still bounds it,
                // so a silent server is "unknown", never a hung pick.
                ack_budget: None,
                ..Default::default()
            })
            .await
        {
            Ok(surface) => surface,
            Err(error) => {
                tracing::warn!("model variant lookup failed: {error}");
                return None;
            }
        };
        materialized
            .scopes
            .into_iter()
            .flat_map(|scope| scope.options)
            .find(|option| option.id == model)
            .map(|option| option.variants)
    }

    /// Auto-clear a `/think` variant when switching to a model that doesn't
    /// declare it (ADR-0020): a leftover variant would make every prompt fail
    /// with a server `VariantUnavailableError`. Works on the variant field of
    /// either a real session or a Pending Session — the settings commands
    /// choose the target, this owns the rule. Returns the cleared variant name,
    /// or `None` when the variant survives. Best-effort: a model not found in
    /// the advertised catalog is left alone.
    pub(crate) async fn clear_variant_for_model(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        variant: &mut Option<String>,
        model_spec: &str,
    ) -> Option<String> {
        if let Some(v) = variant.clone()
            && let Some(m) = crate::backend::parsing::parse_model(model_spec)
            && let Some(variants) = self.model_variants(backend, &m.provider_id, &m.id).await
            && !variants.iter().any(|x| x == &v)
        {
            *variant = None;
            Some(v)
        } else {
            None
        }
    }

    /// Put a settled model selection onto a session: clear a variant the model
    /// does not declare (ADR-0020), then switch the model ref (the variant
    /// inside it). One implementation for the live picks and for a Pending
    /// Session's materialisation, so the two cannot drift. Returns the cleared
    /// variant. The caller owns the local write; V1's switch is a no-op and
    /// only its clear applies.
    pub(crate) async fn apply_model_selection(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        model_spec: &str,
        variant: &mut Option<String>,
    ) -> crate::error::Result<Option<String>> {
        let cleared = self.clear_variant_for_model(backend, variant, model_spec).await;
        let model = crate::backend::parsing::parse_model(model_spec).ok_or_else(|| {
            crate::error::BridgeError::OpenCode(format!("invalid model reference `{model_spec}`"))
        })?;
        backend
            .switch_session_model(
                session_id,
                &crate::backend::types::ModelInfo {
                    id: model.id,
                    provider_id: model.provider_id,
                    variant: variant.clone(),
                },
            )
            .await?;
        Ok(cleared)
    }

    /// Apply a **model-only** pick to a Pending Session in one store write
    /// (spec #930): the model mirror and the `/think` clear rule (ADR-0020).
    /// The provider is never written — it is a config fact, and a Pending
    /// Session's creation takes only the model.
    ///
    /// `expected_epoch` is the pending the caller classified: a replacement
    /// pending (`/new`, `/dir`, the new-thread card) is an honest refusal, never
    /// a model written onto the replacement (issue #910).
    pub(crate) async fn pick_pending_model(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        thread_key: &ThreadKey,
        expected_epoch: u64,
        provider_fact: Option<crate::backend::types::ProviderFactSnapshot>,
        model_spec: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> crate::error::Result<PickOutcome> {
        // The snapshot is only the **compare-and-set** precondition and the
        // input to the variant lookup; no state is written from it.
        let Some((settings, epoch)) = self.settings_and_pending_epoch(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        if settings.session_id.is_some() {
            return Ok(PickOutcome::NoTarget);
        }
        if epoch != Some(expected_epoch) {
            // Replaced while this pick was classified (or awaited its lookup).
            return Ok(PickOutcome::StateChanged);
        }
        // A pending model pick shares one sequence with every other pending
        // pick, so an older lookup finishing after a newer one cannot overwrite
        // it (gate review).
        let pick_gate = self.session_gates.gate(&Self::pick_target_key(thread_key, None));
        let pick_seq = pick_gate.begin_pick();
        let mut variant = settings.variant.clone();
        let cleared = self
            .clear_variant_for_model(backend, &mut variant, model_spec)
            .await;
        let _held = pick_gate.enter().await;
        if !pick_gate.is_latest_pick(pick_seq) {
            return Ok(PickOutcome::StateChanged);
        }
        let outcome = {
            let mut store = self.store.lock().await;
            // Catalog/variant validation may have awaited while the daemon
            // attachment changed. A stale channel is no longer attributable:
            // retain only the model id in Codex's neutral bucket.
            let (model_spec, stale_before_write) =
                model_spec_for_current_provider_generation(backend, provider_fact.as_ref(), model_spec);
            let first = store.set_mirror_pending(
                thread_key,
                expected_epoch,
                settings.model.as_deref(),
                settings.variant.as_deref(),
                crate::bridge::session::MirrorWrite::Model {
                    model: &model_spec,
                    clear_variant: cleared.as_deref(),
                },
                (!stale_before_write)
                    .then(|| provider_fact.as_ref().map(|fact| fact.generation))
                    .flatten(),
                deadline,
            )?;

            // The lifecycle fact can be replaced independently of the session
            // store. Re-check after the mirror mutation; if replacement won
            // between the pre-check and this write, CAS the neutral ref over
            // exactly the model/variant this pick just wrote.
            let cleared_variant = match &first.written {
                crate::bridge::session::MirrorVerdict::Applied { cleared_variant } => {
                    Some(cleared_variant.clone())
                }
                _ => None,
            };
            if let Some(cleared_variant) = cleared_variant
                && provider_fact
                    .as_ref()
                    .map(|fact| fact.generation)
                    .is_some_and(|generation| backend.provider_fact_generation() != generation)
            {
                let (neutral_model, _) = model_spec_for_current_provider_generation(
                    backend,
                    provider_fact.as_ref(),
                    model_spec.as_str(),
                );
                let variant_after_write = if cleared_variant.is_some() {
                    None
                } else {
                    settings.variant.as_deref()
                };
                let corrected = store.set_mirror_pending(
                    thread_key,
                    expected_epoch,
                    Some(&model_spec),
                    variant_after_write,
                    crate::bridge::session::MirrorWrite::Model {
                        model: &neutral_model,
                        clear_variant: None,
                    },
                    None,
                    deadline,
                )?;
                let written = match corrected.written {
                    crate::bridge::session::MirrorVerdict::Applied { .. } => {
                        crate::bridge::session::MirrorVerdict::Applied { cleared_variant }
                    }
                    other => other,
                };
                crate::bridge::session::MirrorWriteOutcome {
                    written,
                    deferred: corrected.deferred,
                }
            } else {
                first
            }
        };
        Ok(match settle_mirror(outcome, deadline).await? {
            crate::bridge::session::MirrorVerdict::Applied { cleared_variant } => {
                PickOutcome::Applied { cleared_variant }
            }
            // A materialising pending, a vanished one, or a newer pick: honest
            // "state changed" (never a claimed model the creation cannot apply).
            crate::bridge::session::MirrorVerdict::Creating
            | crate::bridge::session::MirrorVerdict::Moved
            | crate::bridge::session::MirrorVerdict::Changed => PickOutcome::StateChanged,
        })
    }

    /// CAS-correct a created Session's model mirror after materialisation found
    /// that its validating provider generation expired during activation. A
    /// newer `/model` pick wins because the write compares both mirrored fields.
    pub(crate) async fn correct_created_model_if_unchanged(
        &self,
        thread_key: &ThreadKey,
        session_id: &str,
        expected_model: &str,
        expected_variant: Option<&str>,
        neutral_model: &str,
    ) -> crate::error::Result<bool> {
        let gate = self.session_gates.gate(session_id);
        let _held = gate.enter().await;
        let outcome = {
            let mut store = self.store.lock().await;
            store.set_mirror_live(
                thread_key,
                session_id,
                Some(expected_model),
                expected_variant,
                crate::bridge::session::MirrorWrite::Model {
                    model: neutral_model,
                    clear_variant: None,
                },
                None,
            )?
        };
        Ok(matches!(
            settle_mirror(outcome, None).await?,
            crate::bridge::session::MirrorVerdict::Applied { .. }
        ))
    }

    /// Claim the thread's Pending Session for materialisation (issue #910): the
    /// snapshot and the claim are taken under one lock, so a model write in the
    /// window before `thread/start` cannot claim a model the creation will not
    /// apply.
    pub(crate) async fn claim_pending_for_creation(
        &self,
        thread_key: &ThreadKey,
    ) -> crate::bridge::session::PendingClaim {
        self.store.lock().await.claim_pending_for_creation(thread_key)
    }

    /// Release **this generation's** materialisation claim after a failed
    /// creation (the pending stays, so the next message retries); a newer claim
    /// on the thread is left alone (issue #910).
    pub(crate) async fn unclaim_pending_creation(&self, thread_key: &ThreadKey, generation: u64) {
        self.store
            .lock()
            .await
            .unclaim_pending_creation(thread_key, generation);
    }

    /// Activate the session a materialisation created, scoped to its claim's
    /// generation (issue #910): a replacement pending declared while the
    /// creation ran is left alone.
    pub(crate) async fn activate_created(
        &self,
        entry: SessionEntry,
        generation: u64,
    ) -> crate::error::Result<bool> {
        let mut store = self.store.lock().await;
        let activated = store.activate_created(entry, generation)?;
        self.cache.lock().await.clear();
        Ok(activated)
    }

    /// Whether this generation still owns its materialisation claim (issue
    /// #910): a thread forgotten or re-declared while `thread/start` ran gets no
    /// title, picks or mapping.
    pub(crate) async fn creation_is_current(&self, thread_key: &ThreadKey, generation: u64) -> bool {
        self.store
            .lock()
            .await
            .creation_is_current(thread_key, generation)
    }

    /// Write one conversation's `/agent` override, touching only that field
    /// (issue #910): a whole settings snapshot could restore a stale
    /// model/variant over a recorded switch.
    pub(crate) async fn set_agent(
        &self,
        thread_key: &ThreadKey,
        session_id: Option<&str>,
        agent: Option<&str>,
    ) -> crate::error::Result<bool> {
        self.store.lock().await.set_agent(thread_key, session_id, agent)
    }

    /// The rule both `/model` forms share (spec #930): a model-only pick is
    /// recorded directly, but a provider other than the current channel is
    /// refused **before any request** when that channel is determinable.
    ///
    /// The channel comes from the client's cache — the live thread's ordered
    /// provider fact, or a Pending Session's `configured_provider` **for that
    /// session's own directory** (Codex resolves project config layers, so a
    /// fact read for another directory is not attributable here). An unknown
    /// channel does not block: the model is recorded model-only and the
    /// server's own model error is the fallback (the accepted residual limit).
    /// The neutral `codex` bucket names no channel, so it is always accepted.
    pub(crate) async fn model_pick_decision(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        thread_key: &ThreadKey,
        provider: &str,
    ) -> ModelPickDecision {
        let Some((settings, pending_epoch)) = self.settings_and_pending_epoch(thread_key).await else {
            // Neither a session nor a pending: the caller's own pre-check found
            // one a moment ago, so this is a state change, not "no session".
            return ModelPickDecision::Refuse(
                "⚠️ 会话状态已变化（可能刚切换/创建），这次操作没有生效，请重试。".to_string(),
            );
        };
        if backend.is_neutral_provider(provider) {
            // The neutral catalog bucket names no channel: never compared to
            // the thread's provider, and accepted everywhere. Keep a matching
            // fact only to preserve the existing provider-aware pending display.
            let (target, fact) = if let Some(session_id) = settings.session_id.as_deref() {
                (
                    PickTarget::Live(session_id.to_string()),
                    backend.known_thread_provider_fact(session_id).await,
                )
            } else {
                (
                    PickTarget::Pending(pending_epoch.unwrap_or_default()),
                    backend.configured_provider_fact(&settings.directory),
                )
            };
            return ModelPickDecision::Record {
                target,
                provider_fact: Some(fact),
            };
        }
        let Some(session_id) = settings.session_id else {
            // A Pending Session: the cached config/read provider is the current
            // channel. Without a cached read it is unknown — record, never
            // block (spec #930's residual limit). The snapshot ties the
            // eventual write to the same cache generation.
            let fact = backend.configured_provider_fact(&settings.directory);
            let target = PickTarget::Pending(pending_epoch.unwrap_or_default());
            if let Some(configured) = fact.provider_id.as_deref()
                && configured != provider
                && backend.provider_fact_generation() == fact.generation
            {
                return ModelPickDecision::Refuse(provider_refusal(configured, provider));
            }
            return ModelPickDecision::Record {
                target,
                provider_fact: Some(fact),
            };
        };
        if backend.tracks_thread_provider() {
            // The lifecycle may replace its attachment while the async thread
            // fact is read. The snapshot carries the source generation; if it
            // is already stale, treat the channel as unknown, not a mismatch.
            let fact = backend.known_thread_provider_fact(&session_id).await;
            let target = PickTarget::Live(session_id);
            if let Some(current) = fact.provider_id.as_deref()
                && current != provider
                && backend.provider_fact_generation() == fact.generation
            {
                return ModelPickDecision::Refuse(provider_refusal(current, provider));
            }
            return ModelPickDecision::Record {
                target,
                provider_fact: Some(fact),
            };
        }
        ModelPickDecision::Record {
            target: PickTarget::Live(session_id),
            provider_fact: None,
        }
    }

    /// A durable generation's own session selection (V2): the session's model
    /// (with its variant), so a peer's change is not overwritten by a stale
    /// mirror. An RPC read — callers run it **outside** the state gate, and it
    /// is bounded like the switch it precedes (issue #910): this read runs
    /// inside the session's switch point, so a silent server must not hold the
    /// point (and every prompt behind it) open.
    async fn observed_selection(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        directory: &str,
    ) -> ObservedSelection {
        let read = tokio::time::timeout(
            crate::bridge::session_gates::SWITCH_RPC_BOUND,
            self.durable_selection(backend, session_id, Some(directory)),
        )
        .await;
        match read {
            Ok(Ok(Some(selection))) => ObservedSelection::Observed(selection.model),
            // Answered "no selection": an observation, not an absence of one.
            Ok(Ok(None)) => ObservedSelection::Observed(None),
            // An error or a timeout established nothing (issue #910).
            Ok(Err(_)) | Err(_) => ObservedSelection::Unknown,
        }
    }

    /// What a durable switch's failure actually left on the server (issue
    /// #910). A transport timeout or error is **ambiguous**: the server may
    /// have applied the change before its answer was lost, and cola cannot undo
    /// it. Only a bounded read of the server's authoritative selection can say.
    async fn reconcile_switch(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        directory: &str,
        attempted: &crate::backend::types::ModelInfo,
        previous: &ObservedSelection,
    ) -> SwitchOutcome {
        let read = tokio::time::timeout(
            crate::bridge::session_gates::SWITCH_RPC_BOUND,
            backend.session_selection(session_id, Some(directory)),
        )
        .await;
        let current = match read {
            Ok(Ok(Some(selection))) => ObservedSelection::Observed(selection.model),
            Ok(Ok(None)) => ObservedSelection::Observed(None),
            Ok(Err(_)) | Err(_) => ObservedSelection::Unknown,
        };
        match (&current, previous) {
            (ObservedSelection::Observed(Some(current)), _)
                if same_selection(Some(current), Some(attempted)) =>
            {
                SwitchOutcome::Applied
            }
            // Only an **observed** previous selection can prove "unchanged": an
            // unobserved one plus a model-less answer means the previous state
            // was never established, so the outcome stays unknown (issue #910).
            (ObservedSelection::Observed(current), ObservedSelection::Observed(previous))
                if same_selection(current.as_ref(), previous.as_ref()) =>
            {
                SwitchOutcome::Unchanged
            }
            _ => SwitchOutcome::Unknown,
        }
    }

    /// Forget the session's mirror selection after an unconfirmed switch (issue
    /// #910): `None` claims nothing, so the next prompt runs the server's
    /// authoritative selection instead of a possibly stale mirror. A newer pick
    /// that moved the mirror in the meantime keeps its own record.
    async fn forget_mirror_selection(
        &self,
        thread_key: &ThreadKey,
        session_id: &str,
        expected_model: Option<&str>,
        expected_variant: Option<&str>,
        deadline: Option<tokio::time::Instant>,
    ) -> crate::error::Result<()> {
        let gate = self.session_gates.gate(session_id);
        let _held = gate.enter().await;
        let outcome = {
            let mut store = self.store.lock().await;
            store.set_mirror_live(
                thread_key,
                session_id,
                expected_model,
                expected_variant,
                crate::bridge::session::MirrorWrite::Forget,
                deadline,
            )?
        };
        settle_mirror(outcome, deadline).await?;
        Ok(())
    }

    /// The `/think` clear for a pick whose catalog read runs **inside** the
    /// session's switch point (issue #910): the read is bounded like the switch
    /// itself, so a silent catalog cannot hold the point open and wedge the
    /// prompts queued behind it. A timeout is "unknown" — the variant is kept,
    /// exactly as a failed catalog read is treated elsewhere.
    async fn clear_variant_for_model_bounded(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        variant: &mut Option<String>,
        model_spec: &str,
        bound: std::time::Duration,
    ) -> Option<String> {
        // A timeout is "unknown": no clear is recorded, and `variant` is
        // untouched (the timed-out future never reached its mutation), exactly
        // as a failed catalog read is treated.
        tokio::time::timeout(bound, self.clear_variant_for_model(backend, variant, model_spec))
            .await
            .unwrap_or_default()
    }

    /// Switch a durable session's selection under its **total** bound (issue
    /// #910): the transport only bounds the connect, and a server that stops
    /// answering must fail by name rather than hold the switch point forever.
    async fn switch_session_model_bounded(
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        model: &crate::backend::types::ModelInfo,
    ) -> crate::error::Result<()> {
        tokio::time::timeout(
            crate::bridge::session_gates::SWITCH_RPC_BOUND,
            backend.switch_session_model(session_id, model),
        )
        .await
        .map_err(|_| {
            crate::error::BridgeError::State(format!(
                "切换模型在 {:?} 内没有得到服务器回答；这条会话的选择可能没有生效，\
                 请稍后重试或重新 `/model` 确认。",
                crate::bridge::session_gates::SWITCH_RPC_BOUND
            ))
        })?
    }

    /// Apply a `/model` pick (ADR-0020 and V2's durable switches) for
    /// `expected_session`: a `/switch` between the caller's classification and
    /// this write is a named no-op instead of a record on the new session
    /// (issue #910).
    ///
    /// A durable generation (V2) keeps its selection on the session, so its
    /// pick is an RPC (`switch_session_model`) plus the mirror write. Both run
    /// inside the session's **switch point** — deliberately not the state gate,
    /// whose contract is "no backend call under it" — so (a) a stalled server
    /// never wedges this session's settings or next prompt, and (b) a pick that
    /// had to wait builds on what the previous one left (`base` is read inside
    /// the point), leaving the server and the mirror agreed on the last applied
    /// pick. A failed switch leaves the mirror untouched rather than claiming a
    /// pick that never landed.
    ///
    /// On a durable generation the surviving variant is the SESSION's own
    /// (another client may have changed it); a failed selection read means
    /// unknown, and since the switch replaces the whole ref, the variant is
    /// dropped rather than revived from the mirror.
    #[allow(clippy::too_many_arguments)] // the provider-fact token is part of the model-pick CAS
    pub(crate) async fn pick_model_expecting(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        thread_key: &ThreadKey,
        expected_session: Option<&str>,
        provider_fact: Option<crate::backend::types::ProviderFactSnapshot>,
        model_spec: &str,
        deadline: Option<tokio::time::Instant>,
    ) -> crate::error::Result<PickOutcome> {
        use crate::bridge::session::MirrorWrite;
        let Some((snapshot, pending_epoch)) = self.settings_and_pending_epoch(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        // The card named a session: a `/switch` since then makes this a no-op,
        // never a record on the new session (issue #910).
        if let Some(expected) = expected_session
            && snapshot.session_id.as_deref() != Some(expected)
        {
            return Ok(PickOutcome::StateChanged);
        }
        if snapshot.session_id.is_none() {
            return self
                .pick_pending_model(
                    backend,
                    thread_key,
                    pending_epoch.unwrap_or_default(),
                    provider_fact,
                    model_spec,
                    deadline,
                )
                .await;
        }
        // Capture this pick before the catalog lookup: an older lookup that
        // finishes after a newer pick must not overwrite it (gate review).
        let pick_gate = self
            .session_gates
            .gate(&Self::pick_target_key(thread_key, snapshot.session_id.as_deref()));
        let pick_seq = pick_gate.begin_pick();
        let session_id = snapshot
            .session_id
            .clone()
            .expect("live target after the Pending Session branch");
        if !backend.keeps_session_selection() {
            // V1: the mirror is the whole decision. The clear is a catalog read
            // outside the gate; the state gate makes the write a
            // compare-and-set on what the caller read.
            //
            // A client with a thread-level provider axis (Codex) instead has a
            // one-shot next-turn window (spec #922). `/model` records the
            // pending in the adapter and **must not** write the store: the
            // thread's current model and effort stay the last accepted fact until
            // a new turn runs. The effort the pick keeps is the pending one when
            // a pick is already waiting, else the last accepted level.
            if backend.owns_next_turn_pending() {
                let intended_before = if backend.has_pending_selection(&session_id).await {
                    backend.pending_variant(&session_id).await
                } else {
                    snapshot.variant.clone()
                };
                let mut probe = intended_before.clone();
                let cleared = self
                    .clear_variant_for_model(backend, &mut probe, model_spec)
                    .await;
                let _held = pick_gate.enter().await;
                if !pick_gate.is_latest_pick(pick_seq) {
                    // A newer `/model` or `/think` started while this catalog
                    // read ran: it wins, and this one records nothing.
                    return Ok(PickOutcome::StateChanged);
                }
                let Some(current) = self.session_settings(thread_key).await else {
                    return Ok(PickOutcome::NoTarget);
                };
                let intended_now = if backend.has_pending_selection(&session_id).await {
                    backend.pending_variant(&session_id).await
                } else {
                    snapshot.variant.clone()
                };
                if current.session_id.as_deref() != Some(session_id.as_str())
                    || current.model != snapshot.model
                    || current.variant != snapshot.variant
                    || intended_now != intended_before
                {
                    // The store or the pending effort moved while the catalog
                    // read ran: the newer command wins, retry.
                    return Ok(PickOutcome::StateChanged);
                }
                let (model_spec, _) =
                    model_spec_for_current_provider_generation(backend, provider_fact.as_ref(), model_spec);
                backend
                    .record_pending_model_for_generation(
                        &session_id,
                        &model_spec,
                        probe.as_deref(),
                        provider_fact,
                    )
                    .await?;
                return Ok(PickOutcome::Applied {
                    cleared_variant: cleared,
                });
            }
            let mut probe = snapshot.variant.clone();
            let cleared = self
                .clear_variant_for_model(backend, &mut probe, model_spec)
                .await;
            let _held = pick_gate.enter().await;
            if !pick_gate.is_latest_pick(pick_seq) {
                return Ok(PickOutcome::StateChanged);
            }
            let Some(current) = self.session_settings(thread_key).await else {
                return Ok(PickOutcome::NoTarget);
            };
            if current.session_id.as_deref() != Some(session_id.as_str())
                || current.model != snapshot.model
                || current.variant != snapshot.variant
            {
                return Ok(PickOutcome::StateChanged);
            }
            let outcome = {
                let mut store = self.store.lock().await;
                store.set_mirror_live(
                    thread_key,
                    &session_id,
                    snapshot.model.as_deref(),
                    snapshot.variant.as_deref(),
                    MirrorWrite::Model {
                        model: model_spec,
                        clear_variant: cleared.as_deref(),
                    },
                    deadline,
                )?
            };
            return Ok(mirror_verdict(settle_mirror(outcome, deadline).await?));
        }
        // A durable generation's selection is server state (V2): the selection
        // read, the `/think` clear and `switch_session_model` are RPCs, and they
        // plus the mirror write are ONE ordered step — the per-session **switch
        // point**, deliberately not the state gate, so a stalled server never
        // blocks this session's settings or next prompt (issue #910).
        //
        // Serialising the whole step is what keeps the server and the mirror
        // agreeing: one pick's switch and mirror write cannot interleave with
        // another's, so the server never ends on one pick while the mirror names
        // the other. A pick that had to wait builds on what the previous one
        // left (`base` is read inside the step), so a pick queued behind an
        // in-flight one applies after it — the newer pick wins.
        // The pre-flight releases this point immediately before its submit
        // (`Backend::prompt` has no total response bound), so a pick — an ack
        // path — takes it with a bound instead of waiting behind a slow turn
        // (issue #910).
        let _switching = crate::bridge::session_gates::acquire_switch_bounded(
            &pick_gate,
            crate::bridge::session_gates::SWITCH_SETTLE_BOUND,
        )
        .await?;
        if !pick_gate.is_latest_pick(pick_seq) {
            // A newer pick started while this one waited for the server's
            // switch point; it owns the session's next selection.
            return Ok(PickOutcome::StateChanged);
        }
        let Some(base) = self.session_settings(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        if base.session_id.as_deref() != Some(session_id.as_str()) {
            return Ok(PickOutcome::StateChanged);
        }
        // The session's own selection is the authority (another client may have
        // changed it): resolve it, clear against it, then switch.
        let previous = self
            .observed_selection(backend, &session_id, &base.directory)
            .await;
        let mut variant = previous.model().and_then(|model| model.variant.clone());
        let cleared = self
            .clear_variant_for_model_bounded(
                backend,
                &mut variant,
                model_spec,
                crate::bridge::session_gates::SWITCH_RPC_BOUND,
            )
            .await;
        let model = crate::backend::parsing::parse_model(model_spec).ok_or_else(|| {
            crate::error::BridgeError::OpenCode(format!("invalid model reference `{model_spec}`"))
        })?;
        let attempted = crate::backend::types::ModelInfo {
            id: model.id,
            provider_id: model.provider_id,
            variant: variant.clone(),
        };
        if let Err(error) = Self::switch_session_model_bounded(backend, &session_id, &attempted).await {
            // Ambiguous, not "nothing happened": the server may have applied the
            // change before the answer was lost (issue #910). Reconcile against
            // its authoritative selection under the same bound.
            match self
                .reconcile_switch(backend, &session_id, &base.directory, &attempted, &previous)
                .await
            {
                // The server holds the pick: record it as the success it is.
                SwitchOutcome::Applied => {}
                SwitchOutcome::Unchanged => return Err(error),
                SwitchOutcome::Unknown => {
                    // Never keep a stale mirror as truth: forget it and say the
                    // outcome is unknown.
                    self.forget_mirror_selection(
                        thread_key,
                        &session_id,
                        base.model.as_deref(),
                        base.variant.as_deref(),
                        deadline,
                    )
                    .await?;
                    return Err(crate::error::BridgeError::State(format!(
                        "`{model_spec}` 的切换结果未知：服务器没有回答，也没有读回目标选择。\
                         下一条消息会按服务器当前的选择运行；请用 `/model` 重新确认。"
                    )));
                }
            }
        }
        // The mirror write is inside the same step, compare-and-set against the
        // state this pick read when it took the point.
        let written = {
            let _held = pick_gate.enter().await;
            let Some(current) = self.session_settings(thread_key).await else {
                return Ok(PickOutcome::NoTarget);
            };
            if current.session_id.as_deref() != Some(session_id.as_str())
                || current.model != base.model
                || current.variant != base.variant
            {
                return Ok(PickOutcome::StateChanged);
            }
            let outcome = {
                let mut store = self.store.lock().await;
                store.set_mirror_live(
                    thread_key,
                    &session_id,
                    base.model.as_deref(),
                    base.variant.as_deref(),
                    MirrorWrite::ModelWithVariant {
                        model: model_spec,
                        variant: variant.as_deref(),
                    },
                    deadline,
                )?
            };
            settle_mirror(outcome, deadline).await?
        };
        Ok(match mirror_verdict(written) {
            // A durable generation's clear happens on the session (the write
            // carries only the surviving variant): report it from there.
            PickOutcome::Applied {
                cleared_variant: None,
            } if cleared.is_some() => PickOutcome::Applied {
                cleared_variant: cleared,
            },
            other => other,
        })
    }

    /// The conversation's settings plus the identity of the Pending Session
    /// they describe (issue #910), read under one store lock: a `/new` cannot
    /// slip between the two, so a classified pending can be re-verified by
    /// identity at the write. The epoch is `None` for a live session.
    pub(crate) async fn settings_and_pending_epoch(
        &self,
        thread_key: &ThreadKey,
    ) -> Option<(crate::bridge::session::SessionSettings, Option<u64>)> {
        self.store.lock().await.settings_with_pending_epoch(thread_key)
    }

    /// Write one conversation's `/autoaccept` flag, touching only that field
    /// (issue #910): a whole settings snapshot could restore a stale
    /// model/variant over a recorded switch.
    pub(crate) async fn set_auto_accept(
        &self,
        thread_key: &ThreadKey,
        session_id: Option<&str>,
        expected_epoch: u64,
        on: bool,
    ) -> crate::error::Result<bool> {
        self.store
            .lock()
            .await
            .set_auto_accept(thread_key, session_id, expected_epoch, on)
    }

    /// Apply a `/think` pick: `variant: None` clears it (the model's own
    /// default). On a durable generation the variant is written into the
    /// session's model ref — the effective model is resolved first, so
    /// [`PickOutcome::NoModel`] reports a session that cannot carry one (never
    /// a mirror-only write the server would ignore) — and on V1 it stays the
    /// per-prompt mirror. The write is gated and a compare-and-set (issue #910).
    pub(crate) async fn pick_think(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        thread_key: &ThreadKey,
        variant: Option<String>,
    ) -> crate::error::Result<PickOutcome> {
        use crate::bridge::session::MirrorWrite;
        let Some((snapshot, pending_epoch)) = self.settings_and_pending_epoch(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        // A `/think` takes the same pick sequence as `/model`, so overlapping
        // picks for one target apply in start order (gate review).
        let pick_gate = self
            .session_gates
            .gate(&Self::pick_target_key(thread_key, snapshot.session_id.as_deref()));
        let pick_seq = pick_gate.begin_pick();
        let Some(session_id) = snapshot.session_id.clone() else {
            let _held = pick_gate.enter().await;
            if !pick_gate.is_latest_pick(pick_seq) {
                return Ok(PickOutcome::StateChanged);
            }
            let written = self
                .store
                .lock()
                .await
                .set_mirror_pending(
                    thread_key,
                    pending_epoch.unwrap_or_default(),
                    snapshot.model.as_deref(),
                    snapshot.variant.as_deref(),
                    MirrorWrite::Variant(variant.as_deref()),
                    None,
                    None,
                )?
                .written;
            return Ok(mirror_verdict(written));
        };
        if backend.keeps_session_selection() {
            // A durable generation's selection is server state: resolving it and
            // switching it are RPCs, and they plus the mirror write are ONE
            // ordered step under the session's **switch point** — not the state
            // gate, so settings and the next prompt never wait on a server call
            // (issue #910). Ordering `/think` behind a `/model` (and back) is
            // what keeps the server and the mirror agreeing on the last pick.
            let _switching = crate::bridge::session_gates::acquire_switch_bounded(
                &pick_gate,
                crate::bridge::session_gates::SWITCH_SETTLE_BOUND,
            )
            .await?;
            if !pick_gate.is_latest_pick(pick_seq) {
                return Ok(PickOutcome::StateChanged);
            }
            let Some(base) = self.session_settings(thread_key).await else {
                return Ok(PickOutcome::NoTarget);
            };
            if base.session_id.as_deref() != Some(session_id.as_str()) {
                return Ok(PickOutcome::StateChanged);
            }
            // What the session's own selection was before the attempt, with its
            // observation state (issue #910): the reconcile may only call a
            // failure "unchanged" when the previous state was actually read.
            let observed = self
                .observed_selection(backend, &session_id, &base.directory)
                .await;
            // Bounded like every other read under the point (issue #910): a
            // silent server must not hold it open for a `/think`.
            let Some(previous) = tokio::time::timeout(
                crate::bridge::session_gates::SWITCH_RPC_BOUND,
                self.effective_selection(backend, &base),
            )
            .await
            .ok()
            .flatten() else {
                return Ok(PickOutcome::NoModel);
            };
            let attempted = crate::backend::types::ModelInfo {
                id: previous.id.clone(),
                provider_id: previous.provider_id.clone(),
                variant: variant.clone(),
            };
            if let Err(error) = Self::switch_session_model_bounded(backend, &session_id, &attempted).await {
                // Ambiguous (issue #910): the server may hold the new level
                // already. Reconcile, exactly as a `/model` pick does.
                match self
                    .reconcile_switch(backend, &session_id, &base.directory, &attempted, &observed)
                    .await
                {
                    SwitchOutcome::Applied => {}
                    SwitchOutcome::Unchanged => return Err(error),
                    SwitchOutcome::Unknown => {
                        self.forget_mirror_selection(
                            thread_key,
                            &session_id,
                            base.model.as_deref(),
                            base.variant.as_deref(),
                            None,
                        )
                        .await?;
                        return Err(crate::error::BridgeError::State(
                            "思考等级的切换结果未知：服务器没有回答，也没有读回目标选择。\
                             下一条消息会按服务器当前的选择运行；请用 `/think` 重新确认。"
                                .to_string(),
                        ));
                    }
                }
            }
            let written = {
                let _held = pick_gate.enter().await;
                self.store
                    .lock()
                    .await
                    .set_mirror_live(
                        thread_key,
                        &session_id,
                        base.model.as_deref(),
                        base.variant.as_deref(),
                        MirrorWrite::Variant(variant.as_deref()),
                        None,
                    )?
                    .written
            };
            return Ok(mirror_verdict(written));
        }
        let _held = pick_gate.enter().await;
        if !pick_gate.is_latest_pick(pick_seq) {
            return Ok(PickOutcome::StateChanged);
        }
        let Some(current) = self.session_settings(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        if current.session_id.as_deref() != Some(session_id.as_str())
            || current.model != snapshot.model
            || current.variant != snapshot.variant
        {
            return Ok(PickOutcome::StateChanged);
        }
        // A live Codex thread applies a `/think` on its next **new** turn: the
        // adapter's pending carries the effort, and an accepted turn records it
        // as applied for the bridge to commit once (spec #922). The mirror
        // itself keeps the last accepted level until then, so 当前 never shows
        // an unaccepted 待应用 value.
        if backend.owns_next_turn_pending() {
            backend
                .record_pending_variant(&session_id, variant.as_deref())
                .await?;
            return Ok(PickOutcome::Applied {
                cleared_variant: None,
            });
        }
        let written = self
            .store
            .lock()
            .await
            .set_mirror_live(
                thread_key,
                &session_id,
                snapshot.model.as_deref(),
                snapshot.variant.as_deref(),
                MirrorWrite::Variant(variant.as_deref()),
                None,
            )?
            .written;
        Ok(mirror_verdict(written))
    }

    /// Apply an `/agent` pick: `agent: None` clears it (back to the server's
    /// default). On a durable generation (V2) the selection is switched on the
    /// session — a reset resolves the default from the agent catalog and
    /// switches to that id explicitly, because V2 has no "unset" arm. On V1
    /// clearing is purely local: absence of the per-prompt agent is the clear.
    /// The capability, never a selection read, decides which path applies.
    pub(crate) async fn pick_agent(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        thread_key: &ThreadKey,
        agent: Option<String>,
    ) -> crate::error::Result<PickOutcome> {
        let Some(settings) = self.session_settings(thread_key).await else {
            return Ok(PickOutcome::NoTarget);
        };
        let session_id = settings.session_id.clone();
        if let Some(session_id) = session_id.as_deref()
            && backend.switches_agent_on_pick()
        {
            match &agent {
                Some(picked) => backend.switch_session_agent(session_id, picked).await?,
                None => {
                    let Some(default) = backend.default_agent_for_session(session_id).await? else {
                        return Ok(PickOutcome::NoDefaultAgent);
                    };
                    backend.switch_session_agent(session_id, &default).await?;
                }
            }
        }
        // Only the agent field is written (issue #910): a whole snapshot could
        // restore the model/variant another writer changed meanwhile — a switch
        // recorded since this read, for instance.
        if !self
            .set_agent(thread_key, session_id.as_deref(), agent.as_deref())
            .await?
        {
            return Ok(PickOutcome::NoTarget);
        }
        Ok(PickOutcome::Applied {
            cleared_variant: None,
        })
    }

    /// Whether `candidate` is `root` or a sub-task child reachable by walking
    /// up its parent chain (sub-task child sessions carry their own sessionID).
    /// Shared with the turn-end leftover rejection (#187), which filters the
    /// same way when deciding whose requests a dead turn owns.
    pub(crate) async fn descends_from(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        candidate: &str,
        root: &str,
        directory: &str,
    ) -> bool {
        crate::bridge::pollers::walk_parent_chain(backend, candidate, Some(directory), |current| {
            let current = current.to_string();
            async move { (current == root).then_some(true) }
        })
        .await
        .unwrap_or(false)
    }
}

/// One per-content-key single-flight cell (ADR-0076) plus the number of
/// resolvers currently holding it. The `OnceCell` (`get_or_init` /
/// `get_or_try_init`) makes concurrent resolvers of one content key await ONE
/// platform call instead of each missing the cache and repeating it; the holder
/// count makes eviction skip a cell a resolver is still driving. Dropping a held
/// cell would let a concurrent resolver of the same key create a new one and
/// re-run the platform call, which on the image path could re-open B1's
/// embedded-and-sent split: one resolver reads the cached `None` and sends a
/// File Message while another re-uploads and embeds the same bytes.
///
/// The one holder-counted mechanic backs BOTH the per-content upload caches
/// (keyed by content hash) and the File Message once-guard (keyed by
/// `(session, content hash)`); only the key type and the value type differ, and
/// each cache keeps its own alias. The bookkeeping lives here once, so the two
/// can never drift.
pub(crate) struct ContentCell<T> {
    cell: tokio::sync::OnceCell<T>,
    holders: AtomicUsize,
}

impl<T> ContentCell<T> {
    pub(crate) fn new() -> Self {
        Self {
            cell: tokio::sync::OnceCell::new(),
            holders: AtomicUsize::new(0),
        }
    }

    /// Whether no resolver currently holds this cell — the only state in which
    /// eviction may drop it.
    pub(crate) fn is_idle(&self) -> bool {
        self.holders.load(Ordering::SeqCst) == 0
    }
}

/// One resolver's hold on a content cell (ADR-0076 review round 2): taken under
/// the cache lock by the cell lookup and released by `Drop` (cancellation
/// included), so eviction can never drop a cell whose resolution is still in
/// flight — from cell acquisition through the delivery attach.
pub(crate) struct ContentCellHold<T> {
    entry: Arc<ContentCell<T>>,
}

impl<T> ContentCellHold<T> {
    /// Take a hold on `entry` (the entry's holder count is incremented here, so
    /// the lookup and the hold are one atomic step under the cache lock).
    pub(crate) fn new(entry: Arc<ContentCell<T>>) -> Self {
        entry.holders.fetch_add(1, Ordering::SeqCst);
        Self { entry }
    }

    /// The single-flight cell this hold protects.
    pub(crate) fn cell(&self) -> &tokio::sync::OnceCell<T> {
        &self.entry.cell
    }
}

impl<T> Drop for ContentCellHold<T> {
    fn drop(&mut self) {
        self.entry.holders.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The process-local per-content-key single-flight cache (ADR-0076): a content
/// identity maps to the resolution of that content. Bounded by
/// [`CONTENT_CACHE_CAP`], evicting oldest-first among the entries no resolver
/// holds (ADR-0076 review): a re-upload after eviction is harmless — an upload
/// is cheap to repeat and a stale key would be worse — while an in-flight cell
/// is never dropped.
pub(crate) type ContentCellCache<T> = Arc<Mutex<IndexMap<u64, Arc<ContentCell<T>>>>>;

/// The cap on a per-content-key single-flight cache (ADR-0076 review): past it
/// the oldest **idle** entry is evicted, so a long-running bot does not
/// accumulate one entry per distinct file it ever rendered. Eviction only ever
/// drops an entry no resolver holds — the same rule the File Message once-guard
/// applies to an in-flight send: dropping a held cell would let a concurrent
/// resolver of the same key create a new one and re-run the platform call, which
/// on the image path could re-open B1's embedded-and-sent split. Insertion trims
/// idle entries until the map is back at/under the cap (ADR-0076 review round
/// 2), so a batch of `join_all` insertions cannot leave it permanently oversized;
/// a held entry may push it over temporarily, and the next insertion after those
/// holds drop brings it back down. A re-upload of a settled key after eviction
/// is harmless (an upload is cheap and the resulting key is stable on Feishu's
/// side), which the ADR accepts.
pub(crate) const CONTENT_CACHE_CAP: usize = 1024;

/// The process-local File Content image cache (ADR-0076): a content identity
/// (bytes + mime + name, so a different mime never reuses another's verdict)
/// maps to the single-flight resolution of that content. The inner cell holds
/// `Some(image_key)` for an embedded image or `None` for a content the Platform
/// will not embed — a decided non-image AND a failed embed upload alike, so
/// every resolver reads ONE verdict and the ladder degrades uniformly (never
/// one resolver embedding while a concurrent one sends a File Message). Shared
/// process-wide, so identical content uploads once whichever Session or card
/// renders it.
pub(crate) type FileImageCache = ContentCellCache<Option<String>>;

/// The process-local File Content **file** cache (ADR-0076, #649): a content
/// identity (bytes + mime + name — the upload carries the name) maps to the
/// single-flight resolution of that content as a File Message. The inner cell
/// holds `Some(file_key)` for a deliverable file or `None` for a content past
/// Feishu's 30MB message cap; a failed upload leaves the cell uninitialized, so
/// a later poll retries. Single-flight like [`FileImageCache`]: identical
/// content uploads once, whichever Session renders it.
pub(crate) type FileUploadCache = ContentCellCache<Option<String>>;

/// The single-flight cell for `hash` in a per-content-key cache (ADR-0076): the
/// lock, the `entry`, the `OnceCell` creation and the `Arc::clone` the image and
/// file caches both need, in one place. Every concurrent resolver of one content
/// key shares one cell, so the first's platform call is awaited by the rest
/// instead of repeated. Bounded by [`CONTENT_CACHE_CAP`], evicting the oldest
/// IDLE entry first (ADR-0076 review round 2): eviction never drops a cell a
/// resolver is still holding — dropping an in-flight one would let a concurrent
/// resolver of the same key create a new cell and re-run the platform call,
/// which on the image path could re-open B1's embedded-and-sent split. Insertion
/// trims idle entries until the map is back at/under the cap, so a batch of
/// `join_all` insertions cannot leave it permanently oversized; a held entry may
/// push it over temporarily, and the render path's `ContentCacheTrimGuard`
/// (which drops once the batch's holds release) brings it back down even with no
/// later insertion. A re-upload of a settled key after eviction is harmless, and
/// the ADR accepts it.
///
/// Shared by the transcript render path (ADR-0076) and the File Viewer's
/// whole-bytes lane (ADR-0083 §5), so one content identity's upload is
/// single-flight across both surfaces: an image read by a tool and opened again
/// in `/cat` uploads once.
pub(crate) async fn content_cell<T>(cache: &ContentCellCache<T>, hash: u64) -> ContentCellHold<T> {
    let mut cache = cache.lock().await;
    if !cache.contains_key(&hash) {
        // Evict idle entries until at/under the cap: evicting only one per
        // later insertion would leave a large batch permanently oversized.
        while cache.len() >= CONTENT_CACHE_CAP && evict_oldest_idle(&mut cache, |entry| entry.is_idle()) {}
    }
    let entry = Arc::clone(cache.entry(hash).or_insert_with(|| Arc::new(ContentCell::new())));
    ContentCellHold::new(entry)
}

/// The identity of one File Content for the process-local caches (ADR-0076):
/// stable within the process, never persisted. It covers the bytes AND the mime
/// and name (ADR-0076 review, N1): image embeddability depends on the mime and
/// the file upload carries the name, so identical bytes first seen as
/// `application/octet-stream` must not cache a verdict that blocks a later
/// `image/png` embed, and a reused file key must not carry the first upload's
/// name. ONE function keys both surfaces (the transcript render path and the
/// File Viewer's whole-bytes lane), so a content hash from one can never mean
/// another's bytes; `bytes` is the already-read payload, so the identity never
/// re-decodes a large file.
pub(crate) fn content_identity_hash(mime: &str, name: &str, bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    mime.hash(&mut hasher);
    name.hash(&mut hasher);
    hasher.finish()
}

/// The cap on the process-local File Message once-guard (ADR-0076, #649): the
/// guard is in-memory only and a cola restart may resend, so an entry past this
/// bound is evicted oldest-first — an evicted entry may resend, which the ADR
/// accepts, and the bound keeps a long-running bot from accumulating one entry
/// per file it ever sent. The cap is deliberately far past anything a real
/// deployment reaches in one process lifetime (a bot would have to deliver
/// 65 536 distinct `(session, content)` files), so eviction is practically
/// unreachable — it exists only to keep the map bounded, never as a routine
/// path that duplicates a send. Eviction only ever drops an entry no resolver
/// holds (see [`ContentCell`]), so a key whose send is in flight is never
/// evicted; the map can therefore sit one entry per in-flight send past the cap,
/// bounded by concurrency rather than by every file a bot ever sent.
pub(crate) const FILE_MESSAGE_SENDS_CAP: usize = 1 << 16;

/// Evict the oldest entry `is_idle` accepts, returning whether one was dropped
/// (a trim loop uses `false` to learn every remaining entry is held). Shared by
/// the File Message once-guard (#649) and the per-content caches (ADR-0076
/// review round 2): a key whose platform call is in flight is never dropped
/// while a later insertion needs room. An entry with no holder — a completed
/// send, a stale panel's abandoned cell, a cancelled resolver — is reclaimed
/// here; with every entry held (bounded by concurrency) nothing is evicted and
/// the map is allowed to sit past the cap rather than drop an in-flight key.
/// `IndexMap` preserves insertion order, and re-inserting an existing key never
/// moves it, so the first accepted entry is the oldest.
pub(crate) fn evict_oldest_idle<K, V>(map: &mut IndexMap<K, V>, is_idle: impl Fn(&V) -> bool) -> bool {
    if let Some(index) = map.values().position(is_idle) {
        map.shift_remove_index(index);
        true
    } else {
        false
    }
}

/// The process-local File Message once-guard (ADR-0076, #649): `(session_id,
/// content hash)` entries whose File Message has already been sent, so a later
/// poll never repeats it. Keyed by the Session as well as the bytes — the
/// message is replied under one Session's live card, so the same bytes read by
/// another Session still gets its own. The inner `OnceCell` is the single-flight
/// guard for the SEND, exactly like [`FileImageCache`]'s for the upload: two
/// concurrent resolvers of one key await ONE send attempt instead of both
/// missing the guard and posting duplicate File Messages. A failed send is
/// cached too, so the attempt is made exactly once per key. Bounded by
/// [`FILE_MESSAGE_SENDS_CAP`], evicting only idle entries ([`ContentCell`]);
/// a cola restart may resend (accepted).
pub(crate) type FileMessageSends =
    Arc<Mutex<IndexMap<(String, u64), Arc<ContentCell<crate::feishu::card::tool_render::FileDelivery>>>>>;

/// The live cards, the card-handle registry, the per-session card-write locks,
/// the topic cover records, and the platform that sends them.
///
/// Card delivery is inherently a platform call, so the platform rides this
/// handle: every card path (flush, split, resolution, cover sync) reaches
/// Feishu through it rather than through the aggregate.
///
/// **Locks owned:** [`card_map::CardMap`] (per-session accumulator + identity,
/// through [`Self::card`]), `card_handles`, `cover_titles`, and `write_locks`. Ordering:
///
/// 1. A card write takes the session's [`Self::write_lock`] FIRST and holds it
///    across the whole read-send-record sequence (`flush_card`,
///    `split_card_chain`, `resolve_blocks`); everything else is taken inside
///    that sequence. The `write_locks` map is only the lookup from a session id
///    to its lock, held for that step alone.
/// 2. Inside the sequence, [`Self::card`] and `card_handles` are each taken for
///    one step and released. The resolution path (`resolve_blocks`) also snapshots
///    the request flow's `sent_cards`, briefly, while it holds `write_lock`: the
///    documented order is `write_lock` → `sent_cards` → `card_handles`, with no
///    two of `cards`, `sent_cards` and `card_handles` ever held at the same
///    time.
/// 3. `cover_titles` is independent of both.
/// 4. The Background Task State (ADR-0079, ticket #681) is reached through
///    [`Self::tasks`], inside the `cards` lock — the bind-and-seed in
///    `Turn::install_fresh_session` is the live example, and it deliberately
///    shares the cards critical section (issue #671); its per-Session store is
///    keyed by `(session, chain generation)`, and `Turn::recreate` re-keys a
///    binding whose card moved to a fresh session. The one-way order is
///    **`write_lock` → `cards` → task state**, and within task state the
///    **store lock → cell lock**: both are plain synchronous mutexes, taken
///    and released inside a single call — never awaited and never held across
///    an await — so they can be taken inside the `cards` lock without
///    suspending while holding it. No path may hold a task-state guard and then
///    reach for `cards` or `write_lock`.
#[derive(Clone)]
pub(crate) struct CardsHandle {
    /// session_id → the session's one live card (accumulator + card id chain).
    cards: card_map::CardMap,
    /// The card handles (ADR-0038, rule 2): `request_id → message_id` plus, for
    /// every card that shows a live interaction block, the card JSON as last
    /// rendered.
    pub(crate) card_handles: Arc<Mutex<CardHandles>>,
    /// session_id → the cover card's current title for topics created with a
    /// bot cover card as their root (ADR-0023).
    pub(crate) cover_titles: Arc<Mutex<HashMap<String, CoverTitle>>>,
    pub(crate) feishu: Arc<dyn feishu::Platform>,
    /// The Chain Record (ADR-0069): the durable per-session facts about the
    /// Session's Card Chain — the live card record (ADR-0063) and the Wake
    /// Watermark (ADR-0061) — in one store. Written whenever a card becomes
    /// the session's live card or an announcement lands; read by the reap,
    /// the Fresh gate and the render's anchor refresh.
    pub(crate) chains: Arc<crate::bridge::chain::ChainRecords>,
    /// The Background Task State handle (ADR-0079, ticket #681): the module's
    /// per-Session store, beside the Chain Record it seeds from. A card-install
    /// binds the session's cell here and reads the durable tier through it
    /// ([`crate::bridge::tasks::TasksHandle::restore`]).
    pub(crate) tasks: crate::bridge::tasks::TasksHandle,
    /// session_id → the lock serializing that session's card writes. Private:
    /// [`CardsHandle::write_lock`] is the accessor.
    write_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// How long a **preserved-ending card-view read** is awaited before the
    /// ending degrades to the bare card (ms, spec #571 review): the read a
    /// collect or a settle makes to keep the card's body, which the reap pass
    /// must never await unboundedly. It also bounds the `TakenOver` stamp's
    /// view read and PATCH, so a stalled Feishu write cannot hold the Session's
    /// card write lock indefinitely. The Session Sync pass's own request bound
    /// by default; a test may shorten it through the handle.
    pub(crate) preserved_view_timeout_ms: Arc<std::sync::atomic::AtomicU64>,
    /// The process-local File Content image cache (ADR-0076): `content hash →
    /// the single-flight resolution` — an `OnceCell` holding `Some(image_key)`
    /// embedded / `None` not an embeddable image. Shared with the whole process
    /// so identical bytes upload once, whichever Session or card renders them.
    pub(crate) file_images: FileImageCache,
    /// The process-local File Content file cache (ADR-0076, #649):
    /// `content hash → the single-flight resolution` — an `OnceCell` holding
    /// `Some(file_key)` deliverable / `None` past Feishu's 30MB cap.
    pub(crate) file_uploads: FileUploadCache,
    /// The process-local File Message once-guard (ADR-0076, #649): the
    /// `(session_id, content hash)` entries whose File Message already went out,
    /// so a later poll never sends a second one. Single-flight and bounded (see
    /// [`FileMessageSends`]).
    pub(crate) file_messages_sent: FileMessageSends,
    /// The **File Viewer** whole-bytes lane's per-network-call bound (ms,
    /// ADR-0083 §5), shared with the aggregate so a test can shrink it.
    /// [`Self::viewer_transfer_timeout_ms`] is the accessor.
    viewer_transfer_timeout_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Four bounded blocking slots shared by the File Viewer's command and
    /// callback paths on this bridge instance.
    pub(crate) viewer_fs_read_slots: Arc<tokio::sync::Semaphore>,
}

impl CardsHandle {
    #[allow(clippy::too_many_arguments)] // the card handle's wiring list is flat
    pub(crate) fn new(
        cards: card_map::CardMap,
        card_handles: Arc<Mutex<CardHandles>>,
        cover_titles: Arc<Mutex<HashMap<String, CoverTitle>>>,
        feishu: Arc<dyn feishu::Platform>,
        chains: Arc<crate::bridge::chain::ChainRecords>,
        tasks: crate::bridge::tasks::TasksHandle,
        write_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
        preserved_view_timeout_ms: Arc<std::sync::atomic::AtomicU64>,
        file_images: FileImageCache,
        file_uploads: FileUploadCache,
        file_messages_sent: FileMessageSends,
        viewer_transfer_timeout_ms: Arc<std::sync::atomic::AtomicU64>,
        viewer_fs_read_slots: Arc<tokio::sync::Semaphore>,
    ) -> Self {
        Self {
            cards,
            card_handles,
            cover_titles,
            feishu,
            chains,
            tasks,
            write_locks,
            preserved_view_timeout_ms,
            file_images,
            file_uploads,
            file_messages_sent,
            viewer_transfer_timeout_ms,
            viewer_fs_read_slots,
        }
    }

    /// The File Viewer whole-bytes lane's per-network-call bound (ms, ADR-0083
    /// §5).
    pub(crate) fn viewer_transfer_timeout_ms(&self) -> u64 {
        self.viewer_transfer_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The preserved-ending card-view read's bound (ms, spec #571 review).
    pub(crate) fn preserved_view_timeout_ms(&self) -> u64 {
        self.preserved_view_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The lock serializing card writes for `session_id`. Every path that reads
    /// a session's card state, sends the result to Feishu, and then records it
    /// must hold this across the whole sequence: `flush_card`, `split_card_chain`
    /// and `split_chain_for_continuation` (which enqueue their split and flush it under
    /// the same lock; `split_chain_for_continuation` also writes the outgoing card's
    /// ledger handover), `refresh_yielded_ledger` (a yielded card's in-place
    /// ledger update and quiet true-end settle) and `resolve_blocks` are the
    /// holders.
    ///
    /// Two more holders joined for ADR-0100, and both take it across a
    /// read-send-record sequence rather than one call: `/card`'s post-and-arm-seed
    /// (`post_idle_card`: the seed filter, pointer, send, map insert, chain
    /// record and seed) and the prompt sweep's whole surfacing decision
    /// (`RequestFlow::surface`: the inline-host re-check, the block insert/flush
    /// and the standalone send with its `sent_cards`/surface record). The sweep
    /// takes **one** Session's lock at a time: the HOST's for an inline block,
    /// or the REQUEST Session's for a standalone card — never both. A sub-task
    /// request's host is therefore the only lock its inline path holds, and
    /// that lock is released before the standalone fallback takes the child's;
    /// no path takes the reverse order, so a cross-session cycle cannot form.
    pub(crate) async fn write_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.write_locks
            .lock()
            .await
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// The two request flows and the claim state their settlements use.
///
/// **Locks owned:** the flows' own state (`sent_cards`, `question_state`,
/// `answered_results`), the double-click guard `answered_requests`, and the
/// settlement claims `settling_requests`. The claim sets are taken briefly and
/// never held across a backend or Feishu call. When a path needs both a flow's
/// `sent_cards` and the card-handle registry it snapshots one, drops it, then
/// takes the other (one lock order, no deadlock surface).
#[derive(Clone)]
pub(crate) struct RequestsHandle {
    /// Permission flow: owns `sent_cards`, polls pending requests, auto-accepts
    /// for `/autoaccept` sessions, and handles the "perm" card action.
    pub(crate) permission: Arc<RequestFlow>,
    /// Question flow: owns `sent_cards` + the question kind's request/partial
    /// state, polls pending questions, and handles the "question" card action.
    pub(crate) question: Arc<RequestFlow>,
    /// Auth flow: polls ACP pending auth surfaces and handles the "auth" card
    /// action (ADR-0147, #1598).
    pub(crate) auth: Arc<RequestFlow>,
    /// request ids already answered on the permission/question cards. Guards
    /// against double-click races.
    pub(crate) answered_requests: Arc<Mutex<HashSet<String>>>,
    /// Request ids whose settlement cola has STARTED, each with its claim time.
    /// While an id sits here its disappearance from the pending list is cola's
    /// own doing, so the sweep's vanished passes must not read it as another
    /// client's resolution (`resolve_blocks` clears the claim once it settled);
    /// a claim older than [`SETTLING_CLAIM_TTL`] is abandoned and dropped by
    /// [`Self::claimed_requests`].
    pub(crate) settling_requests: Arc<Mutex<HashMap<String, std::time::Instant>>>,
}

impl RequestsHandle {
    /// The flow that owns requests of `kind` — the pairing of every request
    /// kind with its poller and settlement state.
    pub(crate) fn flow_for(&self, kind: InteractionKind) -> &Arc<RequestFlow> {
        match kind {
            InteractionKind::Permission => &self.permission,
            InteractionKind::Question => &self.question,
            InteractionKind::Auth => &self.auth,
        }
    }

    /// The wait blocking `session_id`, if any (ADR-0054): the two kinds'
    /// pending records combine into the card's wait vocabulary.
    pub(crate) async fn wait_for(&self, session_id: &str) -> Option<crate::feishu::card::AwaitingAction> {
        use crate::feishu::card::AwaitingAction;
        match (
            self.permission.is_pending_for(session_id).await,
            self.question.is_pending_for(session_id).await,
        ) {
            (true, true) => Some(AwaitingAction::Both),
            (true, false) => Some(AwaitingAction::Permission),
            (false, true) => Some(AwaitingAction::Question),
            (false, false) => None,
        }
    }

    /// The requests cola itself is answering or has answered — `answered_requests`
    /// plus the live `settling_requests` claims. The sweep's vanished passes
    /// take one snapshot of this per pass: a request that disappeared from the
    /// pending list because cola handled it must never be read as another
    /// client's resolution. A settlement claim older than [`SETTLING_CLAIM_TTL`]
    /// is dropped here: its task died before rendering the receipt, and
    /// suppressing the request forever would strand its card.
    pub(crate) async fn claimed_requests(&self) -> HashSet<String> {
        let mut claimed = self.answered_requests.lock().await.clone();
        let mut settling = self.settling_requests.lock().await;
        let now = std::time::Instant::now();
        settling.retain(|_, at| now.duration_since(*at) < SETTLING_CLAIM_TTL);
        claimed.extend(settling.keys().cloned());
        claimed
    }
}

/// The per-session wait state: prompt serialization, the `/stop` marker, and
/// the reminder/pin machinery for pending requests.
///
/// **Locks owned:** `inflight` and `stopped_sessions` (plain sets, taken alone
/// and held briefly, never across an await), plus the reminder's and the
/// message-pin registry's own inner mutexes. Those two inner mutexes ARE held
/// across the platform's reminder/pin calls (`set_instant_reminder`,
/// `pin_message`/`unpin_message`): the decision, the call and the state update
/// are one transition, with the failure latch updated inside the guard, so a
/// concurrent sweep cannot interleave a second pin or clear. No lock here is
/// ever nested with another handle's lock.
#[derive(Clone)]
pub(crate) struct WaitsHandle {
    /// Session ids with a prompt currently in flight (serializes prompts per
    /// session so concurrent messages don't clobber each other's cards).
    pub(crate) inflight: Arc<Mutex<HashSet<String>>>,
    /// Whether a `/restart-runtime` or client switch is in flight (ADR-0128),
    /// set under `inflight` so admission and the restart cannot interleave: an
    /// admitted Turn is exactly what a restart kills.
    pub(crate) restart_in_progress: Arc<std::sync::atomic::AtomicBool>,
    /// Whether a client switch froze Pending declarations (ADR-0145). Only a
    /// client switch sets it; `/restart-runtime` leaves pending declarations
    /// allowed.
    pub(crate) declarations_frozen: Arc<std::sync::atomic::AtomicBool>,
    /// The submission gate (ADR-0128): a prompt holds a read guard across its
    /// backend submission; the restart's claim takes the write guard while it
    /// sets `restart_in_progress`. See
    /// [`crate::bridge::restart::RestartClaim::take`].
    pub(crate) submission_gate: Arc<tokio::sync::RwLock<()>>,
    /// The declaration gate: a fresh-topic opening holds a read guard across
    /// cover/seed/set_pending; a client-switch claim drains it (bounded)
    /// before freezing declarations.
    pub(crate) declaration_gate: Arc<tokio::sync::RwLock<()>>,
    /// A restart/switch claim reservation held from acquisition; the freeze
    /// flag stays false until the bounded declaration drain completes.
    pub(crate) restart_claim_reserved: Arc<std::sync::atomic::AtomicBool>,
    /// Prompt submissions currently holding the gate's read guard (ADR-0128).
    pub(crate) inflight_submissions: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-session out-of-turn renderer leases (ADR-0109): see
    /// [`Self::acquire_render_lease`].
    pub(crate) render_leases: Arc<Mutex<HashMap<String, RenderLease>>>,
    /// Session ids with an inbound user message being routed to them (#424):
    /// set at message admission — earlier than `inflight`, because the message
    /// is invisible to the Session Transcript until its Turn writes it — and
    /// cleared by the Turn that takes it, or by the handler when it merges as
    /// a Supplement. A Session Sync Fresh continuation checks it before
    /// posting, so a message arriving inside the Sync read's window cannot be
    /// raced. An entry older than [`INBOUND_CLAIM_TTL`] reads as absent: a
    /// lost clear degrades to "no claim", never to a blocked continuation.
    pub(crate) inbound: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// Session ids whose run was interrupted by `/stop`; the post-prompt drain
    /// (ADR-0043) reads it so a stopped session finalizes promptly.
    pub(crate) stopped_sessions: Arc<Mutex<HashSet<String>>>,
    /// The Instant Reminder lifecycle (ADR-0043): pins a Chat/Topic while a
    /// Permission/Question is pending. Off means every method is a no-op.
    pub(crate) reminder: Arc<ReminderState>,
    /// The waiting-card pin registry (ADR-0043 amendment): pins the exact card a
    /// pending Permission/Question lives on. Same `[bridge] instant_reminder`
    /// opt-in as the reminder itself.
    pub(crate) message_pins: Arc<MessagePins>,
}

/// How long an un-cleared inbound claim suppresses a Fresh continuation
/// (#424). Far longer than any real admission (a Turn claims the session in
/// milliseconds), short enough that a missed clear cannot wedge a session's
/// continuations for the process lifetime.
const INBOUND_CLAIM_TTL: std::time::Duration = std::time::Duration::from_secs(120);

/// The out-of-turn renderer's lease, owned for its window (ADR-0109, ADR-0113).
/// Dropping it releases the lease — **including on a panic unwind** — so a
/// renderer that dies without observing a yield request cannot leave a waiting
/// user message without a guard forever.
pub(crate) struct RenderLeaseOwner {
    waits: WaitsHandle,
    session_id: String,
}

impl Drop for RenderLeaseOwner {
    fn drop(&mut self) {
        let waits = self.waits.clone();
        let session_id = std::mem::take(&mut self.session_id);
        // The release is async and a `Drop` cannot await: hand it to the
        // runtime. A panic during shutdown must not abort the process from a
        // Drop, so the spawn is best-effort.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle.spawn(async move {
                    waits.release_render_lease(&session_id).await;
                });
            }));
            let _ = spawned;
        }
    }
}

/// One Session's out-of-turn renderer lease (ADR-0109): how many renderers are
/// in their window, whether the FIRST of them claimed the inflight guard (a
/// guard a Turn already held is not ours to release), and whether a waiting
/// user message asked the window to yield (ADR-0113).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RenderLease {
    pub(crate) count: usize,
    pub(crate) owns_guard: bool,
    /// A retirement was requested: the holders stop before their next write and
    /// release, handing the chain to the Turn that is waiting for it
    /// ([`WaitsHandle::retire_render_lease`]). Cleared by the first acquire of a
    /// NEW window, so a replacement renderer is never retired for the previous
    /// window's request.
    pub(crate) retire: bool,
}

impl WaitsHandle {
    /// Take (or join) the renderer lease for `session_id` (ADR-0109): the
    /// first holder claims the Session's inflight guard when no Turn/follow
    /// already holds it, and the last release gives it back. A replacement
    /// renderer that starts while a retiring one is still winding down joins
    /// its count, so neither exit can remove the guard the other is rendering
    /// under.
    pub(crate) async fn acquire_render_lease(&self, session_id: &str) {
        let mut leases = self.render_leases.lock().await;
        let lease = leases.entry(session_id.to_string()).or_default();
        if lease.count == 0 {
            // A NEW window starts fresh: the previous window's retirement
            // request must not kill the replacement renderer (ADR-0113).
            lease.retire = false;
            let mut inflight = self.inflight.lock().await;
            // A Turn or follow already proves the writer; never release its
            // claim on our exit.
            lease.owns_guard = !inflight.contains(session_id);
            if lease.owns_guard {
                inflight.insert(session_id.to_string());
            }
        }
        lease.count += 1;
    }

    /// Ask the renderers currently in their window for `session_id` to yield
    /// (ADR-0113): a waiting user message proved no run can be steered, so the
    /// in-process renderer holds a guard it cannot use for that message. The
    /// holder observes it through [`Self::should_yield`] before its writes; the
    /// one exception is the stop terminal's single reconcile pass, which must
    /// land its settled tool states before ⏹ is stamped. A request with no lease
    /// is a no-op.
    pub(crate) async fn retire_render_lease(&self, session_id: &str) {
        if let Some(lease) = self.render_leases.lock().await.get_mut(session_id) {
            lease.retire = true;
        }
    }

    /// Whether the lease currently held for `session_id` was asked to yield.
    /// False when there is no lease (nothing to retire) — a caller that owns no
    /// lease never stops for this.
    pub(crate) async fn render_lease_retire_requested(&self, session_id: &str) -> bool {
        self.render_leases
            .lock()
            .await
            .get(session_id)
            .is_some_and(|lease| lease.retire)
    }

    /// [`Self::render_lease_retire_requested`] with the yield logged once,
    /// `label` naming the loop that stops. The out-of-turn loops use this; a
    /// test reads the bare predicate.
    pub(crate) async fn should_yield(&self, session_id: &str, label: &str) -> bool {
        let yield_now = self.render_lease_retire_requested(session_id).await;
        if yield_now {
            tracing::info!("{label}: session {session_id} yielding its chain to a waiting message");
        }
        yield_now
    }

    /// Take (or join) the Session's renderer lease and return its owner
    /// (ADR-0109, ADR-0113): the lease is released when the returned value
    /// drops, so a render loop's panic unwind cannot strand the guard.
    pub(crate) async fn lease_render(&self, session_id: &str) -> RenderLeaseOwner {
        self.acquire_render_lease(session_id).await;
        RenderLeaseOwner {
            waits: self.clone(),
            session_id: session_id.to_string(),
        }
    }

    /// Give the Session's inflight guard back, unless an out-of-turn renderer
    /// still holds a lease (ADR-0109): the renderer keeps rendering, so the
    /// guard transfers to it rather than disappearing. A Turn or follow that
    /// releases while a replacement renderer is winding up keeps the chain live.
    pub(crate) async fn release_guard(&self, session_id: &str) {
        let mut leases = self.render_leases.lock().await;
        if let Some(lease) = leases.get_mut(session_id) {
            lease.owns_guard = true;
            return;
        }
        self.inflight.lock().await.remove(session_id);
    }

    /// Release one renderer lease slot; the last one also releases the guard it
    /// claimed. A session with no lease is a no-op (a caller that never
    /// acquired must not release someone else's guard). The leases lock stays
    /// held across the guard release, so a replacement acquire cannot see the
    /// guard still present and then lose it to this exit.
    pub(crate) async fn release_render_lease(&self, session_id: &str) {
        let mut leases = self.render_leases.lock().await;
        let Some(lease) = leases.get_mut(session_id) else {
            return;
        };
        lease.count = lease.count.saturating_sub(1);
        if lease.count > 0 {
            return;
        }
        let owns_guard = lease.owns_guard;
        leases.remove(session_id);
        if owns_guard {
            self.inflight.lock().await.remove(session_id);
        }
    }

    /// Whether an out-of-turn renderer's lease is the only thing holding
    /// `session_id`'s in-flight guard — the lease CLAIMED it, so no Turn owns
    /// the chain (a Turn cannot start while a lease owns the guard, and a
    /// renderer that joins a Turn's guard records `owns_guard = false`).
    ///
    /// A lease is not proof of a writer (#1086, ADR-0113): a restart-armed Wake
    /// continuation rehydrates a card and holds the guard while no run is live,
    /// so a continuation handed to it is never rendered. The failed-steer
    /// continuation requires a Turn's own guard, never this.
    pub(crate) async fn owns_render_lease(&self, session_id: &str) -> bool {
        self.render_leases
            .lock()
            .await
            .get(session_id)
            .is_some_and(|lease| lease.owns_guard)
    }

    /// Whether this session's run was stopped with `/stop` — the sticky marker
    /// the drain rule (ADR-0043) and the stop terminal (#394) read. One
    /// accessor so the lock-and-check exists in one place, and every reader
    /// sees the same fact.
    pub(crate) async fn is_stopped(&self, session_id: &str) -> bool {
        self.stopped_sessions.lock().await.contains(session_id)
    }

    /// Mark that a user message is being routed to `session_id` (#424). The
    /// Fresh continuation checks this before posting because the message
    /// cannot yet be seen in the transcript.
    pub(crate) async fn note_inbound(&self, session_id: &str) {
        self.inbound
            .lock()
            .await
            .insert(session_id.to_string(), std::time::Instant::now());
    }

    /// Drop `session_id`'s inbound claim: the message was admitted by a Turn
    /// or merged as a Supplement.
    pub(crate) async fn clear_inbound(&self, session_id: &str) {
        self.inbound.lock().await.remove(session_id);
    }

    /// Whether a message is (still) being routed to `session_id`. A claim past
    /// the TTL is dropped here, so a missed clear reads as no claim.
    pub(crate) async fn inbound_pending(&self, session_id: &str) -> bool {
        let mut inbound = self.inbound.lock().await;
        match inbound.get(session_id) {
            Some(at) if at.elapsed() < INBOUND_CLAIM_TTL => true,
            Some(_) => {
                inbound.remove(session_id);
                false
            }
            None => false,
        }
    }
}

/// The turn knobs: the completion-notice flags, the injectable cadences and
/// thresholds, and the default work directory. Holds no locks (the cadences are
/// atomics).
#[derive(Clone)]
pub(crate) struct TurnConfig {
    /// Whether to send the group completion notice.
    pub(crate) group_completion_notice: bool,
    /// Whether to send the long-task completion notice in p2p.
    pub(crate) long_task_notice: bool,
    /// The long-task notice threshold (ms); injectable for tests.
    pub(crate) long_task_notice_ms: Arc<AtomicU64>,
    /// The Completion Notice's repaint delay (ms, #650): how long a notice waits
    /// after its terminal write's carrier is accepted before it is sent;
    /// injectable for tests.
    pub(crate) completion_notice_delay_ms: Arc<AtomicU64>,
    /// A Turn's render poll cadence (ms); injectable for tests.
    pub(crate) turn_render_poll_ms: Arc<AtomicU64>,
    /// How often the live Turn probes HEAD for a mid-turn footer refresh (ms,
    /// #1219); injectable for tests.
    pub(crate) turn_work_context_probe_ms: Arc<AtomicU64>,
    /// The single grace (ms) on the post-prompt path (#603): the merged
    /// unbounded drain's lost-contact / panel-grace bound (#284/#386) and the
    /// unreceived waiting-hint delay (ADR-0062) — deliberately one knob;
    /// injectable for tests.
    pub(crate) turn_follow_grace_ms: Arc<AtomicU64>,
    /// Per-read bound on the out-of-turn drain follow (ms, #386); injectable
    /// for tests.
    pub(crate) turn_follow_read_timeout_ms: Arc<AtomicU64>,
    /// Default directory for new sessions (from `[bridge] work_dir`).
    work_dir: Option<String>,
    /// The base ref `/diff` compares against when the command names none
    /// (`[review] base`, spec #803). `None` leaves the producer's
    /// `origin/main` → `main` resolution.
    review_base: Option<String>,
    /// The parent directory for new worktrees (`[worktree] root`,
    /// ADR-0088), relative to the primary checkout unless absolute.
    worktree_root: std::path::PathBuf,
    /// The configured integration ref new worktrees start from
    /// (`[worktree] base`, ADR-0095); `None` runs the ladder.
    worktree_base: Option<String>,
}

impl TurnConfig {
    #[allow(clippy::too_many_arguments)] // the turn knobs are a flat wiring list
    pub(crate) fn new(
        group_completion_notice: bool,
        long_task_notice: bool,
        long_task_notice_ms: Arc<AtomicU64>,
        turn_render_poll_ms: Arc<AtomicU64>,
        turn_work_context_probe_ms: Arc<AtomicU64>,
        turn_follow_grace_ms: Arc<AtomicU64>,
        turn_follow_read_timeout_ms: Arc<AtomicU64>,
        completion_notice_delay_ms: Arc<AtomicU64>,
        work_dir: Option<String>,
        review_base: Option<String>,
        worktree_root: std::path::PathBuf,
        worktree_base: Option<String>,
    ) -> Self {
        Self {
            group_completion_notice,
            long_task_notice,
            long_task_notice_ms,
            turn_render_poll_ms,
            turn_work_context_probe_ms,
            turn_follow_grace_ms,
            turn_follow_read_timeout_ms,
            completion_notice_delay_ms,
            work_dir,
            review_base,
            worktree_root,
            worktree_base,
        }
    }

    /// The configured base ref for `/diff` (`[review] base`), if any.
    pub(crate) fn review_base(&self) -> Option<&str> {
        self.review_base.as_deref()
    }

    /// The configured parent directory for new worktrees (`[worktree] root`).
    pub(crate) fn worktree_root(&self) -> &std::path::Path {
        &self.worktree_root
    }

    /// The configured integration ref for new worktrees (`[worktree] base`).
    pub(crate) fn worktree_base(&self) -> Option<&str> {
        self.worktree_base.as_deref()
    }

    /// The directory a brand-new session starts in: `[bridge] work_dir` when
    /// configured, else the process working directory. `/dir` still overrides
    /// per session.
    pub(crate) fn default_session_directory(&self) -> String {
        self.work_dir
            .clone()
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            })
    }

    /// The render poll cadence for a Turn (ms).
    pub(crate) fn render_poll_ms(&self) -> u64 {
        self.turn_render_poll_ms.load(Ordering::Relaxed)
    }

    /// How often the live Turn probes HEAD for a mid-turn footer refresh (ms,
    /// #1219).
    pub(crate) fn work_context_probe_ms(&self) -> u64 {
        self.turn_work_context_probe_ms.load(Ordering::Relaxed)
    }

    /// The single grace (ms) on the post-prompt path: the merged drain's
    /// lost-contact / panel-grace bound and the unreceived waiting-hint delay —
    /// one knob by design (#284/#386, ADR-0062, #603). See the field's docs.
    pub(crate) fn follow_grace_ms(&self) -> u64 {
        self.turn_follow_grace_ms.load(Ordering::Relaxed)
    }

    /// The unified per-read bound on the post-prompt path (ms, #386/#603): every
    /// drain read (transcript and status) and the out-of-turn follow's reads.
    pub(crate) fn follow_read_timeout_ms(&self) -> u64 {
        self.turn_follow_read_timeout_ms.load(Ordering::Relaxed)
    }

    /// The Completion Notice's opt-in rules as a bundle of their own, so
    /// Session Sync — which settles a yielded card's quiet true end and sends
    /// the same notice, without a Turn's config or its cadence knobs — can
    /// carry exactly what the notice decides on (ADR-0060).
    pub(crate) fn notice_rules(&self) -> NoticeRules {
        NoticeRules::new(
            self.group_completion_notice,
            self.long_task_notice,
            Arc::clone(&self.long_task_notice_ms),
            Arc::clone(&self.completion_notice_delay_ms),
        )
    }
}

/// The Completion Notice's opt-in rules (ADR-0043 amendment 2026-09-21), split
/// out of [`TurnConfig`] for callers that are not a Turn: whether groups notify,
/// whether a long p2p run notifies, the injectable threshold, and the repaint
/// delay the send waits out (#650). The threshold and the delay stay the SAME
/// atomics as the Turn config's, so a test that stores a tiny value moves both
/// clock readers at once.
#[derive(Clone)]
pub(crate) struct NoticeRules {
    pub(crate) group_completion_notice: bool,
    pub(crate) long_task_notice: bool,
    long_task_notice_ms: Arc<AtomicU64>,
    completion_notice_delay_ms: Arc<AtomicU64>,
}

impl NoticeRules {
    pub(crate) fn new(
        group_completion_notice: bool,
        long_task_notice: bool,
        long_task_notice_ms: Arc<AtomicU64>,
        completion_notice_delay_ms: Arc<AtomicU64>,
    ) -> Self {
        Self {
            group_completion_notice,
            long_task_notice,
            long_task_notice_ms,
            completion_notice_delay_ms,
        }
    }

    pub(crate) fn long_task_notice_ms(&self) -> u64 {
        self.long_task_notice_ms.load(Ordering::Relaxed)
    }

    /// The repaint delay (ms) the notice waits out after its terminal write's
    /// carrier is accepted (#650, ADR-0074 §3's amendment).
    pub(crate) fn completion_notice_delay_ms(&self) -> u64 {
        self.completion_notice_delay_ms.load(Ordering::Relaxed)
    }
}

/// The narrow handle bundle a Turn runs on (spec #298, A1): exactly the
/// concerns [`Turn::run`](crate::bridge::turn::Turn::run) uses — sessions,
/// cards, the request and wait state, the backend, the platform and the turn
/// config. Built by the coordinator, never by the Turn.
#[derive(Clone)]
pub(crate) struct TurnHandles {
    pub(crate) sessions: SessionsHandle,
    pub(crate) cards: CardsHandle,
    pub(crate) requests: RequestsHandle,
    pub(crate) waits: WaitsHandle,
    pub(crate) backend: Arc<dyn crate::backend::Backend>,
    pub(crate) platform: Arc<dyn feishu::Platform>,
    pub(crate) config: TurnConfig,
    /// The shared Background Task runtime reconciliation (#589): the drain's
    /// read observes it, so a task that dies mid-turn ends the turn directly.
    pub(crate) runtime_reconcile: Arc<crate::bridge::runtime::RuntimeReconcile>,
    /// The one owner of the on-disk layout (ADR-0090 §6). A Turn's flows reach
    /// the pid record, the restart notice and the Terminal Log root through it.
    pub(crate) layout: crate::state::StateLayout,
    /// The configured Access List path, used by the Host open_id fallback for
    /// session-less request-scoped elicitations.
    pub(crate) access_file: std::path::PathBuf,
    /// The per-session model/thinking-level serialization points (issue #910):
    /// the pre-flight takes its session's gate before deciding the selection
    /// the prompt will run with.
    pub(crate) session_gates: crate::bridge::session_gates::SessionGates,
    /// Sessions and user messages that carried the Platform Context (issue #1306).
    pub(crate) platform_context: crate::bridge::platform_context::PlatformContextHandle,
}

impl TurnHandles {
    /// The same handles as the flow bundle — every concern but the turn
    /// config — for the flows that run under a Turn (the shared out-of-turn
    /// settle loop the follow and the Wake continuation both run takes this).
    pub(crate) fn flow(&self) -> FlowHandles {
        FlowHandles {
            sessions: self.sessions.clone(),
            cards: self.cards.clone(),
            requests: self.requests.clone(),
            waits: self.waits.clone(),
            backend: Arc::clone(&self.backend),
            platform: Arc::clone(&self.platform),
            runtime_reconcile: Arc::clone(&self.runtime_reconcile),
            layout: self.layout.clone(),
            access_file: self.access_file.clone(),
            platform_context: Arc::clone(&self.platform_context),
        }
    }
}

/// The bundle every flow runs on (spec #298, B): the four per-concern handles
/// plus the two adapters. The request flow and the external-message flow use it
/// whole; the command, topic and poll bundles embed it and add their own state.
///
/// A bundle holds no locks of its own — it is a named combination of the
/// handles above, each of which documents its own locks.
#[derive(Clone)]
pub(crate) struct FlowHandles {
    pub(crate) sessions: SessionsHandle,
    pub(crate) cards: CardsHandle,
    pub(crate) requests: RequestsHandle,
    pub(crate) waits: WaitsHandle,
    pub(crate) backend: Arc<dyn crate::backend::Backend>,
    pub(crate) platform: Arc<dyn feishu::Platform>,
    /// The shared Background Task runtime reconciliation (#589): Session Sync
    /// and the out-of-turn settle loop observe through the one process-wide
    /// throttle this carries.
    pub(crate) runtime_reconcile: Arc<crate::bridge::runtime::RuntimeReconcile>,
    /// The one owner of the on-disk layout (ADR-0090 §6).
    pub(crate) layout: crate::state::StateLayout,
    /// The configured Access List path, so a session-less request-scoped
    /// elicitation can fall back to the Host's p2p conversation by open_id.
    pub(crate) access_file: std::path::PathBuf,
    /// Sessions and user messages that carried the Platform Context (issue #1306).
    pub(crate) platform_context: crate::bridge::platform_context::PlatformContextHandle,
}

impl FlowHandles {
    /// How long a mapping change waits for the client's best-effort release of
    /// the session it no longer mirrors. The client's unsubscribe is one round
    /// trip; a stalled server must not hold the user's command, so past this
    /// bound the release is logged and abandoned (the client still finishes it
    /// on its own — a bounded wait never abandons the local teardown).
    const SESSION_RELEASE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

    /// Tell the client the bridge no longer mirrors `session_id`, so it may
    /// free whatever it retained for it (a push subscription, say). **Best
    /// effort**: the mapping change has already happened locally and the server
    /// session stays untouched, so a failure — or a client too slow to answer —
    /// is logged and never fails the command that dropped the mapping.
    async fn release_mirror(&self, session_id: &str) {
        match tokio::time::timeout(
            Self::SESSION_RELEASE_BOUND,
            self.backend.release_session(session_id),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                session = %session_id,
                "the client could not release the session it no longer mirrors: {error}"
            ),
            Err(_) => tracing::warn!(
                session = %session_id,
                "the client did not release the session it no longer mirrors within {:?}",
                Self::SESSION_RELEASE_BOUND
            ),
        }
    }

    /// Give the runtime back what this process holds before an explicit exit
    /// (issue #918): a restart or a self-update is about to re-exec, and the
    /// next process will open its own connection.
    ///
    /// Best effort and **bounded**: the caller is already leaving, so a wedged
    /// runtime must never delay the exit. The backend's own pass takes the
    /// budget; the backstop in [`crate::backend::lifecycle::detach_within`] is
    /// the guarantee if an implementation ignores it. A client with nothing to
    /// give back (OpenCode) is a no-op.
    pub(crate) async fn detach_for_exit(&self) {
        crate::backend::lifecycle::detach_within(&*self.backend, crate::backend::lifecycle::DETACH_BUDGET)
            .await;
    }

    /// Promote `entry` as its thread's Active Session, then collect what the
    /// activation displaced (ADR-0059, spec #405). Two Sessions can be left
    /// without a continuation here:
    ///
    /// - the target thread's previous Active Session, which a message in this
    ///   thread can no longer continue;
    /// - `entry`'s previous owner, when it was mapped to ANOTHER thread: the
    ///   atomic store write replaces that mapping (a `--force` steal), so the
    ///   old owner's card must not keep sitting on 「⏳ 等待后台任务」.
    ///
    /// Both ids are captured **before** the write, but every collect runs
    /// **after** it persisted: the store's activation is atomic, so a refused
    /// save leaves the mapping with the old owner and neither card may be
    /// stamped `SwitchedAway` for a switch that never happened. Re-activating
    /// the already-active session collects nothing.
    ///
    /// Each displaced Session is no longer what its chat mirrors, so its
    /// client-held stream is released best-effort (it stays mapped and
    /// switchable; a later read re-adopts it).
    ///
    /// This and the other operations below are the ONLY way to change a
    /// thread's Active Session mapping outside [`SessionsHandle`]: the raw
    /// mutators are module-private, so no switch/adopt/steal path can forget
    /// the collect. A **Pending Session** declaration deliberately does not
    /// collect: the superseded session stays mapped and switchable, and the
    /// next Turn in the thread collects its card — the Turn's supersede collect
    /// reads every mapped session.
    pub(crate) async fn activate(&self, entry: SessionEntry) -> crate::error::Result<()> {
        self.activate_collecting(entry, false).await
    }

    /// Promote `entry` as its thread's Active Session for an adoption,
    /// takeover or re-activation (#1474), collecting displaced waiting cards
    /// with the same rules as [`Self::activate`]. The store resolves the
    /// Thread Origin under its lock — preserving this thread's recorded
    /// origin when the Session is still mapped here, recording `Adopted`
    /// otherwise — so a stale caller snapshot cannot resurrect `ColaCreated`.
    pub(crate) async fn activate_adopted(&self, entry: SessionEntry) -> crate::error::Result<()> {
        self.activate_collecting(entry, true).await
    }

    async fn activate_collecting(&self, entry: SessionEntry, adopted: bool) -> crate::error::Result<()> {
        let session_id = entry.session_id.clone();
        // Both displacement facts and the atomic activation share ONE store
        // critical section: a switch cannot read the previous Active Session,
        // lose the lock to another switch, and then collect a card the other
        // switch already superseded. The activation's save stays atomic, so a
        // refused write still leaves both mappings and their cards untouched.
        let (displaced, stolen) = if adopted {
            self.sessions.activate_adopted_with_displacements(entry).await?
        } else {
            self.sessions.activate_with_displacements(entry).await?
        };
        if let Some(previous) = displaced {
            Turn::collect_waiting(&self.cards, &previous, CollectReason::SwitchedAway).await;
            self.release_mirror(&previous).await;
        }
        if stolen {
            Turn::collect_waiting(&self.cards, &session_id, CollectReason::SwitchedAway).await;
            self.release_mirror(&session_id).await;
        }
        Ok(())
    }

    /// Unmap `session_id` — a `--force` steal by another thread, or a dead
    /// mapping being replaced — collecting the waiting card it leaves behind
    /// (ADR-0059, spec #405): the Session stops being any thread's Active
    /// Session, so its card must not keep sitting on 「⏳ 等待后台任务」. The
    /// collect runs only after the removal persisted: a refused save leaves the
    /// mapping in place, and then its card must stay untouched. The returned
    /// entry is the removed mapping, `None` when nothing was mapped (and then
    /// nothing is collected). A removed mapping has its client-held stream
    /// released best-effort — the server session stays.
    pub(crate) async fn unmap(&self, session_id: &str) -> crate::error::Result<Option<SessionEntry>> {
        let removed = self.sessions.remove_session(session_id).await?;
        if removed.is_some() {
            Turn::collect_waiting(&self.cards, session_id, CollectReason::SwitchedAway).await;
            self.release_mirror(session_id).await;
        }
        Ok(removed)
    }

    /// Unmap every mapping of `thread_key` (`/switch forget`), collecting each
    /// removed Session's waiting card (ADR-0059, spec #405) and releasing its
    /// client-held stream best-effort (the server sessions stay).
    pub(crate) async fn unmap_thread(
        &self,
        thread_key: &ThreadKey,
    ) -> crate::error::Result<Vec<SessionEntry>> {
        let removed = self.sessions.remove_thread_sessions(thread_key).await?;
        for entry in &removed {
            Turn::collect_waiting(&self.cards, &entry.session_id, CollectReason::SwitchedAway).await;
            self.release_mirror(&entry.session_id).await;
        }
        Ok(removed)
    }

    /// Remove every store reference to a **Gone Directory** (#864): this
    /// client's mappings and every Pending whose directory is in `gone`, in ONE
    /// mutation and one write — the `/switch forget` shape, not one `unmap` per
    /// record. After the write, each removed mapping's waiting card is collected
    /// (its Session stopped being active, ADR-0059), its mirror released, and
    /// each removed Pending's topic cover PATCHed to the gone copy. `Ok(None)`
    /// means the store had no matching record by the time the write ran.
    pub(crate) async fn forget_directories(
        &self,
        gone: &std::collections::BTreeSet<String>,
    ) -> crate::error::Result<Option<(Vec<SessionEntry>, Vec<PendingEntry>)>> {
        let records = { self.sessions.store.lock().await.gone_records(gone) };
        if records.is_empty() {
            return Ok(None);
        }
        // The write comes FIRST, exactly `/switch forget`'s order: a card is
        // collected because its Session stopped being active (ADR-0059), so a
        // refused write must leave a surviving mapping's card untouched.
        let (entries, pendings) = {
            let mut store = self.sessions.store.lock().await;
            store.remove_gone_records(gone, &records)?
        };
        for entry in &entries {
            Turn::collect_waiting(&self.cards, &entry.session_id, CollectReason::SwitchedAway).await;
            self.release_mirror(&entry.session_id).await;
        }
        for pending in &pendings {
            crate::bridge::topic::cover_pending_gone(self, pending).await;
        }
        self.sessions.invalidate_cache().await;
        Ok(Some((entries, pendings)))
    }

    /// Create a brand-new session on the current server and make it the
    /// thread's Active Session through [`Self::activate`] (so a session it
    /// displaces is collected: a 404 recreate can leave another mapped session
    /// active until this activation takes over). The per-session overrides
    /// reset to defaults, but the topic's creation messages
    /// (`topic_anchor`/`topic_root`, ADR-0023) are Feishu message ids — not
    /// session state — and survive so the quote-injection guard keeps working
    /// after the recreate.
    pub(crate) async fn create_fresh_session(
        &self,
        thread_key: &ThreadKey,
        directory: String,
        topic_anchor: Option<String>,
        topic_root: Option<String>,
    ) -> crate::error::Result<String> {
        let mut input = self.backend.new_session_input(Some(&directory));
        input.origin = crate::config::ThreadOrigin::ColaCreated;
        input.origin_thread = Some(thread_key.clone());
        let session = self
            .create_session_for_thread(thread_key, &directory, &input)
            .await?;
        let mut entry = SessionEntry::new(thread_key.clone(), session.id.clone(), directory);
        entry.origin = crate::config::ThreadOrigin::ColaCreated;
        // A session cola creates gets the configured Auto-Accept default
        // (#513): this path has no Pending Session to carry it.
        entry.auto_accept = self.sessions.default_auto_accept();
        entry.topic_anchor = topic_anchor;
        entry.topic_root = topic_root;
        self.activate(entry).await?;
        Ok(session.id)
    }
}

/// The read-side bundle a Session Snapshot gather needs: the session store
/// (for the read's span) and the backend, with no platform and no wait state —
/// nothing in a read blocks on a prompt.
#[derive(Clone)]
pub(crate) struct SnapshotHandles {
    pub(crate) sessions: SessionsHandle,
    pub(crate) backend: Arc<dyn crate::backend::Backend>,
    /// How long the adoption read may take before it degrades to the
    /// title-only line. Defaults to the same 30 s bound the gate and the
    /// request flows use; tests may shorten it.
    pub(crate) read_timeout_ms: u64,
    /// Sessions and user messages that carried the Platform Context (issue #1306).
    pub(crate) platform_context: crate::bridge::platform_context::PlatformContextHandle,
}

impl SnapshotHandles {
    /// The read-side subset of a flow bundle.
    pub(crate) fn from_flow(flow: &FlowHandles) -> Self {
        Self {
            sessions: flow.sessions.clone(),
            backend: Arc::clone(&flow.backend),
            read_timeout_ms: 30_000,
            platform_context: Arc::clone(&flow.platform_context),
        }
    }
}

/// The topic-opening bundle: the flow handles plus the read-side subset an
/// adopted topic reads its one-line confirmation from.
#[derive(Clone)]
pub(crate) struct TopicHandles {
    pub(crate) flow: FlowHandles,
}

impl TopicHandles {
    /// The read-side subset of this bundle.
    pub(crate) fn snapshot_handles(&self) -> SnapshotHandles {
        SnapshotHandles::from_flow(&self.flow)
    }
}

/// The command bundle: the flow handles, the question flow (whose durable
/// Location Form decisions `/mcp` reads and reopens) and the turn config (the
/// default session directory a bare `/topic`/`/new` falls back to).
#[derive(Clone)]
pub(crate) struct CommandHandles {
    pub(crate) flow: FlowHandles,
    /// The exact config-file path resolved at daemon startup (`--config`, cwd
    /// `cola.toml`, or the home fallback): the file the daemon actually loaded.
    pub(crate) config_path: std::path::PathBuf,
    /// The active Agent Client id this process booted with (ADR-0090 §5).
    pub(crate) active_client_id: String,
    /// The active Agent Client kind this process booted with.
    pub(crate) active_client_kind: crate::config::ClientKind,
    /// Composition-root target probe for the shared Preflight evaluator.
    pub(crate) target_probe: crate::bridge::services::TargetProbeFactory,
    /// Composition-root process-restart action (`/restart`, `/client`).
    pub(crate) restart: Arc<dyn crate::bridge::services::RestartAction>,
    /// The question flow, for the command-layer reads that need its durable
    /// Location Form decisions (`/mcp`'s dismissal state and reopen).
    pub(crate) question: Arc<crate::bridge::request::flow::RequestFlow>,
    pub(crate) config: TurnConfig,
    /// The external flow, which owns the busy follow `/card` arms on a read
    /// whose Session is still running (ADR-0100): its renderer cadences and
    /// the existing follow machinery.
    pub(crate) external: Arc<crate::bridge::external::ExternalFlow>,
    /// `/diff`'s process-internal cooldown (spec #803): one entry per chat,
    /// claimed before any git/render/upload work. Shared with the rest of the
    /// process through the core, so two `/diff`s in one chat cannot both run
    /// inside the window.
    pub(crate) diff_cooldown: Arc<std::sync::Mutex<crate::bridge::repo_diff::DiffCooldown>>,
    /// The **Terminal Command** slot registry (ADR-0086 decision 6): the
    /// per-**Chat**/**Topic** claim, plus the control channel a card action uses
    /// to reach the live run. Shared through the core with the card-action
    /// handler.
    pub(crate) terminal_runs: Arc<std::sync::Mutex<crate::bridge::terminal::TerminalRuns>>,
    /// The **Terminal Run Record** store (ADR-0086 decision 5): the record a
    /// run is found by after a restart, and the source 「↻ 重跑」 replays from.
    pub(crate) terminal_records: Arc<crate::bridge::terminal_record::TerminalRunRecords>,
    /// Tracked message ids for `/settings` page sets.
    pub(crate) settings_pages: Arc<crate::bridge::settings_pages::SettingsPageStore>,
    /// Oversized `/model` and `/agent` picker callbacks resolved server-side.
    pub(crate) picker_choices: Arc<crate::bridge::picker_choices::PickerChoiceStore>,
    /// The **Terminal Log** root override (ADR-0086 §7): unset in production,
    /// set once by a test so its runs never write under the real home.
    pub(crate) terminal_log_root: Arc<std::sync::OnceLock<std::path::PathBuf>>,
    /// The log's **observed** stop threshold and the probe's own interval
    /// (ADR-0086 decision 7); see `SharedCore::terminal_log_cap_bytes`.
    pub(crate) terminal_log_cap_bytes: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) terminal_size_probe_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Test-only inherited-environment injection for the credential scrub
    /// (ADR-0086 §8); see `SharedCore::terminal_test_env`.
    #[cfg(test)]
    pub(crate) terminal_test_env: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// Test-only seam for one size-probe cycle (whole-branch review, finding 2):
    /// a test parks a cycle across the run's ending and proves it signals
    /// nothing. Exists only in a test build, so production cannot park a probe.
    #[cfg(test)]
    pub(crate) terminal_probe_hook:
        Arc<std::sync::Mutex<Option<Arc<crate::bridge::terminal::TerminalProbeHook>>>>,
    /// Test-only: how many live-patch tasks the run spawned; see
    /// `SharedCore::terminal_live_patch_starts`.
    #[cfg(test)]
    pub(crate) terminal_live_patch_starts: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only: how many cap-announcing patches to fail first; see
    /// `SharedCore::terminal_fail_cap_patches`.
    #[cfg(test)]
    pub(crate) terminal_fail_cap_patches: Arc<std::sync::atomic::AtomicUsize>,
}

impl CommandHandles {
    /// The conversation's current project (ADR-0012): the Pending Session's
    /// directory when one is declared, else the active session's, falling back
    /// to the default directory only when the conversation has neither.
    pub(crate) async fn current_project_directory(&self, thread_key: &ThreadKey) -> String {
        self.flow
            .sessions
            .current_directory(thread_key)
            .await
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| self.config.default_session_directory())
    }

    /// Declare (or replace) the conversation's Pending Session in its current
    /// project (ADR-0041) — the shape `/new` and the switch card's 新建 share.
    pub(crate) async fn declare_pending_in_current_project(
        &self,
        thread_key: &ThreadKey,
        title: Option<String>,
    ) -> crate::error::Result<PendingEntry> {
        let directory = self.current_project_directory(thread_key).await;
        self.flow
            .sessions
            .declare_pending(thread_key, directory, title)
            .await
    }

    /// [`Self::declare_pending_in_current_project`] for a **card callback**
    /// (ADR-0089): the resolution and the declaration share `deadline`, and
    /// only their wait is bounded — a lock still held at the deadline returns
    /// `Ok(None)` with nothing mutated.
    pub(crate) async fn declare_pending_in_current_project_until(
        &self,
        thread_key: &ThreadKey,
        title: Option<String>,
        deadline: tokio::time::Instant,
    ) -> crate::error::Result<Option<PendingEntry>> {
        // The same resolution as [`Self::declare_pending_in_current_project`]
        // (including its `bridge.work_dir` fallback), only bounded: it must not
        // be re-derived here, or the two would drift.
        let Ok(directory) =
            tokio::time::timeout_at(deadline, self.current_project_directory(thread_key)).await
        else {
            return Ok(None);
        };
        self.flow
            .sessions
            .declare_pending_until(thread_key, directory, title, deadline)
            .await
    }

    /// The topic-opening subset of this bundle.
    pub(crate) fn topic_handles(&self) -> TopicHandles {
        TopicHandles {
            flow: self.flow.clone(),
        }
    }

    /// The read-side subset of this bundle.
    pub(crate) fn snapshot_handles(&self) -> SnapshotHandles {
        SnapshotHandles::from_flow(&self.flow)
    }
}
