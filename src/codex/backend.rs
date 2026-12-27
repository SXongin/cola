//! The Codex adapter's `Backend` implementation (spec #860, ticket #879).
//!
//! This is the seam ADR-0090 describes: cola's poll-shaped `Backend` on one
//! side, app-server's push-shaped notifications on the other. The subscription
//! is the adapter's, the cache is the adapter's, and every read call here is a
//! projection over that cache — the bridge learns nothing about item streams.
//!
//! Two types implement the contract:
//!
//! - [`CodexClient`] is one attached connection. It owns the [`Threads`]
//!   subscription surface and the read-model cache, so a test (and an eventual
//!   per-connection caller) can drive the whole read path.
//! - [`CodexLifecycle`] is the active client the composition root stores in
//!   `SharedCore.client`; it owns discovery/attach and delegates the `Backend`
//!   surface to whatever client the last attach pass installed. A read before
//!   an attach is a named error, never a silently empty transcript.
//!
//! Mid-turn reads never wait on the subscription: [`Projections`] is guarded by
//! a plain mutex held only for the projection fold, while the subscriber task is
//! the only thing that awaits the push stream. A dropped-event `Lagged` signal
//! first marks the projection incomplete (so the read states the gap) and then
//! resyncs from `thread/read` with persisted turns.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::lifecycle::{AttachOutcome, EnsureAttached, ServerLifecycle};
use crate::backend::types::{
    AgentInfo, ChangeScope, CreateSessionInput, FormAnswer, ModelInfo, ModelOption, ModelScope, ModelSurface,
    ModelSurfaceQuery, PermissionRequest, PickKind, PromptFile, ProviderModels, QuestionRequest, Session,
    SessionCapabilities, SessionInfo, SessionModel, SessionStatus, ThreadSettings, ThreadSettingsPatch,
};
use crate::backend::{
    Backend, BackendDirectory, ChildEvidence, ModelIdentity, PromptSkill, SessionTranscript, SkillInfo,
    SteerOutcome, TurnDiff,
};
use crate::bridge::tasks::TasksHandle;
use crate::error::{BridgeError, Result};

use super::authorship::SubmissionKind;
pub(crate) use super::capabilities::codex_capabilities;
use super::client::CodexClient;
use super::error::{CodexError, Result as CodexResult};
use super::lifecycle::CodexLifecycle;
use super::read_model::{DiffSnapshot, ThreadProjection, ThreadStatus, decode_thread_status};
use super::threads::{Thread, ThreadEvent, ThreadSubscription, Threads};
use super::transport::{Endpoint, Inbound, RpcConnection};

/// How long a truncated history waits before the next read retries paging. A
/// persistently failing server is polled at this cadence, never in a loop; a
/// healthy server clears the state on the first retry.
#[cfg(not(test))]
const PAGING_RETRY: Duration = Duration::from_secs(2);
#[cfg(test)]
const PAGING_RETRY: Duration = Duration::from_millis(20);

/// How long a first read waits for the subscriber to install a projection
/// before returning the current cache. A read must never block on adoption or
/// a history page; this bound only lets a fast local page finish.
#[cfg(not(test))]
const INITIAL_READ_BOUND: Duration = Duration::from_millis(150);
#[cfg(test)]
const INITIAL_READ_BOUND: Duration = Duration::from_millis(100);

/// Bound the adoption backlog drain. The subscription channel holds 1024
/// events; draining at most that many means a first read either reflects every
/// queued event or is explicitly marked incomplete.
const ADOPTION_DRAIN_LIMIT: usize = 1024;

/// The broadcast notification that carries a thread's run state (ADR-0090's
/// amendment). Unlike `turn/*` and `item/*` it reaches every connection, so it
/// feeds [`Projections`] without a subscription.
const THREAD_STATUS_CHANGED: &str = "thread/status/changed";

/// The image mimes Codex's own image pipeline decodes. `UserInput` has no
/// document/file variant, so a prompt attachment outside this set is a named
/// refusal, never a silently missing part (issue #1055).
const CODEX_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// A live thread's one-shot next-turn selection (spec #922): the model and
/// effort the next **new** `turn/start` should carry. Either half may be
/// absent — a `/think` alone is a pending effort, a `/model` alone a pending
/// model. It is deliberately in-memory (a restart drops it) and consumed by
/// the acceptance of a new turn, never by a steer, a folded turn or a command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PendingSelection {
    /// A process-wide, never-reset stamp: every recorded selection gets a new
    /// value, so an identical re-pick made while a `turn/start` is in flight is
    /// still a *different* pending and survives that request's compare-and-set.
    generation: u64,
    /// The model, with the provider normalized the same way `record_sent_model`
    /// does (a neutral `codex` pick takes the thread's real provider for
    /// display) so the pending line and the read-back compare the same pair.
    pub(crate) model: Option<ModelIdentity>,
    /// The `/think` level to send as `effort`.
    pub(crate) effort: Option<String>,
    /// An explicit `/think --reset`. The selection is a real pending marker
    /// even with no model and no effort, so a fold or a refusal keeps it and an
    /// accepted new turn consumes it before the bridge clears the mirror.
    clear_effort: bool,
}

impl PendingSelection {
    fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none() && !self.clear_effort
    }
}

/// The cancellation arm of a pending next-turn selection (spec #922): if the
/// `turn/start` future is dropped after the request went out and before its
/// answer arrived, the server may have accepted the turn. The selection that
/// was **actually sent** is then dropped by a compare-and-set, exactly like an
/// ambiguous transport failure, and is never re-sent. A newer pending recorded
/// while the request was in flight belongs to the next new turn and survives.
struct PendingGuard {
    pending: Arc<PendingSelections>,
    thread_id: String,
    sent: PendingSelection,
    armed: bool,
}

impl PendingGuard {
    fn arm(pending: Arc<PendingSelections>, thread_id: &str, sent: &PendingSelection) -> Self {
        Self {
            pending,
            thread_id: thread_id.to_string(),
            sent: sent.clone(),
            armed: true,
        }
    }

    /// The request reached a normal exit: acceptance or a definite refusal has
    /// already decided the sent selection's fate.
    fn defuse(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.pending.consume_pending_if(&self.thread_id, &self.sent);
        }
    }
}

/// How many `config/read` directories the pick path remembers. The cache is a
/// convenience for validating a typed prefix, not a source of truth: evicting an
/// entry only makes that directory's channel "unknown", which records a
/// model-only pick and lets the server answer (spec #930's residual limit).
const MAX_CONFIGURED_PROVIDER_DIRECTORIES: usize = 8;
static NEXT_CONFIGURED_PROVIDER_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// The `model_provider` each successful `config/read` named, keyed by the
/// **exact directory** that read was scoped to (spec #930).
///
/// Codex resolves project config layers, so `model_provider` may differ by
/// project. A provider cached for project A must therefore never validate a
/// pick in project B: lookups only match the same directory, and anything else
/// is "channel unknown" → model-only, non-blocking.
///
/// The fact is per attached daemon generation. The lifecycle clears the map
/// whenever it installs a replacement connection or detaches, so a fact read
/// from a prior daemon process can never validate a pick after a restart. A
/// liveness-probe replacement clears it too (conservative: the next `/model`
/// read repopulates it). Cache-only: the pick path never reads config.
pub(crate) struct ConfiguredProviderFact {
    generation: u64,
    /// Least-recently-recorded first; a repeat read moves its directory to the
    /// back so the cap evicts the coldest entry.
    by_directory: Mutex<Vec<(String, String)>>,
}

impl Default for ConfiguredProviderFact {
    fn default() -> Self {
        Self {
            generation: NEXT_CONFIGURED_PROVIDER_GENERATION
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            by_directory: Mutex::new(Vec::new()),
        }
    }
}

impl ConfiguredProviderFact {
    /// Remember a successful read's provider for `directory`. A read outside a
    /// directory, a failed read, or an empty provider writes nothing: a fact
    /// that cannot be attributed to a session's directory must stay unknown.
    pub(crate) fn record(&self, directory: Option<&str>, provider: Option<&str>) {
        let Some(directory) = directory.map(str::trim).filter(|directory| !directory.is_empty()) else {
            return;
        };
        let Some(provider) = provider.map(str::trim).filter(|provider| !provider.is_empty()) else {
            return;
        };
        let mut entries = self.by_directory.lock().expect("codex configured provider fact");
        entries.retain(|(entry, _)| entry != directory);
        entries.push((directory.to_string(), provider.to_string()));
        if entries.len() > MAX_CONFIGURED_PROVIDER_DIRECTORIES {
            entries.remove(0);
        }
    }

    /// The provider cached for exactly `directory`. A different directory, an
    /// empty one, or nothing recorded is unknown.
    pub(crate) fn get(&self, directory: &str) -> Option<String> {
        let directory = directory.trim();
        if directory.is_empty() {
            return None;
        }
        self.by_directory
            .lock()
            .expect("codex configured provider fact")
            .iter()
            .find(|(entry, _)| entry == directory)
            .map(|(_, provider)| provider.clone())
    }

    /// The immutable generation identifies this cache even after the lifecycle
    /// has replaced its current Arc.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Pair a provider value with this cache's generation.
    pub(crate) fn snapshot(
        &self,
        provider_id: Option<String>,
    ) -> crate::backend::types::ProviderFactSnapshot {
        crate::backend::types::ProviderFactSnapshot {
            provider_id,
            generation: self.generation,
        }
    }
}

/// The in-memory next-turn selections shared by every connection the lifecycle
/// attaches (spec #922). A liveness-probe replacement drops the old
/// `CodexClient` and builds a new one, but must not drop a pick the user just
/// made; a process restart still does, because this object is not persisted.
#[derive(Default)]
pub(crate) struct PendingSelections {
    pending: Mutex<HashMap<String, PendingSelection>>,
    /// A process-wide, never-reset counter, so two identical picks are still
    /// distinguishable across an in-flight request.
    generation: std::sync::atomic::AtomicU64,
    /// What the adapter actually applied on an accepted new turn, waiting for
    /// the bridge to commit it to the persisted mirror. Shared at the lifecycle
    /// so a replacement does not lose it. `Some(None)` is an explicit clear.
    applied: Mutex<HashMap<String, Option<String>>>,
}

impl PendingSelections {
    /// Stamp the next pending selection. The counter never restarts, so an
    /// identical pick recorded while a request is in flight gets a distinct
    /// generation.
    fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    pub(crate) fn record_pending_model(
        &self,
        thread_id: &str,
        spec: &str,
        variant: Option<&str>,
        current_provider: Option<String>,
    ) {
        let Some(parsed) = crate::backend::parsing::parse_model(spec) else {
            tracing::warn!(thread = %thread_id, model = %spec, "ignoring a pending model that does not parse");
            return;
        };
        let provider_id = if parsed.provider_id == MODEL_PROVIDER {
            current_provider
                .filter(|provider| provider != MODEL_PROVIDER)
                .unwrap_or(parsed.provider_id)
        } else {
            parsed.provider_id
        };
        let pending = PendingSelection {
            generation: self.next_generation(),
            model: Some(ModelIdentity {
                provider_id,
                model_id: parsed.id,
                variant: None,
            }),
            effort: variant.map(str::to_string),
            // A model pick that carries no effort means the accepted turn
            // should clear the current level (the bridge passes the post-clear
            // value). A pick that keeps a declared level passes it as `Some`.
            clear_effort: variant.is_none(),
        };
        self.pending
            .lock()
            .expect("codex pending selections")
            .insert(thread_id.to_string(), pending);
    }

    fn record_pending_variant(&self, thread_id: &str, variant: Option<&str>) {
        let mut pending = self.pending.lock().expect("codex pending selections");
        let empty = {
            let selection = pending.entry(thread_id.to_string()).or_default();
            selection.effort = variant.map(str::to_string);
            // `None` is an explicit clear: keep a non-empty marker so a fold or
            // a definite refusal does not let the bridge apply it early.
            selection.clear_effort = variant.is_none();
            selection.is_empty()
        };
        if empty {
            pending.remove(thread_id);
        } else if let Some(selection) = pending.get_mut(thread_id) {
            selection.generation = self.next_generation();
        }
    }

    fn pending_selection(&self, thread_id: &str) -> Option<PendingSelection> {
        self.pending
            .lock()
            .expect("codex pending selections")
            .get(thread_id)
            .cloned()
    }

    fn consume_pending_if(&self, thread_id: &str, sent: &PendingSelection) -> bool {
        let mut pending = self.pending.lock().expect("codex pending selections");
        if pending.get(thread_id).map(|held| held.generation) == Some(sent.generation) {
            pending.remove(thread_id);
            true
        } else {
            false
        }
    }

    /// Whether any selection (including a reset-only marker) is pending. This
    /// is the lifecycle's answer even while no client is attached.
    pub(crate) fn has_pending(&self, thread_id: &str) -> bool {
        self.pending
            .lock()
            .expect("codex pending selections")
            .contains_key(thread_id)
    }

    /// A pending model's display reference from the store alone. An effort-only
    /// selection has no thread model fact to anchor here, so it answers `None`;
    /// the attached client's `pending_model` composes it with that fact.
    pub(crate) fn pending_model_ref(&self, thread_id: &str) -> Option<String> {
        let selection = self.pending_selection(thread_id)?;
        let model = selection.model?;
        let mut reference = crate::backend::parsing::join_model(&model.provider_id, &model.model_id);
        if let Some(effort) = selection.effort.as_deref() {
            reference.push('@');
            reference.push_str(effort);
        }
        Some(reference)
    }

    /// The pending effort from the store alone.
    pub(crate) fn pending_variant(&self, thread_id: &str) -> Option<String> {
        self.pending_selection(thread_id)?.effort
    }

    /// Record what an accepted new turn actually applied, for the bridge to
    /// commit to the persisted mirror. The bridge takes it; an interrupted
    /// bridge leaves it for the next turn.
    pub(crate) fn record_applied_effort(&self, thread_id: &str, effort: Option<String>) {
        self.applied
            .lock()
            .expect("codex applied efforts")
            .insert(thread_id.to_string(), effort);
    }

    /// Take the applied effort, if one is waiting to be committed.
    pub(crate) fn take_applied_effort(&self, thread_id: &str) -> Option<Option<String>> {
        self.applied
            .lock()
            .expect("codex applied efforts")
            .remove(thread_id)
    }

    /// Peek at the applied effort without removing it.
    pub(crate) fn applied_effort(&self, thread_id: &str) -> Option<Option<String>> {
        self.applied
            .lock()
            .expect("codex applied efforts")
            .get(thread_id)
            .cloned()
    }

    /// Forget every entry a deleted thread owned: its next-turn pending and
    /// any applied effort still waiting for the bridge. A deleted thread can
    /// never accept a turn, so retaining either would leak state onto a future
    /// thread that reuses the id.
    fn forget(&self, thread_id: &str) {
        self.pending
            .lock()
            .expect("codex pending selections")
            .remove(thread_id);
        self.applied
            .lock()
            .expect("codex applied efforts")
            .remove(thread_id);
    }
}

/// Threads detached by an idle release, shared by one lifecycle's connections
/// so a replacement attachment preserves Desktop-owned config across re-attach.
pub(crate) type DetachedThreads = Arc<Mutex<HashSet<String>>>;

/// One thread's projection and the state of its subscription.
#[derive(Default)]
pub(crate) struct Projections {
    pub(super) threads: Mutex<HashMap<String, Arc<Mutex<ThreadProjection>>>>,
    /// Monotone stamps for the thread-model facts (issue #904): taken **before**
    /// the read that will learn a thread's model, or at the accepted
    /// `turn/start` of a pick. The projection drops a fact older than the one it
    /// holds, so a read in flight across a newer fact cannot resurrect a stale
    /// name.
    model_stamps: std::sync::atomic::AtomicU64,
    states: Mutex<HashMap<String, SubscriptionState>>,
    /// One epoch per thread's subscriber task (issue #910): every new task takes
    /// the next value of a **process-wide, never-reset** counter, and a release
    /// ack only evicts the live state while its epoch still matches. A late ack
    /// from a subscription a restore already replaced must not evict the fresh
    /// projection — and because the counter never restarts, a thread that was
    /// evicted and re-created cannot mint an epoch an old ack still owns.
    epochs: Mutex<HashMap<String, u64>>,
    /// The monotonically increasing source of the epochs above.
    next_epoch: std::sync::atomic::AtomicU64,
    /// One adoption lock per thread. Two concurrent reads of the same new
    /// thread must not both send `thread/resume`, but an unrelated thread (a
    /// repeatedly polled never-run thread included) must never block another's
    /// first adoption. Entries are weak, so a thread that is never adopted
    /// again costs no retained lock.
    adopting: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    /// One wake-up per thread: a read that finds a due paging retry signals
    /// the subscriber, which is the only task allowed to page or apply. Weak
    /// entries: the subscriber holds the strong handle, and a finished thread
    /// keeps no signal.
    resync: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Notify>>>,
    /// Wakes a bounded first read when its thread leaves `Adopting` (and, for a
    /// failed adoption, when the next retry state is known).
    ready: Mutex<HashMap<String, std::sync::Weak<tokio::sync::Notify>>>,
    /// The subscriber tasks this cache owns. Aborted when the last client
    /// holding the cache is dropped, so a replaced attachment stops folding
    /// into a cache nothing reads.
    subscribers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// One release channel per live thread consumer. The consumer task is the
    /// **only** holder of the thread's [`ThreadSubscription`], so the release
    /// path hands it a command and it is that task which sends
    /// `thread/unsubscribe` — only the last local handle may unsubscribe.
    /// Taking the entry here makes a second release of the same thread a
    /// no-op instead of a second unsubscribe.
    releases: Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<ReleaseCommand>>>,
    /// Threads whose subscription was released deliberately as an idle
    /// mapping: reads stay read-only (no `thread/resume`) until a Feishu
    /// interaction explicitly re-attaches them (issue #1442).
    detached: DetachedThreads,
    /// In-flight prompts/steers per thread; an idle detach never races one.
    interactions: Arc<super::detach::Interactions>,
    status_lost: Mutex<HashSet<String>>,
    /// Each thread's working directory, learned when it is created or adopted.
    /// The prompt axis carries no directory, so this is where a skill resolves
    /// against the session's own project first.
    cwds: Mutex<HashMap<String, String>>,
    /// Threads this connection may still have a server-side subscriber for.
    may_hold: Mutex<HashSet<String>>,
    /// Small Turn Diff snapshots for threads whose transcripts were evicted on
    /// release, so an in-flight diff card can still resolve without retaining
    /// the whole transcript.
    diff_snapshots: Mutex<HashMap<String, DiffSnapshot>>,
    /// The adoption backlog drain limit. Zero means the production default;
    /// tests lower it to exercise the truncation-and-retry path.
    drain_limit: Mutex<usize>,
    /// Each live thread's one-shot next-turn selection (spec #922), shared with
    /// every attachment the lifecycle builds so a replacement does not silently
    /// drop a pick. Acceptance, the fold check and the bounded read-back all live
    /// at this protocol boundary; the bridge only records a pick and reads it
    /// back for display.
    pub(crate) pending: Arc<PendingSelections>,
}

impl Drop for Projections {
    fn drop(&mut self) {
        for task in self
            .subscribers
            .get_mut()
            .expect("codex subscriber tasks")
            .drain(..)
        {
            task.abort();
        }
    }
}

/// One request to the task that owns a thread's subscription: release it (the
/// task is the only holder, so only it can decide whether this was the last
/// local handle) and answer with the outcome. The answer lets the caller bound
/// its wait and makes a returned release a clean point: the next
/// `thread/resume` cannot race the teardown.
struct ReleaseCommand {
    /// `Ok(true)` = unsubscribed; `Ok(false)` = idle detach cancelled.
    ack: tokio::sync::oneshot::Sender<CodexResult<bool>>,
    /// Idle detach keeps the cache; explicit release still evicts it.
    keep_cache: bool,
}

/// What one exit-time release pass managed (issue #918): how many held
/// subscriptions it asked to release, and how each attempt ended. Logged, never
/// reported to the user — the process is on its way out.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DetachReport {
    /// Held subscriptions the pass found and tried.
    pub(crate) requested: usize,
    /// Releases that ended without an error within the budget. An already
    /// ended consumer (its connection is gone, so the subscription is too) is a
    /// no-op and counts here, not as a failure.
    pub(crate) released: usize,
    /// Releases the daemon refused or the connection dropped.
    pub(crate) failed: usize,
    /// Attempts the pass gave up on when the budget expired — still awaiting
    /// an answer, or never polled at all. One that did reach its consumer task
    /// may still complete the unsubscribe; the process exits without waiting
    /// to learn.
    pub(crate) unfinished: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubscriptionState {
    /// No subscriber task has finished `thread/resume` yet. Reads wait a
    /// bounded time and then answer from the (empty) cache.
    Adopting,
    /// `thread/resume` succeeded and the full history was paged; a subscriber
    /// task is folding events.
    Live,
    /// The subscription is live but the first history page failed. The bounded
    /// resume page is shown as truncated, and a later read retries paging after
    /// `retry_at`.
    PagingIncomplete { retry_at: Instant },
}

impl Projections {
    /// Share the lifecycle's pending store with this connection's projections.
    /// A directly built client leaves the default and gets its own store.
    pub(crate) fn with_pending(mut self, pending: Option<Arc<PendingSelections>>) -> Self {
        if let Some(pending) = pending {
            self.pending = pending;
        }
        self
    }

    /// Share the lifecycle's detached-thread set with this connection. Every
    /// detached thread starts with unknown status on a fresh connection, so its
    /// first detached read observes the server without subscribing.
    pub(crate) fn with_detached(mut self, detached: Option<DetachedThreads>) -> Self {
        if let Some(detached) = detached {
            let ids: Vec<String> = detached
                .lock()
                .expect("codex detached threads")
                .iter()
                .cloned()
                .collect();
            let mut lost = self.status_lost.lock().expect("codex lost statuses");
            lost.extend(ids);
            self.detached = detached;
        }
        self
    }

    fn adoption_lock(&self, thread_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        shared_lock(&self.adopting, thread_id)
    }

    fn resync_signal(&self, thread_id: &str) -> Arc<tokio::sync::Notify> {
        let mut signals = self.resync.lock().expect("codex resync signals");
        signals.retain(|_, signal| signal.strong_count() > 0);
        if let Some(signal) = signals.get(thread_id).and_then(std::sync::Weak::upgrade) {
            return signal;
        }
        let signal = Arc::new(tokio::sync::Notify::new());
        signals.insert(thread_id.to_string(), Arc::downgrade(&signal));
        signal
    }

    /// Ask the subscriber to re-page a truncated history. Returns whether a
    /// request was actually made: only a due `PagingIncomplete` is signalled,
    /// and the retry deadline is pushed forward so repeated reads coalesce.
    fn request_resync(&self, thread_id: &str) -> bool {
        let mut states = self.states.lock().expect("codex subscription states");
        let due = matches!(
            states.get(thread_id),
            Some(SubscriptionState::PagingIncomplete { retry_at }) if Instant::now() >= *retry_at
        );
        if !due {
            return false;
        }
        states.insert(
            thread_id.to_string(),
            SubscriptionState::PagingIncomplete {
                retry_at: Instant::now() + PAGING_RETRY,
            },
        );
        drop(states);
        self.resync_signal(thread_id).notify_one();
        true
    }

    pub(crate) fn ready_signal(&self, thread_id: &str) -> Arc<tokio::sync::Notify> {
        let mut signals = self.ready.lock().expect("codex ready signals");
        signals.retain(|_, signal| signal.strong_count() > 0);
        if let Some(signal) = signals.get(thread_id).and_then(std::sync::Weak::upgrade) {
            return signal;
        }
        let signal = Arc::new(tokio::sync::Notify::new());
        signals.insert(thread_id.to_string(), Arc::downgrade(&signal));
        signal
    }

    fn notify_ready(&self, thread_id: &str) {
        if let Some(signal) = self
            .ready
            .lock()
            .expect("codex ready signals")
            .get(thread_id)
            .and_then(std::sync::Weak::upgrade)
        {
            signal.notify_one();
        }
    }

    /// Whether this thread's run state has a live subscription AND a paged
    /// history. Retained history alone is NOT enough: a dead subscription
    /// leaves stale state, so status/transcript must re-adopt before answering.
    pub(crate) fn is_seeded(&self, thread_id: &str) -> bool {
        self.state(thread_id) == Some(SubscriptionState::Live)
    }

    fn projection(&self, thread_id: &str) -> Arc<Mutex<ThreadProjection>> {
        let mut threads = self.threads.lock().expect("codex projections");
        threads
            .entry(thread_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(ThreadProjection::new(thread_id))))
            .clone()
    }

    pub(crate) fn apply_at(&self, thread_id: &str, seq: u64, method: &str, params: &Value) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .apply_at(seq, method, params);
        if method == super::read_model::SETTINGS_UPDATED {
            self.apply_thread_model_settings(thread_id, params);
        }
    }

    pub(crate) fn seed(&self, thread_id: &str, turns: &[Value], boundary_seq: u64) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .seed(turns, boundary_seq);
    }

    pub(crate) fn resync(&self, thread_id: &str, turns: &[Value], boundary_seq: u64) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .resync(turns, boundary_seq);
    }

    pub(crate) fn mark_incomplete(&self, thread_id: &str) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .mark_incomplete();
    }

    pub(crate) fn apply_read_status(&self, thread_id: &str, status: Option<ThreadStatus>, seq: u64) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .apply_read_status(status, seq);
    }

    pub(crate) fn transcript(&self, thread_id: &str) -> SessionTranscript {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .transcript()
    }

    pub(crate) fn diff(&self, thread_id: &str, from: Option<&str>) -> Option<TurnDiff> {
        let live = self
            .threads
            .lock()
            .expect("codex projections")
            .get(thread_id)
            .cloned()
            .and_then(|projection| projection.lock().expect("codex projection").diff_for(from));
        if live.as_ref().is_some_and(|diff| !diff.is_empty()) {
            return live;
        }
        if let Some(snapshot) = self
            .diff_snapshots
            .lock()
            .expect("codex diff snapshots")
            .get(thread_id)
            .and_then(|snapshot| snapshot.resolve(from))
        {
            // A live empty diff (a re-adopted completed turn) must not hide
            // the snapshot from the turn that actually changed files.
            if live.is_none() || (!snapshot.is_empty() && live.as_ref().is_some_and(TurnDiff::is_empty)) {
                return Some(snapshot);
            }
        }
        live
    }

    /// The context window of whichever projection last recorded one. The
    /// `Backend` call names provider/model, but Codex's usage notification is
    /// per thread; an attached thread's figure is the only one there is.
    pub(crate) fn any_context_window(&self) -> Option<i64> {
        self.threads
            .lock()
            .expect("codex projections")
            .values()
            .filter_map(|projection| {
                projection
                    .lock()
                    .expect("codex projection")
                    .model_context_window()
            })
            .next()
    }

    pub(crate) fn status(&self, thread_id: &str) -> Option<SessionStatus> {
        let projection = self.projection(thread_id);
        let projection = projection.lock().expect("codex projection");
        Some(match projection.observed_status() {
            // The broadcast is the server's own run state for this thread,
            // whether or not this connection subscribed: it wins over the
            // subscription-derived live flag.
            Some(ThreadStatus::Active) => SessionStatus::Busy,
            Some(ThreadStatus::Idle) => SessionStatus::Idle,
            None => {
                if projection.is_live() {
                    SessionStatus::Busy
                } else {
                    SessionStatus::Idle
                }
            }
        })
    }

    /// The last `thread/status/changed` state observed for this thread, if
    /// any. `None` means the broadcast has not reported one, so the caller may
    /// have to adopt the thread to learn its run state.
    pub(crate) fn observed_status(&self, thread_id: &str) -> Option<ThreadStatus> {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .observed_status()
    }

    /// Fold a `thread/status/changed` broadcast into the cache. This path is
    /// deliberately independent of a subscription: the server broadcasts the
    /// notification to every connection, so Session Sync learns a thread's
    /// busy/idle state without `thread/resume`.
    fn ingest_status(&self, params: &Value, seq: u64) {
        let Some(thread_id) = params.get("threadId").and_then(Value::as_str) else {
            return;
        };
        self.mark_status_known(thread_id);
        let decoded = params.get("status").and_then(decode_thread_status);
        if decoded.is_none() {
            tracing::warn!(
                thread = %thread_id,
                "a codex thread status did not decode; clearing the cached state"
            );
        }
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .set_observed_status_at(decoded, seq);
    }

    /// Forget every explicit status after the connection's push stream lagged:
    /// a status notification that was dropped could otherwise leave a session
    /// busy forever. With no cached state the next read adopts the thread (or
    /// answers from its subscription-derived live flag).
    fn clear_statuses(&self, seq: u64) {
        let projections: Vec<(String, _)> = self
            .threads
            .lock()
            .expect("codex projections")
            .iter()
            .map(|(thread_id, projection)| (thread_id.clone(), projection.clone()))
            .collect();
        let mut lost = self.status_lost.lock().expect("codex lost statuses");
        for (thread_id, projection) in projections {
            projection
                .lock()
                .expect("codex projection")
                .clear_observed_status_at(seq);
            lost.insert(thread_id);
        }
    }

    /// Start the status consumer over `connection`'s push stream. The status
    /// family is server-broadcast (ADR-0090's amendment), so this is a second,
    /// subscription-free reader of the same broadcast the thread dispatcher
    /// consumes; it owns no thread and sends no request.
    fn spawn_reattach(threads: Threads, projections: Arc<Self>, thread_id: String) {
        tokio::spawn(async move {
            if let Err(error) = ensure_subscription_with(&threads, &projections, &thread_id, true).await {
                tracing::debug!(
                    thread = %thread_id,
                    "could not re-attach a detached codex thread: {error}"
                );
            }
        });
    }

    pub(crate) fn watch_thread_status(self: &Arc<Self>, connection: &RpcConnection, threads: Threads) {
        let mut inbound = connection.inbound();
        let connection = connection.clone();
        let projections = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            loop {
                match inbound.recv().await {
                    Ok(Inbound::Notification { seq, method, params }) if method == THREAD_STATUS_CHANGED => {
                        let Some(projections) = projections.upgrade() else {
                            return;
                        };
                        let thread_id = params.get("threadId").and_then(Value::as_str).map(str::to_string);
                        let active =
                            params.get("status").and_then(decode_thread_status) == Some(ThreadStatus::Active);
                        let reattach =
                            active && thread_id.as_deref().is_some_and(|id| projections.is_detached(id));
                        projections.ingest_status(&params, seq);
                        if reattach && let Some(thread_id) = thread_id {
                            Self::spawn_reattach(threads.clone(), Arc::clone(&projections), thread_id);
                        }
                    }
                    Ok(Inbound::Closed) | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // The socket is gone: a cached run state can no longer
                        // be trusted, so the next status read adopts (or fails)
                        // instead of presenting a stale busy.
                        if let Some(projections) = projections.upgrade() {
                            projections.clear_statuses(connection.inbound_seq());
                        }
                        return;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "the codex status stream fell behind; clearing the cached statuses"
                        );
                        if let Some(projections) = projections.upgrade() {
                            projections.clear_statuses(connection.inbound_seq());
                        }
                    }
                    _ => {}
                }
            }
        });
        self.track(task);
    }

    /// Record that `/compact` asked for a manual compaction on this thread: the
    /// protocol's `contextCompaction` item carries no reason, so the request is
    /// the only evidence the existing card path can use to title the row 手动
    /// rather than 自动 (ADR-0082, ADR-0092).
    ///
    /// Deliberately in memory: the label is cosmetic (the compaction item is
    /// the fact, and the card renders it either way). Persisting it would add a
    /// durable shape for a display hint, and a restart before the item projects
    /// simply titles that one row 自动.
    pub(crate) fn mark_manual_compaction(&self, thread_id: &str) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .mark_manual_compaction();
    }

    /// Whether a `/compact` request is still waiting for its item (test-only).
    #[cfg(test)]
    pub(crate) fn manual_compaction_pending(&self, thread_id: &str) -> bool {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .manual_compaction_pending()
    }

    /// Forget a manual-compaction request whose `thread/compact/start` failed.
    pub(crate) fn clear_manual_compaction(&self, thread_id: &str) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .clear_manual_compaction();
    }

    pub(crate) fn live_turn(&self, thread_id: &str) -> Option<String> {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .live_turn()
            .map(str::to_string)
    }

    /// Remember a thread's working directory (from `thread/start` or
    /// `thread/resume`), so a skill resolves against its own project first.
    pub(crate) fn set_cwd(&self, thread_id: &str, cwd: &str) {
        if cwd.is_empty() {
            return;
        }
        self.cwds
            .lock()
            .expect("codex thread cwds")
            .insert(thread_id.to_string(), cwd.to_string());
    }

    /// Remember everything a thread read just told us about the thread: its
    /// directory (skill resolution) and the model it runs with (the card
    /// footer's only per-message fact, issue #904). One call so a new thread
    /// fact cannot be forgotten at one of the sites that read a thread.
    pub(crate) fn remember_thread_metadata(&self, thread: &Thread, observed: u64) {
        self.set_cwd(&thread.id, &thread.cwd);
        // The projection decides what silence means (a name the server itself
        // gave is dropped; a model cola sent survives an omitted field), and
        // which of two answers is the newer one.
        self.observe_thread_model(&thread.id, thread_model(thread), observed);
    }

    /// The stamp a read takes **before** it asks the server, so its answer can
    /// be ordered against a pick accepted while it was in flight (issue #904).
    pub(crate) fn next_model_stamp(&self) -> u64 {
        self.model_stamps
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// Apply the model a thread read reported, including its silence: the
    /// projection owns what silence may clear (see
    /// [`ThreadProjection::observe_thread_model`]), and drops an answer an
    /// older read produced than the fact it already holds.
    pub(crate) fn observe_thread_model(&self, thread_id: &str, model: Option<ModelIdentity>, observed: u64) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .observe_thread_model(model, observed);
    }

    /// Record the model cola's own accepted `turn/start` sent: it is "for this
    /// turn and subsequent turns", so the thread now runs it — without this the
    /// footer would keep naming the model from before the pick.
    pub(crate) fn record_sent_model(&self, thread_id: &str, model: ModelIdentity, sent: u64) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .record_sent_model(model, sent);
    }

    /// Record the next new turn's model for a live thread (spec #922). The
    /// provider is normalized like an accepted pick's: a neutral `codex` ref
    /// takes the thread's real provider when one is known, so the pending line
    /// and the bounded read-back compare the same pair.
    pub(crate) fn record_pending_model(&self, thread_id: &str, spec: &str, variant: Option<&str>) {
        let current_provider = self.model(thread_id).map(|held| held.provider_id);
        self.pending
            .record_pending_model(thread_id, spec, variant, current_provider);
    }

    /// Record a pending `/think` level, preserving a pending model (spec #922).
    /// Every call is a fresh generation, so an identical level re-picked while
    /// a request is in flight survives that request's compare-and-set.
    pub(crate) fn record_pending_variant(&self, thread_id: &str, variant: Option<&str>) {
        self.pending.record_pending_variant(thread_id, variant);
    }

    /// A live thread's one-shot next-turn selection, if one is recorded.
    pub(crate) fn pending_selection(&self, thread_id: &str) -> Option<PendingSelection> {
        self.pending.pending_selection(thread_id)
    }

    /// Consume the pending selection only when it is still the generation that
    /// was actually sent. A `/model` (even an identical re-pick) recorded while
    /// the request was in flight replaced it and belongs to the next new turn,
    /// so it must survive this response (spec #922). Returns whether the sent
    /// selection was removed.
    pub(crate) fn consume_pending_if(&self, thread_id: &str, sent: &PendingSelection) -> bool {
        self.pending.consume_pending_if(thread_id, sent)
    }

    /// The display reference of a live thread's pending selection, for the
    /// model card's 待应用 line. A model-only pending is its `provider/model`;
    /// an effort-only pending composes the thread's current pair with the same
    /// `@variant` spelling the current line uses; a model **and** an effort show
    /// both. `None` when nothing is pending (or an effort-only pending has no
    /// thread fact to anchor).
    pub(crate) fn pending_model(&self, thread_id: &str) -> Option<String> {
        let selection = self.pending_selection(thread_id)?;
        // A reset-only marker has no model or effort to spell here: it clears
        // the current level on acceptance, and showing the thread's model as
        // 待应用 would name a value the pending does not change. The bridge
        // renders its own clear label for this marker (via
        // `has_pending_selection`).
        if selection.model.is_none() && selection.effort.is_none() {
            return None;
        }
        let mut reference = match selection.model {
            Some(model) => crate::backend::parsing::join_model(&model.provider_id, &model.model_id),
            None => {
                // An effort-only pending is shown against the thread's current
                // pair. When there is no current model fact there is no current
                // line to compose either; inventing one would lie on the card,
                // so this stays `None` until a model is known.
                let model = self.model(thread_id)?;
                crate::backend::parsing::join_model(&model.provider_id, &model.model_id)
            }
        };
        if let Some(effort) = selection.effort.as_deref() {
            reference.push('@');
            reference.push_str(effort);
        }
        Some(reference)
    }

    /// The effort of a live thread's pending selection, for the footer of the
    /// turn that will carry it.
    pub(crate) fn pending_variant(&self, thread_id: &str) -> Option<String> {
        self.pending_selection(thread_id)?.effort
    }

    /// The model the ordered store holds for a thread (issue #904), which is
    /// what both surfaces must report: a read whose answer an accepted pick
    /// superseded is not shown, even to the caller that made the read.
    pub(crate) fn model(&self, thread_id: &str) -> Option<ModelIdentity> {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .model()
    }

    pub(crate) fn cwd(&self, thread_id: &str) -> Option<String> {
        self.cwds
            .lock()
            .expect("codex thread cwds")
            .get(thread_id)
            .cloned()
    }

    pub(crate) fn submission_of_item(&self, thread_id: &str, item_id: &str) -> Option<String> {
        let projection = self
            .threads
            .lock()
            .expect("codex projections")
            .get(thread_id)
            .cloned()?;
        projection
            .lock()
            .expect("codex projection")
            .submission_of_item(item_id)
            .map(str::to_string)
    }

    /// Which thread and turn an item belongs to. The authorship question is
    /// asked with a transcript message id (a Codex item id), while the durable
    /// record is keyed by the turn cola started, so the projection — the only
    /// owner of the item→turn mapping — answers it.
    pub(crate) fn turn_of_item(&self, item_id: &str) -> Option<(String, String)> {
        let projections: Vec<(String, Arc<Mutex<ThreadProjection>>)> = self
            .threads
            .lock()
            .expect("codex projections")
            .iter()
            .map(|(thread, projection)| (thread.clone(), projection.clone()))
            .collect();
        for (thread, projection) in projections {
            let turn = projection
                .lock()
                .expect("codex projection")
                .turn_of_item(item_id)
                .map(str::to_string);
            if let Some(turn) = turn {
                return Some((thread, turn));
            }
        }
        None
    }

    /// How many adoption-lock slots are retained (test-only; proves a finished
    /// adoption's slot is pruned rather than leaking).
    #[cfg(test)]
    fn adoption_lock_count(&self) -> usize {
        self.adopting.lock().expect("codex adoption locks").len()
    }

    fn drain_limit(&self) -> usize {
        let configured = *self.drain_limit.lock().expect("codex drain limit");
        if configured == 0 {
            ADOPTION_DRAIN_LIMIT
        } else {
            configured
        }
    }

    #[cfg(test)]
    fn set_drain_limit(&self, limit: usize) {
        *self.drain_limit.lock().expect("codex drain limit") = limit;
    }

    pub(crate) fn state(&self, thread_id: &str) -> Option<SubscriptionState> {
        self.states
            .lock()
            .expect("codex subscription states")
            .get(thread_id)
            .copied()
    }

    fn track(&self, task: tokio::task::JoinHandle<()>) {
        self.subscribers
            .lock()
            .expect("codex subscriber tasks")
            .push(task);
    }

    pub(crate) fn set_state(&self, thread_id: &str, state: SubscriptionState) {
        self.states
            .lock()
            .expect("codex subscription states")
            .insert(thread_id.to_string(), state);
        self.notify_ready(thread_id);
    }

    /// Leave no subscription state (a never-run thread): the next read retries
    /// adoption.
    pub(crate) fn clear_state(&self, thread_id: &str) {
        self.states
            .lock()
            .expect("codex subscription states")
            .remove(thread_id);
        self.notify_ready(thread_id);
    }

    pub(crate) fn clear_incomplete(&self, thread_id: &str) {
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .clear_incomplete();
    }

    /// Whether the thread is still waiting for its first `thread/resume`.
    pub(crate) fn is_adopting(&self, thread_id: &str) -> bool {
        self.state(thread_id) == Some(SubscriptionState::Adopting)
    }

    /// Mark a timed-out first read truncated, but only if it is still the
    /// adoption that is pending. Held under the state lock so a concurrent
    /// `Live` transition (and its completed page) cannot be marked after the
    /// fact.
    pub(crate) fn mark_incomplete_if_adopting(&self, thread_id: &str) {
        let states = self.states.lock().expect("codex subscription states");
        if !matches!(states.get(thread_id), Some(SubscriptionState::Adopting)) {
            return;
        }
        self.projection(thread_id)
            .lock()
            .expect("codex projection")
            .mark_incomplete_if_unseeded();
    }

    /// Register the consumer that owns `thread_id`'s subscription. A re-adopt
    /// replaces any previous sender (which by then belongs to a task that has
    /// already ended or is about to).
    /// Per-thread subscription epochs (issue #910): bumped by every new
    /// subscriber task, so a late release ack can be recognised as stale.
    fn watch_release(&self, thread_id: &str, sender: tokio::sync::mpsc::UnboundedSender<ReleaseCommand>) {
        self.releases
            .lock()
            .expect("codex release channels")
            .insert(thread_id.to_string(), sender);
    }

    /// Every thread this connection holds a live subscription to, sorted so a
    /// release pass and its log are deterministic. The release channel is
    /// registered before the subscriber task starts, so an `Adopting` thread
    /// is included and a completed release is not.
    fn live_threads(&self) -> Vec<String> {
        let mut threads: Vec<String> = self
            .releases
            .lock()
            .expect("codex release channels")
            .keys()
            .cloned()
            .collect();
        threads.sort();
        threads
    }

    /// Claim `thread_id`'s release channel. `None` means no consumer is live:
    /// the thread was never adopted on this connection, or it was already
    /// released — either way there is nothing to unsubscribe.
    fn take_release(&self, thread_id: &str) -> Option<tokio::sync::mpsc::UnboundedSender<ReleaseCommand>> {
        self.releases
            .lock()
            .expect("codex release channels")
            .remove(thread_id)
    }

    fn has_release(&self, thread_id: &str) -> bool {
        self.releases
            .lock()
            .expect("codex release channels")
            .contains_key(thread_id)
    }

    pub(crate) fn is_detached(&self, thread_id: &str) -> bool {
        self.detached
            .lock()
            .expect("codex detached threads")
            .contains(thread_id)
    }

    pub(crate) fn mark_detached(&self, thread_id: &str) {
        self.detached
            .lock()
            .expect("codex detached threads")
            .insert(thread_id.to_string());
    }

    fn clear_detached(&self, thread_id: &str) {
        self.detached
            .lock()
            .expect("codex detached threads")
            .remove(thread_id);
    }

    fn cancel_idle_release(&self, thread_id: &str) -> bool {
        !self.is_idle(thread_id) || self.interactions.has(thread_id)
    }

    fn mark_status_known(&self, thread_id: &str) {
        self.status_lost
            .lock()
            .expect("codex lost statuses")
            .remove(thread_id);
    }

    fn status_lost(&self, thread_id: &str) -> bool {
        self.status_lost
            .lock()
            .expect("codex lost statuses")
            .contains(thread_id)
    }

    fn mark_may_hold(&self, thread_id: &str) {
        self.may_hold
            .lock()
            .expect("codex may-hold threads")
            .insert(thread_id.to_string());
    }

    fn may_hold(&self, thread_id: &str) -> bool {
        self.may_hold
            .lock()
            .expect("codex may-hold threads")
            .contains(thread_id)
    }

    fn clear_may_hold(&self, thread_id: &str) {
        self.may_hold
            .lock()
            .expect("codex may-hold threads")
            .remove(thread_id);
    }

    /// Whether an idle subscription may be released: no live turn, no active
    /// status broadcast, and no adoption still in flight. An unread thread has
    /// no cached live state, so it is idle without creating a projection.
    fn is_idle(&self, thread_id: &str) -> bool {
        if matches!(self.state(thread_id), Some(SubscriptionState::Adopting)) {
            return false;
        }
        let projection = self
            .threads
            .lock()
            .expect("codex projections")
            .get(thread_id)
            .cloned();
        let Some(projection) = projection else {
            return true;
        };
        let projection = projection.lock().expect("codex projection");
        projection.live_turn().is_none() && projection.observed_status() != Some(ThreadStatus::Active)
    }

    /// Drop a released thread's live state and evict its transcript. Only the
    /// small Turn Diff snapshot survives, so an in-flight diff card can still
    /// resolve; re-adoption pages the history again.
    /// Mint the epoch of a new subscriber task (issue #910). It orders a late
    /// `thread/unsubscribe` ack against the subscription that replaced it: a
    /// release whose ack arrives after a restore re-adopted the thread must not
    /// evict the fresh projection.
    fn begin_subscription(&self, thread_id: &str) -> u64 {
        let epoch = self.next_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.epochs
            .lock()
            .expect("codex subscription epochs")
            .insert(thread_id.to_string(), epoch);
        epoch
    }

    /// A subscription's release ack: drop the live state only while it still
    /// belongs to that subscription's epoch (issue #910). An idle detach keeps
    /// the projection as the read-only cache; the other release paths still
    /// evict the transcript. Only a successful unsubscribe marks the thread
    /// detached (a failure leaves it re-adoptable and retryable).
    fn released(&self, thread_id: &str, epoch: u64, keep_cache: bool, result: &CodexResult<()>) {
        let current = self
            .epochs
            .lock()
            .expect("codex subscription epochs")
            .get(thread_id)
            .copied();
        if current != Some(epoch) {
            tracing::debug!(
                thread = %thread_id,
                "a late release ack belongs to a superseded subscription; keeping the live state"
            );
            return;
        }
        if keep_cache {
            self.epochs
                .lock()
                .expect("codex subscription epochs")
                .remove(thread_id);
            self.states
                .lock()
                .expect("codex subscription states")
                .remove(thread_id);
            self.releases
                .lock()
                .expect("codex release channels")
                .remove(thread_id);
            if result.is_ok() {
                self.clear_may_hold(thread_id);
                self.mark_detached(thread_id);
            } else if matches!(result, Err(CodexError::Timeout(_))) {
                self.mark_detached(thread_id);
            } else {
                self.clear_detached(thread_id);
            }
            self.notify_ready(thread_id);
            return;
        }
        self.evict(thread_id, true);
    }

    /// Remove a thread's live state and projection. `keep_diffs` retains the
    /// small Turn Diff snapshot (release); a deleted thread keeps nothing.
    fn evict(&self, thread_id: &str, keep_diffs: bool) {
        self.detached
            .lock()
            .expect("codex detached threads")
            .remove(thread_id);
        self.status_lost
            .lock()
            .expect("codex lost statuses")
            .remove(thread_id);
        self.may_hold
            .lock()
            .expect("codex may-hold threads")
            .remove(thread_id);
        self.epochs
            .lock()
            .expect("codex subscription epochs")
            .remove(thread_id);
        self.states
            .lock()
            .expect("codex subscription states")
            .remove(thread_id);
        self.notify_ready(thread_id);
        let projection = self.threads.lock().expect("codex projections").remove(thread_id);
        if let Some(projection) = projection
            && keep_diffs
        {
            let snapshot = projection.lock().expect("codex projection").diff_snapshot();
            if !snapshot.is_empty() {
                self.diff_snapshots
                    .lock()
                    .expect("codex diff snapshots")
                    .insert(thread_id.to_string(), snapshot);
            }
        } else if !keep_diffs {
            self.diff_snapshots
                .lock()
                .expect("codex diff snapshots")
                .remove(thread_id);
            // A deleted thread keeps no next-turn pending or applied effort:
            // nothing can consume them, and a re-created id must not inherit
            // them (gate review).
            self.pending.forget(thread_id);
        }
        self.cwds.lock().expect("codex thread cwds").remove(thread_id);
        self.releases
            .lock()
            .expect("codex release channels")
            .remove(thread_id);
    }

    #[cfg(test)]
    fn projection_count(&self) -> usize {
        self.threads.lock().expect("codex projections").len()
    }

    /// Forget a dead subscription so the next read adopts again, and state the
    /// gap on the retained history: a later read must not present stale state
    /// as current.
    ///
    /// The thread's **model fact** dies with the subscription too: once nothing
    /// observes `thread/settings/updated`, another client may have changed the
    /// provider, so the cached pair can no longer prove a pick is same-provider
    /// (spec #922 refuses an unproven provider change). Unknown is the safe
    /// answer; the next read re-learns the pair.
    pub(crate) fn forget(&self, thread_id: &str) {
        self.states
            .lock()
            .expect("codex subscription states")
            .remove(thread_id);
        let projection = self.projection(thread_id);
        let mut projection = projection.lock().expect("codex projection");
        projection.forget_model();
        projection.forget_thread_settings();
        projection.mark_incomplete();
        drop(projection);
        self.notify_ready(thread_id);
    }
}

/// One lazily-created lock per key, held weakly so a finished generation does
/// not accumulate. Callers upgrade the same lock while any holder is alive.
fn shared_lock(
    locks: &Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    key: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = locks.lock().expect("codex shared locks");
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(key).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key.to_string(), Arc::downgrade(&lock));
    lock
}

impl CodexClient {
    /// The endpoint this connection dialled, for the neutral base-URL read.
    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Stop mirroring `thread_id` on this connection: the subscriber task sends
    /// `thread/unsubscribe` when it was the last local handle, then the thread's
    /// live state is dropped (the retained history stays, explicitly
    /// incomplete). The server session is untouched — it stays listable,
    /// resumable and readable — and a thread this connection never adopted (or
    /// already released) is a `Ok(())` no-op.
    ///
    /// Serialised with [`Self::ensure_subscription`] by the same per-thread
    /// adoption lock: a release cannot kill a subscription a concurrent read
    /// just made, and a release that has returned is not raced by the next
    /// `thread/resume`.
    pub(crate) async fn release_thread(&self, thread_id: &str) -> CodexResult<()> {
        let adoption = self.projections.adoption_lock(thread_id);
        let _adopting = adoption.lock().await;
        self.release_thread_locked(thread_id, false).await.map(|_| ())
    }

    async fn direct_unsubscribe(&self, thread_id: &str) -> CodexResult<bool> {
        let result = tokio::time::timeout(
            super::threads::UNSUBSCRIBE_TIMEOUT,
            self.connection()
                .request("thread/unsubscribe", json!({ "threadId": thread_id })),
        )
        .await
        .map_err(|_| CodexError::Timeout(super::threads::UNSUBSCRIBE_TIMEOUT))??;
        Ok(result.get("status").and_then(Value::as_str) == Some("unsubscribed"))
    }

    fn idle_to_detach(&self, thread_id: &str) -> bool {
        self.projections.is_idle(thread_id)
            && !self.projections.interactions.has(thread_id)
            && !self.approvals.has_pending_for_thread(thread_id)
            && !self.authored.is_pending(thread_id)
    }

    async fn direct_release(&self, thread_id: &str) -> CodexResult<bool> {
        match self.direct_unsubscribe(thread_id).await {
            Ok(released) => {
                self.projections.clear_may_hold(thread_id);
                Ok(released)
            }
            Err(error) => {
                if !matches!(error, CodexError::Timeout(_)) {
                    self.projections.clear_detached(thread_id);
                }
                Err(error)
            }
        }
    }

    /// Release an idle mapped thread's subscription while keeping its
    /// mapping, card and transcript cache: the thread stays detached and reads
    /// observe it read-only until the next interaction re-subscribes without
    /// config (issue #1442). Returns whether a live subscription was released.
    pub(crate) async fn detach_if_idle(&self, thread_id: &str) -> CodexResult<bool> {
        let adoption = self.projections.adoption_lock(thread_id);
        let _adopting = adoption.lock().await;
        if self.projections.is_detached(thread_id) {
            if !self.projections.may_hold(thread_id)
                || !self.idle_to_detach(thread_id)
                || !super::detach::confirm_idle(self.threads(), thread_id).await
                || !self.idle_to_detach(thread_id)
            {
                return Ok(false);
            }
            self.projections.mark_status_known(thread_id);
            return self.direct_release(thread_id).await;
        }
        if !self.idle_to_detach(thread_id) {
            return Ok(false);
        }
        // Mark detached atomically with a prompt's interaction guard so
        // neither can fast-path the live subscription across the release.
        if !self.projections.interactions.try_mark_detached(thread_id, || {
            self.projections.mark_detached(thread_id);
        }) {
            return Ok(false);
        }
        let had = self.projections.has_release(thread_id);
        if !super::detach::confirm_idle(self.threads(), thread_id).await || !self.idle_to_detach(thread_id) {
            self.projections.clear_detached(thread_id);
            return Ok(false);
        }
        self.projections.mark_status_known(thread_id);
        if !had {
            if !self.projections.may_hold(thread_id) {
                self.projections.clear_detached(thread_id);
                return Ok(false);
            }
            return self.direct_release(thread_id).await;
        }
        match self.release_thread_locked(thread_id, true).await {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.projections.clear_detached(thread_id);
                Ok(false)
            }
            Err(error) => {
                if !matches!(error, CodexError::Timeout(_)) {
                    self.projections.clear_detached(thread_id);
                }
                Err(error)
            }
        }
    }

    /// [`Self::release_thread`] **without** taking the adoption lock: the caller
    /// already holds it, because a release and the provider-specific resume it
    /// precedes must be one step — a poll's ordinary adopt between them would
    /// load the thread first and turn the provider resume into a silent no-op
    /// (issue #910).
    async fn release_thread_locked(&self, thread_id: &str, keep_cache: bool) -> CodexResult<bool> {
        let Some(release) = self.projections.take_release(thread_id) else {
            return Ok(false);
        };
        // Drop live state before the unsubscribe returns so the next read
        // re-adopts; idle detach keeps the cache for read-only display.
        if !keep_cache {
            self.projections.forget(thread_id);
        }
        let (ack, answer) = tokio::sync::oneshot::channel();
        if release.send(ReleaseCommand { ack, keep_cache }).is_err() {
            // The consumer already ended (its connection closed), taking the
            // local handle with it; there is nothing left to unsubscribe.
            return Ok(false);
        }
        match answer.await {
            Ok(result) => result,
            // The consumer ended without answering: its task was aborted with
            // the cache, so this connection is gone.
            Err(_) => Err(CodexError::NoResponse(format!("thread/unsubscribe {thread_id}"))),
        }
    }

    /// Release every thread this connection holds, best-effort within `budget`
    /// (issue #918). Process exit calls this; a turn or a reconcile also
    /// releases a child session once the run it served retires, while a live
    /// run keeps its subscription. A connection's ordinary reads release only
    /// what they retired (never the parent chain), so the normal path gains no
    /// extra requests.
    ///
    /// Each release goes through the thread's subscriber task, the only holder
    /// of its [`ThreadSubscription`], so the "last local handle" rule still
    /// decides whether `thread/unsubscribe` goes out. The attempts run
    /// concurrently because they are independent threads, and the whole pass
    /// shares one deadline: a wedged daemon costs the budget once, not once per
    /// thread.
    ///
    /// What it buys is only the daemon's own grace window starting earlier.
    /// Nothing depends on a thread being unloaded (spec #922 made the provider
    /// creation-only), and a thread another client holds cannot be unloaded at
    /// all — this is hygiene, never a guarantee.
    pub(crate) async fn release_all(&self, budget: Duration) -> DetachReport {
        let threads = self.projections.live_threads();
        let mut report = DetachReport {
            requested: threads.len(),
            ..DetachReport::default()
        };
        if threads.is_empty() {
            return report;
        }
        let deadline = tokio::time::Instant::now() + budget;
        let mut pending: FuturesUnordered<_> = threads
            .iter()
            .map(|thread_id| async move { (thread_id.as_str(), self.release_thread(thread_id).await) })
            .collect();
        loop {
            match tokio::time::timeout_at(deadline, pending.next()).await {
                Ok(Some((thread_id, Ok(())))) => {
                    report.released += 1;
                    tracing::debug!(
                        thread = %thread_id,
                        "codex: released a held thread subscription on exit"
                    );
                }
                Ok(Some((thread_id, Err(error)))) => {
                    report.failed += 1;
                    tracing::warn!(
                        thread = %thread_id,
                        "codex: thread/unsubscribe failed on exit: {error}"
                    );
                }
                Ok(None) => break,
                Err(_) => {
                    // The attempts were cancelled with the budget; their
                    // consumer tasks may still complete the unsubscribe, but
                    // the process stops waiting here.
                    report.unfinished = pending.len();
                    break;
                }
            }
        }
        tracing::info!(
            requested = report.requested,
            released = report.released,
            failed = report.failed,
            unfinished = report.unfinished,
            "codex: released held thread subscriptions before exit"
        );
        report
    }

    /// The live turn a `/stop` should interrupt.
    ///
    /// The cache can miss a turn this process started: the subscription may
    /// begin *after* the server emitted `turn/started`, or — the race that
    /// matters — `/stop` can arrive after `turn/start` was sent but before the
    /// server persisted the turn. The thread's own persisted record is then the
    /// authority (`thread/read`'s bounded page carries its newest turns, and an
    /// `inProgress` one is the run to interrupt), and the lookup is **polled**
    /// for a short bound so a stop right after a prompt interrupts the run the
    /// moment it appears. Only a thread that still has none after the bound is
    /// genuinely idle.
    async fn live_turn_for_stop(&self, session_id: &str) -> Result<Option<String>> {
        if let Some(turn) = self.projections.live_turn(session_id) {
            return Ok(Some(turn));
        }
        let deadline = std::time::Instant::now() + STOP_LOOKUP_BOUND;
        loop {
            // Each read is bounded: a wedged RPC must not hold `/stop` past its
            // own look-up window.
            match tokio::time::timeout(STOP_LOOKUP_READ_TIMEOUT, self.threads().read(session_id, true)).await
            {
                Ok(Ok(thread)) => {
                    if let Some(turn) = thread
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.get("status").and_then(Value::as_str) == Some("inProgress"))
                        .and_then(|turn| turn.get("id").and_then(Value::as_str))
                    {
                        return Ok(Some(turn.to_string()));
                    }
                }
                Ok(Err(error)) => return Err(client_error(error)),
                Err(_) => {
                    tracing::warn!(
                        thread = %session_id,
                        "the codex thread read did not answer within {STOP_LOOKUP_READ_TIMEOUT:?} \
                         during a stop; retrying until the lookup bound"
                    );
                }
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(STOP_LOOKUP_INTERVAL.min(deadline - now)).await;
        }
    }

    /// Bind every pending submission this read can place: the user item whose
    /// `clientId` is a pending chosen id tells us which turn cola's accepted
    /// (but unanswered, or pre-restart) prompt landed in. This is the recovery
    /// path for a lost `turn/start` response (ADR-0092 decision 2), and it runs
    /// on the read the bridge is about to make, before it asks authorship.
    fn reconcile_submissions(&self, thread_id: &str, transcript: &SessionTranscript) {
        // Prune first: the safety valve must be able to stop an aged id from
        // vouching on the very read that would otherwise bind it.
        self.authored.expire(thread_id);
        for (submission, message) in &transcript.submissions {
            // Only an id this record actually saw may vouch. A peer chooses its
            // own `clientUserMessageId`, so the id's shape proves nothing: an
            // unfamiliar id — however it is spelled — is somebody else's.
            let Some(kind) = self.authored.pending_kind(thread_id, submission) else {
                continue;
            };
            let Some((owner, turn)) = self.projections.turn_of_item(message.as_str()) else {
                continue;
            };
            if owner != thread_id {
                continue;
            }
            match kind {
                // A prompt claims the turn it started.
                SubmissionKind::Prompt => self.authored.bind_submission(thread_id, submission, &turn),
                // A steer claims only its own item; the turn belongs to whoever
                // started it.
                SubmissionKind::Steer => self.authored.resolve_steer(thread_id, submission),
            }
        }
    }

    /// The `turn/start` params for one prompt. Model and effort ride the turn
    /// (and the thread's subsequent turns, per the protocol's own field
    /// documentation) rather than a durable session switch. On a live Codex
    /// thread the bridge hands over no pick at all (spec #922): the adapter's
    /// one-shot pending owns it, and it is sent only until the next new turn is
    /// accepted. The direct arguments remain for adapter-level callers (and an
    /// effort a caller states explicitly), but a pending always wins so a
    /// consumed pick can never be re-sent from a stale mirror.
    #[allow(clippy::too_many_arguments)] // session/text/files/skills/model/variant/id/pending
    fn turn_params(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        message_id: Option<&str>,
        pending: Option<&PendingSelection>,
    ) -> Result<Value> {
        let mut params = json!({
            "threadId": session_id,
            "input": self.input_items(session_id, text, files, skills)?,
        });
        if let Some(message_id) = message_id {
            params["clientUserMessageId"] = json!(message_id);
        }
        if let Some(pending) = pending {
            if let Some(model) = &pending.model {
                params["model"] = json!(model.model_id);
            }
            if let Some(effort) = &pending.effort {
                params["effort"] = json!(effort);
            }
        } else {
            if let Some(model) = model {
                params["model"] = json!(model.id);
            }
            if let Some(effort) = variant.or_else(|| model.and_then(|model| model.variant.as_deref())) {
                params["effort"] = json!(effort);
            }
        }
        Ok(params)
    }

    /// The bounded `thread/read` after a pending selection's acceptance (spec
    /// #922): it updates the thread fact, and a disagreement is a **named
    /// mismatch** only. The pending is already consumed and is never
    /// resurrected — a peer may have changed the pair after us, and re-sending
    /// the stale pick would overwrite it.
    async fn read_back_pending(&self, session_id: &str, pending: &PendingSelection) {
        let observed = self.projections.next_model_stamp();
        match tokio::time::timeout(PENDING_READ_BACK_TIMEOUT, self.threads().read(session_id, false)).await {
            Ok(Ok(thread)) => {
                self.projections.remember_thread_metadata(&thread, observed);
                let Some(expected) = pending.model.as_ref() else {
                    return;
                };
                let Some(actual) = self.projections.model(session_id) else {
                    return;
                };
                if actual.provider_id != expected.provider_id || actual.model_id != expected.model_id {
                    let expected =
                        crate::backend::parsing::join_model(&expected.provider_id, &expected.model_id);
                    let actual = crate::backend::parsing::join_model(&actual.provider_id, &actual.model_id);
                    tracing::warn!(
                        thread = %session_id,
                        expected = %expected,
                        observed = %actual,
                        "next-turn model mismatch after turn/start: the read still reports another pair; \
                         keeping the thread fact and not re-sending the consumed pick"
                    );
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    thread = %session_id,
                    "the next-turn model read-back failed; keeping the thread's own model: {error}"
                );
            }
            Err(_) => {
                tracing::warn!(
                    thread = %session_id,
                    "the next-turn model read-back did not answer within {PENDING_READ_BACK_TIMEOUT:?}; \
                     keeping the thread's own model"
                );
            }
        }
    }

    /// Refuse an image prompt when the catalog says the model the submission
    /// would run on is text-only (issue #1055). This mirrors the Codex TUI's
    /// own `current_model_supports_images` gate, including its default: a model
    /// the catalog does not name (a custom provider) or a catalog that cannot
    /// be read is treated as image-capable, so cola never invents a capability
    /// the server did not declare.
    ///
    /// `pending` is the one-shot next-turn pick: a `/model` selection is the
    /// model a **new** turn would use, so it wins over the thread's current
    /// fact. A non-image attachment is not this gate's business; [`Self::input_items`]
    /// refuses it by name.
    async fn ensure_images_supported(
        &self,
        session_id: &str,
        files: &[PromptFile],
        model: Option<&ModelInfo>,
        pending: Option<&PendingSelection>,
    ) -> Result<()> {
        if files.is_empty()
            || files
                .iter()
                .any(|file| !CODEX_IMAGE_MIMES.contains(&file.mime.as_str()))
        {
            return Ok(());
        }
        let model_id = if let Some(pending) = pending.and_then(|pending| pending.model.as_ref()) {
            Some(pending.model_id.clone())
        } else if let Some(model) = model {
            Some(model.id.clone())
        } else {
            self.projections.model(session_id).map(|held| held.model_id)
        };
        let Some(model_id) = model_id else {
            return Ok(());
        };
        if self.model_images_supported(&model_id).await != Some(false) {
            return Ok(());
        }
        Err(BridgeError::Client {
            client: "codex",
            detail: format!(
                "model `{model_id}` does not advertise image input; request rejected rather \
                 than sending an image it would drop. Remove the image or switch models"
            ),
        })
    }

    /// Whether the `model/list` catalog advertises `image` input for
    /// `model_id`. `None` is unknown — a custom-provider model absent from the
    /// catalog, or a failed/expired read — and the caller treats it as
    /// supported, matching the TUI's default-true gate.
    async fn model_images_supported(&self, model_id: &str) -> Option<bool> {
        let entries = self
            .list_model_entries(
                tokio::time::Instant::now() + IMAGE_MODEL_READ_TIMEOUT,
                tokio::time::Instant::now,
            )
            .await;
        entries
            .iter()
            .find(|entry| entry.id == model_id || (!entry.model.is_empty() && entry.model == model_id))
            .map(|entry| {
                entry
                    .input_modalities
                    .as_ref()
                    .is_none_or(|modalities| modalities.iter().any(|modality| modality == "image"))
            })
    }

    /// The protocol's `input` array: the prompt text, one inline `image` part
    /// per attached image, then one `skill` part per attached skill.
    ///
    /// Codex's `UserInput` has no document/file variant, so only the four
    /// image mimes its own pipeline decodes are carried; anything else is a
    /// named refusal rather than a silently missing attachment (issue #1055).
    /// The image is an **inline data URL**: the app-server rejects remote
    /// `http(s)` URLs (`validate_user_input_image_urls`), and an inline URL
    /// needs no file on disk, so the bridge's decoded base64 is the payload
    /// as-is.
    ///
    /// Codex's skill input needs the skill's path, so an id the last
    /// `skills/list` did not name is a named error rather than a silently
    /// dropped request (the model would otherwise answer without the skill).
    /// The session's own directory is tried first, so a same-named skill in
    /// another project can never be substituted for it.
    fn input_items(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
    ) -> Result<Value> {
        // `text_elements` is the protocol's spelling (`UserInput::Text` keeps
        // it snake_case, unlike the surrounding camelCase fields).
        let mut input = vec![json!({ "type": "text", "text": text, "text_elements": [] })];
        for file in files {
            if !CODEX_IMAGE_MIMES.contains(&file.mime.as_str()) {
                return Err(BridgeError::Client {
                    client: "codex",
                    detail: format!(
                        "the codex adapter carries image attachments only \
                         (png/jpeg/gif/webp); `{}` was not sent",
                        file.name.as_deref().unwrap_or(file.mime.as_str())
                    ),
                });
            }
            input.push(json!({
                "type": "image",
                "url": format!("data:{};base64,{}", file.mime, file.data_base64),
            }));
        }
        let directory = self.projections.cwd(session_id);
        for skill in skills {
            let Some(path) = self.skills.path_of(&skill.id, directory.as_deref()) else {
                return Err(BridgeError::Client {
                    client: "codex",
                    detail: format!(
                        "skill `{}` is not in the app-server's skill list; send `/skill` to \
                         reload it",
                        skill.id
                    ),
                });
            };
            input.push(json!({ "type": "skill", "name": skill.name, "path": path }));
        }
        Ok(Value::Array(input))
    }

    /// The thread's own model fact (issue #908): the ordered projection when
    /// this connection has one; otherwise — only on a **command page**
    /// (`may_read`, never a card callback's ack budget) — one bounded
    /// `thread/read`. `None` is unknown, never a guess.
    async fn thread_model_fact(
        &self,
        session_id: Option<&str>,
        may_read: bool,
    ) -> Option<crate::backend::ModelIdentity> {
        let session_id = session_id?;
        if let Some(fact) = self.projections.model(session_id) {
            return Some(fact);
        }
        if !may_read {
            return None;
        }
        let observed = self.projections.next_model_stamp();
        if let Ok(Ok(thread)) =
            tokio::time::timeout(PROVIDER_READ_TIMEOUT, self.threads().read(session_id, false)).await
        {
            self.projections.remember_thread_metadata(&thread, observed);
        }
        self.projections.model(session_id)
    }

    /// Subscribe the thread if this connection has not already: `thread/resume`
    /// **is** the subscription (ADR-0090's amendment, question 2). A never-run
    /// thread is a named state, not an error; its read is an empty transcript.
    ///
    /// Adoption and paging run in the subscriber task, never on the read path.
    /// A read waits at most [`INITIAL_READ_BOUND`] for the first projection and
    /// otherwise returns what is cached, explicitly truncated; the task keeps
    /// paging and the next read sees the complete history.
    pub(crate) async fn ensure_subscription(&self, thread_id: &str) -> CodexResult<()> {
        ensure_subscription_with(self.threads(), &self.projections, thread_id, false).await
    }

    /// Best-effort on-demand re-attach when a status broadcast reports an
    /// active turn on a detached thread (issue #1442).
    async fn reattach_if_active(&self, session_id: &str) {
        if super::detach::is_active_detached(&self.projections, session_id)
            && let Err(error) =
                ensure_subscription_with(self.threads(), &self.projections, session_id, true).await
        {
            tracing::debug!(
                thread = %session_id,
                "could not re-attach a detached codex thread after it became active: {error}"
            );
        }
    }

    /// Refresh a detached thread's cache from the server's read endpoints
    /// without subscribing (issue #1442). Returns whether the fresh status
    /// proves an active turn; a failed read keeps the cache incomplete.
    async fn refresh_detached(&self, thread_id: &str) -> bool {
        let observed = self.projections.next_model_stamp();
        self.projections.clear_thread_settings(thread_id);
        let boundary = self.threads().inbound_seq();
        let status = match self.threads().read(thread_id, false).await {
            Ok(thread) => {
                self.projections.remember_thread_metadata(&thread, observed);
                decode_thread_status(&thread.status)
            }
            Err(_) => None,
        };
        if !self.projections.is_detached(thread_id) {
            return false;
        }
        if status == Some(ThreadStatus::Active) {
            self.projections.apply_read_status(thread_id, status, boundary);
            if self.projections.observed_status(thread_id) == Some(ThreadStatus::Active) {
                return true;
            }
        }
        let turns = match self.threads().all_turns(thread_id).await {
            Ok(turns) => turns,
            Err(error) => {
                tracing::debug!(
                    thread = %thread_id,
                    "detached codex read failed; keeping the retained cache marked incomplete: {error}"
                );
                let adoption = self.projections.adoption_lock(thread_id);
                let _guard = adoption.lock().await;
                if !self.projections.is_detached(thread_id) {
                    return false;
                }
                self.projections.mark_incomplete(thread_id);
                if status == Some(ThreadStatus::Active) {
                    self.projections.apply_read_status(thread_id, status, boundary);
                }
                return self.projections.observed_status(thread_id) == Some(ThreadStatus::Active);
            }
        };
        let adoption = self.projections.adoption_lock(thread_id);
        let _guard = adoption.lock().await;
        if !self.projections.is_detached(thread_id) {
            return false;
        }
        self.projections.resync(thread_id, &turns, boundary);
        let live = self.projections.live_turn(thread_id).is_some();
        let observed = self.projections.observed_status(thread_id);
        if observed == Some(ThreadStatus::Active) || (live && observed != Some(ThreadStatus::Idle)) {
            return true;
        }
        if status.is_some() || !self.projections.status_lost(thread_id) {
            self.projections.mark_status_known(thread_id);
        }
        false
    }
}

/// Subscribe `thread_id` on `threads`, serialized with detach by the per-thread
/// adoption lock. Shared by the client read path and the status watcher's
/// detached-active re-attach.
async fn ensure_subscription_with(
    threads: &Threads,
    projections: &Arc<Projections>,
    thread_id: &str,
    require_active: bool,
) -> CodexResult<()> {
    if require_active && !super::detach::is_active_detached(projections, thread_id) {
        return Ok(());
    }
    let detached = projections.is_detached(thread_id);
    match projections.state(thread_id) {
        Some(SubscriptionState::Live) if !detached => return Ok(()),
        Some(SubscriptionState::PagingIncomplete { .. }) if !detached => {
            // A read never pages. It signals the subscriber, which is the
            // only consumer, so no event can be held across a page.
            projections.request_resync(thread_id);
            return Ok(());
        }
        Some(SubscriptionState::Adopting) => {
            super::detach::wait_for_initial(projections, thread_id, INITIAL_READ_BOUND).await;
            return Ok(());
        }
        _ => {}
    }
    let adoption = projections.adoption_lock(thread_id);
    let adopting = adoption.lock().await;
    if require_active && !super::detach::is_active_detached(projections, thread_id) {
        return Ok(());
    }
    let detached = projections.is_detached(thread_id);
    match projections.state(thread_id) {
        Some(SubscriptionState::Live) if !detached => return Ok(()),
        Some(SubscriptionState::PagingIncomplete { .. }) if !detached => {
            projections.request_resync(thread_id);
            return Ok(());
        }
        Some(SubscriptionState::Adopting) => {
            drop(adopting);
            super::detach::wait_for_initial(projections, thread_id, INITIAL_READ_BOUND).await;
            return Ok(());
        }
        _ => {
            let was_detached = projections.is_detached(thread_id);
            projections.clear_detached(thread_id);
            projections.mark_may_hold(thread_id);
            let (release, releases) = tokio::sync::mpsc::unbounded_channel();
            projections.watch_release(thread_id, release);
            projections.set_state(thread_id, SubscriptionState::Adopting);
            let epoch = projections.begin_subscription(thread_id);
            let task = tokio::spawn(run_thread(
                threads.clone(),
                Arc::downgrade(projections),
                thread_id.to_string(),
                projections.resync_signal(thread_id),
                releases,
                epoch,
                was_detached,
            ));
            projections.track(task);
        }
    }
    drop(adopting);
    super::detach::wait_for_initial(projections, thread_id, INITIAL_READ_BOUND).await;
    Ok(())
}

/// Adopt, page, drain and then consume one thread. This runs as the thread's
/// subscriber task: the read path only signals it, so a slow `thread/resume`
/// or `thread/turns/list` can never hold a read.
async fn run_thread(
    threads: Threads,
    projections: std::sync::Weak<Projections>,
    thread_id: String,
    signal: Arc<tokio::sync::Notify>,
    releases: tokio::sync::mpsc::UnboundedReceiver<ReleaseCommand>,
    epoch: u64,
    was_detached: bool,
) {
    // The model the resume reports describes the thread as it was when the
    // read started; stamp it BEFORE asking so an accepted pick cannot be
    // overwritten by an answer that was already in flight (issue #904).
    let observed = projections
        .upgrade()
        .map(|cache| cache.next_model_stamp())
        .unwrap_or_default();
    let settings_boundary = threads.inbound_seq();
    let subscription = match threads.adopt(&thread_id).await {
        Ok(super::threads::Adoption::Subscribed(subscription)) => *subscription,
        Ok(super::threads::Adoption::NoHistoryYet) => {
            super::detach::no_history_yet(&projections, &thread_id, was_detached);
            return;
        }
        Err(error) => {
            super::detach::adoption_failed(&projections, &thread_id, was_detached, &error);
            return;
        }
    };
    {
        let Some(cache) = projections.upgrade() else {
            return;
        };
        cache.remember_thread_metadata(subscription.thread(), observed);
    }
    // Every status this connection had already received when the history
    // request starts is superseded by the page; a status received after this
    // boundary still applies (it is newer than the page).
    let boundary = threads.inbound_seq();
    // `thread/resume` carries only a bounded history page. Page every turn
    // before the subscriber starts folding; the receiver was registered
    // before `thread/resume`, so events that arrive during this paging wait
    // in its queue. Hold no cache reference across the await: a replaced
    // attachment must still be able to drop the cache and abort this task.
    let paged = threads.all_turns(&thread_id).await;
    let Some(cache) = projections.upgrade() else {
        return;
    };
    let next_state = match paged {
        Ok(turns) => {
            cache.resync(&thread_id, &turns, boundary);
            super::detach::apply_resumed_status(&cache, subscription.thread(), boundary);
            SubscriptionState::Live
        }
        Err(error) => {
            tracing::warn!(
                thread = %thread_id,
                "could not page the codex thread history on adoption; the bounded resume \
                 page is explicitly incomplete: {error}"
            );
            cache.seed(&thread_id, &subscription.thread().turns, boundary);
            cache.mark_incomplete(&thread_id);
            SubscriptionState::PagingIncomplete {
                retry_at: Instant::now() + PAGING_RETRY,
            }
        }
    };
    // `resync` clears the settings fact (history carries no settings), so
    // restore the resume response's authoritative facts before the pending
    // state becomes observable; a higher-sequence broadcast still wins while
    // the queued events drain.
    cache.remember_thread_settings(&thread_id, subscription.settings(), settings_boundary);
    cache.mark_status_known(&thread_id);
    cache.set_state(&thread_id, next_state);
    // Drain the events that queued while `thread/resume` and the history page
    // were in flight, so the first read reflects them and cannot present a
    // transcript as complete when the backlog already overflowed the broadcast
    // buffer.
    let mut subscription = subscription;
    let mut drained = 0;
    let mut backlog_truncated = false;
    let mut subscription_dead = false;
    loop {
        if drained >= cache.drain_limit() {
            backlog_truncated = true;
            break;
        }
        match subscription.try_next_event() {
            Ok(Some(ThreadEvent::Notification { seq, method, params })) => {
                cache.apply_at(&thread_id, seq, &method, &params);
                drained += 1;
            }
            Ok(Some(ThreadEvent::Lagged { skipped })) => {
                tracing::warn!(
                    thread = %thread_id,
                    skipped,
                    "the adoption backlog overflowed the event buffer; marking the projection \
                     incomplete"
                );
                backlog_truncated = true;
                break;
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(
                    thread = %thread_id,
                    "the adoption backlog ended before it drained: {error}"
                );
                backlog_truncated = true;
                subscription_dead = true;
                break;
            }
        }
    }
    if subscription_dead {
        // No live subscription is left to page through: forget the state so
        // the next read re-adopts rather than sitting in a paging retry
        // against a dead connection.
        cache.forget(&thread_id);
    } else if backlog_truncated {
        // A limit hit (or a lag) leaves the projection incomplete with no
        // later lag to schedule a resync. Enter the paging-retry state so a
        // later read recovers instead of staying truncated forever. Dropped
        // events may include a settings broadcast; clear the cached mode so
        // it cannot be presented as current.
        cache.clear_thread_settings(&thread_id);
        cache.mark_incomplete(&thread_id);
        cache.set_state(
            &thread_id,
            SubscriptionState::PagingIncomplete {
                retry_at: Instant::now() + PAGING_RETRY,
            },
        );
    }
    drop(cache);
    consume(subscription, threads, projections, signal, releases, epoch).await;
}

/// Fold one subscription's events into the cache. Notifications are applied
/// inline; a lag or a lost connection is explicitly surfaced. A release command
/// ends the task: it is the only holder of the subscription, so it sends the
/// acknowledged `thread/unsubscribe` (unless another local handle still holds
/// the thread) and forgets the thread's live state.
async fn consume(
    mut subscription: ThreadSubscription,
    threads: Threads,
    projections: std::sync::Weak<Projections>,
    signal: Arc<tokio::sync::Notify>,
    mut releases: tokio::sync::mpsc::UnboundedReceiver<ReleaseCommand>,
    epoch: u64,
) {
    let thread_id = subscription.thread().id.clone();
    loop {
        // The subscriber is the only consumer, so an event is either dequeued
        // and applied immediately or left queued while this task pages. It can
        // never be in hand across a page and applied twice.
        tokio::select! {
            biased;
            command = releases.recv() => {
                let Some(command) = command else {
                    return;
                };
                if command.keep_cache
                    && projections
                        .upgrade()
                        .is_some_and(|cache| cache.cancel_idle_release(&thread_id))
                {
                    if let Some(cache) = projections.upgrade() {
                        cache.clear_detached(&thread_id);
                    }
                    let _ = command.ack.send(Ok(false));
                    continue;
                }
                let result = subscription.release().await.map(|_| ());
                if let Some(projections) = projections.upgrade() {
                    projections.released(&thread_id, epoch, command.keep_cache, &result);
                }
                let _ = command.ack.send(result.map(|_| true));
                return;
            }
            _ = signal.notified() => {
                let due = projections.upgrade().is_some_and(|projections| {
                    matches!(
                        projections.state(&thread_id),
                        Some(SubscriptionState::PagingIncomplete { .. })
                    )
                });
                if due {
                    super::detach::resync(&threads, &projections, &thread_id, PAGING_RETRY).await;
                }
            }
            event = subscription.next_event() => match event {
                Ok(ThreadEvent::Notification { seq, method, params }) => {
                    let Some(projections) = projections.upgrade() else {
                        return;
                    };
                    projections.apply_at(&thread_id, seq, &method, &params);
                }
                Ok(ThreadEvent::Lagged { skipped }) => {
                    tracing::warn!(
                        thread = %thread_id,
                        skipped,
                        "the codex push stream dropped events; resyncing the projection from paged turns"
                    );
                    super::detach::resync(&threads, &projections, &thread_id, PAGING_RETRY).await;
                }
                Err(CodexError::SubscriptionLagged { skipped, .. }) => {
                    tracing::warn!(
                        thread = %thread_id,
                        skipped,
                        "the codex subscription fell behind; resyncing the projection from paged turns"
                    );
                    super::detach::resync(&threads, &projections, &thread_id, PAGING_RETRY).await;
                }
                Err(error) => {
                    tracing::warn!(
                        thread = %thread_id,
                        "the codex thread subscription ended: {error}"
                    );
                    if let Some(projections) = projections.upgrade() {
                        projections.forget(&thread_id);
                    }
                    return;
                }
            }
        }
    }
}

/// How long `/stop` polls for a turn the server has not persisted yet. A
/// `turn/start` the server accepts is persisted within tens of milliseconds, so
/// a stop that lands just before the turn exists retries this long before it
/// declares the session idle.
#[cfg(not(test))]
const STOP_LOOKUP_BOUND: Duration = Duration::from_millis(600);
#[cfg(test)]
const STOP_LOOKUP_BOUND: Duration = Duration::from_millis(200);

/// One poll's own deadline: a stalled `thread/read` must not hold `/stop`, so a
/// slow read is abandoned and the loop either retries or reaches its bound.
#[cfg(not(test))]
const STOP_LOOKUP_READ_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(test)]
const STOP_LOOKUP_READ_TIMEOUT: Duration = Duration::from_millis(60);

#[cfg(not(test))]
const STOP_LOOKUP_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(test)]
const STOP_LOOKUP_INTERVAL: Duration = Duration::from_millis(10);

/// The bound on the thread metadata read a skill prompt takes when this client
/// has not learned the session's directory yet. A half-open connection must not
/// hang the prompt before submission; on expiry the prompt fails by name, since
/// a skill cannot be resolved without its directory.
#[cfg(not(test))]
const SKILL_CWD_READ_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const SKILL_CWD_READ_TIMEOUT: Duration = Duration::from_millis(60);

/// How long an on-demand `thread/read` may wait when this connection has not
/// observed the thread's model/provider fact (issue #908). The read runs on a
/// command page, never a card callback's ack budget, and a timeout leaves the
/// fact **unknown** rather than guessing.
#[cfg(not(test))]
const PROVIDER_READ_TIMEOUT: Duration = Duration::from_millis(800);
#[cfg(test)]
const PROVIDER_READ_TIMEOUT: Duration = Duration::from_millis(200);

/// The bounded `thread/read` after a pending `/model`'s new turn is accepted
/// (spec #922). It only updates the thread fact; a timeout leaves that fact as
/// the accepted turn set it, never a retry of the consumed pick.
#[cfg(not(test))]
const PENDING_READ_BACK_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const PENDING_READ_BACK_TIMEOUT: Duration = Duration::from_millis(500);

/// The provider bucket the `/model` picker shows for Codex. `model/list` names
/// no provider: a Codex model is whatever the attached app-server resolves
/// through its own `[model_providers.*]`, and the picker's `provider/model`
/// ref is cola's neutral mirror, so a client-scoped bucket is the honest label
/// — never a claim that the model is served by OpenAI.
const MODEL_PROVIDER: &str = "codex";

/// The `(provider, model)` a thread runs with, as the server reports them
/// (issue #904). `model/list` names no provider — its catalog is flat — so an
/// absent `modelProvider` falls back to that same neutral bucket rather than
/// claiming OpenAI. `None` when the server named no model: a fact cola does not
/// have is never filled in from config (that would be `config/read`, a
/// different read).
fn thread_model(thread: &Thread) -> Option<ModelIdentity> {
    let model_id = thread.model.as_deref().filter(|model| !model.trim().is_empty())?;
    let provider_id = thread
        .model_provider
        .as_deref()
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or(MODEL_PROVIDER);
    Some(ModelIdentity {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        variant: None,
    })
}

/// Bound the `/model` catalog read. A server that keeps minting fresh cursors
/// would otherwise hold the picker forever; past the bound the catalog is what
/// was read so far, and the truncation is logged.
const MAX_MODEL_PAGES: usize = 64;

/// A catalog read with **no ack budget** (a command's page, or the variant
/// validation a model pick awaits) still gets a finite total bound: a silently
/// stalled `model/list` must not hold the pick forever. Alive-but-slow servers
/// still page through it; the partial catalog is "unknown", which preserves a
/// stored variant rather than deciding it has none.
#[cfg(not(test))]
const CATALOG_READ_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const CATALOG_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// One `model/list` round-trip's own bound inside that read. A request that
/// does not answer in this time stops the page loop; whatever was read so far
/// is the catalog.
#[cfg(not(test))]
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_millis(200);

/// The image-capability read before an image prompt (issue #1055). The Codex
/// TUI answers it from its local catalog; cola has no local copy, so it asks
/// `model/list` under this bound. An expired or failed read is "unknown",
/// which treats the model as image-capable — exactly the TUI's own default
/// (`current_model_supports_images`) when its catalog cannot be read.
#[cfg(not(test))]
const IMAGE_MODEL_READ_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
const IMAGE_MODEL_READ_TIMEOUT: Duration = Duration::from_millis(200);

/// Map Codex's flat `model/list` catalog onto the client-declared surface when
/// there is no config read to enrich it (the cheap catalog-only read the
/// `/think` variant lookup asks for). The real surface is
/// [`super::model_surface::build_surface`], which adds the config default and
/// the current channel's probed models.
/// The card before a Codex daemon is attached. Its catalog, `config/read` and
/// probes all live behind that connection, so the honest answer is a reason —
/// not an empty "no models" list, which reads as if the client had none. The
/// daemon attaches (or starts under the client's policy) on the first message;
/// [`crate::feishu::card::command::send_model_card`] also runs that demand pass
/// before asking for this surface.
fn unattached_surface(query: &ModelSurfaceQuery<'_>) -> ModelSurface {
    ModelSurface {
        current: query.current.clone(),
        scopes: vec![ModelScope {
            id: "model".into(),
            title: "模型".into(),
            changeable: ChangeScope::ThisTurn,
            pick: PickKind::Model,
            options: Vec::new(),
            note: Some(
                "Codex 尚未连接（daemon 未运行）；先发一条消息完成连接，再打开 `/model`。".to_string(),
            ),
            free_text: None,
            intro: None,
        }],
    }
}

#[cfg(test)] // the unattached surface no longer uses it; its shape test still does
fn model_surface_from_catalog(providers: &[ProviderModels], query: &ModelSurfaceQuery<'_>) -> ModelSurface {
    super::model_surface::build_surface(
        providers,
        &super::model_surface::CodexModelConfig::default(),
        &std::collections::HashMap::new(),
        None,
        query,
    )
}

/// The `skills/list` reads, scoped by the directory the read was made for.
/// Codex's `skill` prompt part carries a **path** as well as a name, and the
/// neutral [`crate::backend::PromptSkill`] only carries `{ id, name }`, so the
/// path is remembered here from the same read the `/skill` command made
/// immediately before the prompt.
///
/// Each read **replaces its own scope**: a skill deleted between two lists must
/// stop resolving (the prompt then fails by name, never sending a stale path),
/// while a read for another project cannot erase this one's entries. A prompt
/// resolves **only** in the session's own directory: a same-named skill from
/// another project is a different file and must never be substituted.
#[derive(Default)]
pub(crate) struct SkillCatalog {
    /// Directory key (`""` for the server default) → (skill name → path).
    scopes: Mutex<HashMap<String, HashMap<String, String>>>,
}

impl SkillCatalog {
    /// Replace one directory's scope with what its latest read advertised.
    /// `skills` empty is a real "this directory has none" answer: the scope is
    /// emptied, so a vanished skill is refused rather than resolved stale.
    fn replace_scope(&self, directory: Option<&str>, skills: impl IntoIterator<Item = (String, String)>) {
        let key = directory.unwrap_or_default().to_string();
        let paths: HashMap<String, String> = skills.into_iter().collect();
        let mut scopes = self.scopes.lock().expect("codex skill catalog");
        if paths.is_empty() {
            scopes.remove(&key);
        } else {
            scopes.insert(key, paths);
        }
    }

    /// Resolve `name` for the session's own directory, and only there. A skill
    /// advertised for another project must never be substituted: the paths and
    /// the skill itself may differ, and the prompt would silently use the wrong
    /// one. A thread whose `cwd` is unknown resolves nothing — the adapter
    /// reads the thread before a skill prompt rather than guessing.
    fn path_of(&self, name: &str, directory: Option<&str>) -> Option<String> {
        let directory = directory?;
        self.scopes
            .lock()
            .expect("codex skill catalog")
            .get(&super::detach::scope_key(Some(directory)))
            .and_then(|scope| scope.get(name))
            .cloned()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnStartResponse {
    turn: TurnRef,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnRef {
    id: String,
    /// Epoch seconds; the second signal that tells a genuinely new turn from a
    /// fold into one that already existed (spec #922). Absent means unknown,
    /// which is treated as new when the id also differs.
    #[serde(default)]
    started_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelListResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelEntry {
    id: String,
    /// The model slug the entry runs as. The TUI's image gate matches this
    /// against the active model, while cola's picker uses [`Self::id`], so the
    /// capability lookup accepts either.
    #[serde(default)]
    model: String,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    supported_reasoning_efforts: Vec<EffortOption>,
    /// `None` when the field is absent: the schema's own default is
    /// `["text", "image"]`, so a missing list is not a text-only declaration.
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EffortOption {
    reasoning_effort: String,
}

#[derive(Debug, Deserialize)]
struct SkillsListResponse {
    #[serde(default)]
    data: Vec<SkillsEntry>,
}

#[derive(Debug, Deserialize)]
struct SkillsEntry {
    #[serde(default)]
    skills: Vec<SkillMetadata>,
    #[serde(default)]
    errors: Vec<SkillError>,
}

#[derive(Debug, Deserialize)]
struct SkillMetadata {
    name: String,
    #[serde(default)]
    description: String,
    path: String,
}

#[derive(Debug, Deserialize)]
struct SkillError {
    #[serde(default)]
    path: String,
    #[serde(default)]
    message: String,
}

/// Decode one method's result into its typed shape; a changed payload is a
/// named protocol failure, never a silently empty answer.
fn decode<T: serde::de::DeserializeOwned>(method: &str, value: Value) -> CodexResult<T> {
    serde_json::from_value(value).map_err(|error| CodexError::Protocol {
        method: method.to_string(),
        detail: error.to_string(),
    })
}

/// Whether the server **definitely refused** a request: it answered with a
/// JSON-RPC error, so the work did not start. Every other failure — a closed
/// connection, a timeout, an undecodable result — is ambiguous (the request may
/// have been accepted and only its answer lost), and an authorship marker for
/// an ambiguous submission must stay reconcilable (ADR-0092).
fn definitely_refused(error: &CodexError) -> bool {
    matches!(error, CodexError::Rpc { .. })
}

pub(crate) fn client_error(error: CodexError) -> BridgeError {
    BridgeError::Client {
        client: "codex",
        detail: error.to_string(),
    }
}

/// The evidence a child thread's own persisted turns carry (spec #1057's P4,
/// ADR-0080): its newest turn is the terminal item. A turn still `inProgress`
/// (or one with no completion clock) is no evidence — the run stays exactly as
/// the read marked it, never guessed dead.
fn thread_evidence(turns: &[Value]) -> ChildEvidence {
    let Some(turn) = turns.last() else {
        return ChildEvidence::Unfinished;
    };
    if turn.get("status").and_then(Value::as_str) == Some("inProgress") {
        return ChildEvidence::Unfinished;
    }
    let Some(completed_at) = turn.get("completedAt").and_then(Value::as_i64) else {
        return ChildEvidence::Unfinished;
    };
    // Codex's persisted `turn` wire times are epoch SECONDS (`startedAt` /
    // `completedAt`; `ThreadProjection::seed_turn` converts them the same way),
    // while the neutral run and item clocks are epoch milliseconds. Convert
    // both at this boundary; the stale guard compares the turn's OWN start to
    // the run's start, so rounding the completion cannot make a previous turn
    // look new.
    ChildEvidence::Terminal {
        completed_at: completed_at.saturating_mul(1000),
        started_at: turn
            .get("startedAt")
            .and_then(Value::as_i64)
            .map(|seconds| seconds.saturating_mul(1000)),
    }
}

#[async_trait]
impl ServerLifecycle for CodexClient {
    /// One attached connection is already attached: there is no discovery to
    /// run here. The active client's lifecycle is [`CodexLifecycle`].
    async fn ensure_attached(&self, _request: EnsureAttached<'_>) -> Result<AttachOutcome> {
        Ok(AttachOutcome::Attached)
    }

    /// Hand the daemon back every thread this connection still subscribes to
    /// (issue #918). See [`CodexClient::release_all`].
    async fn detach(&self, budget: Duration) {
        self.release_all(budget).await;
    }
}

/// The earlier of the read's overall deadline and this page's own bound: a page
/// never outlives the callback slice, and a long slice still caps one request
/// ([`CATALOG_REQUEST_TIMEOUT`]).
fn page_request_deadline(
    deadline: tokio::time::Instant,
    now: tokio::time::Instant,
    request_timeout: Duration,
) -> tokio::time::Instant {
    deadline.min(now + request_timeout)
}

/// Project the flat catalog entries onto the picker's one provider group,
/// keeping the visible ones. An all-hidden catalog is the picker's "no models"
/// answer, unchanged.
fn models_from_entries(entries: Vec<ModelEntry>) -> Vec<ProviderModels> {
    let models: Vec<ModelOption> = entries
        .into_iter()
        .filter(|entry| !entry.hidden)
        .map(|entry| ModelOption {
            id: entry.id,
            // The server's own reasoning-effort set rides the model entry
            // (ADR-0020: each model declares its own scale).
            variants: entry
                .supported_reasoning_efforts
                .into_iter()
                .map(|effort| effort.reasoning_effort)
                .collect(),
            ..ModelOption::default()
        })
        .collect();
    if models.is_empty() {
        return Vec::new();
    }
    vec![ProviderModels {
        provider: MODEL_PROVIDER.to_string(),
        models,
    }]
}

impl CodexClient {
    /// Learn the thread's directory before a skill prompt when this client has
    /// not seen it yet. A failed read leaves the directory unknown, and a skill
    /// is then refused rather than taken from another project.
    async fn ensure_skill_cwd(&self, session_id: &str) -> Result<()> {
        if self.projections.cwd(session_id).is_some() {
            return Ok(());
        }
        let observed_stamp = self.projections.next_model_stamp();
        match tokio::time::timeout(SKILL_CWD_READ_TIMEOUT, self.threads().read(session_id, false)).await {
            Ok(Ok(thread)) => {
                self.projections.remember_thread_metadata(&thread, observed_stamp);
                Ok(())
            }
            Ok(Err(error)) => Err(BridgeError::Client {
                client: "codex",
                detail: format!("could not read the thread's directory before a skill prompt: {error}"),
            }),
            Err(_) => Err(BridgeError::Client {
                client: "codex",
                detail: format!(
                    "the codex thread metadata read did not answer within \
                     {SKILL_CWD_READ_TIMEOUT:?}; refusing to submit a skill prompt \
                     without the session's directory"
                ),
            }),
        }
    }

    /// The accepted submission's next-turn selection: consume it when the
    /// response named a genuinely new turn, and record what that turn applied.
    /// A fold leaves the selection for the next new turn.
    fn consume_sent_selection(
        &self,
        session_id: &str,
        sent: Option<&PendingSelection>,
        accepted_new_turn: bool,
    ) {
        let Some(sent) = sent.filter(|_| accepted_new_turn) else {
            return;
        };
        // Compare-and-set on the **generation actually sent**: even an
        // identical `/model` re-picked while this request was in flight is
        // a newer pending and survives for the next new turn.
        self.projections.consume_pending_if(session_id, sent);
        // Record what this accepted turn actually sent for the bridge's
        // mirror commit. A model-only pick leaves the effort unchanged.
        if sent.effort.is_some() || sent.clear_effort {
            self.projections
                .pending
                .record_applied_effort(session_id, sent.effort.clone());
        }
        // The override is "for this turn and subsequent turns", so the
        // thread now runs it (issue #904). Record it before the read so
        // a read that omits the model does not erase what was sent; a
        // read that reports a different pair then wins (and is only
        // reported, never undone — spec #922).
        if let Some(model) = sent.model.clone() {
            let sent = self.projections.next_model_stamp();
            self.projections.record_sent_model(session_id, model, sent);
        }
    }

    /// `model/list` paged to exhaustion, or until `deadline` (a card
    /// callback's slice) leaves no time for the next page.
    ///
    /// A deadline hit keeps the pages already read: a partial catalog is a
    /// usable degraded surface (the rest of the card still renders), whereas
    /// waiting on a stalled server would miss the callback ack. **`None` is
    /// still finite**: a command's page or a validation read gets
    /// [`CATALOG_READ_TIMEOUT`] in total, and each request is additionally
    /// bounded by [`CATALOG_REQUEST_TIMEOUT`], so a permanently silent server
    /// cannot hold a model pick forever. `MAX_MODEL_PAGES` caps the loop.
    pub(crate) async fn list_models_within(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Vec<ProviderModels> {
        let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + CATALOG_READ_TIMEOUT);
        self.list_models_page_loop(deadline, tokio::time::Instant::now)
            .await
    }

    /// [`Self::list_models_within`]'s page loop, with its wall clock injected.
    ///
    /// The deadline check and the per-request bound are both computed from
    /// `now`, so a test can place the deadline and step past it between pages
    /// instead of racing a real span (issue #958).
    async fn list_models_page_loop(
        &self,
        deadline: tokio::time::Instant,
        now: impl Fn() -> tokio::time::Instant,
    ) -> Vec<ProviderModels> {
        models_from_entries(self.list_model_entries(deadline, now).await)
    }

    /// The `model/list` pages themselves, shared by the picker's projection and
    /// the image-capability lookup. Stops at `deadline`, a repeated cursor, or
    /// [`MAX_MODEL_PAGES`]; the entries read so far are the answer.
    async fn list_model_entries(
        &self,
        deadline: tokio::time::Instant,
        now: impl Fn() -> tokio::time::Instant,
    ) -> Vec<ModelEntry> {
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut entries = Vec::new();
        for page in 0..MAX_MODEL_PAGES {
            let at = now();
            if at >= deadline {
                tracing::warn!("codex model/list reached its read deadline; showing the catalog read so far");
                break;
            }
            let mut params = json!({});
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = json!(cursor);
            }
            let request = self.connection().request("model/list", params);
            // A callback's slice may be shorter than one request's own bound;
            // the earlier of the two wins.
            let request_deadline = page_request_deadline(deadline, at, CATALOG_REQUEST_TIMEOUT);
            let result = match tokio::time::timeout_at(request_deadline, request).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!(
                        "codex model/list did not answer before its read deadline; \
                         showing the catalog read so far"
                    );
                    break;
                }
            };
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!("codex model/list failed; the picker degrades: {error}");
                    break;
                }
            };
            let response: ModelListResponse = match decode("model/list", result) {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!("codex model/list did not decode: {error}");
                    break;
                }
            };
            entries.extend(response.data);
            match response.next_cursor {
                None => break,
                Some(next) => {
                    if !seen.insert(next.clone()) {
                        tracing::warn!(
                            "codex model/list repeated pagination cursor `{next}`; \
                             showing the catalog read so far"
                        );
                        break;
                    }
                    cursor = Some(next);
                }
            }
            if page + 1 == MAX_MODEL_PAGES {
                tracing::warn!("codex model/list did not finish in {MAX_MODEL_PAGES} pages");
            }
        }
        entries
    }

    /// [`Backend::model_surface`] with its catalog clock injected, so a test
    /// can drive the catalog deadline instead of racing it (issue #958).
    ///
    /// A card-callback read's slice becomes one absolute `deadline`, and the
    /// page loop is handed the same clock, so the catalog read's stop is
    /// decided by the injected view of "now". The config read keeps its own
    /// real-time bound.
    async fn model_surface_at(
        &self,
        query: ModelSurfaceQuery<'_>,
        now: impl Fn() -> tokio::time::Instant,
    ) -> ModelSurface {
        // `/think`'s variant lookup is the one caller that asks for the bare
        // catalog (`catalog_only`): it runs on a card callback's short ack
        // budget and needs only the advertised variants. Every card page — the
        // root page, a Pending Session's page included — keeps the full
        // config/provider shape.
        let fast = query.catalog_only;
        // A callback-originated read carries its budget; a command's page does
        // not. `catalog_only` never reaches the config/probe path.
        let callback = query.ack_budget.is_some();
        // One slice, used by both concurrent reads. The catalog's own page loop
        // is bounded by this deadline too, so a paginated-but-alive server
        // cannot spend the whole budget.
        let catalog_deadline =
            super::model_surface::callback_read_slice(query.ack_budget).map(|slice| now() + slice);
        // With a deadline the catalog is read through the page loop's bounded
        // form; without one it stays the trait's read (the declared catalog
        // source). Both produce the same `ProviderModels`.
        let catalog = async {
            match catalog_deadline {
                Some(deadline) => self.list_models_page_loop(deadline, &now).await,
                None => Backend::list_models(self).await,
            }
        };
        let (catalog, config) = if fast {
            (catalog.await, super::model_surface::CodexModelConfig::default())
        } else {
            let (catalog, config) = tokio::join!(
                catalog,
                super::model_surface::read_config(
                    self.connection(),
                    query.directory,
                    super::model_surface::config_read_timeout(query.ack_budget),
                )
            );
            let config = config.unwrap_or_else(|error| {
                tracing::debug!(
                    "codex config/read failed; the model surface shows the catalog only: {error}"
                );
                super::model_surface::CodexModelConfig {
                    read_failed: true,
                    ..Default::default()
                }
            });
            // A successful read is the pick path's cached channel fact: a text
            // `/model <provider>/<model>` can then reject a wrong prefix without
            // a request (spec #930). An unknown read leaves the last fact alone.
            if !config.read_failed {
                self.configured_provider_fact
                    .record(query.directory, config.configured_provider());
            }
            (catalog, config)
        };
        let probes = if fast {
            Default::default()
        } else if callback {
            // A callback must not start a probe: 2 s of network on top of the
            // config read would miss the ack budget. The previous root open
            // already warmed this cache; a cold click simply omits the groups.
            self.model_probes.cached(&config.providers)
        } else {
            self.model_probes.probe_all(&config.providers).await
        };
        // The thread's own pair is the current line (issue #908): a recorded
        // but unapplied pair is shown separately, so the footer (the thread
        // fact) and this line stay same-source. A neutral provider fact names
        // no channel, so it keeps the caller's resolved line.
        let thread_model = self
            .thread_model_fact(query.session_id, query.ack_budget.is_none())
            .await;
        let thread_provider = thread_model.as_ref().map(|model| model.provider_id.clone());
        let mut effective_query = query.clone();
        if let Some(model) = &thread_model
            && model.provider_id != MODEL_PROVIDER
        {
            let reference = crate::backend::parsing::join_model(&model.provider_id, &model.model_id);
            // The thread read carries no `/think` level; the resolved selection
            // does (`provider/model@variant`). Compose the label from the thread's
            // pair plus that level when it names this **model** — the resolved ref
            // may sit on the neutral bucket (`codex/<id>`) while the thread runs a
            // real provider — and fall back to the fact's own variant (issue
            // #908).
            let resolved_variant = query.current.as_ref().and_then(|current| {
                let (base, variant) = current.label.split_once('@')?;
                let same_model = crate::backend::parsing::parse_model(base)
                    .is_some_and(|resolved| resolved.id == model.model_id);
                same_model.then(|| variant.to_string())
            });
            let label = match resolved_variant.or_else(|| model.variant.clone()) {
                Some(variant) => format!("{reference}@{variant}"),
                None => reference.clone(),
            };
            effective_query.current = Some(crate::backend::types::ModelSelection { label, reference });
        }
        let mut surface = super::model_surface::build_surface(
            &catalog,
            &config,
            &probes,
            thread_provider.as_deref(),
            &effective_query,
        );
        // The recorded pair is unapplied even when it spells the current pair:
        // a one-shot pick equal to what the thread runs still rides the next
        // new turn, so it must be visible (spec #922). It rides the one model
        // page (#931).
        if let Some(pending) = query.pending
            && let Some(scope) = surface.scopes.first_mut()
        {
            let line = format!("待应用：`{pending}`（下一条新消息生效）");
            scope.note = Some(match scope.note.take() {
                Some(note) => format!("{note}　{line}"),
                None => line,
            });
        }
        surface
    }
}

/// The one Codex capability declaration (ADR-0106, spec #1057 P5). The pinned
/// app-server schema is the source, not the connection: every Codex attachment
/// this adapter can make answers the same struct. `CodexClient` and
/// `CodexLifecycle` both read it here, so the two cannot disagree.
#[async_trait]
impl Backend for CodexClient {
    fn client_kind(&self) -> crate::config::ClientKind {
        crate::config::ClientKind::Codex
    }

    fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput {
        super::detach::neutral_session_input(directory)
    }

    async fn create_session(&self, input: &CreateSessionInput) -> Result<Session> {
        if input.id.is_some() {
            // Codex assigns the thread id itself; a caller-supplied one cannot
            // be honoured without inventing an identity the server did not
            // issue.
            return Err(BridgeError::Client {
                client: "codex",
                detail: "thread/start assigns the thread id; a caller-supplied session id is not \
                         supported by this adapter"
                    .to_string(),
            });
        }
        let cwd = input
            .location
            .as_ref()
            .map(|location| location.directory.as_str())
            .filter(|directory| !directory.is_empty());
        let observed_stamp = self.projections.next_model_stamp();
        let settings_boundary = self.threads().inbound_seq();
        // Creation carries the model only (spec #930): Codex's daemon runs one
        // provider per process, and `modelProvider` is no longer a creation
        // field cola sends. There is no config pre-flight: there is no
        // provider choice left to validate.
        let thread_model = super::threads::ThreadModel {
            model: input.model.as_ref().map(|model| model.id.as_str()),
        };
        let started = self
            .threads()
            .start_with_origin(cwd, thread_model, input.origin)
            .await
            .map_err(client_error)?;
        let thread = &started.thread;
        self.projections.remember_thread_metadata(thread, observed_stamp);
        self.projections
            .remember_thread_settings(&thread.id, started.settings, settings_boundary);
        Ok(Session {
            id: thread.id.clone(),
            project_id: None,
            agent: None,
            title: (!thread.title().is_empty()).then(|| thread.title().to_string()),
            location: Some(json!({ "directory": thread.cwd })),
            cost: None,
            time: Some(crate::backend::types::SessionTime {
                created: thread.created_at,
                updated: thread.updated_at,
                archived: None,
            }),
        })
    }

    async fn list_sessions(
        &self,
        query: crate::backend::types::SessionListQuery,
    ) -> Result<crate::backend::types::SessionList> {
        let sessions = self.threads().list_all_any().await.map_err(client_error)?;
        Ok(query.apply_locally(crate::backend::types::SessionList::new(sessions, false)))
    }

    async fn readiness_probe(&self) -> Result<()> {
        Ok(()) // the app-server connection is already initialized at attach
    }

    async fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.threads()
            .rename(session_id, title)
            .await
            .map_err(client_error)
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        // Stop mirroring before the thread disappears, so the subscriber task is
        // not left folding a stream whose thread is gone. A failed release is
        // not the delete's failure: the server is the authority on the delete.
        if let Err(error) = self.release_thread(session_id).await {
            tracing::debug!(
                thread = %session_id,
                "could not release the codex thread subscription before deleting the thread: {error}"
            );
        }
        self.connection()
            .request("thread/delete", json!({ "threadId": session_id }))
            .await
            .map_err(client_error)?;
        self.projections.evict(session_id, false);
        // The thread is gone; its authorship turns cannot be asked about again,
        // and a recreated id must not inherit them.
        self.authored.forget(session_id);
        Ok(())
    }

    async fn release_session(&self, session_id: &str) -> Result<()> {
        self.release_thread(session_id).await.map_err(client_error)
    }

    async fn release_idle_session(&self, session_id: &str) -> Result<bool> {
        self.detach_if_idle(session_id).await.map_err(client_error)
    }

    fn client_name(&self) -> &'static str {
        "Codex"
    }

    fn start_hint(&self) -> &'static str {
        "请启动 Codex daemon（`codex app-server daemon start`，并确认 `CODEX_HOME` 指向正确的 home），\
         或把配置改为 `start_server = \"auto\"`。"
    }

    fn owns_next_turn_pending(&self) -> bool {
        true
    }

    fn tracks_thread_provider(&self) -> bool {
        true
    }

    /// `codex` is **reserved** for cola's neutral catalog namespace: the ref
    /// `codex/<id>` is the flat `model/list` catalog's value, so it must never
    /// address a configured channel. A `[model_providers.codex]` therefore
    /// cannot be selected as a pair (the card says so); the classification
    /// stays lexical, with no config read on the pick path (ADR-0092).
    fn is_neutral_provider(&self, provider: &str) -> bool {
        provider == MODEL_PROVIDER
    }

    /// The provider the last successful `config/read` named for the session's
    /// own directory, cached by the `/model` surface this client rendered.
    /// Cache-only: a pick must never cost a request (spec #930).
    fn configured_provider(&self, directory: &str) -> Option<String> {
        self.configured_provider_fact.get(directory)
    }

    fn configured_provider_fact(&self, directory: &str) -> crate::backend::types::ProviderFactSnapshot {
        self.configured_provider_fact
            .snapshot(self.configured_provider_fact.get(directory))
    }

    fn provider_fact_generation(&self) -> u64 {
        self.configured_provider_fact.generation()
    }

    fn neutral_provider_id(&self) -> Option<&'static str> {
        Some(MODEL_PROVIDER)
    }

    /// The ordered thread fact, cache-only (issue #910): the neutral `codex`
    /// bucket is not a channel, so it reads as unknown. A cold projection is
    /// unknown — deciding whether a provider comparison is relevant must not
    /// cost a request, and a live thread's provider is creation-only.
    async fn known_thread_provider(&self, session_id: &str) -> Option<String> {
        self.projections
            .model(session_id)
            .map(|model| model.provider_id)
            .filter(|provider| provider != MODEL_PROVIDER)
    }

    async fn known_thread_provider_fact(
        &self,
        session_id: &str,
    ) -> crate::backend::types::ProviderFactSnapshot {
        self.configured_provider_fact.snapshot(
            self.projections
                .model(session_id)
                .map(|model| model.provider_id)
                .filter(|provider| provider != MODEL_PROVIDER),
        )
    }

    /// Record the next new turn's selection (spec #922). Codex has no durable
    /// model switch on its public surface, so `/model` is a one-shot pending
    /// held here; it rides the next genuinely new `turn/start` and is consumed
    /// when that turn is accepted.
    async fn record_pending_model(&self, session_id: &str, model: &str, variant: Option<&str>) -> Result<()> {
        self.projections.record_pending_model(session_id, model, variant);
        Ok(())
    }

    async fn record_pending_variant(&self, session_id: &str, variant: Option<&str>) -> Result<()> {
        self.projections.record_pending_variant(session_id, variant);
        Ok(())
    }

    async fn pending_model(&self, session_id: &str) -> Option<String> {
        self.projections.pending_model(session_id)
    }

    async fn pending_variant(&self, session_id: &str) -> Option<String> {
        self.projections.pending_variant(session_id)
    }

    async fn has_pending_selection(&self, session_id: &str) -> bool {
        self.projections.pending_selection(session_id).is_some()
    }

    async fn take_applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.projections.pending.take_applied_effort(session_id)
    }

    async fn applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.projections.pending.applied_effort(session_id)
    }

    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        _agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<()> {
        let _interaction = self.projections.interactions.begin(session_id);
        // A skill resolves in the session's own directory only, and the prompt
        // axis carries no directory: learn the thread's `cwd` from the server
        // when this client has not seen it yet (a fresh restart can prompt
        // before its first read). A failed read leaves the directory unknown,
        // and a skill is then refused rather than taken from another project.
        if !skills.is_empty() {
            self.ensure_skill_cwd(session_id).await?;
        }
        // The one-shot next-turn selection (spec #922) is read **before** the
        // send and before the params: a `/model` that lands while this submit
        // is in flight belongs to the next turn, and the acceptance check below
        // must compare against the live turn this request saw.
        let pending = self.projections.pending_selection(session_id);
        // The model this submission would run on must be able to read an image
        // before the request leaves (issue #1055); the check mirrors the Codex
        // TUI's own gate and defaults to supported when the model is unknown.
        self.ensure_images_supported(session_id, files, model, pending.as_ref())
            .await?;
        // A detached idle mapping re-attaches here, without config overrides,
        // before the prompt can produce live events (issue #1442).
        self.ensure_subscription(session_id).await.map_err(client_error)?;
        let live_before = self.projections.live_turn(session_id);
        // `turn/start` is the write half of this ticket's read model; a failed
        // submit is its own error, while the Turn's outcome is observed from
        // the transcript and session status (ADR-0011).
        //
        // The params are built BEFORE the pending marker: a pre-send validation
        // failure (an unknown skill) must not leave a marker behind, or a later
        // external live turn on this thread could be classified cola's.
        let params = self.turn_params(
            session_id,
            text,
            files,
            skills,
            model,
            variant,
            message_id,
            pending.as_ref(),
        )?;
        // The turn id is Codex's, so the authorship record is bound from the
        // response. The chosen submission id is recorded durably BEFORE the
        // request: the server may emit the turn's user item before this task
        // processes the response, and an accepted request whose response is
        // lost must still be recognisable — by that id — after a restart.
        if let Err(detail) = self.authored.begin(session_id, message_id) {
            // The marker is a precondition: a prompt the record did not learn
            // about is exactly the turn a restart would report as external.
            return Err(BridgeError::Client {
                client: "codex",
                detail,
            });
        }
        // The send instant and the cancellation guard are taken together, just
        // before the request can leave: a response naming an older turn is a
        // fold (the protocol's `startedAt` is epoch seconds), and a future
        // dropped while the answer is outstanding must drop the selection that
        // was actually sent — never one recorded meanwhile.
        let sent_at = super::detach::unix_now_seconds();
        let mut pending_guard = pending
            .as_ref()
            .map(|sent| PendingGuard::arm(Arc::clone(&self.projections.pending), session_id, sent));
        let result = match self.connection().request("turn/start", params).await {
            Ok(result) => result,
            Err(error) => {
                let refused = definitely_refused(&error);
                if refused {
                    // The server answered a JSON-RPC error, so the turn did not
                    // start: the pending is still owed to the next new turn.
                    if let Some(guard) = pending_guard.take() {
                        guard.defuse();
                    }
                }
                // Otherwise the guard stays armed and drops the sent selection
                // when this error returns: ambiguous transport failures,
                // timeouts and lost responses may have landed, so never retry.
                if refused || message_id.is_none() {
                    // A definite refusal did not start the turn. A submission
                    // with no chosen id cannot be reconciled by a later read
                    // either, so its in-memory marker is always cleared when
                    // the call returns — otherwise it would vouch for a later
                    // external live turn forever.
                    self.authored.abandon(session_id, message_id);
                }
                // An ambiguous failure (a closed connection, no response) keeps
                // a chosen id: the server may have accepted the turn, and the
                // next history read binds it by that id.
                return Err(client_error(error));
            }
        };
        let turn = match decode::<TurnStartResponse>("turn/start", result) {
            Ok(response) => response.turn,
            Err(error) => {
                // The server answered, but the payload did not name the turn:
                // it may have started one, so a chosen id's pending marker
                // stays for the next read. The same ambiguity covers the
                // next-turn selection: the guard drops the sent one on return,
                // and never touches a pending recorded meanwhile.
                if message_id.is_none() {
                    self.authored.abandon(session_id, message_id);
                }
                return Err(client_error(error));
            }
        };
        // A prompt whose response names an already-active turn (the spike's
        // fold) binds that turn: it is the turn cola's message landed in, and
        // the card must settle on it. Never a second turn.
        self.authored.bind(session_id, &turn.id, message_id);
        // Only a *new* turn is the acceptance this waits for. A response naming
        // the live turn observed before the send was folded into it, and so was
        // a turn that existed but this connection had not observed — the
        // protocol's own `startedAt` is the second signal, so a fold into a
        // turn that started before this request must not consume the pending
        // (spec #922 decision 2). A missing `startedAt` is **not proven new**:
        // treat it as a fold, because consuming a pick a folded turn may not
        // apply is the worse failure. The pinned protocol always includes it for
        // a genuinely new turn; one that omits it simply re-sends the pending on
        // the next new turn. A steer and a command never reach this path.
        //
        // Deliberate residual race: `startedAt` is whole epoch seconds, and the
        // stable API exposes no monotonic turn sequence. A TUI turn that starts
        // in the same second as our send, or after `sent_at` but before our
        // delayed `turn/start` is handled, still classifies as new. Biasing
        // equality toward "fold" would make every normal same-second new turn
        // fail to consume and re-send its pick, so equality stays "new"; the
        // uncommon residual can leave a pick consumed early, never replayed.
        let accepted_new_turn = live_before.as_deref() != Some(turn.id.as_str())
            && turn.started_at.map(|started| started >= sent_at).unwrap_or(false);
        self.consume_sent_selection(session_id, pending.as_ref(), accepted_new_turn);
        // Every normal exit has now decided the sent selection's fate: a new
        // turn consumed it, a fold leaves it for the next new turn.
        if let Some(guard) = pending_guard.take() {
            guard.defuse();
        }
        if accepted_new_turn && let Some(sent) = pending.as_ref() {
            self.read_back_pending(session_id, sent).await;
        }
        if pending.is_none()
            && let Some(model) = model
        {
            // The direct-call path (adapter tests and callers that are not the
            // bridge): a pick rides `turn/start` "for this turn and subsequent
            // turns", so the thread now runs this model. The bridge itself
            // never passes one on this client — the pending above is the only
            // next-turn source.
            //
            // The pick's provider is the neutral `codex` bucket when it came from
            // the picker, and a model pick does not change the thread's provider
            // (`model_provider` is configuration, not part of `turn/start`). A
            // provider the thread already named is the honest label to show —
            // the footer must not claim `codex/<model>` for a custom provider.
            let provider_id = self
                .projections
                .model(session_id)
                .map(|held| held.provider_id)
                .unwrap_or_else(|| model.provider_id.clone());
            self.projections.record_sent_model(
                session_id,
                ModelIdentity {
                    provider_id,
                    model_id: model.id.clone(),
                    variant: None,
                },
                self.projections.next_model_stamp(),
            );
        }
        Ok(())
    }

    /// `turn/steer` merges the message into the active turn. Its protocol
    /// precondition is the active turn's id. When this adapter has not observed
    /// one, the outcome depends on the caller's contract (ADR-0109): a caller
    /// that permits a start falls back to `turn/start` (the server folds it into
    /// the active turn or starts a fresh one, never a second competing turn) and
    /// is told [`SteerOutcome::StartedTurn`]; a caller that must merge — the
    /// bridge's Supplement, which owns no renderer for a fresh run — is refused
    /// with [`SteerOutcome::RefusedNoLiveRun`] **before** anything is submitted,
    /// so a message never starts a run nobody renders and the caller may
    /// re-route it (#1086, ADR-0113).
    #[allow(clippy::too_many_arguments)]
    async fn steer(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
        may_start_turn: bool,
    ) -> Result<SteerOutcome> {
        if self.projections.is_detached(session_id)
            && self.projections.observed_status(session_id) == Some(ThreadStatus::Active)
        {
            let _ = self.ensure_subscription(session_id).await;
        }
        let Some(turn_id) = self.projections.live_turn(session_id) else {
            if !may_start_turn {
                return Ok(SteerOutcome::RefusedNoLiveRun);
            }
            return self
                .prompt(session_id, text, files, skills, model, variant, agent, message_id)
                .await
                .map(|()| SteerOutcome::StartedTurn);
        };
        // A steer adds input to a turn that already captured its model, so the
        // image gate reads the thread's own fact (never the per-prompt axis).
        self.ensure_images_supported(session_id, files, None, None)
            .await?;
        let input = self.input_items(session_id, text, files, skills)?;
        let mut params = json!({
            "threadId": session_id,
            "expectedTurnId": turn_id,
            "input": input,
        });
        if let Some(message_id) = message_id {
            params["clientUserMessageId"] = json!(message_id);
        }
        // Record the id before the request, as a **steer**: only the item the
        // server writes for it is cola's. The turn may have been started by the
        // user's TUI, so neither the turn nor its other items are claimed — an
        // id-less item in it must stay external. Recording before the send also
        // keeps an ambiguous (lost) response reconcilable by id.
        self.authored
            .begin_steer(session_id, message_id)
            .map_err(|detail| BridgeError::Client {
                client: "codex",
                detail,
            })?;
        // No `model`/`effort` here: a steer adds input to a turn that already
        // captured its settings.
        let result = match self.connection().request("turn/steer", params).await {
            Ok(result) => result,
            Err(error) => {
                if definitely_refused(&error) || message_id.is_none() {
                    self.authored.abandon(session_id, message_id);
                }
                // An ambiguous failure keeps the marker: the steer may have
                // landed, and the next history read resolves it by its id.
                return Err(client_error(error));
            }
        };
        let _ = result;
        // The server accepted the steer, so the item exists and the id is now a
        // resolved precise match (it stays recorded for later reads, including
        // after a restart, but no longer counts as unresolved).
        if let Some(message_id) = message_id {
            self.authored.resolve_steer(session_id, message_id);
        }
        Ok(SteerOutcome::Merged)
    }

    async fn is_cola_authored(&self, message_id: &str) -> bool {
        let Some((thread, turn)) = self.projections.turn_of_item(message_id) else {
            // Not in the cache: nothing cola can vouch for, unless the record
            // itself is unusable — then everything is cola's (fail closed).
            return !self.authored.is_trusted();
        };
        if self.authored.is_authored(&thread, Some(&turn)) {
            return true;
        }
        // The provenance answer before the turn is bound. An item carrying the
        // chosen submission id is cola's only if that id is still pending — no
        // other client's message can match it. An item with no client id falls
        // back to the in-flight marker, which is only consulted for the
        // thread's live turn (ADR-0092 decision 2).
        match self.projections.submission_of_item(&thread, message_id) {
            Some(submission) => self.authored.is_pending_submission(&thread, &submission),
            None => {
                self.authored.is_pending(&thread)
                    && self.projections.live_turn(&thread).as_deref() == Some(turn.as_str())
            }
        }
    }

    async fn reply_permission(
        &self,
        _session_id: &str,
        request_id: &str,
        reply: &str,
        _directory: Option<&str>,
    ) -> Result<()> {
        // The server request lives on this connection, so the directory is not
        // a routing axis: a Codex approval is answered where it arrived.
        self.approvals
            .reply_permission(self.connection(), request_id, reply)
            .await
    }

    async fn list_permissions(&self, directory: Option<&str>) -> Result<Vec<PermissionRequest>> {
        Ok(self.approvals.permissions(directory))
    }

    async fn list_questions(&self, directory: Option<&str>) -> Result<Vec<QuestionRequest>> {
        Ok(self.approvals.questions(directory))
    }

    async fn reply_question(
        &self,
        _session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        _directory: Option<&str>,
    ) -> Result<()> {
        self.approvals
            .reply_question(self.connection(), request_id, answers)
            .await
    }

    async fn reject_question(
        &self,
        _session_id: &str,
        request_id: &str,
        _directory: Option<&str>,
    ) -> Result<()> {
        self.approvals
            .reject_question(self.connection(), request_id)
            .await
    }

    fn is_addressable_session_id(&self, id: &str) -> bool {
        super::detach::codable_thread_id(id)
    }

    async fn transcript(&self, session_id: &str) -> Result<SessionTranscript> {
        if self.projections.is_detached(session_id) {
            let mut synced = false;
            if self.projections.status_lost(session_id) {
                self.refresh_detached(session_id).await;
                synced = true;
            }
            // An external Desktop turn became active: re-attach best-effort so
            // live events and new requests reach the mirror, backfilling
            // history from `thread/resume`.
            self.reattach_if_active(session_id).await;
            if self.projections.is_detached(session_id) && !synced {
                self.refresh_detached(session_id).await;
                self.reattach_if_active(session_id).await;
            }
        } else {
            self.ensure_subscription(session_id).await.map_err(client_error)?;
        }
        let mut transcript = self.projections.transcript(session_id);
        // The read is where a lost `turn/start` response is reconciled: a
        // pending chosen id binds to the turn whose user item carries it, so
        // the authorship answer is exact even before the next prompt.
        self.reconcile_submissions(session_id, &transcript);
        // The same life's run lifecycle OpenCode applies: a child run the
        // reconcile ended must not reappear from the parent's launch items.
        let capabilities = self.capabilities();
        let surface = crate::backend::runs::LiveRunSurface {
            reports_live_runs: capabilities.reports_live_runs(),
            child_evidence: capabilities.child_evidence,
        };
        // A read has no carrier write to gate the overlay on: the pass's
        // durable facts are already recorded, so its admission is dropped here
        // (ADR-0111 §2).
        let _pass = self.tasks.runs().observe(session_id, &mut transcript, surface);
        Ok(transcript)
    }

    async fn session_diff(
        &self,
        session_id: &str,
        from: Option<&str>,
        _to: Option<&str>,
        _context: Option<u32>,
    ) -> Result<Option<TurnDiff>> {
        Ok(self.projections.diff(session_id, from))
    }

    async fn session_status(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<SessionStatus>> {
        // The cache is not the server's status service: an unseeded projection
        // answering `Idle` would present "never observed" as an authoritative
        // idle run. A `thread/status/changed` broadcast is already the server's
        // own run state for the thread — subscribed or not — so a status it
        // reported is answered without adopting (Session Sync must not resume a
        // thread just to read its state). Otherwise adopt the thread first
        // (which seeds its live turn from the resume history); a never-run
        // thread then genuinely has no live run.
        if self.projections.is_detached(session_id) {
            if self.projections.status_lost(session_id) {
                self.refresh_detached(session_id).await;
            }
            self.reattach_if_active(session_id).await;
            if self.projections.is_detached(session_id) {
                if self.projections.status_lost(session_id) {
                    return Ok(None);
                }
                return Ok(self.projections.status(session_id));
            }
        }
        if self.projections.observed_status(session_id).is_none() && !self.projections.is_seeded(session_id) {
            self.ensure_subscription(session_id).await.map_err(client_error)?;
        }
        if self.projections.is_adopting(session_id) {
            // The bounded first-read wait expired before adoption finished; an
            // empty cache must not answer `Idle` as if it were observed.
            return Ok(None);
        }
        Ok(self.projections.status(session_id))
    }

    /// The thread's own capability servers from `mcpServerStatus/list`
    /// (issue #1440). A read failure is an `Err`; it never becomes an empty
    /// capability list, because "nothing configured" and "could not read" are
    /// different facts.
    async fn session_capabilities(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<SessionCapabilities>> {
        super::capabilities::session_capabilities(self, session_id)
            .await
            .map(Some)
    }

    async fn thread_settings(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        super::thread_settings::read(self, session_id).await
    }

    async fn update_thread_settings(
        &self,
        session_id: &str,
        patch: &ThreadSettingsPatch,
        _directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        super::thread_settings::update(self, session_id, patch).await
    }

    fn tasks(&self) -> &TasksHandle {
        &self.tasks
    }

    fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        self.tasks.runs()
    }

    /// Codex's explicit capability declaration (ADR-0106, spec #1057 P5).
    /// Every axis names the pinned app-server fact:
    ///
    /// - `background_runs = false`: Codex publishes no shell records, child
    ///   session registry or runtime verdict endpoint (`task_runtime` defaults
    ///   empty); its items are turn-scoped tool calls.
    /// - `child_agents = ActivityReports`: `collabAgentToolCall` launches a
    ///   child thread and `subAgentActivity` reports its lifecycle — there is no
    ///   child transcript of Codex's own to render as a session.
    /// - `child_evidence = true`: `thread/read` (or the thread list) carries the
    ///   child thread's terminal item, so a child that ends with no Wake still
    ///   retires. This is why `reports_live_runs` is true.
    /// - `plan = TurnPlan`: `turn/plan/updated` replaces the card-tail list.
    /// - `compaction = true`: `thread/compact/start` plus its compaction item.
    /// - `usage = PerTurn`: a turn-scoped `tokenUsage` notification.
    /// - `questions = Session`: `item/tool/requestUserInput` and a form-mode
    ///   `mcpServer/elicitation/request` are thread-scoped; Codex has no
    ///   Location Form.
    /// - `modes = false`: the app-server publishes no agent list
    ///   (`list_agents` is empty) and no agent-selection surface.
    /// - `diffs = true`: `turn/diff/updated` reaches the neutral transcript.
    /// - `mcp = false`: `mcpServerStatus/list` exists, but the full `/mcp`
    ///   pair (statuses **and** a Location Form) does not (ADR-0103).
    fn capabilities(&self) -> crate::backend::AgentCapabilities {
        codex_capabilities()
    }

    fn pending_request_recovery(&self) -> crate::backend::PendingRequestRecovery {
        crate::backend::PendingRequestRecovery::Reattach
    }
    async fn recover_pending_requests(&self, session_id: &str, _directory: Option<&str>) -> Result<()> {
        self.ensure_subscription(session_id).await.map_err(client_error)
    }

    /// A child thread's own terminal item (spec #1057's P4, ADR-0080): a child
    /// agent that ends with no Wake still has to retire its run and settle the
    /// yielded Turn, and the child thread's last persisted turn is the
    /// evidence. `thread/read` carries the turns; the newest one is the
    /// verdict.
    ///
    /// "No rollout found" alone is not absence: a freshly spawned child is a
    /// thread in its first turn. But a DELETED child can answer the same way,
    /// so the verdict needs the server's thread list either way: absent →
    /// `Gone`, listed + no-rollout → `Unfinished` (a healthy first-turn
    /// child), listed + some other read failure → the read stays failed. A
    /// failed probe is never an absence.
    async fn child_evidence(&self, child_id: &str) -> Result<ChildEvidence> {
        match self.threads().read(child_id, false).await {
            Ok(_) => {}
            Err(error) => {
                let no_history = super::detach::thread_has_no_history(&error, child_id);
                return match self.threads().child_exists(child_id).await {
                    Ok(false) => Ok(ChildEvidence::Gone),
                    Ok(true) if no_history => Ok(ChildEvidence::Unfinished),
                    Ok(true) | Err(_) => Err(client_error(error)),
                };
            }
        }
        // `thread/read` carries only a bounded page of turns, so the newest
        // persisted turn (the evidence) can lie outside it. Page the full list
        // through `thread/turns/list`; `all_turns` returns oldest-first, so the
        // last element is the newest.
        let turns = self.threads().all_turns(child_id).await.map_err(client_error)?;
        Ok(thread_evidence(&turns))
    }

    async fn model_context_window(&self, _provider: &str, _model: &str) -> Result<Option<i64>> {
        // The Codex usage notification states the window for the running
        // model; a read with no attached turn has no figure to report.
        Ok(self.projections.any_context_window())
    }

    fn configured_default_model(&self) -> Option<ModelInfo> {
        // The Codex model picker is a later ticket; no config model exists to
        // report, and a guess would be worse than the server default.
        None
    }

    async fn list_agents(&self) -> Vec<AgentInfo> {
        Vec::new()
    }

    async fn list_skills(&self, directory: Option<&str>) -> Vec<SkillInfo> {
        // A project's skills live under its own cwd, so the read is scoped to
        // the directory the session runs in; `None` keeps the server default.
        let mut params = json!({});
        if let Some(directory) = directory.filter(|directory| !directory.is_empty()) {
            params["cwds"] = json!([directory]);
        }
        let result = match self.connection().request("skills/list", params).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!("codex skills/list failed; the picker degrades to no skills: {error}");
                return Vec::new();
            }
        };
        let response: SkillsListResponse = match decode("skills/list", result) {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!("codex skills/list did not decode: {error}");
                return Vec::new();
            }
        };
        let mut skills = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut catalog = Vec::new();
        for entry in response.data {
            for error in entry.errors {
                tracing::warn!(
                    path = %error.path,
                    "codex reported a skill it could not load: {}",
                    error.message
                );
            }
            for skill in entry.skills {
                catalog.push((skill.name.clone(), skill.path.clone()));
                if !seen.insert(skill.name.clone()) {
                    continue;
                }
                // Codex has no separate skill id: the name is what a prompt's
                // `skill` input names, so it IS the neutral id (V1's rule).
                skills.push(SkillInfo {
                    id: skill.name.clone(),
                    name: skill.name,
                    description: (!skill.description.trim().is_empty()).then_some(skill.description),
                    // The list route carries no body, so the neutral view has
                    // none to expose.
                    content: None,
                });
            }
        }
        self.skills.replace_scope(directory, catalog);
        skills
    }

    async fn list_models(&self) -> Vec<ProviderModels> {
        self.list_models_within(None).await
    }

    /// The `/model` surface: one 「模型」 scope (#931) holding the built-in
    /// catalog (global, its own group), the top-level `model` as the config
    /// default, and the **current channel's** probed models. Every callback
    /// value is `<channel>/<model>` — the thread provider on a live thread, the
    /// `config/read` provider on a Pending Session or a cold projection, and the
    /// neutral `codex` bucket only when the channel is unknown. A provider is a
    /// config fact, so there is no provider page, drill or pair row.
    /// `[profiles.*]` is not read (spec #922); `turn/start` never carries a
    /// provider.
    ///
    /// # Read budgets
    ///
    /// A root `/model` page is a text command, so `query.ack_budget` is `None`:
    /// it keeps full fidelity, with a
    /// [`super::model_surface::CONFIG_READ_TIMEOUT`] (2 s) config read and a
    /// catalog read bounded by [`CATALOG_READ_TIMEOUT`] in total (2 s per
    /// request), with fresh probes.
    ///
    /// A **card-callback** read arrives with `ack_budget = Some(budget)`. It
    /// cannot chain those two waits, so **both** its config read and its catalog
    /// read get `budget - 1.4 s` (600 ms out of a 2 s budget) — they run
    /// concurrently, so the surface returns by about that slice — probes are
    /// served **cache-only** (zero network), and the rest of the budget is left
    /// for the card build and the ack response. A stalled `model/list` yields
    /// the pages read so far (or an empty catalog) plus the normal note and
    /// hand-write hint, never a hung card. A cold callback read therefore shows
    /// the providers without their probed models; the next root open fills them.
    async fn model_surface(&self, query: ModelSurfaceQuery<'_>) -> ModelSurface {
        self.model_surface_at(query, tokio::time::Instant::now).await
    }

    async fn session_info(&self, session_id: &str, _directory: Option<&str>) -> Result<SessionInfo> {
        let observed_stamp = self.projections.next_model_stamp();
        let thread = self
            .threads()
            .read(session_id, false)
            .await
            .map_err(client_error)?;
        // The read is the freshest model fact cola has (a peer client may have
        // switched it), so the footer's projection learns it too — the same
        // read serves both surfaces (issue #904). Its stamp was taken before the
        // request, so a pick accepted while it was in flight still wins; the
        // answer therefore comes from the ordered store, never from this
        // response alone (the picker must not show a name the picker's own pick
        // superseded).
        self.projections.remember_thread_metadata(&thread, observed_stamp);
        // Keyed by the id the response names, the same id the metadata was
        // remembered under: a response that named another thread must not report
        // this session's cached model for it.
        let model = self.projections.model(&thread.id).map(|model| SessionModel {
            provider_id: model.provider_id,
            id: model.model_id,
            variant: None,
        });
        let title = (!thread.title().is_empty()).then(|| thread.title().to_string());
        Ok(SessionInfo {
            id: thread.id,
            parent_id: thread.parent_thread_id,
            directory: crate::paths::plain_display(&thread.cwd),
            title,
            agent: None,
            model,
            time: Some(crate::backend::types::SessionTime {
                created: thread.created_at,
                updated: thread.updated_at,
                archived: None,
            }),
        })
    }

    async fn interrupt(&self, session_id: &str) -> Result<()> {
        let Some(turn_id) = self.live_turn_for_stop(session_id).await? else {
            // No turn has been observed even after adopting the thread:
            // nothing to interrupt. `/stop` on an idle session is a no-op,
            // exactly as the bridge expects.
            return Ok(());
        };
        if self.projections.is_detached(session_id) {
            let _ = self.ensure_subscription(session_id).await;
        }
        self.connection()
            .request(
                "turn/interrupt",
                json!({ "threadId": session_id, "turnId": turn_id }),
            )
            .await
            .map_err(client_error)?;
        Ok(())
    }

    async fn compact(&self, session_id: &str) -> Result<()> {
        let _interaction = self.projections.interactions.begin(session_id);
        self.ensure_subscription(session_id).await.map_err(client_error)?;
        // Mark the request before it goes out: the compaction's item can reach
        // the subscription before this task processes the response.
        self.projections.mark_manual_compaction(session_id);
        if let Err(error) = self
            .connection()
            .request("thread/compact/start", json!({ "threadId": session_id }))
            .await
        {
            // Only a definite refusal proves no compaction started, so only it
            // clears the marker: an ambiguous failure (a lost response after
            // acceptance) must still title the item 手动. An item that never
            // arrives leaves the marker for the thread's next compaction; the
            // next `/compact` overwrites it, so it cannot linger across a
            // request that failed at the transport.
            if definitely_refused(&error) {
                self.projections.clear_manual_compaction(session_id);
            }
            return Err(client_error(error));
        }
        Ok(())
    }

    fn base_url(&self) -> String {
        self.endpoint().display_url()
    }

    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn crate::backend::DirectoryBackend> {
        Arc::new(BackendDirectory::new(self, directory.to_string()))
    }
}

/// The active client the composition root installs in `SharedCore.client`:
/// the lifecycle owns discovery/attach, and the `Backend` surface delegates to
/// the client the last attach pass installed.
#[async_trait]
impl Backend for CodexLifecycle {
    fn client_name(&self) -> &'static str {
        "Codex"
    }

    fn client_kind(&self) -> crate::config::ClientKind {
        crate::config::ClientKind::Codex
    }

    fn start_hint(&self) -> &'static str {
        "请启动 Codex daemon（`codex app-server daemon start`，并确认 `CODEX_HOME` 指向正确的 home），\
         或把配置改为 `start_server = \"auto\"`。"
    }

    // Both capabilities are properties of the *client kind*, so the wrapper can
    // answer them without a connection (issue #910 follow-up).
    fn owns_next_turn_pending(&self) -> bool {
        true
    }

    fn tracks_thread_provider(&self) -> bool {
        true
    }

    fn is_neutral_provider(&self, provider: &str) -> bool {
        provider == MODEL_PROVIDER
    }

    /// The cached config provider is shared with the attached connection and
    /// keyed by its `config/read` directory. The attach pass swaps it out on a
    /// replacement; an old client's late read only reaches its orphaned Arc,
    /// so a prior daemon process never validates a pick.
    fn configured_provider(&self, directory: &str) -> Option<String> {
        self.configured_provider_fact
            .read()
            .expect("codex configured provider fact cache")
            .get(directory)
    }

    fn configured_provider_fact(&self, directory: &str) -> crate::backend::types::ProviderFactSnapshot {
        let fact = self
            .configured_provider_fact
            .read()
            .expect("codex configured provider fact cache")
            .clone();
        fact.snapshot(fact.get(directory))
    }

    fn provider_fact_generation(&self) -> u64 {
        self.configured_provider_fact
            .read()
            .expect("codex configured provider fact cache")
            .generation()
    }

    fn neutral_provider_id(&self) -> Option<&'static str> {
        Some(MODEL_PROVIDER)
    }

    /// The pending next-turn selection lives on the attached client (it must
    /// travel with the connection's projections), so the wrapper delegates. A
    /// missing attachment is a named error: `/model` and `/think` must not
    /// report a recorded pick the adapter never received.
    async fn record_pending_model(&self, session_id: &str, model: &str, variant: Option<&str>) -> Result<()> {
        Backend::record_pending_model(&self.current().await?, session_id, model, variant).await
    }

    async fn record_pending_model_for_generation(
        &self,
        session_id: &str,
        model: &str,
        variant: Option<&str>,
        provider_fact: Option<crate::backend::types::ProviderFactSnapshot>,
    ) -> Result<()> {
        self.record_pending_model_if_current_generation(session_id, model, variant, provider_fact)
            .await
    }

    async fn record_pending_variant(&self, session_id: &str, variant: Option<&str>) -> Result<()> {
        Backend::record_pending_variant(&self.current().await?, session_id, variant).await
    }

    async fn pending_model(&self, session_id: &str) -> Option<String> {
        // A model pending is answered from the lifecycle-owned store directly:
        // an attachment replacement briefly leaves no client, but the pending is
        // still real and must not look empty to the bridge.
        if let Some(reference) = self.pending.pending_model_ref(session_id) {
            return Some(reference);
        }
        // An effort-only pending needs the attached client's thread-model fact
        // to compose `provider/model@effort`; without a thread fact there is no
        // current line to display either. A reset-only marker has no display.
        if self
            .pending
            .pending_selection(session_id)
            .is_some_and(|selection| selection.effort.is_some())
        {
            return match self.attached_client().await {
                Some(client) => Backend::pending_model(&client, session_id).await,
                None => None,
            };
        }
        None
    }

    async fn pending_variant(&self, session_id: &str) -> Option<String> {
        self.pending.pending_variant(session_id)
    }

    async fn has_pending_selection(&self, session_id: &str) -> bool {
        self.pending.has_pending(session_id)
    }

    async fn take_applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.pending.take_applied_effort(session_id)
    }

    async fn applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.pending.applied_effort(session_id)
    }

    async fn known_thread_provider(&self, session_id: &str) -> Option<String> {
        match self.attached_client().await {
            Some(client) => Backend::known_thread_provider(&client, session_id).await,
            None => None,
        }
    }

    async fn known_thread_provider_fact(
        &self,
        session_id: &str,
    ) -> crate::backend::types::ProviderFactSnapshot {
        self.thread_provider_fact_snapshot(session_id).await
    }

    fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput {
        super::detach::neutral_session_input(directory)
    }

    async fn create_session(&self, input: &CreateSessionInput) -> Result<Session> {
        Backend::create_session(&self.current().await?, input).await
    }

    async fn list_sessions(
        &self,
        query: crate::backend::types::SessionListQuery,
    ) -> Result<crate::backend::types::SessionList> {
        Backend::list_sessions(&self.current().await?, query).await
    }

    async fn readiness_probe(&self) -> Result<()> {
        Backend::readiness_probe(&self.current().await?).await
    }

    async fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        Backend::update_session_title(&self.current().await?, session_id, title).await
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        Backend::delete_session(&self.current().await?, session_id).await
    }

    async fn release_session(&self, session_id: &str) -> Result<()> {
        Backend::release_session(&self.current().await?, session_id).await
    }

    async fn release_idle_session(&self, session_id: &str) -> Result<bool> {
        match self.attached_client().await {
            Some(client) => Backend::release_idle_session(&client, session_id).await,
            None => Ok(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<()> {
        Backend::prompt(
            &self.current().await?,
            session_id,
            text,
            files,
            skills,
            model,
            variant,
            agent,
            message_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn steer(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
        may_start_turn: bool,
    ) -> Result<SteerOutcome> {
        Backend::steer(
            &self.current().await?,
            session_id,
            text,
            files,
            skills,
            model,
            variant,
            agent,
            message_id,
            may_start_turn,
        )
        .await
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        Backend::reply_permission(&self.current().await?, session_id, request_id, reply, directory).await
    }

    async fn list_permissions(&self, directory: Option<&str>) -> Result<Vec<PermissionRequest>> {
        Backend::list_permissions(&self.current().await?, directory).await
    }

    async fn list_questions(&self, directory: Option<&str>) -> Result<Vec<QuestionRequest>> {
        Backend::list_questions(&self.current().await?, directory).await
    }

    async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()> {
        Backend::reply_question(&self.current().await?, session_id, request_id, answers, directory).await
    }

    async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        Backend::reject_question(&self.current().await?, session_id, request_id, directory).await
    }

    fn is_addressable_session_id(&self, id: &str) -> bool {
        super::detach::codable_thread_id(id)
    }

    async fn transcript(&self, session_id: &str) -> Result<SessionTranscript> {
        Backend::transcript(&self.current().await?, session_id).await
    }

    async fn session_diff(
        &self,
        session_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u32>,
    ) -> Result<Option<TurnDiff>> {
        Backend::session_diff(&self.current().await?, session_id, from, to, context).await
    }

    async fn session_status(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionStatus>> {
        Backend::session_status(&self.current().await?, session_id, directory).await
    }

    async fn session_capabilities(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionCapabilities>> {
        Backend::session_capabilities(&self.current().await?, session_id, directory).await
    }

    async fn thread_settings(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        Backend::thread_settings(&self.current().await?, session_id, directory).await
    }

    async fn update_thread_settings(
        &self,
        session_id: &str,
        patch: &ThreadSettingsPatch,
        directory: Option<&str>,
    ) -> Result<Option<ThreadSettings>> {
        Backend::update_thread_settings(&self.current().await?, session_id, patch, directory).await
    }

    fn tasks(&self) -> &TasksHandle {
        &self.tasks
    }

    fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        self.tasks.runs()
    }

    /// Every Codex client this lifecycle can attach has the same surface, so
    /// the declaration does not depend on the connection: read it through the
    /// one shared constant.
    fn capabilities(&self) -> crate::backend::AgentCapabilities {
        codex_capabilities()
    }

    fn pending_request_recovery(&self) -> crate::backend::PendingRequestRecovery {
        crate::backend::PendingRequestRecovery::Reattach
    }
    async fn recover_pending_requests(&self, session_id: &str, directory: Option<&str>) -> Result<()> {
        Backend::recover_pending_requests(&self.current().await?, session_id, directory).await
    }

    async fn child_evidence(&self, child_id: &str) -> Result<ChildEvidence> {
        Backend::child_evidence(&self.current().await?, child_id).await
    }

    async fn model_context_window(&self, provider: &str, model: &str) -> Result<Option<i64>> {
        Backend::model_context_window(&self.current().await?, provider, model).await
    }

    fn configured_default_model(&self) -> Option<ModelInfo> {
        None
    }

    async fn list_agents(&self) -> Vec<AgentInfo> {
        Vec::new()
    }

    async fn list_skills(&self, directory: Option<&str>) -> Vec<SkillInfo> {
        match self.attached_client().await {
            Some(client) => Backend::list_skills(&client, directory).await,
            None => Vec::new(),
        }
    }

    async fn list_models(&self) -> Vec<ProviderModels> {
        match self.attached_client().await {
            Some(client) => Backend::list_models(&client).await,
            None => Vec::new(),
        }
    }

    async fn model_surface(&self, query: ModelSurfaceQuery<'_>) -> ModelSurface {
        // Card reads must not queue behind `ensure_attached`'s liveness probe,
        // which holds the attachment mutex. The snapshot is bounded by the
        // provider-fact generation; a later replacement only leaves this read
        // working against its old, now-untrusted client cache.
        match self.provider_fact_client_snapshot() {
            Some(client) => Backend::model_surface(&client, query).await,
            None => unattached_surface(&query),
        }
    }

    async fn is_cola_authored(&self, message_id: &str) -> bool {
        // The answer needs the item→turn mapping, which only a live
        // projection has; a call with no attachment cannot name a message this
        // process was handed, so there is nothing to vouch for.
        match self.attached_client().await {
            Some(client) => Backend::is_cola_authored(&client, message_id).await,
            None => false,
        }
    }

    async fn session_info(&self, session_id: &str, directory: Option<&str>) -> Result<SessionInfo> {
        Backend::session_info(&self.current().await?, session_id, directory).await
    }

    async fn interrupt(&self, session_id: &str) -> Result<()> {
        Backend::interrupt(&self.current().await?, session_id).await
    }

    async fn compact(&self, session_id: &str) -> Result<()> {
        Backend::compact(&self.current().await?, session_id).await
    }

    fn base_url(&self) -> String {
        // The control socket is the stable target even while serverless: a
        // replacement daemon keeps the same path, and the lifecycle's liveness
        // pass (not this string) decides whether it is the same server.
        format!("unix://{}", self.environment_socket().display())
    }

    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn crate::backend::DirectoryBackend> {
        Arc::new(BackendDirectory::new(self, directory.to_string()))
    }
}

impl CodexLifecycle {
    async fn current(&self) -> Result<CodexClient> {
        self.attached_client()
            .await
            .ok_or_else(super::detach::not_attached)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::backend::MessageRole;
    use crate::backend::types::{ThreadSettingKind, ThreadSettingRisk, ThreadSettingsPatch};
    use crate::codex::client::CodexOptions;
    use crate::codex::schema::{PinnedProbe, SETTINGS_UPDATE_METHOD, Surface, SurfaceProbe};
    use crate::codex::test_server::{FakeServer, ScriptedThread};
    use crate::codex::transport::Endpoint;

    struct ExperimentalProbe(Surface);

    #[async_trait::async_trait]
    impl SurfaceProbe for ExperimentalProbe {
        async fn wants_experimental_api(&self) -> CodexResult<bool> {
            Ok(self.0.needs_experimental_api())
        }

        async fn surface(&self, _server: &super::super::client::ServerVersion) -> CodexResult<Surface> {
            Ok(self.0.clone())
        }

        fn source(&self) -> String {
            "test fixture".to_string()
        }
    }

    const RECORDING: &str = include_str!("fixtures/turn-recording.json");

    /// ADR-0106 / ticket #1062: Codex declares every capability axis from the
    /// pinned app-server schema — no field is left at a default, and the
    /// child-only shape (no background runs, but child evidence) is what makes
    /// `reports_live_runs` true.
    #[test]
    fn capabilities_are_the_pinned_app_server_surface() {
        let capabilities = codex_capabilities();
        assert_eq!(
            capabilities,
            crate::backend::AgentCapabilities {
                background_runs: false,
                child_agents: crate::backend::ChildAgentMode::ActivityReports,
                child_evidence: true,
                plan: crate::backend::PlanMode::TurnPlan,
                compaction: true,
                usage: crate::backend::UsageMode::PerTurn,
                questions: crate::backend::QuestionMode::Session,
                modes: false,
                diffs: true,
                mcp: false,
            }
        );
        assert!(
            capabilities.reports_live_runs(),
            "child evidence is a live-run surface even without background runs"
        );
    }

    async fn connect(url: &str) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        CodexClient::connect(&CodexOptions::new(endpoint), &PinnedProbe)
            .await
            .expect("attach to the scripted app-server")
    }

    async fn connect_with(url: &str, authored: Arc<crate::codex::Authorship>) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        CodexClient::connect(
            &CodexOptions::new(endpoint).with_authorship(authored),
            &PinnedProbe,
        )
        .await
        .expect("attach to the scripted app-server")
    }

    async fn connect_with_computer_use(
        url: &str,
        plan: crate::codex::computer_use::ProvisioningPlan,
    ) -> CodexClient {
        let endpoint = Endpoint::parse(url).expect("endpoint");
        let defaults = crate::codex::threads::ThreadCreationDefaults {
            reasoning_summary: Some(crate::config::ReasoningSummary::Detailed),
            ..crate::codex::threads::ThreadCreationDefaults::default()
        };
        CodexClient::connect(
            &CodexOptions::new(endpoint)
                .with_new_thread_defaults(defaults)
                .with_computer_use(true, Some(plan)),
            &PinnedProbe,
        )
        .await
        .expect("attach to the scripted app-server")
    }

    /// Start the thread's adoption and wait until the subscriber has left
    /// `Adopting`.
    ///
    /// Nothing adopts a thread until a read asks for it, and that read is
    /// bounded ([`INITIAL_READ_BOUND`], 100–150 ms): one that loses the race
    /// returns the cached projection — empty while adoption is still paging —
    /// explicitly truncated, by design. A test that asserts on the *contents*
    /// of a read therefore has to start adoption and let it settle, or it races
    /// a loaded runner: on 2026-11-05 the macOS leg read an empty projection and
    /// `a_repeated_turns_cursor_leaves_the_first_read_truncated` saw 0 messages
    /// where its bounded resume page carried 1.
    ///
    /// `ensure_subscription` is the read path's own entry point, so this primes
    /// adoption without a transcript read whose side effects (a paging request,
    /// submission reconciliation) would perturb what the test measures.
    async fn settled(client: &CodexClient, thread_id: &str) {
        client
            .ensure_subscription(thread_id)
            .await
            .expect("start the thread's adoption");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while client.projections.is_adopting(thread_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the subscriber stayed in Adopting past the deadline"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The four first-read tests lean on [`settled`], so pin what it promises:
    /// a page slower than `INITIAL_READ_BOUND` leaves the projection empty
    /// until adoption finishes, and the helper returns only after it has.
    #[tokio::test]
    async fn settled_waits_out_an_adoption_slower_than_the_read_bound() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        // Slower than the read bound, so an unpinned helper would return while
        // adoption is still paging.
        thread.turns_page_delay_ms = 400;
        server.seed_thread(thread);
        let client = connect(&url).await;

        assert!(
            client.projections.transcript("thread-1").messages.is_empty(),
            "nothing adopts a thread until a read asks for it"
        );

        settled(&client, "thread-1").await;

        assert_eq!(
            client.projections.transcript("thread-1").messages.len(),
            1,
            "the helper returns only once adoption has settled"
        );
    }

    /// Wait until the projection has folded the live turn a prompt started.
    async fn wait_for_live_turn(client: &CodexClient, thread_id: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.live_turn(thread_id).is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the prompt's live turn never reached the projection"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn recording() -> Vec<Value> {
        serde_json::from_str(RECORDING).expect("the recording is a JSON array")
    }

    /// One persisted turn in the fake server's history: one agent-message
    /// item, with the turn status the projection reads.
    fn scripted_turn(id: &str, status: &str, started_at: i64, item_id: &str, text: &str) -> Value {
        json!({
            "id": id,
            "status": status,
            "startedAt": started_at,
            "completedAt": (status != "inProgress").then_some(started_at + 1),
            "error": null,
            "items": [{ "type": "agentMessage", "id": item_id, "text": text }],
        })
    }

    fn tokens_total(transcript: &SessionTranscript) -> Option<i64> {
        transcript
            .messages
            .iter()
            .filter_map(|message| message.tokens.map(|tokens| tokens.total))
            .next()
    }

    /// Wait for one token-usage total. The fixture's usage notification is its
    /// last data event, so a matching total is the replay's terminal sentinel:
    /// nothing earlier in that pass remains in flight.
    async fn wait_for_tokens(client: &CodexClient, thread_id: &str, total: i64) -> SessionTranscript {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript(thread_id).await.expect("transcript");
            if tokens_total(&transcript) == Some(total) {
                return transcript;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for token usage {total}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_text(client: &CodexClient, thread_id: &str, needle: &str) -> SessionTranscript {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript(thread_id).await.expect("transcript");
            if transcript
                .messages
                .iter()
                .any(|message| message.text().contains(needle))
            {
                return transcript;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for `{needle}`"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait until the broadcast status for `thread_id` is `expected` — the
    /// status consumer is a task of its own, so an assertion on its next tick
    /// would race it.
    async fn wait_for_observed_status(client: &CodexClient, thread_id: &str, expected: Option<ThreadStatus>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if client.projections.observed_status(thread_id) == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for status {expected:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Ticket #879: the recorded notification fixture replays through the real
    /// connection, and two reads deliver the same transcript with no duplicate
    /// items.
    #[tokio::test]
    async fn a_recorded_fixture_replays_over_the_subscription_without_duplicates() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        // The first read subscribes the thread; no history yet, so it is empty.
        assert!(
            client
                .transcript("thread-1")
                .await
                .expect("the empty read")
                .messages
                .is_empty()
        );
        server.wait_for_subscribers("thread-1", 1).await;

        for event in recording() {
            let method = event["method"].as_str().expect("recorded method");
            let pushed = server.push_to_thread("thread-1", method, event["params"].clone());
            assert_eq!(pushed, 1, "the subscriber receives `{method}`");
        }

        // Synchronise on the fixture's terminal usage marker, then on the
        // completed turn: agent text alone arrives several events too early and
        // would compare a mid-replay snapshot.
        let first = wait_for_tokens(&client, "thread-1", 12_345).await;
        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("session status"),
            Some(SessionStatus::Idle)
        );
        assert!(!first.truncated, "a complete recording is not a prefix");

        // Replay the whole recording over the live subscription, then push a
        // sentinel usage update: WebSocket order means seeing the sentinel
        // proves the second pass was fully folded, not merely that a stale
        // read happened to match.
        for event in recording() {
            let method = event["method"].as_str().unwrap();
            server.push_to_thread("thread-1", method, event["params"].clone());
        }
        server.push_to_thread(
            "thread-1",
            "thread/tokenUsage/updated",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "tokenUsage": {
                    "total": {
                        "totalTokens": 24690,
                        "inputTokens": 16000,
                        "cachedInputTokens": 8000,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 690,
                        "reasoningOutputTokens": 100
                    },
                    "last": {
                        "totalTokens": 99999,
                        "inputTokens": 1,
                        "cachedInputTokens": 0,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 1,
                        "reasoningOutputTokens": 0
                    },
                    "modelContextWindow": 128000
                }
            }),
        );
        let second = wait_for_tokens(&client, "thread-1", 99_999).await;
        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("session status"),
            Some(SessionStatus::Idle)
        );

        // The only expected difference is the sentinel usage; the second
        // replay must not add a message or double any streamed text.
        let mut first_messages = first.messages.clone();
        let mut second_messages = second.messages.clone();
        for message in first_messages.iter_mut().chain(second_messages.iter_mut()) {
            message.tokens = None;
        }
        assert_eq!(
            first_messages, second_messages,
            "a replayed recording produces the same transcript"
        );
        let ids: std::collections::HashSet<&str> = second
            .messages
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(
            second.messages.len(),
            ids.len(),
            "a replayed read must not duplicate an item"
        );
        assert_eq!(
            second
                .messages
                .iter()
                .find(|message| message.id.as_str() == "item-agent")
                .unwrap()
                .text(),
            "The fix",
            "the replay must not double the streamed text"
        );

        // The turn boundary reached the status read: completed is idle.
        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("session status"),
            Some(SessionStatus::Idle)
        );
    }

    /// Contract finding: `session_status` is the server's live run state, so
    /// the first call on a busy thread must adopt and seed before answering —
    /// never present an unseeded cache as `Idle`.
    #[tokio::test]
    async fn a_status_first_read_on_a_busy_thread_is_busy() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a real thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "inProgress",
            1_700_000_000,
            "item-live",
            "working",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(SessionStatus::Busy),
            "the status read seeded the live turn instead of guessing idle"
        );
        assert_eq!(server.resume_calls(), 1);
        server.wait_for_subscribers("thread-1", 1).await;
    }

    /// Ticket #880 acceptance 2: Session Sync's status read is served by the
    /// `thread/status/changed` broadcast — which reaches every connection,
    /// subscribed or not — so a session whose thread cola never resumed still
    /// reports Busy/Idle. No `thread/resume` may be sent.
    #[tokio::test]
    async fn session_status_is_fed_by_the_status_broadcast_without_subscribing() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let client = connect(&url).await;

        server.push_notification(
            "thread/status/changed",
            json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] },
            }),
        );
        wait_for_observed_status(&client, "thread-1", Some(ThreadStatus::Active)).await;

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(SessionStatus::Busy),
            "the broadcast's active status reads as busy"
        );
        assert_eq!(
            server.resume_calls(),
            0,
            "Session Sync must not subscribe a thread just to read its status"
        );

        server.push_notification(
            "thread/status/changed",
            json!({ "threadId": "thread-1", "status": { "type": "idle" } }),
        );
        wait_for_observed_status(&client, "thread-1", Some(ThreadStatus::Idle)).await;

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(SessionStatus::Idle),
            "a discarded run reads as idle"
        );
        assert_eq!(server.resume_calls(), 0);
    }

    /// Ticket #880 review finding: a closed connection cannot vouch for a
    /// cached run state. The status watcher clears it, so a later read adopts
    /// (or fails loudly) instead of reporting a stale busy forever.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_connection_clears_its_cached_status() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let client = connect(&url).await;
        server.push_notification(
            "thread/status/changed",
            json!({ "threadId": "thread-1", "status": { "type": "active", "activeFlags": [] } }),
        );
        wait_for_observed_status(&client, "thread-1", Some(ThreadStatus::Active)).await;

        server.die().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.observed_status("thread-1").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a closed connection kept its cached status"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The lag path clears every thread's cached state through the same
    /// wrapper: a dropped status notification must not leave a session busy.
    #[test]
    fn clearing_the_status_cache_drops_every_thread() {
        let projections = Projections::default();
        for thread in ["thread-a", "thread-b"] {
            projections
                .projection(thread)
                .lock()
                .expect("projection")
                .set_observed_status_at(Some(ThreadStatus::Active), 5);
        }
        projections.clear_statuses(7);
        assert_eq!(projections.observed_status("thread-a"), None);
        assert_eq!(projections.observed_status("thread-b"), None);
        // A status queued behind the clear is stale too.
        projections
            .projection("thread-a")
            .lock()
            .expect("projection")
            .set_observed_status_at(Some(ThreadStatus::Active), 6);
        assert_eq!(projections.observed_status("thread-a"), None);
    }

    /// Issue #904: the thread is where Codex keeps the model fact (`model` +
    /// `modelProvider`), and it is the only place — items carry none. Both the
    /// card footer (through the transcript) and the `/model` current-model line
    /// (through `session_info`) read it from there, so a session cola never
    /// picked a model for still names the model it is actually running.
    #[tokio::test]
    async fn the_threads_model_reaches_the_transcript_and_the_session_info() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        let transcript = client.transcript("thread-1").await.expect("the transcript read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the turn's assistant message");
        let model = answering.model.as_ref().expect("the model the thread runs with");
        assert_eq!(model.model_id, "gpt-6-luna");
        assert_eq!(model.provider_id, "opencode-go");

        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        assert_eq!(
            info.directory, "/work/cola",
            "thread cwd decodes onto SessionInfo"
        );
        let model = info.model.expect("the session names its model");
        assert_eq!(model.id, "gpt-6-luna");
        assert_eq!(model.provider_id, "opencode-go");
    }

    /// Codex's `thread/list` walks every page with no page cap, so its neutral
    /// session list is never marked truncated (issue #1392).
    #[tokio::test]
    async fn list_sessions_is_never_truncated_for_codex_threads() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let client = connect(&url).await;

        let list = client
            .list_sessions(crate::backend::types::SessionListQuery::default())
            .await
            .expect("the thread list read");
        assert!(!list.truncated, "Codex has no page cap to truncate the list");
        assert_eq!(list.sessions.len(), 1);
        assert_eq!(list.sessions[0].directory, "/work/cola");
    }

    /// The wire's `modelProvider` is nullable, and cola must not turn "the
    /// server named no provider" into a false one: the neutral `codex` bucket
    /// is the documented fallback (`model/list` names no provider either), and
    /// a thread the server reports no model for stays modelless.
    #[tokio::test]
    async fn a_thread_without_a_reported_provider_or_model_shows_no_invented_one() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = None;
        server.seed_thread(thread);
        let client = connect(&url).await;

        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        assert_eq!(
            info.model.map(|model| model.provider_id),
            Some("codex".to_string()),
            "an absent provider falls back to the neutral bucket"
        );

        let (bare_server, bare_url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut bare = ScriptedThread::adopted("thread-2", "session-two", "/work/cola", "bare");
        bare.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        bare_server.seed_thread(bare);
        let bare_client = connect(&bare_url).await;
        let info = bare_client
            .session_info("thread-2", Some("/work/cola"))
            .await
            .expect("the session read");
        assert!(info.model.is_none(), "no model on the wire, none invented");
        let transcript = bare_client.transcript("thread-2").await.expect("the read");
        assert!(
            transcript.messages.iter().all(|message| message.model.is_none()),
            "the transcript invents no model either"
        );
    }

    /// A thread read is authoritative **including silence** (review round 1):
    /// when the server stops naming a model for a thread, the projection clears
    /// the one it remembered, so the footer drops the name instead of keeping a
    /// stale one. A stale name would claim the wrong model answered.
    #[tokio::test]
    async fn a_read_that_names_no_model_clears_the_footers_model() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        let transcript = wait_for_text(&client, "thread-1", "one").await;
        assert!(
            transcript.messages.iter().any(|message| message.model.is_some()),
            "the thread already names its model"
        );

        server.set_thread_model("thread-1", None, None);
        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        assert!(info.model.is_none(), "the read named no model");
        let transcript = client.transcript("thread-1").await.expect("the read");
        assert!(
            transcript.messages.iter().all(|message| message.model.is_none()),
            "the silent read must clear the remembered model, not keep a stale one"
        );
    }

    /// The `/model` read is also how the footer learns a **peer's** switch (a
    /// TUI changing the thread's model), so `session_info` must feed the same
    /// projection the footer reads — not just answer the picker.
    #[tokio::test]
    async fn a_peer_model_switch_reaches_the_footer_through_the_session_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        wait_for_text(&client, "thread-1", "one").await;

        server.set_thread_model("thread-1", Some("gpt-5.5"), Some("opencode-go"));
        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        assert_eq!(
            info.model.map(|model| model.id),
            Some("gpt-5.5".to_string()),
            "the picker read names the model the peer switched to"
        );
        let transcript = client.transcript("thread-1").await.expect("the read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        assert_eq!(
            answering.model.as_ref().map(|model| model.model_id.as_str()),
            Some("gpt-5.5"),
            "the footer's projection is refreshed by the same read"
        );
    }

    /// A refused `turn/start` changed nothing on the thread, so it must not
    /// move the recorded model: only the accepted response is evidence.
    #[tokio::test]
    async fn a_refused_pick_does_not_move_the_footers_model() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        wait_for_text(&client, "thread-1", "one").await;

        server.reject_next_turn_start("model is not available here");
        let pick = ModelInfo {
            id: "gpt-5.5".into(),
            provider_id: "opencode-go".into(),
            variant: None,
        };
        client
            .prompt("thread-1", "run it", &[], &[], Some(&pick), None, None, None)
            .await
            .expect_err("the refusal is an error");

        let transcript = client.transcript("thread-1").await.expect("the read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        assert_eq!(
            answering.model.as_ref().map(|model| model.model_id.as_str()),
            Some("gpt-6-luna"),
            "a refused turn/start changed nothing on the thread"
        );
    }

    /// A server that omits the model field must not erase what cola just
    /// picked (review round 2): silence is not evidence against cola's own
    /// accepted `turn/start`, while a name the server gave IS dropped on
    /// silence (the test above). Same rule, seen from the two sources.
    #[tokio::test]
    async fn a_silent_read_keeps_the_models_cola_picked() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        wait_for_text(&client, "thread-1", "one").await;

        let pick = ModelInfo {
            id: "gpt-5.5".into(),
            provider_id: "opencode-go".into(),
            variant: None,
        };
        client
            .prompt("thread-1", "run it", &[], &[], Some(&pick), None, None, None)
            .await
            .expect("the prompt");

        // The server stops naming a model on the wire.
        server.set_thread_model("thread-1", None, None);
        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        assert_eq!(
            info.model.map(|model| model.id),
            Some("gpt-5.5".to_string()),
            "the picker line reads the same ordered store: cola's pick stands \
             while the wire names nothing"
        );

        let transcript = client.transcript("thread-1").await.expect("the read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        assert_eq!(
            answering.model.as_ref().map(|model| model.model_id.as_str()),
            Some("gpt-5.5"),
            "an omitted field must not erase the model cola sent"
        );
    }

    /// A picker pick carries the neutral `codex` bucket as its provider (that
    /// is the reference cola sends back), but a model pick does not move the
    /// thread's `model_provider`. The footer must keep naming the real provider
    /// the thread reported, not claim `codex/<model>` for a custom one.
    #[tokio::test]
    async fn a_neutral_picker_value_keeps_the_threads_real_provider() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        wait_for_text(&client, "thread-1", "one").await;

        // Exactly what the picker's button value parses to: the neutral bucket.
        let pick = ModelInfo {
            id: "gpt-5.5".into(),
            provider_id: "codex".into(),
            variant: None,
        };
        client
            .prompt("thread-1", "run it", &[], &[], Some(&pick), None, None, None)
            .await
            .expect("the prompt");

        // The projection, not a fresh thread read: a read answers with what the
        // server currently reports, which the scripted server does not apply.
        let transcript = client.transcript("thread-1").await.expect("the read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        let model = answering.model.as_ref().expect("the picked model");
        assert_eq!(model.model_id, "gpt-5.5");
        assert_eq!(
            model.provider_id, "opencode-go",
            "the footer keeps the thread's real provider"
        );

        // Once the server reflects the pick (it does: the override is "for this
        // turn and subsequent turns"), `/model`'s line names it too.
        server.set_thread_model("thread-1", Some("gpt-5.5"), Some("opencode-go"));
        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the session read");
        let model = info.model.expect("the session's model");
        assert_eq!(model.id, "gpt-5.5");
        assert_eq!(model.provider_id, "opencode-go");
    }

    /// A `thread/read` that answers with a **different** thread than the one
    /// asked for must not hand this session the other thread's cached model:
    /// the read's id keys both the metadata update and the model lookup.
    #[tokio::test]
    async fn a_response_naming_another_thread_is_not_answered_with_this_ones_model() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut asked = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "asked");
        asked.model = Some("gpt-6-luna".into());
        asked.model_provider = Some("opencode-go".into());
        server.seed_thread(asked);
        let mut other = ScriptedThread::adopted("thread-2", "session-other", "/work/other", "other");
        other.model = Some("gpt-5.5".into());
        other.model_provider = Some("opencode-go".into());
        server.seed_thread(other);
        let client = connect(&url).await;

        assert_eq!(
            client
                .session_info("thread-1", Some("/work/cola"))
                .await
                .expect("the first read")
                .model
                .map(|model| model.id),
            Some("gpt-6-luna".to_string()),
            "thread-1's own model"
        );

        server.answer_next_thread_read_with("thread-2");
        let info = client
            .session_info("thread-1", Some("/work/cola"))
            .await
            .expect("the substituted read");
        assert_eq!(info.id, "thread-2", "the response names thread-2");
        assert_eq!(
            info.model.map(|model| model.id),
            Some("gpt-5.5".to_string()),
            "the model comes from the thread the response named, never thread-1's cache"
        );
    }

    /// A bounded `thread/resume` page is never presented as the whole history:
    /// adoption pages `thread/turns/list` before the first transcript read.
    #[tokio::test]
    async fn adoption_pages_the_whole_history_without_a_lag() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a long thread");
        thread.turns = vec![
            scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
            scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            scripted_turn("turn-3", "completed", 1_700_000_020, "item-3", "three"),
        ];
        // The bounded resume page carries only the first turn.
        thread.read_turn_limit = Some(1);
        server.seed_thread(thread);
        let client = connect(&url).await;
        settled(&client, "thread-1").await;

        let first = client.transcript("thread-1").await.expect("first read");
        assert_eq!(
            first.messages.len(),
            3,
            "the first read must not present the bounded resume page as complete"
        );
        assert!(!first.truncated);
        assert_eq!(
            first
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["item-1", "item-2", "item-3"]
        );
        assert!(
            server.turns_calls() >= 2,
            "three turns at two per page need paging"
        );
        let params = server.turns_params();
        assert_eq!(params[0]["itemsView"], "full");
        assert_eq!(params[0]["sortDirection"], "asc");
    }

    /// The `ThreadEvent::Lagged` path through the subscriber pages the history
    /// again, rather than resyncing from the bounded `thread/read` page.
    #[tokio::test]
    async fn a_lagged_subscription_resyncs_every_paged_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a long thread");
        thread.turns = vec![
            scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
            scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            scripted_turn("turn-3", "completed", 1_700_000_020, "item-3", "three"),
        ];
        thread.read_turn_limit = Some(1);
        server.seed_thread(thread);
        let client = connect(&url).await;

        assert_eq!(
            client.transcript("thread-1").await.expect("adopt").messages.len(),
            3
        );
        server.wait_for_subscribers("thread-1", 1).await;
        let pages_before = server.turns_calls();
        client.threads().simulate_lag(3);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let resynced = loop {
            let transcript = client.transcript("thread-1").await.expect("resynced read");
            if transcript.messages.len() == 3 && server.turns_calls() > pages_before {
                break transcript;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the lag resync did not page the history again"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(!resynced.truncated, "a full paged resync is complete");
        assert_eq!(
            resynced
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["item-1", "item-2", "item-3"]
        );
    }

    /// A malformed `thread/turns/list` page is a decode error, not an empty
    /// successful history: the bounded resume page is kept and the projection
    /// stays explicitly truncated.
    #[tokio::test]
    async fn a_malformed_turns_page_leaves_the_first_read_truncated() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a long thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.read_turn_limit = Some(1);
        thread.malformed_turns_page = true;
        server.seed_thread(thread);
        let client = connect(&url).await;
        settled(&client, "thread-1").await;

        let first = client.transcript("thread-1").await.expect("first read");
        assert_eq!(first.messages.len(), 1, "the bounded page is still shown");
        assert!(
            first.truncated,
            "a failed page must keep the projection incomplete"
        );
        assert_eq!(server.turns_calls(), 1);
    }

    /// A server that repeats its cursor is refused rather than looped, and the
    /// projection stays explicitly incomplete.
    #[tokio::test]
    async fn a_repeated_turns_cursor_leaves_the_first_read_truncated() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a long thread");
        thread.turns = vec![
            scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
            scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            scripted_turn("turn-3", "completed", 1_700_000_020, "item-3", "three"),
        ];
        thread.read_turn_limit = Some(1);
        thread.repeat_turns_cursor = true;
        server.seed_thread(thread);
        let client = connect(&url).await;
        settled(&client, "thread-1").await;

        let first = client.transcript("thread-1").await.expect("first read");
        assert_eq!(first.messages.len(), 1, "the bounded page is still shown");
        assert!(
            first.truncated,
            "a repeated cursor must keep the projection incomplete"
        );
        assert!(
            server.turns_calls() >= 2,
            "the repeat is only detected after a second page"
        );
    }

    /// The discriminating case: an event the retry page ALSO contains must not
    /// be applied a second time. The client has "Hello"; the page snapshot is
    /// "Hello world" and the same " world" delta is delivered while the page is
    /// in flight, so the final text must be "Hello world", not doubled.
    #[tokio::test]
    async fn an_event_already_in_the_page_is_applied_once() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a live thread");
        thread.turns = vec![json!({
            "id": "turn-live",
            "status": "inProgress",
            "startedAt": 1_700_000_000,
            "completedAt": null,
            "error": null,
            "items": [{ "type": "agentMessage", "id": "item-live", "text": "Hello" }],
        })];
        thread.read_turn_limit = Some(1);
        thread.turns_page_delay_ms = 150;
        server.seed_thread(thread);
        // Armed before the attach so the *adoption* page is the one that
        // fails; otherwise the page races the failure and the test reads a
        // projection that may or may not carry the bounded page.
        server.fail_turns_pages(1);
        let client = connect(&url).await;
        settled(&client, "thread-1").await;

        let first = client.transcript("thread-1").await.expect("first read");
        assert!(first.truncated, "the first page failed");
        let bounded = first
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-live")
            .map(|message| message.text())
            .unwrap_or_default();
        assert_eq!(bounded, "Hello", "the fallback carries the pre-delta text");

        // The page snapshot now includes the delta's effect.
        server.set_turns(
            "thread-1",
            vec![json!({
                "id": "turn-live",
                "status": "inProgress",
                "startedAt": 1_700_000_000,
                "completedAt": null,
                "error": null,
                "items": [{ "type": "agentMessage", "id": "item-live", "text": "Hello world" }],
            })],
        );
        tokio::time::sleep(PAGING_RETRY + Duration::from_millis(20)).await;

        // Trigger the retry and inject the delta while its page reply is
        // delayed. Under the old ordering the in-hand delta is applied after
        // the page that already contains it.
        let retry = tokio::spawn({
            let client = client.clone();
            async move { client.transcript("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turns_calls() < 2 {
            assert!(tokio::time::Instant::now() < deadline, "no paging retry started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        server.push_to_thread(
            "thread-1",
            "item/agentMessage/delta",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-live",
                "itemId": "item-live",
                "delta": " world"
            }),
        );
        retry.await.expect("retry joined").expect("the retry read");

        // A terminal sentinel after the delta proves the delta was folded
        // before this assertion even though the retry itself is complete.
        server.push_to_thread(
            "thread-1",
            "thread/tokenUsage/updated",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-live",
                "tokenUsage": {
                    "total": {
                        "totalTokens": 77777,
                        "inputTokens": 1,
                        "cachedInputTokens": 0,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 1,
                        "reasoningOutputTokens": 0
                    },
                    "last": {
                        "totalTokens": 77777,
                        "inputTokens": 1,
                        "cachedInputTokens": 0,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 1,
                        "reasoningOutputTokens": 0
                    },
                    "modelContextWindow": 128000
                }
            }),
        );
        let transcript = wait_for_tokens(&client, "thread-1", 77_777).await;
        let text = transcript
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-live")
            .map(|message| message.text())
            .unwrap_or_default();
        assert_eq!(
            text, "Hello world",
            "an event already contained in the page was applied twice"
        );
        assert!(!transcript.truncated, "the retry completed");
    }

    /// A paging retry must not erase an event the subscriber applied while the
    /// page was in flight: paging and application share one serialisation.
    #[tokio::test]
    async fn an_event_during_a_paging_retry_survives_the_resync() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.turns_page_delay_ms = 150;
        server.seed_thread(thread);
        let client = connect(&url).await;
        server.fail_turns_pages(1);

        let first = client.transcript("thread-1").await.expect("first read");
        assert!(first.truncated, "the failed page is stated");

        tokio::time::sleep(PAGING_RETRY + Duration::from_millis(20)).await;
        let retry = tokio::spawn({
            let client = client.clone();
            async move { client.transcript("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turns_calls() < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the paging retry never reached the server"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Lands after the retry's page was read but before its resync applies.
        server.push_to_thread(
            "thread-1",
            "item/completed",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "completedAtMs": 1_700_000_002_000_i64,
                "item": { "type": "agentMessage", "id": "item-late", "text": "late event" }
            }),
        );

        retry.await.expect("retry joined").expect("the retried read");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript("thread-1").await.expect("settled read");
            if transcript
                .messages
                .iter()
                .any(|message| message.id.as_str() == "item-late" && message.text() == "late event")
            {
                assert!(!transcript.truncated, "the retry completed");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "an event applied during the retry was erased by its resync"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A drain that reaches its limit must schedule a paging retry rather than
    /// leaving the transcript truncated forever with no lag marker.
    #[tokio::test]
    async fn a_limited_drain_recovers_on_the_next_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.turns_page_delay_ms = 150;
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.projections.set_drain_limit(1);

        let adoption = tokio::spawn({
            let client = client.clone();
            async move { client.transcript("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turns_calls() < 1 {
            assert!(tokio::time::Instant::now() < deadline, "adoption never paged");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for id in ["item-flood-a", "item-flood-b"] {
            server.push_to_thread(
                "thread-1",
                "item/completed",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_003_000_i64,
                    "item": { "type": "agentMessage", "id": id, "text": id }
                }),
            );
        }
        let first = adoption.await.expect("adoption joined").expect("first read");
        assert!(first.truncated, "the drain limit leaves the first read truncated");

        tokio::time::sleep(PAGING_RETRY + Duration::from_millis(20)).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript("thread-1").await.expect("retried read");
            if !transcript.truncated {
                assert!(
                    transcript
                        .messages
                        .iter()
                        .any(|message| message.id.as_str() == "item-1"),
                    "the retry recovered the paged history"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a limited drain must schedule a paging retry"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Spec #879: a mid-turn (here, first) read never blocks on a history
    /// page. A stalled page returns the cache as truncated, and the subscriber
    /// finishes the page in the background.
    #[tokio::test]
    async fn a_stalled_first_history_page_returns_promptly_then_completes() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        thread.turns_page_delay_ms = 400;
        server.seed_thread(thread);
        let client = connect(&url).await;

        let started = std::time::Instant::now();
        let first = client.transcript("thread-1").await.expect("bounded first read");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "the first read waited for the stalled page: {:?}",
            started.elapsed()
        );
        assert!(
            first.truncated,
            "a read that outran the page must say it is truncated"
        );
        assert!(
            first.messages.is_empty(),
            "the stalled page has not delivered a projection yet"
        );

        let complete = wait_for_text(&client, "thread-1", "one").await;
        assert!(!complete.truncated, "the background page completed the read");
    }

    /// Released threads evict their transcripts; only the small Turn Diff
    /// snapshot survives, and re-adoption pages the history again.
    #[tokio::test]
    async fn released_threads_evict_transcripts_and_keep_their_diff() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        for index in 0..3 {
            let id = format!("thread-{index}");
            let mut thread = ScriptedThread::adopted(&id, "session-root", "/work/cola", &id);
            thread.turns = vec![scripted_turn(
                "turn-1",
                "completed",
                1_700_000_000,
                &format!("item-{index}"),
                &format!("text {index}"),
            )];
            server.seed_thread(thread);
        }
        let client = connect(&url).await;

        for index in 0..3 {
            let id = format!("thread-{index}");
            wait_for_text(&client, &id, &format!("text {index}")).await;
        }
        assert_eq!(client.projections.projection_count(), 3);

        server.push_to_thread(
            "thread-0",
            "turn/diff/updated",
            json!({
                "threadId": "thread-0",
                "turnId": "turn-1",
                "diff": "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+new\n"
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let diff = client
                .session_diff("thread-0", Some("item-0"), None, None)
                .await
                .expect("diff read");
            if diff.as_ref().is_some_and(|diff| !diff.is_empty()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the diff notification never applied"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        for index in 0..3 {
            let id = format!("thread-{index}");
            client.release_thread(&id).await.expect("release");
        }
        assert_eq!(
            client.projections.projection_count(),
            0,
            "released threads must not retain their transcripts"
        );

        let diff = client
            .session_diff("thread-0", Some("item-0"), None, None)
            .await
            .expect("diff read")
            .expect("the retained diff snapshot");
        assert_eq!(diff.0.len(), 1);
        assert_eq!(diff.0[0].path, "src/lib.rs");

        let restored = wait_for_text(&client, "thread-0", "text 0").await;
        assert!(
            !restored.truncated,
            "re-adoption pages the evicted transcript again"
        );
        assert_eq!(client.projections.projection_count(), 1);
    }

    /// An in-progress historical turn is not authoritative: a statusless tool
    /// seeded from it must be running, and the queued completion settles it.
    #[tokio::test]
    async fn an_in_progress_history_item_seeds_as_running() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a live thread");
        thread.turns = vec![json!({
            "id": "turn-live",
            "status": "inProgress",
            "startedAt": 1_700_000_000,
            "completedAt": null,
            "error": null,
            "items": [{
                "type": "webSearch",
                "id": "item-web",
                "query": "still running",
                "action": { "type": "search", "query": "still running", "queries": null },
                "results": null
            }],
        })];
        server.seed_thread(thread);
        let client = connect(&url).await;

        let first = client.transcript("thread-1").await.expect("first read");
        let crate::backend::Part::Tool(call) = first
            .messages
            .iter()
            .find(|message| message.id.as_str() == "item-web")
            .and_then(|message| message.parts.first())
            .expect("the web search item")
        else {
            panic!("web search maps to a tool part");
        };
        assert_eq!(
            call.status,
            crate::backend::ToolStatus::Running,
            "an in-progress turn's item is not finished"
        );

        server.push_to_thread(
            "thread-1",
            "item/completed",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-live",
                "completedAtMs": 1_700_000_002_000_i64,
                "item": {
                    "type": "webSearch",
                    "id": "item-web",
                    "query": "still running",
                    "action": { "type": "search", "query": "still running", "queries": null },
                    "results": [{ "title": "done", "url": "https://example.test" }]
                }
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript("thread-1").await.expect("settled read");
            let crate::backend::Part::Tool(call) = transcript
                .messages
                .iter()
                .find(|message| message.id.as_str() == "item-web")
                .and_then(|message| message.parts.first())
                .unwrap()
            else {
                panic!("web search maps to a tool part");
            };
            if call.status == crate::backend::ToolStatus::Completed {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the queued completion must settle the seeded item"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A failed history page is retried on a later read (bounded by backoff),
    /// not left truncated forever by the live subscription state.
    #[tokio::test]
    async fn a_failed_history_page_retries_on_the_next_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a long thread");
        thread.turns = vec![
            scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
            scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            scripted_turn("turn-3", "completed", 1_700_000_020, "item-3", "three"),
        ];
        thread.read_turn_limit = Some(1);
        server.seed_thread(thread);
        let client = connect(&url).await;
        server.fail_turns_pages(1);

        let first = client.transcript("thread-1").await.expect("first read");
        assert_eq!(first.messages.len(), 1, "the bounded fallback is the only data");
        assert!(first.truncated, "the failed page is stated");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let complete = loop {
            let transcript = client.transcript("thread-1").await.expect("retried read");
            if transcript.messages.len() == 3 && !transcript.truncated {
                break transcript;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a failed history page must retry on a later read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            complete
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["item-1", "item-2", "item-3"]
        );
        assert_eq!(
            server.resume_calls(),
            1,
            "the retry pages history, it does not re-subscribe"
        );
        assert!(
            server.turns_calls() >= 3,
            "the failed page and both retry pages ran"
        );
    }

    /// A dead subscription must not leave retained history looking seeded: the
    /// next status read re-adopts rather than answering stale state.
    #[tokio::test]
    async fn a_dead_subscription_reopens_on_the_next_status_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;

        assert_eq!(
            client
                .transcript("thread-1")
                .await
                .expect("subscribe")
                .messages
                .len(),
            1
        );
        assert_eq!(server.resume_calls(), 1);

        client.threads().simulate_close();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let status = client
                .session_status("thread-1", None)
                .await
                .expect("status read");
            if server.resume_calls() >= 2 {
                assert_eq!(status, Some(SessionStatus::Idle));
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "a dead subscription must be re-adopted by the next status read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn finished_adoption_locks_are_pruned() {
        let projections = Projections::default();
        {
            let _first = projections.adoption_lock("thread-a");
            let _second = projections.adoption_lock("thread-b");
            assert_eq!(projections.adoption_lock_count(), 2);
        }
        // Both locks have no strong owner now; the next call prunes them.
        let _next = projections.adoption_lock("thread-c");
        assert_eq!(
            projections.adoption_lock_count(),
            1,
            "finished threads must not retain adoption-lock slots"
        );
    }

    /// Contract finding: adoption locks are per thread. A hung `thread/resume`
    /// for one never-run thread must not block an unrelated thread's first
    /// read.
    #[tokio::test]
    async fn a_hung_adoption_does_not_block_an_unrelated_thread() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut other =
            ScriptedThread::adopted("thread-other", "session-other", "/work/cola", "another thread");
        other.turns = vec![scripted_turn(
            "turn-other",
            "completed",
            1_700_000_000,
            "item-other",
            "ready",
        )];
        server.seed_thread(other);
        server.seed_thread(ScriptedThread::never_run(
            "thread-new",
            "session-new",
            "/work/cola",
        ));
        let client = connect(&url).await;

        server.silence_next_resume();
        let hung = tokio::spawn({
            let client = client.clone();
            async move { client.transcript("thread-new").await }
        });
        server.wait_for_resume_calls(1).await;

        let other = tokio::time::timeout(Duration::from_secs(1), client.transcript("thread-other"))
            .await
            .expect("an unrelated adoption must not wait on the hung one")
            .expect("the unrelated thread reads");
        assert_eq!(other.messages.len(), 1);

        hung.abort();
    }

    /// A mid-turn read must not block on the push stream, and it keeps the
    /// deltas already folded into the cache. The read is bounded by a timeout
    /// that a subscription-awaiting implementation would miss.
    #[tokio::test]
    async fn a_mid_turn_read_is_prompt_and_keeps_applied_deltas() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        // Stop the recording at the first agent delta: the turn is live.
        let events = recording();
        for event in &events {
            let method = event["method"].as_str().unwrap();
            server.push_to_thread("thread-1", method, event["params"].clone());
            if method == "item/agentMessage/delta" {
                break;
            }
        }
        let mid = tokio::time::timeout(Duration::from_secs(1), wait_for_text(&client, "thread-1", "The"))
            .await
            .expect("a mid-turn read must not block");
        assert_eq!(
            mid.messages
                .iter()
                .find(|message| message.id.as_str() == "item-agent")
                .expect("the streamed message")
                .text(),
            "The"
        );
        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("session status"),
            Some(SessionStatus::Busy),
            "the neutral status says the projection is live"
        );

        // The rest of the turn settles the same cache; nothing is dropped.
        for event in events
            .iter()
            .skip_while(|event| event["method"] != "item/agentMessage/delta")
            .skip(1)
        {
            let method = event["method"].as_str().unwrap();
            server.push_to_thread("thread-1", method, event["params"].clone());
        }
        let final_read = wait_for_text(&client, "thread-1", "The fix").await;
        assert_eq!(
            final_read
                .messages
                .iter()
                .find(|message| message.id.as_str() == "item-agent")
                .unwrap()
                .text(),
            "The fix"
        );
    }

    /// A never-run thread's read is empty, and the next read retries the
    /// subscription. That is the peer story: the user's own client runs the
    /// first turn, and cola starts mirroring the moment the rollout exists.
    #[tokio::test]
    async fn a_never_run_thread_retries_the_subscription_after_its_first_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::never_run(
            "thread-new",
            "session-root",
            "/work/cola",
        ));
        let client = connect(&url).await;

        assert!(
            client
                .transcript("thread-new")
                .await
                .expect("the empty read")
                .messages
                .is_empty()
        );
        assert_eq!(server.resume_calls(), 1, "the first read tried to resume");

        server.mark_history("thread-new");
        assert!(
            client
                .transcript("thread-new")
                .await
                .expect("the retried read")
                .messages
                .is_empty()
        );
        assert_eq!(
            server.resume_calls(),
            2,
            "a read after the first turn retries `thread/resume`"
        );
        server.wait_for_subscribers("thread-new", 1).await;
    }

    /// Turn Diff and token usage reach the neutral seam for a turn that changed
    /// a file.
    #[tokio::test]
    async fn turn_diff_and_token_usage_are_served_for_a_changed_file_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        for event in recording() {
            let method = event["method"].as_str().unwrap();
            server.push_to_thread("thread-1", method, event["params"].clone());
        }
        let _transcript = wait_for_text(&client, "thread-1", "The fix").await;
        let transcript = {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let read = client.transcript("thread-1").await.expect("transcript");
                if read.messages.iter().any(|message| message.tokens.is_some()) {
                    break read;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for token usage"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };

        let diff = client
            .session_diff("thread-1", Some("item-user"), None, None)
            .await
            .expect("diff read")
            .expect("the turn's diff");
        assert_eq!(diff.0.len(), 1);
        assert_eq!(diff.0[0].path, "src/lib.rs");
        assert_eq!(diff.0[0].additions, 1);
        assert_eq!(diff.0[0].deletions, 1);

        let usage = transcript
            .messages
            .iter()
            .find_map(|message| message.tokens)
            .expect("token usage on the turn's newest assistant message");
        assert_eq!(usage.total, 12_345);
        assert_eq!(
            client
                .model_context_window("openai", "gpt-5")
                .await
                .expect("context window"),
            Some(128_000)
        );
    }

    /// Ticket #881 acceptance 1: a bridge prompt reaches the thread as a user
    /// message the server writes, and the turn it started is recorded as cola's
    /// (ADR-0090's authorship consequence) — never an External Message.
    #[tokio::test]
    async fn a_prompt_becomes_the_threads_user_message_and_is_recorded_as_colas() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let authored = crate::codex::Authorship::in_memory();
        let client = connect_with(&url, authored).await;

        client
            .prompt(
                "thread-1",
                "hello codex",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
            )
            .await
            .expect("the prompt submits");

        let params = server.turn_params("thread-1");
        assert_eq!(params.len(), 1, "one turn/start");
        assert_eq!(
            params[0]["input"],
            json!([{ "type": "text", "text": "hello codex", "text_elements": [] }]),
            "the prompt is the turn's input, with the protocol's own field spelling"
        );
        assert_eq!(
            params[0]["clientUserMessageId"], "msg_cola_1",
            "cola's own id rides the submission"
        );

        // The server persisted the turn: an adoption after the stream still
        // carries the user message, and the item's turn is in cola's record.
        let transcript = wait_for_text(&client, "thread-1", "hello codex").await;
        let user = transcript
            .messages
            .iter()
            .find(|message| message.role == crate::backend::MessageRole::User)
            .expect("the prompt's user message");
        assert!(
            client.is_cola_authored(user.id.as_str()).await,
            "the turn cola started is cola's"
        );
        assert!(
            !client.is_cola_authored("item-not-ours").await,
            "a message outside cola's record is external"
        );
    }

    /// Issue #1055: an image prompt attachment rides the turn as the protocol's
    /// inline `image` part, the only form the app-server accepts (a remote URL
    /// is rejected, and a `localImage` would need a file on disk). The text
    /// keeps its place as the first part.
    #[tokio::test]
    async fn a_prompt_maps_images_into_inline_image_parts() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        server.set_skills(vec![json!({
            "name": "caveman",
            "description": "Ultra-compressed communication mode.",
            "path": "/home/u/.codex/skills/caveman/SKILL.md",
            "scope": "user",
            "enabled": true,
            "pluginId": null,
        })]);
        let client = connect(&url).await;
        client
            .list_skills(Some("/work/cola"))
            .await
            .into_iter()
            .next()
            .expect("the skill the prompt will attach");

        let files = vec![
            PromptFile {
                mime: "image/png".into(),
                data_base64: "aW1n".into(),
                name: None,
            },
            PromptFile {
                mime: "image/jpeg".into(),
                data_base64: "anBlZw==".into(),
                name: None,
            },
        ];
        client
            .prompt(
                "thread-1",
                "what is wrong here?",
                &files,
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                Some("msg_cola_img"),
            )
            .await
            .expect("the image prompt submits");

        let params = server.turn_params("thread-1");
        assert_eq!(params.len(), 1, "one turn/start");
        assert_eq!(
            params[0]["input"],
            json!([
                { "type": "text", "text": "what is wrong here?", "text_elements": [] },
                { "type": "image", "url": "data:image/png;base64,aW1n" },
                { "type": "image", "url": "data:image/jpeg;base64,anBlZw==" },
                {
                    "type": "skill",
                    "name": "caveman",
                    "path": "/home/u/.codex/skills/caveman/SKILL.md"
                },
            ]),
            "text, then each image in attachment order, then the skills"
        );
    }

    /// A supplement's image takes the same mapping: `turn/steer` carries the
    /// `input` array too, so the in-flight case from issue #1055 works.
    #[tokio::test]
    async fn a_supplement_steers_images_as_inline_image_parts() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .prompt(
                "thread-1",
                "first message",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
            )
            .await
            .expect("the first prompt");
        wait_for_live_turn(&client, "thread-1").await;

        client
            .steer(
                "thread-1",
                "and this screenshot",
                &[PromptFile {
                    mime: "image/png".into(),
                    data_base64: "aW1n".into(),
                    name: None,
                }],
                &[],
                None,
                None,
                None,
                Some("msg_cola_2"),
                false,
            )
            .await
            .expect("the image supplement steers");

        let steers = server.steer_params();
        assert_eq!(steers.len(), 1, "turn/steer, not a second turn/start");
        assert_eq!(
            steers[0]["input"],
            json!([
                { "type": "text", "text": "and this screenshot", "text_elements": [] },
                { "type": "image", "url": "data:image/png;base64,aW1n" },
            ]),
            "the steer carries the image the same way"
        );
        assert_eq!(server.turn_starts(), 1, "the supplement never starts a turn");
    }

    /// Codex's `UserInput` has no document/file variant, so a PDF (or text
    /// file) is refused **by name before** the turn starts, rather than being
    /// silently left out. The refusal is a pre-send validation failure, so no
    /// authorship marker may be left behind.
    #[tokio::test]
    async fn a_non_image_attachment_is_refused_before_the_turn_starts() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        let error = client
            .prompt(
                "thread-1",
                "[文件: report.pdf]",
                &[PromptFile {
                    mime: "application/pdf".into(),
                    data_base64: "JVBERi0=".into(),
                    name: Some("report.pdf".into()),
                }],
                &[],
                None,
                None,
                None,
                Some("msg_cola_pdf"),
            )
            .await
            .expect_err("a PDF has no codex input variant");

        let detail = error.to_string();
        assert!(detail.contains("image attachments only"), "{detail}");
        assert!(detail.contains("report.pdf"), "{detail}");
        assert_eq!(server.turn_starts(), 0, "nothing was submitted");
        assert!(
            client.authored.pending_kind("thread-1", "msg_cola_pdf").is_none(),
            "a pre-send refusal leaves no marker behind"
        );
    }

    /// The supplement path refuses a non-image the same way, before
    /// `turn/steer` — a failed supplement must cost no marker either.
    #[tokio::test]
    async fn a_supplement_refuses_a_non_image_attachment_before_the_steer() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .prompt(
                "thread-1",
                "first message",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
            )
            .await
            .expect("the first prompt");
        wait_for_live_turn(&client, "thread-1").await;

        let error = client
            .steer(
                "thread-1",
                "[文件: report.pdf]",
                &[PromptFile {
                    mime: "application/pdf".into(),
                    data_base64: "JVBERi0=".into(),
                    name: Some("report.pdf".into()),
                }],
                &[],
                None,
                None,
                None,
                Some("msg_cola_pdf"),
                false,
            )
            .await
            .expect_err("a PDF has no codex input variant");

        assert!(error.to_string().contains("report.pdf"));
        assert!(server.steer_params().is_empty(), "nothing was steered");
        assert_eq!(server.turn_starts(), 1, "no new turn either");
        assert!(
            client.authored.pending_kind("thread-1", "msg_cola_pdf").is_none(),
            "a pre-send refusal leaves no marker behind"
        );
    }

    /// Issue #1055's other half, matching the Codex TUI's own gate: when the
    /// `model/list` catalog says the model is text-only, the image is refused
    /// **before** the turn starts — Codex would otherwise replace it with a
    /// text fragment and the model would never see it.
    #[tokio::test]
    async fn an_image_prompt_is_refused_when_the_model_is_text_only() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a real thread");
        thread.model = Some("text-only".into());
        thread.model_provider = Some("custom".into());
        server.seed_thread(thread);
        server.set_models(vec![json!({
            "id": "text-only",
            "model": "text-only",
            "hidden": false,
            "inputModalities": ["text"],
            "supportedReasoningEfforts": [],
        })]);
        let client = connect(&url).await;
        settled(&client, "thread-1").await;
        assert_eq!(
            client.projections.model("thread-1").map(|held| held.model_id),
            Some("text-only".to_string()),
            "the gate has the thread's model fact to answer for"
        );

        let error = client
            .prompt(
                "thread-1",
                "[图片]",
                &[PromptFile {
                    mime: "image/png".into(),
                    data_base64: "aW1n".into(),
                    name: None,
                }],
                &[],
                None,
                None,
                None,
                Some("msg_cola_img"),
            )
            .await
            .expect_err("a text-only model cannot take the image");

        let detail = error.to_string();
        assert!(detail.contains("does not advertise image input"), "{detail}");
        assert!(detail.contains("text-only"), "{detail}");
        assert_eq!(server.turn_starts(), 0, "nothing was submitted");
        assert!(
            client.authored.pending_kind("thread-1", "msg_cola_img").is_none(),
            "a pre-send refusal leaves no marker behind"
        );
    }

    /// A supplement applies the same gate against the live turn's model fact,
    /// since a steer cannot change the model the running turn captured.
    #[tokio::test]
    async fn an_image_supplement_is_refused_when_the_model_is_text_only() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a real thread");
        thread.model = Some("text-only".into());
        thread.model_provider = Some("custom".into());
        server.seed_thread(thread);
        server.set_models(vec![json!({
            "id": "text-only",
            "model": "text-only",
            "hidden": false,
            "inputModalities": ["text"],
            "supportedReasoningEfforts": [],
        })]);
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        settled(&client, "thread-1").await;

        client
            .prompt(
                "thread-1",
                "first message",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
            )
            .await
            .expect("a text-only turn still accepts text");
        wait_for_live_turn(&client, "thread-1").await;

        let error = client
            .steer(
                "thread-1",
                "[图片]",
                &[PromptFile {
                    mime: "image/png".into(),
                    data_base64: "aW1n".into(),
                    name: None,
                }],
                &[],
                None,
                None,
                None,
                Some("msg_cola_img"),
                false,
            )
            .await
            .expect_err("the live turn's text-only model cannot take the image");

        assert!(error.to_string().contains("does not advertise image input"));
        assert!(server.steer_params().is_empty(), "nothing was steered");
        assert_eq!(server.turn_starts(), 1, "no new turn either");
        assert!(
            client.authored.pending_kind("thread-1", "msg_cola_img").is_none(),
            "a pre-send refusal leaves no marker behind"
        );
    }

    /// Ticket #881 acceptance 6: the record survives a restart. A second
    /// process builds a fresh connection and projection from the same state
    /// directory and still answers "cola's" for the earlier turn.
    #[tokio::test]
    async fn a_turn_cola_started_survives_a_restart() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");

        let first = connect_with(
            &url,
            crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens"),
        )
        .await;
        first
            .prompt("thread-1", "before the restart", &[], &[], None, None, None, None)
            .await
            .expect("the prompt submits");
        let transcript = wait_for_text(&first, "thread-1", "before the restart").await;
        let user_id = transcript
            .messages
            .iter()
            .find(|message| message.role == crate::backend::MessageRole::User)
            .map(|message| message.id.as_str().to_string())
            .expect("the user message");
        drop(first);

        // The restarted process: a fresh connection, the record reloaded from
        // disk, and the projection rebuilt from the server's persisted turns.
        let second = connect_with(
            &url,
            crate::codex::Authorship::open(path, "codex").expect("the record reloads"),
        )
        .await;
        let rebuilt = second.transcript("thread-1").await.expect("the rebuilt read");
        assert!(
            rebuilt
                .messages
                .iter()
                .any(|message| message.id.as_str() == user_id),
            "the restarted projection still carries the turn"
        );
        assert!(
            second.is_cola_authored(&user_id).await,
            "a restart must not report cola's own turn as external"
        );
    }

    /// The record is the only evidence, so an unusable file fails closed: every
    /// message is treated as cola's and the adapter says so loudly.
    #[tokio::test]
    async fn a_corrupt_authorship_record_never_reports_a_message_as_external() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");
        std::fs::write(&path, "{not json").expect("write a corrupt record");

        let authored = crate::codex::Authorship::open(path, "codex").expect("a corrupt file loads");
        let client = connect_with(&url, authored).await;
        assert!(
            client.is_cola_authored("item-anything").await,
            "an unusable record must not point External Message detection at cola's own turns"
        );
    }

    /// Ticket #881: a prompt that returns an already-active turn is folded into
    /// it (the spike's finding) — never a second turn — and the bound turn is
    /// recorded for the card to settle on.
    #[tokio::test]
    async fn a_prompt_that_folds_into_an_active_turn_binds_that_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let authored = crate::codex::Authorship::in_memory();
        let cola = connect_with(&url, authored).await;
        cola.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        // The user's own client starts the turn.
        let tui = connect(&url).await;
        tui.transcript("thread-1").await.expect("the TUI's subscription");
        tui.prompt("thread-1", "from the TUI", &[], &[], None, None, None, None)
            .await
            .expect("the TUI's prompt");
        wait_for_live_turn(&cola, "thread-1").await;
        let live = cola.projections.live_turn("thread-1").expect("a live turn");

        // cola's prompt while that turn runs folds into it.
        cola.prompt(
            "thread-1",
            "cola's addition",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_fold"),
        )
        .await
        .expect("the prompt is accepted");

        assert_eq!(
            cola.projections.live_turn("thread-1").as_deref(),
            Some(live.as_str()),
            "a fold never creates a second turn"
        );
        assert_eq!(server.turn_params("thread-1").len(), 2, "both prompts ran");
        let transcript = wait_for_text(&cola, "thread-1", "cola's addition").await;
        let tui_message = transcript
            .messages
            .iter()
            .find(|message| message.text().contains("from the TUI"))
            .expect("the TUI's message is in the same turn");
        assert_eq!(
            client_turn(&cola, tui_message.id.as_str()).as_deref(),
            Some(live.as_str()),
            "both messages belong to the one active turn"
        );
        assert!(
            cola.is_cola_authored(tui_message.id.as_str()).await,
            "the turn cola joined is now cola's turn (the protocol has no per-message author)"
        );
    }

    /// The turn a message belongs to, from the adapter's own projection.
    fn client_turn(client: &CodexClient, item_id: &str) -> Option<String> {
        client.projections.turn_of_item(item_id).map(|(_, turn)| turn)
    }

    /// Ticket #881 acceptance 3: a Supplement steers the in-flight turn
    /// (`turn/steer`, with the active turn's id as its precondition) instead of
    /// starting a new one, and the text appears once in the transcript.
    #[tokio::test]
    async fn a_supplement_steers_the_in_flight_turn_once() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .prompt(
                "thread-1",
                "first message",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
            )
            .await
            .expect("the first prompt");
        wait_for_live_turn(&client, "thread-1").await;
        let live = client.projections.live_turn("thread-1").expect("live");

        client
            .steer(
                "thread-1",
                "and also this",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_2"),
                false,
            )
            .await
            .expect("the supplement steers");

        let steers = server.steer_params();
        assert_eq!(steers.len(), 1, "turn/steer, not a second turn/start");
        assert_eq!(steers[0]["expectedTurnId"].as_str(), Some(live.as_str()));
        assert_eq!(steers[0]["input"][0]["text"], "and also this");
        assert_eq!(server.turn_starts(), 1, "the supplement never starts a turn");

        let transcript = wait_for_text(&client, "thread-1", "and also this").await;
        assert_eq!(
            transcript
                .messages
                .iter()
                .filter(|message| message.text().contains("and also this"))
                .count(),
            1,
            "the steered text appears exactly once"
        );
        assert_eq!(
            client.projections.live_turn("thread-1").as_deref(),
            Some(live.as_str()),
            "the steer lands in the same turn"
        );
    }

    /// ADR-0109 / ADR-0113: a Supplement must merge. With no live turn to
    /// steer, a merge-only steer is refused BEFORE anything is submitted — no
    /// `turn/steer`, no fallback `turn/start` — and the answer is the typed
    /// `RefusedNoLiveRun`, so the caller knows the message never landed and may
    /// re-route it.
    #[tokio::test]
    async fn a_merge_only_steer_refuses_instead_of_starting_a_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        let outcome = client
            .steer(
                "thread-1",
                "a supplement",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
                false,
            )
            .await
            .expect("a merge-only refusal is an answer, not an error");

        assert_eq!(
            outcome,
            crate::backend::SteerOutcome::RefusedNoLiveRun,
            "the caller is told the message was not submitted"
        );
        assert!(server.steer_params().is_empty(), "nothing was steered");
        assert_eq!(server.turn_starts(), 0, "no fallback turn/start was sent");
    }

    /// A caller that permits a start gets the fallback and is told the steer
    /// did not merge ([`SteerOutcome::StartedTurn`]), so it can own the run.
    #[tokio::test]
    async fn a_steer_allowed_to_start_reports_started_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        let outcome = client
            .steer(
                "thread-1",
                "a supplement",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_1"),
                true,
            )
            .await
            .expect("the fallback start is permitted");

        assert_eq!(outcome, crate::backend::SteerOutcome::StartedTurn);
        assert!(server.steer_params().is_empty(), "no live turn to steer");
        assert_eq!(server.turn_starts(), 1, "the fallback started a turn");
    }

    /// Ticket #881 acceptance 2: `/stop` interrupts the turn the projection
    /// observed, and the server's `interrupted` ending settles it — not an
    /// error, not a hang.
    #[tokio::test]
    async fn interrupting_sends_the_live_turn_and_settles_interrupted() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        client
            .prompt("thread-1", "a long run", &[], &[], None, None, None, None)
            .await
            .expect("the prompt");
        wait_for_live_turn(&client, "thread-1").await;
        let live = client.projections.live_turn("thread-1").expect("live");

        client.interrupt("thread-1").await.expect("the interrupt");

        let interrupts = server.interrupt_params();
        assert_eq!(interrupts.len(), 1);
        assert_eq!(interrupts[0]["threadId"], "thread-1");
        assert_eq!(
            interrupts[0]["turnId"].as_str(),
            Some(live.as_str()),
            "the interrupt names the observed live turn"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.live_turn("thread-1").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "an interrupted turn must settle, not hang live"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            client.session_status("thread-1", None).await.expect("status"),
            Some(SessionStatus::Idle),
            "an interrupted run is idle, never an error or a hang"
        );
        assert_eq!(server.live_turn("thread-1"), None);
    }

    /// An idle `/stop` is a no-op: there is no turn id to interrupt, and no
    /// request is sent.
    #[tokio::test]
    async fn interrupting_an_idle_thread_sends_nothing() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.interrupt("thread-1").await.expect("idle stop is a no-op");
        assert!(server.interrupt_params().is_empty());
    }

    /// Ticket #881 acceptance 4: `/compact` runs `thread/compact/start`, and
    /// the server's `contextCompaction` item is projected as the neutral
    /// Compaction the existing card path already renders — exactly once.
    #[tokio::test]
    async fn compact_runs_and_projects_the_compaction_once() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        client.compact("thread-1").await.expect("the compaction starts");

        assert_eq!(
            server.compact_params(),
            vec![json!({ "threadId": "thread-1" })],
            "thread/compact/start names the thread"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let transcript = client.transcript("thread-1").await.expect("read");
            let compactions: Vec<_> = transcript
                .messages
                .iter()
                .filter(|message| {
                    message
                        .parts
                        .iter()
                        .any(|part| matches!(part, crate::backend::Part::Compaction(_)))
                })
                .collect();
            if !compactions.is_empty() {
                assert_eq!(compactions.len(), 1, "one compaction item, one row");
                let crate::backend::Part::Compaction(fact) = &compactions[0].parts[0] else {
                    unreachable!()
                };
                assert_eq!(fact.status, crate::backend::CompactionStatus::Completed);
                assert_eq!(
                    fact.reason,
                    crate::backend::CompactionReason::Manual,
                    "a /compact-requested row is manual, not auto"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the compaction never reached the transcript"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A second read is not a second compaction (the projection dedupes on
        // the server's item id).
        let read = client.transcript("thread-1").await.expect("second read");
        assert_eq!(
            read.messages
                .iter()
                .filter(|message| {
                    message
                        .parts
                        .iter()
                        .any(|part| matches!(part, crate::backend::Part::Compaction(_)))
                })
                .count(),
            1
        );
    }

    /// Ticket #881 acceptance 5 (listing half): `/model` shows the server's
    /// catalog, paged, with each model's reasoning efforts as its variants.
    #[tokio::test]
    async fn list_models_pages_the_catalog_with_effort_variants() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(vec![
            json!({
                "id": "gpt-5.1-codex",
                "displayName": "GPT-5.1 Codex",
                "hidden": false,
                "supportedReasoningEfforts": [
                    { "reasoningEffort": "low", "description": "fast" },
                    { "reasoningEffort": "high", "description": "careful" }
                ],
                "defaultReasoningEffort": "high"
            }),
            json!({
                "id": "an-internal-model",
                "displayName": "Internal",
                "hidden": true,
                "supportedReasoningEfforts": [],
                "defaultReasoningEffort": "low"
            }),
        ]);
        server.set_model_page_size(1);
        let client = connect(&url).await;

        let providers = client.list_models().await;

        assert_eq!(providers.len(), 1, "one neutral provider bucket");
        assert_eq!(providers[0].provider, "codex");
        assert_eq!(
            providers[0]
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-5.1-codex"],
            "a hidden model is not offered"
        );
        assert_eq!(providers[0].models[0].variants, ["low", "high"]);
        assert_eq!(
            server.model_list_calls(),
            2,
            "the catalog is paged to the end, not read as its first page"
        );
    }

    /// The `/model` surface has exactly one 「模型」 scope (#931): the built-in
    /// catalog, the config default and the current channel's probed models.
    /// Callback values name that channel — never a bare id, never a pair — and
    /// a stale `provider` scope request still gets the same one page.
    #[test]
    fn codex_has_one_model_page_for_the_current_provider() {
        use crate::backend::types::{ChangeScope, ModelSelection, ModelSurfaceQuery};

        let providers = vec![ProviderModels {
            provider: MODEL_PROVIDER.to_string(),
            models: vec![ModelOption {
                id: "gpt-5.1-codex".into(),
                variants: vec!["low".into(), "high".into()],
                ..Default::default()
            }],
        }];
        let mut config = crate::codex::model_surface::CodexModelConfig {
            model_provider: Some("opencode-go".into()),
            ..Default::default()
        };
        config
            .providers
            .push(crate::codex::model_surface::ConfiguredProvider {
                id: "opencode-go".into(),
                name: "OpenCode Go".into(),
                base_url: None,
                token: None,
                env_key: Some("OPENCODE_KEY".into()),
                mixed_layers: false,
            });
        let mut probes = std::collections::HashMap::new();
        probes.insert(
            "opencode-go".into(),
            crate::codex::model_surface::ProbeOutcome::Models(vec!["gpt-5.1-codex".into()]),
        );
        let query = ModelSurfaceQuery {
            session_id: Some("thread-1"),
            directory: Some("/work/cola"),
            current: Some(ModelSelection {
                label: "opencode-go/gpt-6-luna@high".into(),
                reference: "opencode-go/gpt-6-luna".into(),
            }),
            ..Default::default()
        };

        // The root page, and a stale `provider` drill alike: one page.
        for scope in [None, Some("provider")] {
            let query = ModelSurfaceQuery {
                scope,
                ..query.clone()
            };
            let surface = crate::codex::model_surface::build_surface(
                &providers,
                &config,
                &probes,
                Some("opencode-go"),
                &query,
            );
            assert_eq!(surface.scopes.len(), 1, "one scope, no provider page");
            assert_eq!(
                surface.current.as_ref().map(|c| c.label.as_str()),
                Some("opencode-go/gpt-6-luna@high")
            );
            let model = &surface.scopes[0];
            assert_eq!(model.id, "model");
            assert_eq!(model.title, "模型");
            assert_eq!(model.changeable, ChangeScope::ThisTurn);
            assert_eq!(model.pick, crate::backend::types::PickKind::Model);
            assert!(
                model
                    .options
                    .iter()
                    .all(|option| option.pick.is_none() && !option.disabled),
                "no drill or pair rows: {:?}",
                model.options
            );

            let catalog_row = model
                .options
                .iter()
                .find(|option| option.group.as_deref() == Some(crate::codex::model_surface::CATALOG_GROUP))
                .expect("the built-in catalog");
            assert_eq!(catalog_row.callback_value(), "opencode-go/gpt-5.1-codex");

            let probed = model
                .options
                .iter()
                .find(|option| option.group.as_deref() == Some("OpenCode Go（/models）"))
                .expect("the current provider's probed group");
            assert_eq!(probed.id, "gpt-5.1-codex");
            assert_eq!(probed.callback_value(), "opencode-go/gpt-5.1-codex");

            assert!(
                model.free_text.as_deref().unwrap().contains("opencode-go/<id>"),
                "the hand-write hint names the current channel"
            );
            let note = model.note.as_deref().expect("the config-fact note");
            assert_eq!(
                note.matches(crate::codex::model_surface::PROVIDER_RULE_NOTE)
                    .count(),
                1,
                "the config fact appears exactly once: {note}"
            );
            assert!(note.contains("model_provider") && note.contains("重启 daemon"));
        }
    }

    /// An empty catalog still degrades with a note and the hand-write hint —
    /// never a blank card.
    #[test]
    fn model_surface_degrades_to_a_note_and_hint() {
        use crate::backend::types::ModelSurfaceQuery;

        let surface = model_surface_from_catalog(&[], &ModelSurfaceQuery::default());
        let scope = &surface.scopes[0];
        assert!(scope.options.is_empty(), "nothing to select");
        let note = scope.note.as_deref().unwrap();
        assert!(note.contains("没有可用模型"), "note: {note}");
        assert!(
            note.contains(crate::codex::model_surface::PROVIDER_RULE_NOTE),
            "the config fact still shows: {note}"
        );
        assert!(scope.free_text.is_some(), "the hand-write hint stays");
    }

    /// Before the daemon is attached the card names that reason instead of
    /// rendering an empty "no models" list (a brand-new chat's `/model`).
    #[test]
    fn an_unattached_codex_client_says_so_instead_of_no_models() {
        use crate::backend::types::ModelSurfaceQuery;

        let surface = unattached_surface(&ModelSurfaceQuery::default());
        let scope = &surface.scopes[0];
        assert!(scope.options.is_empty());
        assert!(
            scope.note.as_deref().unwrap_or_default().contains("daemon"),
            "the note names the connection: {:?}",
            scope.note
        );
        assert!(surface.current.is_none());
    }

    /// Issue #908: after `/think high` the current-model line keeps the level,
    /// even though the thread read carries none: the label is the thread's pair
    /// plus the **resolved selection's** variant.
    #[tokio::test]
    async fn the_current_line_keeps_the_resolved_think_level() {
        use crate::backend::types::{ModelSelection, ModelSurfaceQuery};

        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        server.set_thread_model("thread-1", Some("gpt-custom"), Some("openai"));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        let surface = Backend::model_surface(
            &client,
            ModelSurfaceQuery {
                session_id: Some("thread-1"),
                directory: Some("/work/cola"),
                current: Some(ModelSelection {
                    label: "codex/gpt-custom@high".into(),
                    reference: "codex/gpt-custom".into(),
                }),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            surface.current.as_ref().map(|current| current.label.as_str()),
            Some("openai/gpt-custom@high"),
            "the thread's pair plus the resolved `/think` level"
        );
    }

    /// Issue #908: a model the bridge recorded but the thread has not run yet is
    /// **not** the current line. The current line is the thread's own pair; the
    /// recorded one is shown as 待应用, so the footer and the card agree.
    #[tokio::test]
    async fn a_recorded_model_is_pending_not_current() {
        use crate::backend::types::{ModelSelection, ModelSurfaceQuery};

        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        let surface = Backend::model_surface(
            &client,
            ModelSurfaceQuery {
                session_id: Some("thread-1"),
                directory: Some("/work/cola"),
                current: Some(ModelSelection {
                    label: "deepseek/deepseek-v4-pro".into(),
                    reference: "deepseek/deepseek-v4-pro".into(),
                }),
                pending: Some("deepseek/deepseek-v4-pro"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            surface.current.as_ref().map(|current| current.reference.as_str()),
            Some("openai/gpt-5.1-codex"),
            "the current line is the thread's pair"
        );
        let note = surface.scopes[0].note.as_deref().unwrap_or_default();
        assert!(
            note.contains("待应用") && note.contains("deepseek/deepseek-v4-pro"),
            "the recorded pair is shown separately: {note}"
        );
    }

    /// The wired surface: `config/read` supplies providers and the config
    /// default; a provider with a token is probed against its own `/models`; a
    /// second open inside the TTL reuses that answer. A `[profiles.*]` table in
    /// the same layer is ignored.
    #[tokio::test]
    async fn model_surface_wires_config_read_and_per_provider_probes() {
        use crate::backend::types::{ModelSelection, ModelSurfaceQuery};

        let probed = crate::test_http::TestHttpServer::start().await;
        probed.route(
            "GET",
            "/v1/models",
            200,
            r#"{"data":[{"id":"deepseek-flash"},{"id":"deepseek-v4-pro"}]}"#,
        );
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(vec![json!({
            "id": "gpt-5.1-codex",
            "hidden": false,
            "supportedReasoningEfforts": [],
        })]);
        server.set_config_read(json!({
            "config": {},
            "layers": [{
                "name": { "type": "user" },
                "version": "v1",
                "config": {
                    "model": "gpt-5.1-codex",
                    "model_provider": "deepseek",
                    "model_providers": {
                        "deepseek": {
                            "name": "DeepSeek",
                            "base_url": format!("{}/v1", probed.base_url()),
                            "experimental_bearer_token": "sentinel-wired-token"
                        },
                        "opencode-go": {
                            "name": "OpenCode Go",
                            "base_url": "http://127.0.0.1:1/v1",
                            "env_key": "OPENCODE_KEY"
                        }
                    },
                    "profiles": {
                        "fast": { "model": "deepseek-v4-pro", "model_provider": "deepseek" }
                    }
                }
            }]
        }));
        let client = connect(&url).await;

        let query = || ModelSurfaceQuery {
            session_id: Some("thread-1"),
            directory: Some("/work/cola"),
            current: Some(ModelSelection {
                label: "opencode-go/gpt-6-luna".into(),
                reference: "opencode-go/gpt-6-luna".into(),
            }),
            ..Default::default()
        };
        let surface = Backend::model_surface(&client, query()).await;

        assert_eq!(server.config_read_calls(), 1);
        let params = server.config_read_params();
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["includeLayers"], true, "layers are required");
        assert_eq!(params[0]["cwd"], "/work/cola", "the project scope is resolved");
        assert_eq!(probed.request_count(), 1);
        assert_eq!(surface.scopes.len(), 1, "one scope per page");
        let model = &surface.scopes[0];
        assert_eq!(
            model
                .options
                .iter()
                .filter(|option| option.group.as_deref() == Some(crate::codex::model_surface::CATALOG_GROUP))
                .count(),
            1,
            "the catalog keeps its own group"
        );
        // The current channel is the config provider (`deepseek`): its probed
        // models are on the one page, named `<provider>/<model>` and carrying
        // no `provider` callback field (#931).
        let probed_rows: Vec<&ModelOption> = model
            .options
            .iter()
            .filter(|option| option.group.as_deref() == Some("DeepSeek（/models）"))
            .collect();
        assert_eq!(
            probed_rows.len(),
            2,
            "the current provider's probed models: {:?}",
            model.options
        );
        assert_eq!(probed_rows[0].callback_value(), "deepseek/deepseek-flash");
        assert_eq!(probed_rows[1].callback_value(), "deepseek/deepseek-v4-pro");
        assert!(probed_rows.iter().all(|option| !option.disabled));
        assert!(
            !model.options.iter().any(|option| option
                .group
                .as_deref()
                .is_some_and(|group| group.contains("OpenCode Go"))),
            "a provider this daemon is not on contributes no group"
        );
        assert!(
            !model
                .options
                .iter()
                .any(|option| option.display_label().contains("fast")),
            "a [profiles.*] table contributes no row"
        );
        assert!(
            model.note.as_deref().is_none_or(|note| !note.contains("env_key")),
            "no probe prose on the model page: {:?}",
            model.note
        );
        let note = model.note.as_deref().unwrap();
        assert!(
            note.contains("model_provider") && note.contains("重启 daemon"),
            "the config fact is stated once: {note}"
        );
        assert!(
            !model.options.iter().any(|option| option.pick.is_some()),
            "no drill row: {:?}",
            model.options
        );

        // A second open within the cache TTL: another `config/read` and
        // catalog read, but no second `/models` request.
        let again = Backend::model_surface(&client, query()).await;
        assert_eq!(again.scopes.len(), 1);
        assert_eq!(probed.request_count(), 1, "the probe answer was cached");

        // The config fact is cached for the read's own directory only: another
        // project's pick must see "unknown", never this project's provider.
        assert_eq!(
            Backend::configured_provider(&client, "/work/cola"),
            Some("deepseek".to_string()),
            "the read's directory keeps its provider"
        );
        assert_eq!(
            Backend::configured_provider(&client, "/work/other"),
            None,
            "another directory is unknown"
        );
    }

    /// The cache is keyed by exact directory, drops directory-less reads, keeps
    /// its bounded set warm for repeats (spec #930). Attachment invalidation
    /// replaces the Arc rather than mutating this cache in place.
    #[test]
    fn configured_provider_facts_are_directory_scoped() {
        let fact = ConfiguredProviderFact::default();
        fact.record(Some("/work/a"), Some("openai"));
        fact.record(Some("/work/b"), Some("deepseek"));
        assert_eq!(fact.get("/work/a"), Some("openai".to_string()));
        assert_eq!(fact.get("/work/b"), Some("deepseek".to_string()));
        assert_eq!(fact.get("/work/c"), None, "unattributed is unknown");
        assert_eq!(fact.get(""), None, "an empty directory is unknown");

        // A read outside a directory cannot be attributed to any project.
        fact.record(None, Some("openai"));
        assert_eq!(fact.get("/work/c"), None);
        // A failed read writes nothing.
        fact.record(Some("/work/a"), None);
        assert_eq!(
            fact.get("/work/a"),
            Some("openai".to_string()),
            "a failed read keeps the last known fact for that directory"
        );
    }

    /// The cap evicts the coldest directory, never another directory's fact.
    #[test]
    fn configured_provider_facts_are_bounded() {
        let fact = ConfiguredProviderFact::default();
        for index in 0..MAX_CONFIGURED_PROVIDER_DIRECTORIES {
            fact.record(Some(&format!("/work/{index}")), Some("openai"));
        }
        // Touch the first entry, then add one more: the coldest is now index 1.
        fact.record(Some("/work/0"), Some("openai"));
        fact.record(Some("/work/last"), Some("openai"));
        assert_eq!(
            fact.by_directory.lock().expect("configured provider facts").len(),
            MAX_CONFIGURED_PROVIDER_DIRECTORIES,
            "the fact cache must remain capped"
        );
        assert_eq!(fact.get("/work/0"), Some("openai".to_string()));
        assert_eq!(fact.get("/work/1"), None, "the coldest entry was evicted");
        assert_eq!(fact.get("/work/last"), Some("openai".to_string()));
    }

    /// The context-free read (`/think`'s variant lookup: no session, no
    /// directory) is answered from the catalog alone, so a pick callback never
    /// waits on config or a provider.
    #[tokio::test]
    async fn model_surface_variant_lookup_skips_config_and_probes() {
        let probed = crate::test_http::TestHttpServer::start().await;
        probed.route("GET", "/v1/models", 200, r#"{"data":[{"id":"one"}]}"#);
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(vec![
            json!({ "id": "gpt-5.1-codex", "supportedReasoningEfforts": [] }),
        ]);
        server.set_config_read(json!({
            "layers": [{
                "name": { "type": "user" },
                "version": "v1",
                "config": {
                    "model_providers": {
                        "deepseek": {
                            "name": "DeepSeek",
                            "base_url": format!("{}/v1", probed.base_url()),
                            "experimental_bearer_token": "sentinel-fast-token"
                        }
                    }
                }
            }]
        }));
        let client = connect(&url).await;

        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                catalog_only: true,
                ..Default::default()
            },
        )
        .await;

        assert!(
            surface.scopes[0]
                .options
                .iter()
                .any(|option| option.id == "gpt-5.1-codex")
        );
        assert_eq!(server.config_read_calls(), 0, "the cheap read never asks config");
        assert_eq!(probed.request_count(), 0, "and never probes a provider");
    }

    /// A Pending Session's card read has a directory but no session id. Only
    /// `/think`'s explicit `catalog_only` read skips config; a card read keeps
    /// it, names the config provider in every value, and a cold cache must not
    /// start a probe on a callback. There is no provider row or page any more
    /// (#931), even when a stale `provider` scope is requested.
    #[tokio::test]
    async fn a_pending_sessions_cold_card_read_names_the_config_provider() {
        let probed = crate::test_http::TestHttpServer::start().await;
        probed.route("GET", "/v1/models", 200, r#"{"data":[{"id":"one"}]}"#);
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(vec![
            json!({ "id": "gpt-5.1-codex", "supportedReasoningEfforts": [] }),
        ]);
        server.set_config_read(json!({
            "config": {},
            "layers": [{
                "name": { "type": "user" },
                "version": "v1",
                "config": {
                    "model_provider": "deepseek",
                    "model_providers": {
                        "deepseek": {
                            "name": "DeepSeek",
                            "base_url": format!("{}/v1", probed.base_url()),
                            "experimental_bearer_token": "sentinel-drilled-token"
                        },
                        "opencode-go": { "name": "OpenCode Go" }
                    },
                    // A `[profiles.*]` table is ignored (spec #922).
                    "profiles": {
                        "fast": { "model": "deepseek-v4-pro", "model_provider": "deepseek" }
                    }
                }
            }]
        }));
        let client = connect(&url).await;

        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                directory: Some("/work/cola"),
                // A stale drill request must not resurrect the provider page.
                scope: Some("provider"),
                // A card callback; 2 s mirrors the bridge's ack budget without
                // naming the Feishu layer here.
                ack_budget: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(
            server.config_read_calls(),
            1,
            "a card page reads config even without a session id"
        );
        assert_eq!(
            probed.request_count(),
            0,
            "a callback read never starts a probe on a cold cache"
        );
        assert_eq!(surface.scopes.len(), 1, "one model page");
        let page = &surface.scopes[0];
        assert_eq!(page.id, "model");
        assert_eq!(
            page.changeable,
            crate::backend::types::ChangeScope::ThisTurn,
            "a model pick is per-turn; the provider is a config fact"
        );
        assert!(
            page.options
                .iter()
                .all(|option| !option.disabled && option.pick.is_none()),
            "no status row or drill: {:?}",
            page.options
        );
        let catalog_row = page
            .options
            .iter()
            .find(|option| option.group.as_deref() == Some(crate::codex::model_surface::CATALOG_GROUP))
            .expect("the built-in catalog");
        assert_eq!(catalog_row.callback_value(), "deepseek/gpt-5.1-codex");
        assert!(
            !page
                .options
                .iter()
                .any(|option| option.display_label().contains("fast")),
            "a [profiles.*] table contributes no row"
        );
        let note = page.note.as_deref().unwrap();
        assert!(note.contains("model_provider") && note.contains("重启 daemon"));
        let params = server.config_read_params();
        assert_eq!(params[0]["includeLayers"], true);
        assert_eq!(params[0]["cwd"], "/work/cola");
    }

    /// A card-callback read (`ack_budget = Some`) is bounded: a stalled config
    /// read is abandoned at the callback slice of `CARD_ACK_BUDGET` (600 ms),
    /// not at the root page's 2 s, and probes are not started. The model page
    /// then says config was unreadable instead of hanging the ack.
    #[tokio::test]
    async fn a_callback_config_read_is_bounded_by_the_ack_budget() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_config_read_delay(Duration::from_secs(5));
        let client = connect(&url).await;

        let started = Instant::now();
        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                directory: Some("/work/cola"),
                // A card callback; 2 s mirrors the bridge's ack budget without
                // naming the Feishu layer here.
                ack_budget: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(server.config_read_calls(), 1, "the read was sent");
        assert!(
            elapsed < Duration::from_millis(600) + Duration::from_secs(3),
            "a callback read took {elapsed:?}; the 600ms slice plus test-runner \
             scheduling exceeded it"
        );
        assert!(
            elapsed >= Duration::from_millis(600),
            "the callback read should wait for its 600ms config slice, took {elapsed:?}"
        );
        let note = surface.scopes[0].note.as_deref().unwrap_or_default();
        assert!(note.contains("读不到 config"), "note: {note}");
    }

    /// A stalled `model/list` is bounded by the same callback slice, and the
    /// page still renders: provider options, the degraded model note and the
    /// hand-write hint, never an empty card or a call past the ack budget.
    #[tokio::test]
    async fn a_stalled_model_list_is_bounded_by_the_callback_budget() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.silence_next_model_list();
        server.set_config_read(json!({
            "config": {},
            "layers": [{
                "name": { "type": "user" },
                "version": "v1",
                "config": {
                    "model_providers": { "deepseek": { "name": "DeepSeek" } },
                    "profiles": {
                        "fast": { "model": "deepseek-v4-pro", "model_provider": "deepseek" }
                    }
                }
            }]
        }));
        let client = connect(&url).await;

        let started = Instant::now();
        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                directory: Some("/work/cola"),
                ack_budget: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(
            server.model_list_calls(),
            1,
            "the stalled page was attempted once, then the deadline stopped the loop"
        );
        assert!(
            elapsed < Duration::from_millis(600) + Duration::from_secs(3),
            "a stalled catalog took {elapsed:?}; the bounded read plus test-runner \
             scheduling exceeded it"
        );
        assert!(
            elapsed >= Duration::from_millis(150),
            "the stalled page should wait for the request bound, took {elapsed:?}"
        );
        assert!(
            surface.scopes[0].options.is_empty(),
            "no profile pair is invented while the catalog stalls: {:?}",
            surface.scopes[0].options
        );
        assert!(
            surface.scopes[0]
                .note
                .as_deref()
                .is_some_and(|note| note.contains("没有可用模型")),
            "the page says there is no available model: {:?}",
            surface.scopes[0].note
        );
        assert!(
            surface.scopes[0].free_text.is_some(),
            "the hand-write hint survives a stalled catalog"
        );
    }

    /// A paginated catalog read stops at its callback slice and keeps the page
    /// it already read: the loop re-checks the deadline before every page, so
    /// the partial catalog and the hand-write hint still render.
    ///
    /// The clock is injected (issue #958): it starts a day out — no real tokio
    /// timer can fire inside the test — and jumps past the deadline once page 1
    /// has been requested. The 3 s budget leaves a 1.6 s slice, so page 1 sits
    /// inside it and page 2 is past it. No wall-clock value decides anything
    /// here; a broken deadline check would page through the whole catalog and
    /// the call count would say so.
    #[tokio::test]
    async fn the_catalog_deadline_stops_between_pages_and_keeps_what_it_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(
            (0..100)
                .map(|index| json!({ "id": format!("model-{index}"), "supportedReasoningEfforts": [] }))
                .collect(),
        );
        server.set_model_page_size(1);
        let client = connect(&url).await;

        let base = tokio::time::Instant::now() + Duration::from_secs(24 * 60 * 60);
        // Keyed to the requests the server saw, not to how many times
        // production happens to read its clock: before page 1's request the
        // clock sits at `base`; once page 1 is in flight it is past the slice.
        let clock = || {
            if server.model_list_calls() == 0 {
                base
            } else {
                base + Duration::from_secs(2)
            }
        };

        let surface = client
            .model_surface_at(
                crate::backend::types::ModelSurfaceQuery {
                    directory: Some("/work/cola"),
                    ack_budget: Some(Duration::from_secs(3)),
                    ..Default::default()
                },
                clock,
            )
            .await;

        assert_eq!(
            server.model_list_calls(),
            1,
            "page 1 was read; the deadline stopped the loop before page 2"
        );
        assert!(
            surface
                .scopes
                .iter()
                .flat_map(|scope| scope.options.iter())
                .any(|option| option.id == "model-0"),
            "the page that landed is shown, not discarded"
        );
        assert!(
            surface.scopes[0].free_text.is_some(),
            "the page still offers the hand-write hint"
        );
    }

    /// A page is cut by the earlier of the read's slice and its own bound: a
    /// callback slice shorter than [`CATALOG_REQUEST_TIMEOUT`] wins, and a long
    /// slice still caps a single request. This is the `deadline.min(…)` that the
    /// `cfg(test)` request bound would otherwise mask (issue #958).
    #[test]
    fn a_page_is_cut_by_the_earlier_of_the_slice_and_its_own_bound() {
        let now = tokio::time::Instant::from_std(Instant::now());
        let slice = now + Duration::from_millis(600);
        assert_eq!(
            page_request_deadline(slice, now, Duration::from_secs(2)),
            slice,
            "the callback slice is earlier than the request bound"
        );
        assert_eq!(
            page_request_deadline(now + Duration::from_secs(10), now, Duration::from_millis(200)),
            now + Duration::from_millis(200),
            "the request bound is earlier than a long slice"
        );
    }

    /// A catalog read whose deadline has already passed sends NO page request:
    /// the page loop's bound is checked before its first page, so a callback
    /// budget bounds the read itself and not merely each request (issue #958).
    /// The contrast is a live deadline below, which does send one — both halves
    /// run on an injected clock, so no span decides them.
    #[tokio::test]
    async fn an_expired_catalog_deadline_sends_no_page_request() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_models(
            (0..100)
                .map(|index| json!({ "id": format!("model-{index}"), "supportedReasoningEfforts": [] }))
                .collect(),
        );
        server.set_model_page_size(1);
        let client = connect(&url).await;

        let models = client.list_models_within(Some(tokio::time::Instant::now())).await;
        assert!(
            models.is_empty(),
            "an expired budget reads no catalog: {models:?}"
        );
        assert_eq!(
            server.model_list_calls(),
            0,
            "the deadline is checked before the first page is requested"
        );

        // The same page loop with its deadline still ahead does request pages.
        // The clock stays below a day-out deadline, so only the loop's own
        // check decides — and its request timer is a day away too.
        server.set_model_page_size(200);
        let base = tokio::time::Instant::now() + Duration::from_secs(24 * 60 * 60);
        let models = client
            .list_models_page_loop(base, || base - Duration::from_secs(1))
            .await;
        assert!(!models.is_empty(), "a live deadline serves the catalog");
        assert!(
            server.model_list_calls() > 0,
            "a live deadline is not cut before its first page"
        );
    }

    /// A model on a later catalog page still resolves its variants when the
    /// earlier pages are slow — the validation read has no ack slice, so it is
    /// never truncated before the target's page.
    #[tokio::test]
    async fn a_later_catalog_page_resolves_variants_without_an_ack_budget() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let models: Vec<Value> = (0..6)
            .map(|index| {
                let efforts = if index == 4 {
                    json!([{ "reasoningEffort": "high" }])
                } else {
                    json!([])
                };
                json!({ "id": format!("model-{index}"), "supportedReasoningEfforts": efforts })
            })
            .collect();
        server.set_models(models);
        server.set_model_page_size(1);
        // Slow enough to span many requests, fast enough that test-runner
        // scheduling cannot trip the per-request bound.
        server.set_model_list_delay(Duration::from_millis(50));
        let client = connect(&url).await;

        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                catalog_only: true,
                // The validation read: no budget, so every page is read.
                ..Default::default()
            },
        )
        .await;

        let model = surface.scopes[0]
            .options
            .iter()
            .find(|option| option.id == "model-4")
            .expect("the later page's model is in the catalog");
        assert_eq!(model.variants, ["high"]);
    }

    /// A validation read has no ack slice, but it is still finite: a silent
    /// `model/list` stops at the request bound and the catalog is unknown
    /// (empty plus the normal note), not a hung pick.
    #[tokio::test]
    async fn a_silent_catalog_validation_read_is_bounded() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.silence_next_model_list();
        let client = connect(&url).await;

        let started = Instant::now();
        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                catalog_only: true,
                // The validation read: no ack budget, still finite.
                ..Default::default()
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(server.model_list_calls(), 1);
        assert!(
            elapsed < Duration::from_millis(200) + Duration::from_secs(3),
            "a silent catalog held the validation read for {elapsed:?}"
        );
        assert!(
            surface.scopes[0].options.is_empty(),
            "an unknown catalog leaves no rows"
        );
        assert!(
            surface.scopes[0].note.is_some(),
            "the degraded catalog still renders its note"
        );
    }

    /// The `/think` variant lookup's `catalog_only` shape is bounded too: it
    /// sends a callback budget, so a stalled catalog cannot hold the pick.
    #[tokio::test]
    async fn a_stalled_catalog_only_variant_lookup_is_bounded() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.silence_next_model_list();
        let client = connect(&url).await;

        let started = Instant::now();
        let surface = Backend::model_surface(
            &client,
            crate::backend::types::ModelSurfaceQuery {
                catalog_only: true,
                ack_budget: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(server.model_list_calls(), 1);
        assert!(
            elapsed < Duration::from_millis(600) + Duration::from_secs(3),
            "the variant lookup took {elapsed:?}; the bounded read plus \
             test-runner scheduling exceeded it"
        );
        assert!(
            elapsed >= Duration::from_millis(150),
            "the lookup should wait for the request bound, took {elapsed:?}"
        );
        // Degrades to the empty-page note + hint, never a failed read.
        assert!(surface.scopes[0].options.is_empty());
        assert!(surface.scopes[0].note.is_some());
        assert!(surface.scopes[0].free_text.is_some());
    }

    /// A neutral `codex/<id>` pick (catalog, config default or provider row)
    /// reaches the next `turn/start` as its bare model id — the provider is a
    /// creation fact, not a per-turn protocol field.
    #[tokio::test]
    async fn a_neutral_model_pick_rides_the_next_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        // `codex/deepseek-v4-pro` is the neutral ref a catalog/default row
        // sends; the bridge parses it into this ModelInfo.
        let model = ModelInfo {
            id: "deepseek-v4-pro".into(),
            provider_id: "codex".into(),
            variant: None,
        };
        client
            .prompt("thread-1", "run it", &[], &[], Some(&model), None, None, None)
            .await
            .expect("the prompt");
        let params = server.turn_params("thread-1");
        assert_eq!(params[0]["model"], "deepseek-v4-pro");
        assert_eq!(
            params[0].get("modelProvider"),
            None,
            "turn/start has no provider field; the thread's provider stays put"
        );
    }

    /// Ticket #881 acceptance 5 (skills half): `/skill` lists what the server
    /// advertises, and a pick reaches the next turn as the protocol's `skill`
    /// input (which needs the path the neutral DTO does not carry).
    #[tokio::test]
    async fn a_skill_pick_reaches_the_next_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        server.set_skills(vec![json!({
            "name": "caveman",
            "description": "Ultra-compressed communication mode.",
            "path": "/home/u/.codex/skills/caveman/SKILL.md",
            "scope": "user",
            "enabled": true,
            "pluginId": null,
        })]);
        let client = connect(&url).await;

        let skills = client.list_skills(Some("/work/cola")).await;
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "caveman", "Codex's identity is the name");
        assert_eq!(skills[0].name, "caveman");
        assert_eq!(
            skills[0].description.as_deref(),
            Some("Ultra-compressed communication mode.")
        );
        assert_eq!(skills[0].content, None, "the list route carries no body to fold");

        client
            .prompt(
                "thread-1",
                "explain this",
                &[],
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("the prompt submits with the skill");

        let params = server.turn_params("thread-1");
        assert_eq!(
            params[0]["input"][1],
            json!({ "type": "skill", "name": "caveman", "path": "/home/u/.codex/skills/caveman/SKILL.md" })
        );
    }

    /// A skill the last list did not name is a named error, never a silently
    /// dropped request (the model would answer without it).
    #[tokio::test]
    async fn an_unknown_skill_fails_the_prompt_by_name_and_leaves_no_marker() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        let error = client
            .prompt(
                "thread-1",
                "x",
                &[],
                &[PromptSkill {
                    id: "never-listed".into(),
                    name: "never-listed".into(),
                }],
                None,
                None,
                None,
                Some("msg_cola_never"),
            )
            .await
            .expect_err("an unknown skill is refused");
        assert!(error.to_string().contains("never-listed"), "{error}");
        // Finding 2: a pre-send validation failure must not leave a marker
        // that would suppress a later external turn on the thread.
        assert!(!client.authored.is_pending("thread-1"));
        assert!(
            !client
                .authored
                .is_pending_submission("thread-1", "msg_cola_never")
        );

        // A turn the user's own client starts afterwards is external.
        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-tui", "status": "inProgress", "startedAt": 5 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-tui",
                    "startedAtMs": 5_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-tui",
                        "clientId": null,
                        "content": [{ "type": "text", "text": "from the TUI", "textElements": [] }],
                    },
                }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        wait_for_text(&client, "thread-1", "from the TUI").await;
        assert!(
            !client.is_cola_authored("item-tui").await,
            "a failed pre-send validation must not vouch for a later external turn"
        );
    }

    /// Finding 4: a skill deleted between two lists must stop resolving, so the
    /// prompt fails by name instead of sending a stale path. A name present in
    /// two directories is ambiguous until the session's own directory answers.
    #[tokio::test]
    async fn a_skill_that_disappears_between_lists_is_refused() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.set_skills(vec![json!({
            "name": "caveman",
            "description": "Brief mode",
            "path": "/work/cola/.codex/skills/caveman/SKILL.md",
            "scope": "repo",
            "enabled": true,
            "pluginId": null,
        })]);
        let client = connect(&url).await;
        assert_eq!(client.list_skills(Some("/work/cola")).await.len(), 1);

        server.set_skills(vec![json!({
            "name": "caveman",
            "description": "Brief mode",
            "path": "/work/other/.codex/skills/caveman/SKILL.md",
            "scope": "repo",
            "enabled": true,
            "pluginId": null,
        })]);
        assert_eq!(client.list_skills(Some("/work/other")).await.len(), 1);
        assert_eq!(
            client.skills.path_of("caveman", Some("/work/cola")).as_deref(),
            Some("/work/cola/.codex/skills/caveman/SKILL.md"),
            "the session's own directory answers first"
        );
        assert_eq!(
            client.skills.path_of("caveman", Some("/work/other")).as_deref(),
            Some("/work/other/.codex/skills/caveman/SKILL.md")
        );
        assert!(
            client.skills.path_of("caveman", None).is_none(),
            "without a directory no skill resolves, however many scopes agree"
        );

        // The session's own skill vanishes: the other project's skill is NOT a
        // substitute, even as the only remaining scope.
        server.set_skills(Vec::new());
        assert!(
            client.list_skills(Some("/work/cola")).await.is_empty(),
            "the vanished scope is replaced"
        );
        assert!(
            client.skills.path_of("caveman", Some("/work/cola")).is_none(),
            "another directory's skill is never substituted"
        );
        assert_eq!(
            client.skills.path_of("caveman", Some("/work/other")).as_deref(),
            Some("/work/other/.codex/skills/caveman/SKILL.md"),
            "the other directory still resolves its own"
        );
        assert!(client.list_skills(Some("/work/other")).await.is_empty());
        assert!(
            client.skills.path_of("caveman", Some("/work/cola")).is_none(),
            "a vanished skill is not resolved from a stale path"
        );
        let error = client
            .prompt(
                "thread-1",
                "be brief",
                &[],
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("the deleted skill is refused");
        assert!(error.to_string().contains("caveman"), "{error}");
    }

    /// Finding 5: the prompt resolves a skill in the session's own directory,
    /// so a same-named skill advertised for another project is never sent.
    #[tokio::test]
    async fn a_skill_resolves_in_the_sessions_own_directory() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/other",
            "a real thread",
        ));
        let skill = |path: &str| {
            json!({
                "name": "caveman",
                "description": "Brief mode",
                "path": path,
                "scope": "repo",
                "enabled": true,
                "pluginId": null,
            })
        };
        let client = connect(&url).await;
        server.set_skills(vec![skill("/work/cola/.codex/skills/caveman/SKILL.md")]);
        client.list_skills(Some("/work/cola")).await;
        server.set_skills(vec![skill("/work/other/.codex/skills/caveman/SKILL.md")]);
        client.list_skills(Some("/work/other")).await;
        // Adopting the thread teaches the adapter its cwd.
        client.transcript("thread-1").await.expect("subscribe");

        client
            .prompt(
                "thread-1",
                "be brief",
                &[],
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                None,
            )
            .await
            .expect("the prompt submits");
        let params = server.turn_params("thread-1");
        assert_eq!(
            params[0]["input"][1]["path"], "/work/other/.codex/skills/caveman/SKILL.md",
            "the session's own project wins over the other read"
        );
    }

    /// Finding 3 (suppression): a chosen id whose request never reached the
    /// server must stop vouching for the thread-wide fallback after its window,
    /// so a later foreign live turn with no client id is reported external.
    #[tokio::test]
    async fn a_never_delivered_marker_does_not_vouch_for_a_later_tui_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        client
            .authored
            .begin("thread-1", Some("msg_cola_never"))
            .expect("the marker is recorded");
        tokio::time::sleep(Duration::from_millis(
            (crate::codex::authorship::PENDING_FALLBACK_TTL_MS as u64) + 30,
        ))
        .await;
        assert!(!client.authored.is_pending("thread-1"), "the window expired");

        // A live turn the user's own client starts, with no client id.
        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-tui", "status": "inProgress", "startedAt": 5 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-tui",
                    "startedAtMs": 5_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-tui",
                        "clientId": null,
                        "content": [{ "type": "text", "text": "from the TUI", "textElements": [] }],
                    },
                }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        wait_for_text(&client, "thread-1", "from the TUI").await;
        assert!(
            !client.is_cola_authored("item-tui").await,
            "an unresolved, never-delivered submission must not suppress a foreign turn"
        );
    }

    /// Finding 1 (adapter): a marker that cannot be persisted refuses the
    /// prompt before anything is sent, and leaves the existing record trusted.
    #[tokio::test]
    async fn a_prompt_is_refused_when_its_marker_cannot_be_persisted() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");
        let record = crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens");
        // A directory at the writer's temp path makes the atomic replace fail.
        let blocked = path.with_extension("tmp");
        std::fs::create_dir(&blocked).expect("block the temp path");
        let client = connect_with(&url, record.clone()).await;

        let error = client
            .prompt(
                "thread-1",
                "cannot be recorded",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_blocked"),
            )
            .await
            .expect_err("the marker cannot be persisted");
        assert!(error.to_string().contains("could not be persisted"), "{error}");
        assert_eq!(
            server.turn_starts(),
            0,
            "nothing may be sent without a durable provenance record"
        );
        assert!(record.is_trusted(), "the valid record is still trusted");
        assert!(!record.is_pending("thread-1"));

        // Once the record can be written again, the next prompt goes out.
        std::fs::remove_dir(&blocked).expect("unblock");
        client
            .prompt(
                "thread-1",
                "recordable now",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_ok"),
            )
            .await
            .expect("the retry submits");
        assert_eq!(server.turn_starts(), 1);
    }

    /// Finding 2 (adapter): an unresolved marker is never evicted to make room;
    /// the prompt that would exceed the cap is refused and not sent.
    #[tokio::test]
    async fn a_full_authorship_record_refuses_the_next_prompt() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        for index in 0..32 {
            client
                .authored
                .begin("thread-1", Some(&format!("msg_cola_{index}")))
                .expect("below the cap");
        }
        let error = client
            .prompt(
                "thread-1",
                "over capacity",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_over"),
            )
            .await
            .expect_err("at capacity");
        assert!(error.to_string().contains("unresolved submissions"), "{error}");
        assert_eq!(server.turn_starts(), 0, "nothing was sent");
        assert!(
            client.authored.is_pending_submission("thread-1", "msg_cola_0"),
            "the oldest unresolved marker is still owed"
        );
    }

    /// Finding 4: a stalled `thread/read` cannot hold `/stop`.
    #[tokio::test]
    async fn a_stalled_stop_read_is_bounded() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        server.silence_next_thread_read();
        tokio::time::timeout(Duration::from_secs(1), client.interrupt("thread-1"))
            .await
            .expect("a stalled read must not hold the stop")
            .expect("the stop completes");
        assert!(
            server.interrupt_params().is_empty(),
            "the idle thread had nothing to interrupt"
        );
    }

    /// A steer into a turn the user's TUI started claims only the item the
    /// supplement created: the turn and its other (id-less) items stay external.
    #[tokio::test]
    async fn a_steer_into_a_tui_turn_marks_only_its_own_item() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let tui = connect(&url).await;
        tui.transcript("thread-1").await.expect("the TUI's subscription");
        tui.prompt("thread-1", "from the TUI", &[], &[], None, None, None, None)
            .await
            .expect("the TUI's prompt");
        let live = server.live_turn("thread-1").expect("the turn is running");

        let cola = connect(&url).await;
        cola.transcript("thread-1").await.expect("cola's subscription");
        wait_for_live_turn(&cola, "thread-1").await;

        cola.steer(
            "thread-1",
            "feishu supplement",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_supp"),
            false,
        )
        .await
        .expect("the supplement steers");

        let steers = server.steer_params();
        assert_eq!(steers.len(), 1);
        assert_eq!(steers[0]["expectedTurnId"].as_str(), Some(live.as_str()));
        let transcript = wait_for_text(&cola, "thread-1", "feishu supplement").await;
        let supplement = transcript
            .messages
            .iter()
            .find(|message| message.text() == "feishu supplement")
            .expect("the supplement's user item");
        let tui_message = transcript
            .messages
            .iter()
            .find(|message| message.text() == "from the TUI")
            .expect("the TUI's own message");
        assert!(
            cola.is_cola_authored(supplement.id.as_str()).await,
            "the supplement item is cola's, even though the turn is not"
        );
        assert!(
            !cola.is_cola_authored(tui_message.id.as_str()).await,
            "the TUI's id-less item in the same turn stays external"
        );
        assert!(
            !cola.authored.is_authored("thread-1", Some(live.as_str())),
            "a steer never claims the turn it joined"
        );
        assert!(
            transcript.submissions.contains_key("msg_cola_supp"),
            "the anchor map carries the steer id: {:?}",
            transcript.submissions
        );
    }

    /// The steer id is durable: a rebuilt client still classifies the item.
    #[tokio::test]
    async fn a_steer_id_survives_a_restart() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let tui = connect(&url).await;
        tui.transcript("thread-1").await.expect("the TUI's subscription");
        tui.prompt("thread-1", "from the TUI", &[], &[], None, None, None, None)
            .await
            .expect("the TUI's prompt");
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");
        let first = connect_with(
            &url,
            crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens"),
        )
        .await;
        first.transcript("thread-1").await.expect("subscribe");
        wait_for_live_turn(&first, "thread-1").await;
        first
            .steer(
                "thread-1",
                "feishu supplement",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_supp"),
                false,
            )
            .await
            .expect("the supplement steers");
        let transcript = wait_for_text(&first, "thread-1", "feishu supplement").await;
        let item_id = transcript
            .messages
            .iter()
            .find(|message| message.text() == "feishu supplement")
            .map(|message| message.id.as_str().to_string())
            .expect("the supplement item");
        drop(first);

        let second = connect_with(
            &url,
            crate::codex::Authorship::open(path, "codex").expect("the record reloads"),
        )
        .await;
        let rebuilt = second.transcript("thread-1").await.expect("the rebuilt read");
        assert!(
            second.is_cola_authored(&item_id).await,
            "the durable steer id still classifies its item after a restart"
        );
        let tui_message = rebuilt
            .messages
            .iter()
            .find(|message| message.text() == "from the TUI")
            .expect("the TUI's message");
        assert!(!second.is_cola_authored(tui_message.id.as_str()).await);
    }

    /// An aged, never-delivered steer marker neither vouches for its id nor
    /// drives the thread-wide fallback.
    #[tokio::test]
    async fn an_aged_steer_marker_vouches_for_nothing() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");
        let aged = jiff::Timestamp::now().as_millisecond() - crate::codex::authorship::PENDING_ID_TTL_MS - 1;
        std::fs::write(
            &path,
            format!(
                r#"{{"version":1,"turns":{{}},"pending":{{"codex":{{"thread-1":[{{"id":"msg_cola_steer","at_ms":{aged},"kind":"steer"}}]}}}}}}"#
            ),
        )
        .expect("write an aged steer record");
        let record = crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens");
        let cola = connect_with(&url, record.clone()).await;
        cola.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-tui", "status": "inProgress", "startedAt": 5 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-tui",
                    "startedAtMs": 5_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-tui",
                        "clientId": null,
                        "content": [{ "type": "text", "text": "from the TUI", "textElements": [] }],
                    },
                }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        wait_for_text(&cola, "thread-1", "from the TUI").await;
        assert!(
            !cola.is_cola_authored("item-tui").await,
            "an aged steer marker must not vouch for an id-less TUI item"
        );
        assert!(
            !cola.authored.is_pending_submission("thread-1", "msg_cola_steer"),
            "the aged steer entry is out of its recorded life"
        );
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert!(
            file["pending"].get("codex").is_none(),
            "the read pruned the aged steer entry: {file}"
        );
    }

    /// Finding 1 (aged id): the precise match is bounded by the recorded life,
    /// and the read prunes before it binds. After the thread sat unread past the
    /// safety valve, its very first history read sees a foreign item reusing the
    /// aged id — and must not bind it. The foreign item is in the persisted
    /// history, so this is the first-read case the finding names.
    #[tokio::test]
    async fn an_aged_recorded_id_cannot_bind_a_foreign_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        // A peer starts a turn whose chosen id reuses an aged recorded one.
        let tui = connect(&url).await;
        tui.prompt(
            "thread-1",
            "reusing an aged id",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_aged"),
        )
        .await
        .expect("the peer's prompt");

        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");
        let aged = jiff::Timestamp::now().as_millisecond() - crate::codex::authorship::PENDING_ID_TTL_MS - 1;
        std::fs::write(
            &path,
            format!(
                r#"{{"version":1,"turns":{{}},"pending":{{"codex":{{"thread-1":[{{"id":"msg_cola_aged","at_ms":{aged}}}]}}}}}}"#
            ),
        )
        .expect("write an aged record");
        let record = crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens");
        let cola = connect_with(&url, record.clone()).await;

        // cola's FIRST read of the thread pages the peer's persisted turn.
        let transcript = cola.transcript("thread-1").await.expect("the first read");
        let mut transcript = transcript;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !transcript
            .messages
            .iter()
            .any(|message| message.text() == "reusing an aged id")
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the peer's persisted prompt never reached the read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
            transcript = cola.transcript("thread-1").await.expect("the retried read");
        }
        let item = transcript
            .messages
            .iter()
            .find(|message| message.text() == "reusing an aged id")
            .expect("the peer's user message");
        assert!(
            !cola.is_cola_authored(item.id.as_str()).await,
            "an aged recorded id must not vouch for a foreign item that reuses it"
        );
        assert!(
            !cola.authored.is_authored("thread-1", Some("turn-1")),
            "the read must not have bound the foreign turn"
        );
        assert!(
            !record.is_pending_submission("thread-1", "msg_cola_aged"),
            "the aged entry is out of its recorded life"
        );
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert!(
            file["pending"].get("codex").is_none(),
            "the read pruned the aged entry before reconciling: {file}"
        );
    }

    /// Finding 2: a stalled metadata read on the skill path fails the prompt by
    /// name instead of hanging before submission.
    #[tokio::test]
    async fn a_stalled_cwd_read_fails_the_skill_prompt_by_name() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        // No adoption: the client has not learned the thread's cwd.
        let client = connect(&url).await;
        server.silence_next_thread_read();
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            client.prompt(
                "thread-1",
                "be brief",
                &[],
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                Some("msg_cola_skill"),
            ),
        )
        .await
        .expect("a stalled metadata read must not hang the prompt")
        .expect_err("the read timed out");
        assert!(error.to_string().contains("did not answer within"), "{error}");
        assert_eq!(server.turn_starts(), 0, "nothing was sent");
        assert!(!client.authored.is_pending("thread-1"));
    }

    /// Finding 1: a peer chooses its own `clientUserMessageId`, so the id's
    /// spelling proves nothing. Only an id this record saw may vouch — an
    /// unfamiliar id claiming cola's prefix is somebody else's turn.
    #[tokio::test]
    async fn a_foreign_client_id_claiming_colas_prefix_is_external() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-forged", "status": "inProgress", "startedAt": 5 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-forged",
                    "startedAtMs": 5_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-forged",
                        "clientId": "msg_cola_forged",
                        "content": [{ "type": "text", "text": "a peer claiming cola's id", "textElements": [] }],
                    },
                }),
            ),
            (
                "turn/completed",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-forged", "status": "completed", "startedAt": 5, "completedAt": 6 } }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        let transcript = wait_for_text(&client, "thread-1", "a peer claiming cola's id").await;
        assert!(
            transcript
                .messages
                .iter()
                .any(|message| message.id.as_str() == "item-forged"),
            "the read sees the peer's turn"
        );
        assert!(
            !client.is_cola_authored("item-forged").await,
            "an id the record never saw is never inferred from its spelling"
        );
        assert!(
            !client.authored.is_authored("thread-1", Some("turn-forged")),
            "the read must not bind a foreign turn as cola's"
        );
    }

    /// Finding 3: a skill that exists only in another project is refused, not
    /// silently taken from that directory.
    #[tokio::test]
    async fn a_skill_only_in_another_directory_is_refused() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.set_skills(vec![json!({
            "name": "caveman",
            "description": "Brief mode",
            "path": "/work/other/.codex/skills/caveman/SKILL.md",
            "scope": "repo",
            "enabled": true,
            "pluginId": null,
        })]);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        // Only the other project's directory was read.
        client.list_skills(Some("/work/other")).await;

        let error = client
            .prompt(
                "thread-1",
                "be brief",
                &[],
                &[PromptSkill {
                    id: "caveman".into(),
                    name: "caveman".into(),
                }],
                None,
                None,
                None,
                None,
            )
            .await
            .expect_err("another project's skill is not substituted");
        assert!(error.to_string().contains("caveman"), "{error}");
        assert_eq!(
            server.turn_starts(),
            0,
            "the refused skill never reached the server"
        );
    }

    /// Finding 3: `/stop` can land after `turn/start` was accepted but before
    /// the server persisted the turn. The lookup polls the thread's record, so
    /// the interrupt fires the moment the turn appears.
    #[tokio::test]
    async fn a_stop_waits_for_the_turn_the_server_persists_a_moment_later() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        // The user's own client starts the turn; cola has no subscription, so
        // its cache cannot see it.
        let tui = connect(&url).await;
        tui.transcript("thread-1").await.expect("the TUI's subscription");
        tui.prompt("thread-1", "a long run", &[], &[], None, None, None, None)
            .await
            .expect("the TUI's prompt");
        let live = server.live_turn("thread-1").expect("the turn is running");

        let cola = connect(&url).await;
        // The first read still hides the in-progress turn: the stop must retry.
        server.hide_live_turn_for("thread-1", 1);
        cola.interrupt("thread-1")
            .await
            .expect("the stop waits for the turn");

        let interrupts = server.interrupt_params();
        assert_eq!(interrupts.len(), 1, "the retry interrupted the run");
        assert_eq!(interrupts[0]["turnId"].as_str(), Some(live.as_str()));
        assert_eq!(server.live_turn("thread-1"), None);
    }

    /// Finding 5: an ambiguous `thread/compact/start` failure (the request was
    /// accepted, its response lost) keeps the manual marker, so the item is not
    /// mislabelled automatic; a definite refusal clears it.
    #[tokio::test]
    async fn an_ambiguous_compaction_failure_keeps_the_manual_marker() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        server.drop_next_compact_response();
        client
            .compact("thread-1")
            .await
            .expect_err("the response was lost");
        assert!(
            client.projections.manual_compaction_pending("thread-1"),
            "an ambiguous failure must not relabel the compaction automatic"
        );
    }

    #[tokio::test]
    async fn a_refused_compaction_clears_the_manual_marker() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.reject_next_compact();
        let client = connect(&url).await;
        client.compact("thread-1").await.expect_err("the server refused");
        assert!(
            !client.projections.manual_compaction_pending("thread-1"),
            "a definite refusal did not start a compaction"
        );
    }

    /// A `/model` and `/think` pick ride the next `turn/start`: the model as
    /// `model`, the variant as `effort`. That is the per-turn shape Codex
    /// accepts (its durable-switch route does not exist), which is why
    /// `switch_session_model` stays the trait's no-op here.
    #[tokio::test]
    async fn a_model_and_effort_pick_ride_the_next_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        let model = ModelInfo {
            id: "gpt-5.1-codex".into(),
            provider_id: "codex".into(),
            variant: None,
        };
        client
            .prompt(
                "thread-1",
                "run it",
                &[],
                &[],
                Some(&model),
                Some("high"),
                None,
                None,
            )
            .await
            .expect("the prompt");
        let params = server.turn_params("thread-1");
        assert_eq!(params[0]["model"], "gpt-5.1-codex");
        assert_eq!(params[0]["effort"], "high");
        assert!(
            !client.keeps_session_selection(),
            "the pick is per-turn, not a durable session switch"
        );
    }

    /// Spec #922: a live thread's `/model` is a one-shot pending. The next new
    /// turn carries `model` + `effort`, its acceptance consumes the pending, and
    /// the bounded read-back reporting the old pair is only a named mismatch —
    /// the pending is never resurrected and later turns send no pick.
    #[tokio::test]
    async fn a_pending_model_rides_the_next_new_turn_then_is_consumed() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high")
        );

        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            client
                .prompt("thread-1", "run it", &[], &[], None, None, None, None)
                .await
                .expect("the prompt");
        })
        .await;
        let params = server.turn_params("thread-1");
        assert_eq!(params.len(), 1, "one turn/start");
        assert_eq!(params[0]["model"], "gpt-6-luna");
        assert_eq!(params[0]["effort"], "high");
        assert_eq!(
            client.pending_model("thread-1").await,
            None,
            "the accepted new turn consumed the pending"
        );
        assert!(
            logs.contains("next-turn model mismatch after turn/start")
                && logs.contains("thread-1")
                && logs.contains("openai/gpt-6-luna")
                && logs.contains("openai/gpt-5.1-codex"),
            "the read-back mismatch names the thread and both pairs: {logs}"
        );

        // The next prompt carries no model/effort: the thread's default is the
        // fact, and a peer's later change is respected.
        client
            .prompt("thread-1", "again", &[], &[], None, None, None, None)
            .await
            .expect("the second prompt");
        let params = server.turn_params("thread-1");
        let second = params.last().expect("the second turn/start");
        assert_eq!(second.get("model"), None, "no re-sent model: {second}");
        assert_eq!(second.get("effort"), None, "no re-sent effort: {second}");
        assert_eq!(
            client.pending_model("thread-1").await,
            None,
            "the mismatch did not resurrect the pending"
        );
    }

    /// Spec #922 decision 2: a steer, a folded `turn/start`, and a command do
    /// not consume the pending. Only a genuinely new turn does.
    #[tokio::test]
    async fn a_steer_a_fold_and_a_command_do_not_consume_the_pending() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .prompt("thread-1", "start", &[], &[], None, None, None, None)
            .await
            .expect("the first turn");
        wait_for_live_turn(&client, "thread-1").await;
        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");

        client
            .steer(
                "thread-1",
                "extra",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_steer"),
                false,
            )
            .await
            .expect("the steer");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a steer carries no model and consumes nothing"
        );

        // The server folds this into the live turn (its response names the same
        // turn id); the protocol does not promise the override applies there.
        client
            .prompt("thread-1", "folded", &[], &[], None, None, None, None)
            .await
            .expect("the folded turn");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a folded turn does not consume the pending"
        );

        client.compact("thread-1").await.expect("the compaction");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a command does not consume the pending"
        );
    }

    /// Spec #922: a definite JSON-RPC refusal leaves the pending for a retry,
    /// while an ambiguous failure (the accepted request's response is lost)
    /// drops it — the server may have applied it, so re-sending could overwrite
    /// a peer.
    #[tokio::test]
    async fn a_definite_refusal_keeps_the_pending_and_an_ambiguous_failure_drops_it() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;
        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");

        server.reject_next_turn_start("model is not available here");
        client
            .prompt("thread-1", "run it", &[], &[], None, None, None, None)
            .await
            .expect_err("the refusal is an error");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a definite refusal did not apply the pick, so it may be retried"
        );

        server.drop_next_turn_start_response();
        client
            .prompt("thread-1", "run it again", &[], &[], None, None, None, None)
            .await
            .expect_err("the response was lost");
        assert_eq!(
            client.pending_model("thread-1").await,
            None,
            "an ambiguous failure drops the pending and never retries it"
        );
    }

    /// Spec #922 gate review: an explicit `/think --reset` is a pending marker,
    /// not "no pending". A fold and a definite refusal keep it; only a genuinely
    /// new accepted turn consumes it.
    #[tokio::test]
    async fn a_reset_only_pending_survives_fold_and_refusal_until_acceptance() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .prompt("thread-1", "start", &[], &[], None, None, None, None)
            .await
            .expect("the live turn");
        wait_for_live_turn(&client, "thread-1").await;
        client
            .record_pending_variant("thread-1", None)
            .await
            .expect("the reset is recorded");
        assert!(
            client.has_pending_selection("thread-1").await,
            "an explicit reset is a pending marker"
        );

        // Folded into the running turn: the marker survives and sends no effort.
        client
            .prompt("thread-1", "folded", &[], &[], None, None, None, None)
            .await
            .expect("the folded turn");
        let folded = server
            .turn_params("thread-1")
            .pop()
            .expect("the folded turn/start");
        assert_eq!(folded.get("model"), None);
        assert_eq!(folded.get("effort"), None);
        assert!(
            client.has_pending_selection("thread-1").await,
            "a fold does not consume an explicit reset"
        );
        assert!(
            client.take_applied_effort("thread-1").await.is_none(),
            "a fold applied nothing"
        );

        // A definite refusal keeps it too.
        server.reject_next_turn_start("no reset here");
        client
            .prompt("thread-1", "refused", &[], &[], None, None, None, None)
            .await
            .expect_err("the refusal is an error");
        assert!(
            client.has_pending_selection("thread-1").await,
            "a definite refusal keeps an explicit reset"
        );
        assert!(
            client.take_applied_effort("thread-1").await.is_none(),
            "a definite refusal applied nothing"
        );

        // End the folded turn, then accept a genuinely new one.
        client.interrupt("thread-1").await.expect("interrupt the turn");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.live_turn("thread-1").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the interrupted turn never settled"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client
            .prompt("thread-1", "accepted", &[], &[], None, None, None, None)
            .await
            .expect("the new turn");
        assert!(
            !client.has_pending_selection("thread-1").await,
            "the accepted new turn consumes the reset marker"
        );
        assert_eq!(
            client.take_applied_effort("thread-1").await,
            Some(None),
            "the accepted reset reports a clear to the bridge"
        );
    }

    /// Spec #922: a `/think` alone is a pending too — the next new turn carries
    /// the effort with no model field.
    #[tokio::test]
    async fn a_pending_effort_alone_rides_the_next_new_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .record_pending_variant("thread-1", Some("low"))
            .await
            .expect("the pending is recorded");
        assert_eq!(client.pending_variant("thread-1").await.as_deref(), Some("low"));
        client
            .prompt("thread-1", "run it", &[], &[], None, None, None, None)
            .await
            .expect("the prompt");
        let params = server.turn_params("thread-1");
        assert_eq!(params[0]["effort"], "low");
        assert_eq!(params[0].get("model"), None, "a variant-only pending");
        assert_eq!(client.pending_variant("thread-1").await, None);
    }

    /// Spec #922 (review blocking 1): a pending recorded while a `turn/start` is
    /// in flight is the next new turn's selection. The response for the older
    /// request consumes only what it actually sent, so the newer pending
    /// survives and is what the following new turn carries.
    #[tokio::test]
    async fn a_pending_recorded_while_a_turn_is_in_flight_survives_its_acceptance() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .record_pending_model("thread-1", "openai/gpt-a", Some("low"))
            .await
            .expect("the pending is recorded");
        let gate = server.hold_next_turn_start_response();
        let first_client = client.clone();
        let first = tokio::spawn(async move {
            first_client
                .prompt("thread-1", "first", &[], &[], None, None, None, None)
                .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turn_start_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first turn/start never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The server has already recorded the turn it will accept; complete it
        // after the held reply so the next prompt can start a genuinely new one.
        let live = server.live_turn("thread-1").expect("the gated turn");
        server.script_turn(
            "thread-1",
            vec![json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thread-1",
                    "turn": {
                        "id": live,
                        "status": "completed",
                        "startedAt": 1_700_000_000,
                        "completedAt": 1_700_000_001
                    }
                }
            })],
        );
        // A newer pick lands while the first request is still waiting.
        client
            .record_pending_model("thread-1", "openai/gpt-b", Some("high"))
            .await
            .expect("the pending is recorded");
        gate.add_permits(1);
        first
            .await
            .expect("the prompt task joins")
            .expect("the first prompt");
        server.script_turn("thread-1", Vec::new());

        let first_params = server.turn_params("thread-1");
        assert_eq!(first_params[0]["model"], "gpt-a");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-b@high"),
            "the older response must not erase the newer pick"
        );

        // The completion event clears the live turn; wait for the projection to
        // settle so the second prompt is a genuinely new turn.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.live_turn("thread-1").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the completed turn never settled"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client
            .prompt("thread-1", "second", &[], &[], None, None, None, None)
            .await
            .expect("the second prompt");
        let second = server
            .turn_params("thread-1")
            .pop()
            .expect("the second turn/start");
        assert_eq!(second["model"], "gpt-b", "the newer pending is sent");
        assert_eq!(second["effort"], "high");
        assert_eq!(client.pending_model("thread-1").await, None);
    }

    /// Spec #922 (review round 2): even an **identical** re-pick recorded while
    /// the first request is in flight is a newer generation. The sent request
    /// consumes only its own generation, so the explicit re-pick survives and is
    /// what the next new turn sends.
    #[tokio::test]
    async fn an_identical_pending_recorded_in_flight_survives_by_generation() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .record_pending_model("thread-1", "openai/gpt-a", Some("low"))
            .await
            .expect("the pending is recorded");
        let gate = server.hold_next_turn_start_response();
        let first_client = client.clone();
        let first = tokio::spawn(async move {
            first_client
                .prompt("thread-1", "first", &[], &[], None, None, None, None)
                .await
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turn_start_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first turn/start never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let live = server.live_turn("thread-1").expect("the gated turn");
        server.script_turn(
            "thread-1",
            vec![json!({
                "method": "turn/completed",
                "params": {
                    "threadId": "thread-1",
                    "turn": {
                        "id": live,
                        "status": "completed",
                        "startedAt": 1_700_000_000,
                        "completedAt": 1_700_000_001
                    }
                }
            })],
        );
        // The very same selection, recorded again while the request is in
        // flight: only the generation distinguishes it.
        client
            .record_pending_model("thread-1", "openai/gpt-a", Some("low"))
            .await
            .expect("the pending is recorded");
        gate.add_permits(1);
        first
            .await
            .expect("the prompt task joins")
            .expect("the first prompt");
        server.script_turn("thread-1", Vec::new());
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-a@low"),
            "the older generation's acceptance must not erase the re-pick"
        );
        assert_eq!(client.pending_variant("thread-1").await.as_deref(), Some("low"));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.live_turn("thread-1").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the completed turn never settled"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client
            .prompt("thread-1", "second", &[], &[], None, None, None, None)
            .await
            .expect("the second prompt");
        let second = server
            .turn_params("thread-1")
            .pop()
            .expect("the second turn/start");
        assert_eq!(second["model"], "gpt-a", "the re-pick is sent");
        assert_eq!(second["effort"], "low");
        assert_eq!(
            client.pending_model("thread-1").await,
            None,
            "the next new turn consumes the newer generation"
        );
    }

    /// Spec #922 (review blocking 2): a turn this connection never observed can
    /// still be the one our `turn/start` folds into. Its protocol `startedAt`
    /// predates our send, so the response is not an acceptance and the pending
    /// stays — even though the returned id differs from the empty snapshot.
    #[tokio::test]
    async fn an_unobserved_live_turn_with_an_older_started_at_does_not_consume_the_pending() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        server.start_next_turn_at(100);
        let tui = connect(&url).await;
        tui.prompt("thread-1", "from the TUI", &[], &[], None, None, None, None)
            .await
            .expect("the TUI turn");

        // A second connection that never adopted the thread: `live_before` is
        // None, but the server's fold reply names the TUI's older turn.
        let client = connect(&url).await;
        assert_eq!(client.projections.live_turn("thread-1"), None);
        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");
        client
            .prompt("thread-1", "from cola", &[], &[], None, None, None, None)
            .await
            .expect("the folded prompt");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a fold into a turn that started before our send does not consume the pending"
        );
    }

    /// Spec #922 gate review: a fold reply that omits `startedAt` is not proven
    /// new, so it must not consume the pending either.
    #[tokio::test]
    async fn an_unobserved_fold_without_started_at_does_not_consume_the_pending() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let tui = connect(&url).await;
        tui.prompt("thread-1", "from the TUI", &[], &[], None, None, None, None)
            .await
            .expect("the TUI turn");
        server.omit_next_fold_started_at();

        let client = connect(&url).await;
        assert_eq!(client.projections.live_turn("thread-1"), None);
        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");
        client
            .prompt("thread-1", "from cola", &[], &[], None, None, None, None)
            .await
            .expect("the folded prompt");
        assert_eq!(
            client.pending_model("thread-1").await.as_deref(),
            Some("openai/gpt-6-luna@high"),
            "a fold without a start time does not consume the pending"
        );
    }

    /// Spec #922 (review blocking 3): a prompt cancelled after its request went
    /// out is ambiguous — the server may have accepted it. The sent selection is
    /// dropped by the cancellation guard and never re-sent.
    #[tokio::test]
    async fn a_cancelled_pending_prompt_drops_the_sent_selection() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-5.1-codex".into());
        thread.model_provider = Some("openai".into());
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .record_pending_model("thread-1", "openai/gpt-6-luna", Some("high"))
            .await
            .expect("the pending is recorded");
        server.silence_next_turn_start();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            client.prompt("thread-1", "never answered", &[], &[], None, None, None, None),
        )
        .await;
        assert!(cancelled.is_err(), "the prompt future must be cancelled");
        assert_eq!(
            client.pending_model("thread-1").await,
            None,
            "a cancelled request may have landed, so its pending is dropped"
        );

        client
            .prompt("thread-1", "later", &[], &[], None, None, None, None)
            .await
            .expect("the later prompt");
        let later = server
            .turn_params("thread-1")
            .pop()
            .expect("the later turn/start");
        assert_eq!(later.get("model"), None, "the dropped pick is not re-sent");
        assert_eq!(later.get("effort"), None);
    }

    /// The pick changes what the thread runs from then on ("for this turn and
    /// subsequent turns"), so the footer must name the PICKED model after the
    /// prompt, not the one the thread was adopted with (issue #904).
    #[tokio::test]
    async fn a_pick_moves_the_transcript_model_with_it() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.model = Some("gpt-6-luna".into());
        thread.model_provider = Some("opencode-go".into());
        server.seed_thread(thread);
        let client = connect(&url).await;

        // The first read is the adoption, so the item pushed afterwards is
        // delivered to a subscriber.
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.push_item("thread-1", "item-1", "one");
        let transcript = wait_for_text(&client, "thread-1", "one").await;
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        assert_eq!(
            answering.model.as_ref().map(|model| model.model_id.as_str()),
            Some("gpt-6-luna"),
            "adoption names the model the thread already runs"
        );

        let pick = ModelInfo {
            id: "gpt-5.5".into(),
            provider_id: "opencode-go".into(),
            variant: None,
        };
        client
            .prompt("thread-1", "run it", &[], &[], Some(&pick), None, None, None)
            .await
            .expect("the prompt");

        let transcript = client.transcript("thread-1").await.expect("the read");
        let answering = transcript
            .messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::Assistant)
            .expect("the assistant item");
        let model = answering.model.as_ref().expect("the picked model");
        assert_eq!(model.model_id, "gpt-5.5");
        assert_eq!(model.provider_id, "opencode-go");
    }

    /// The provenance window (ADR-0092 decision 2): an item can reach the
    /// subscription before the `turn/start` response names its turn. With a
    /// submission in flight, the thread's live turn is cola's — an older,
    /// completed turn of the same thread is not.
    #[tokio::test]
    async fn an_item_without_a_client_id_in_the_live_turn_is_colas_while_a_prompt_is_pending() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect_with(&url, crate::codex::Authorship::in_memory()).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        // An older, completed turn from another client.
        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-old", "status": "inProgress", "startedAt": 1 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-old",
                    "startedAtMs": 1_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-old",
                        "clientId": null,
                        "content": [{ "type": "text", "text": "someone else's message", "textElements": [] }],
                    },
                }),
            ),
            (
                "turn/completed",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-old", "status": "completed", "startedAt": 1, "completedAt": 2 } }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        wait_for_text(&client, "thread-1", "someone else's message").await;
        assert!(
            !client.is_cola_authored("item-old").await,
            "a completed turn cola never touched is external"
        );

        // cola's prompt is in flight; its turn's stream arrives first, and the
        // item carries no client id (the server dropped it).
        client
            .authored
            .begin("thread-1", None)
            .expect("the marker is recorded");
        server.push_to_thread(
            "thread-1",
            "turn/started",
            json!({ "threadId": "thread-1", "turn": { "id": "turn-live", "status": "inProgress", "startedAt": 3 } }),
        );
        server.push_to_thread(
            "thread-1",
            "item/started",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-live",
                "startedAtMs": 3_000_i64,
                "item": {
                    "type": "userMessage",
                    "id": "item-live",
                    "clientId": null,
                    "content": [{ "type": "text", "text": "cola's live prompt", "textElements": [] }],
                },
            }),
        );
        wait_for_text(&client, "thread-1", "cola's live prompt").await;
        assert!(
            client.is_cola_authored("item-live").await,
            "the in-flight submission vouches for the live turn before the response names it"
        );
        assert!(
            !client.is_cola_authored("item-old").await,
            "the pending marker never reaches back into a finished turn"
        );

        // The response binds the turn: the record answers from here on.
        client.authored.bind("thread-1", "turn-live", None);
        assert!(client.is_cola_authored("item-live").await);
        assert!(!client.authored.is_pending("thread-1"));
    }

    /// A pending **durable** submission binds to the turn its user item landed
    /// in on the next history read: this is how a lost `turn/start` response is
    /// recovered (ADR-0092 decision 2).
    #[tokio::test]
    async fn an_item_carrying_the_pending_submission_binds_its_turn_on_the_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect_with(&url, crate::codex::Authorship::in_memory()).await;
        client.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        client
            .authored
            .begin("thread-1", Some("msg_cola_early"))
            .expect("the marker is recorded");
        for (method, params) in [
            (
                "turn/started",
                json!({ "threadId": "thread-1", "turn": { "id": "turn-early", "status": "inProgress", "startedAt": 3 } }),
            ),
            (
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-early",
                    "startedAtMs": 3_000_i64,
                    "item": {
                        "type": "userMessage",
                        "id": "item-early",
                        "clientId": "msg_cola_early",
                        "content": [{ "type": "text", "text": "cola's early prompt", "textElements": [] }],
                    },
                }),
            ),
        ] {
            server.push_to_thread("thread-1", method, params);
        }
        // The read is what reconciles: the item's client id names the pending
        // submission, and its turn is bound.
        wait_for_text(&client, "thread-1", "cola's early prompt").await;
        assert!(
            client.authored.is_authored("thread-1", Some("turn-early")),
            "the read bound the pending submission's turn"
        );
        assert!(
            !client
                .authored
                .is_pending_submission("thread-1", "msg_cola_early"),
            "the pending marker is resolved by the binding"
        );
        assert!(client.is_cola_authored("item-early").await);
    }

    /// Finding 1: an accepted `turn/start` whose response is lost must not be
    /// forgotten — not even by a restart. The chosen id is durable before the
    /// request, and the restarted process reconciles it from persisted history.
    #[tokio::test]
    async fn an_accepted_prompt_with_a_lost_response_is_colas_after_a_restart() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        server.echo_prompts("thread-1");
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("authored_turns.json");

        let first = connect_with(
            &url,
            crate::codex::Authorship::open(path.clone(), "codex").expect("the record opens"),
        )
        .await;
        first.transcript("thread-1").await.expect("subscribe");
        server.wait_for_subscribers("thread-1", 1).await;
        server.drop_next_turn_start_response();
        let error = first
            .prompt(
                "thread-1",
                "accepted but unanswered",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_lost"),
            )
            .await
            .expect_err("the response was lost");
        let _ = error;
        assert!(
            first.authored.is_pending_submission("thread-1", "msg_cola_lost"),
            "an ambiguous failure keeps the chosen id"
        );
        drop(first);

        // The restarted process: a fresh connection and the durable record. Its
        // history read binds the submission to the turn the server persisted.
        let second = connect_with(
            &url,
            crate::codex::Authorship::open(path, "codex").expect("the record reloads"),
        )
        .await;
        let mut transcript = second.transcript("thread-1").await.expect("the read");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !transcript
            .messages
            .iter()
            .any(|message| message.text() == "accepted but unanswered")
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the persisted prompt never reached the read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
            transcript = second.transcript("thread-1").await.expect("the retried read");
        }
        let user = transcript
            .messages
            .iter()
            .find(|message| message.text() == "accepted but unanswered")
            .expect("the prompt's user message");
        assert!(
            second.is_cola_authored(user.id.as_str()).await,
            "a restart must not report the accepted, unanswered prompt as external"
        );
        assert!(
            !second.authored.is_pending_submission("thread-1", "msg_cola_lost"),
            "the history read resolved the pending submission"
        );
    }

    /// Finding 1 (the other side): a **definite** refusal clears its marker, so
    /// a later external turn on the thread is not suppressed.
    #[tokio::test]
    async fn a_definitely_refused_prompt_clears_its_pending_marker() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect_with(&url, crate::codex::Authorship::in_memory()).await;
        server.reject_next_turn_start("model not found");
        let error = client
            .prompt(
                "thread-1",
                "never sent",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_refused"),
            )
            .await
            .expect_err("the server refused");
        assert!(error.to_string().contains("model not found"), "{error}");
        assert!(!client.authored.is_pending("thread-1"));
        assert!(
            !client
                .authored
                .is_pending_submission("thread-1", "msg_cola_refused")
        );
    }

    /// The adapter is constructed by kind, and an unattached lifecycle is a
    /// named "not attached" read rather than an empty transcript that could be
    /// mistaken for a real one.
    #[tokio::test]
    async fn an_unattached_lifecycle_refuses_a_transcript_read_by_name() {
        let directory = tempfile::tempdir().expect("tempdir");
        let settings = crate::config::CodexConfig::default();
        let environment = crate::codex::discovery::Environment {
            home: directory.path().to_path_buf(),
            cli: directory.path().join("no-codex"),
            version_timeout: Duration::from_millis(50),
            start_timeout: Duration::from_millis(50),
            socket_ready_timeout: Duration::from_millis(50),
            desktop: crate::codex::installation::DesktopInstallation::default(),
        };
        let lifecycle = CodexLifecycle::new(settings, environment, Box::new(crate::codex::ManagedProbe));
        let error = lifecycle
            .transcript("thread-1")
            .await
            .expect_err("an unattached client has no transcript");
        assert!(error.to_string().contains("not attached"), "{error}");
        let status_error = lifecycle
            .session_status("thread-1", None)
            .await
            .expect_err("no client to read");
        assert!(
            status_error.to_string().contains("not attached"),
            "{status_error}"
        );
    }

    /// A release frees this connection's subscription: `thread/unsubscribe`
    /// goes out once, the released thread's items stop reaching its projection,
    /// and another connection's subscription to the SAME thread keeps
    /// streaming (the server must not unload a thread another subscriber
    /// holds).
    #[tokio::test]
    async fn releasing_a_thread_unsubscribes_this_connection_only() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let first = connect(&url).await;
        let second = connect(&url).await;
        first.transcript("thread-1").await.expect("adopt on the first");
        second.transcript("thread-1").await.expect("adopt on the second");
        server.wait_for_subscribers("thread-1", 2).await;

        first.release_session("thread-1").await.expect("release");
        assert_eq!(server.unsubscribe_calls(), 1, "exactly one unsubscribe");
        server.wait_for_subscribers("thread-1", 1).await;

        // The peer's stream survives, so the server had another subscriber.
        assert_eq!(
            server.push_item("thread-1", "item-1", "after the release"),
            1,
            "only the peer is still subscribed"
        );
        wait_for_text(&second, "thread-1", "after the release").await;
        assert!(
            first
                .projections
                .transcript("thread-1")
                .messages
                .iter()
                .all(|message| !message.text().contains("after the release")),
            "a released thread folds no further items"
        );
    }

    /// Releasing a session no read ever adopted is a `Ok(())` no-op: no
    /// `thread/unsubscribe` for a subscription this connection never made.
    #[tokio::test]
    async fn releasing_a_session_that_was_never_adopted_is_a_no_op() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        client
            .release_session("thread-1")
            .await
            .expect("an unadopted release is a no-op");
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.resume_calls(), 0, "a release never adopts");
    }

    /// Seed `count` adoptable threads (`thread-0`…).
    fn seed_held_threads(server: &FakeServer, count: usize) {
        for index in 0..count {
            server.seed_thread(ScriptedThread::adopted(
                &format!("thread-{index}"),
                "session-root",
                "/work/cola",
                "a real thread",
            ));
        }
    }

    /// Adopt `thread-0`… on `client`, so the connection holds `count` live
    /// subscriptions.
    async fn adopt_held_threads(client: &CodexClient, count: usize) {
        for index in 0..count {
            client
                .transcript(&format!("thread-{index}"))
                .await
                .expect("adopt");
        }
    }

    /// A process exit releases every subscription this connection still holds
    /// (issue #918): one `thread/unsubscribe` per held thread, and a report
    /// that names what it managed.
    #[tokio::test]
    async fn exit_detach_releases_every_held_thread() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        seed_held_threads(&server, 3);
        let client = connect(&url).await;
        adopt_held_threads(&client, 3).await;
        assert_eq!(server.unsubscribe_calls(), 0);

        let report = client.release_all(Duration::from_millis(500)).await;
        assert_eq!(report.requested, 3);
        assert_eq!(report.released, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(report.unfinished, 0);
        assert_eq!(
            server.unsubscribe_calls(),
            3,
            "every held thread is asked to unsubscribe exactly once"
        );
        assert_eq!(server.resume_calls(), 3, "a release pass never adopts");
    }

    /// A daemon that never answers `thread/unsubscribe` cannot hold an exit
    /// past the pass's budget (issue #918): the pass returns, reports what was
    /// left unfinished, and does not panic.
    #[tokio::test]
    async fn exit_detach_is_bounded_when_the_daemon_never_answers() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        seed_held_threads(&server, 2);
        let client = connect(&url).await;
        adopt_held_threads(&client, 2).await;
        server.silence_unsubscribe(2);

        let started = std::time::Instant::now();
        let report = client.release_all(Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the pass must return near its budget instead of waiting on the daemon"
        );
        assert_eq!(report.requested, 2);
        assert_eq!(report.released, 0);
        assert_eq!(report.unfinished, 2);
    }

    /// A daemon that refuses the release is reported as a failure and does not
    /// abort the pass (issue #918).
    #[tokio::test]
    async fn exit_detach_reports_a_refused_release() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        seed_held_threads(&server, 1);
        let client = connect(&url).await;
        adopt_held_threads(&client, 1).await;
        server.reject_unsubscribe(1);

        let report = client.release_all(Duration::from_millis(500)).await;
        assert_eq!(report.requested, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.released, 0);
        assert_eq!(server.unsubscribe_calls(), 1);
    }

    /// An exit pass on a connection that holds nothing sends nothing at all —
    /// no unsubscribe and, above all, no adoption (issue #918's "the normal
    /// paths gain no requests").
    #[tokio::test]
    async fn exit_detach_sends_nothing_when_nothing_is_held() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;

        let report = client.release_all(Duration::from_millis(50)).await;
        assert_eq!(report.requested, 0);
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.resume_calls(), 0, "an exit pass never adopts");
    }

    /// The active client's lifecycle hands the pass to its attached connection;
    /// unattached, there is nothing to give back and no error to report.
    #[tokio::test]
    async fn detaching_an_unattached_lifecycle_holds_nothing() {
        let directory = tempfile::tempdir().expect("tempdir");
        let settings = crate::config::CodexConfig::default();
        let environment = crate::codex::discovery::Environment {
            home: directory.path().to_path_buf(),
            cli: directory.path().join("no-codex"),
            version_timeout: Duration::from_millis(50),
            start_timeout: Duration::from_millis(50),
            socket_ready_timeout: Duration::from_millis(50),
            desktop: crate::codex::installation::DesktopInstallation::default(),
        };
        let lifecycle = CodexLifecycle::new(settings, environment, Box::new(crate::codex::ManagedProbe));
        let started = std::time::Instant::now();
        lifecycle.detach(Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an unattached detach must not discover or dial a daemon"
        );
    }

    /// A released thread is adoptable again: the next read sends a fresh
    /// `thread/resume` and its item stream works.
    #[tokio::test]
    async fn re_adopting_a_released_thread_resumes_again() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        client.release_session("thread-1").await.expect("release");
        server.wait_for_subscribers("thread-1", 0).await;

        client.transcript("thread-1").await.expect("re-adopt");
        assert_eq!(server.resume_calls(), 2, "the re-adoption resumes again");
        server.wait_for_subscribers("thread-1", 1).await;
        assert_eq!(server.push_item("thread-1", "item-2", "after re-adoption"), 1);
        wait_for_text(&client, "thread-1", "after re-adoption").await;
    }

    /// Issue #1442 review: a prompt arriving while the fresh idle check is in
    /// flight must wait for the detach decision, not fast-path the cached Live
    /// subscription that the check may be about to release.
    #[tokio::test]
    async fn ensure_subscription_waits_while_the_idle_check_is_in_flight() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.clear_calls();
        server.silence_next_thread_read();

        let releasing = tokio::spawn({
            let client = client.clone();
            async move { client.release_idle_session("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !server.call_log().iter().any(|method| method == "thread/read") {
            assert!(tokio::time::Instant::now() < deadline, "idle check never read");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let early =
            tokio::time::timeout(Duration::from_millis(20), client.ensure_subscription("thread-1")).await;
        assert!(
            early.is_err(),
            "ensure_subscription must wait out the in-flight idle check"
        );
        assert!(
            !releasing
                .await
                .expect("join")
                .expect("the timed-out idle check skips release"),
            "an unanswered idle confirmation does not release"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert!(
            !client.projections.is_detached("thread-1"),
            "the skipped release clears the tentative detached mark"
        );
        client
            .ensure_subscription("thread-1")
            .await
            .expect("the live subscription remains usable");
    }

    /// Issue #1442 review: an active status broadcast arriving while the
    /// fresh idle confirmation is in flight cancels the release; the original
    /// subscription stays live.
    #[tokio::test]
    async fn an_active_broadcast_during_idle_confirmation_cancels_the_release() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        let gate = server.hold_next_thread_read_response();

        let releasing = tokio::spawn({
            let client = client.clone();
            async move { client.release_idle_session("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.thread_read_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the idle confirmation read never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            client.projections.is_detached("thread-1"),
            "the detach is tentative while its confirmation is in flight"
        );
        client
            .projections
            .projection("thread-1")
            .lock()
            .expect("projection")
            .set_observed_status_at(Some(ThreadStatus::Active), u64::MAX);
        gate.add_permits(1);

        assert!(
            !releasing
                .await
                .expect("join")
                .expect("the cancelled detach is not an error"),
            "the active broadcast cancels the pending idle release"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
        assert!(
            !client.projections.is_detached("thread-1"),
            "the cancelled detach clears its tentative mark"
        );
    }

    /// Issue #1442 review: a detached thread whose status cache was cleared
    /// re-attaches conservatively instead of reporting a stale idle state.
    #[tokio::test]
    async fn a_cleared_status_cache_reattaches_a_detached_thread() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        server.set_turns(
            "thread-1",
            vec![scripted_turn(
                "turn-live",
                "inProgress",
                1_700_000_000,
                "item-live",
                "working",
            )],
        );
        client.projections.clear_statuses(client.threads().inbound_seq());

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(crate::backend::types::SessionStatus::Busy),
            "unknown status re-attaches and reads the live turn as busy"
        );
        assert_eq!(server.resume_calls(), 2);
        server.wait_for_subscribers("thread-1", 1).await;
        assert!(
            !client.projections.is_detached("thread-1"),
            "the re-attached thread is no longer detached"
        );
    }

    /// Issue #1442 review: clearing status for an idle detached thread is
    /// resolved by a read-only fresh read, not a subscription that would
    /// block Desktop's config refresh.
    #[tokio::test]
    async fn a_cleared_status_cache_keeps_an_idle_thread_detached() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        client.projections.clear_statuses(client.threads().inbound_seq());

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(crate::backend::types::SessionStatus::Idle),
            "the fresh read proves idle without re-subscribing"
        );
        assert_eq!(server.resume_calls(), 1);
        assert_eq!(server.subscribers("thread-1"), 0);
        assert!(
            client.projections.is_detached("thread-1"),
            "an idle thread stays detached across status-cache recovery"
        );
    }

    /// Issue #1442 review: a newer idle broadcast arriving during the fresh
    /// active read wins, so the stale read does not re-attach.
    #[tokio::test]
    async fn a_newer_idle_broadcast_overrides_a_stale_active_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        server.set_thread_status("thread-1", json!({ "type": "active", "activeFlags": [] }));
        client.projections.clear_statuses(client.threads().inbound_seq());
        let gate = server.hold_next_thread_read_response();
        let reading = tokio::spawn({
            let client = client.clone();
            async move { client.session_status("thread-1", None).await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.thread_read_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the fresh read never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        client
            .projections
            .projection("thread-1")
            .lock()
            .expect("projection")
            .set_observed_status_at(Some(ThreadStatus::Idle), u64::MAX);
        gate.add_permits(1);

        assert_eq!(
            reading.await.expect("join").expect("status read"),
            Some(crate::backend::types::SessionStatus::Idle),
            "the newer idle broadcast wins over the stale active read"
        );
        assert_eq!(
            server.resume_calls(),
            1,
            "the stale active read did not re-attach"
        );
        assert_eq!(
            server.subscribers("thread-1"),
            0,
            "the detached thread stayed at zero subscribers"
        );
        assert!(
            client.projections.is_detached("thread-1"),
            "the newer idle broadcast keeps the thread detached"
        );
    }

    /// Issue #1442 review: a re-attach during a delayed detached history read
    /// must not let the stale history page overwrite the live projection.
    #[tokio::test]
    async fn a_reattach_during_a_delayed_history_read_keeps_the_live_turn() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "idle");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "old",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        server.set_turns_page_delay("thread-1", 500);
        let before = server.turns_calls();
        let reading = tokio::spawn({
            let client = client.clone();
            async move { client.transcript("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turns_calls() == before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the detached history read never reached its turn page"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        server.set_turns_page_delay("thread-1", 0);
        server.set_turns(
            "thread-1",
            vec![
                scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "old"),
                scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "new"),
            ],
        );
        server.push_notification(
            "thread/status/changed",
            json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] },
            }),
        );
        loop {
            let live = client.projections.transcript("thread-1");
            if !client.projections.is_detached("thread-1")
                && live.messages.iter().any(|message| message.text().contains("new"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the active broadcast never re-attached and folded the new turn"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let original = reading.await.expect("join").expect("the detached read completes");
        assert!(
            original
                .messages
                .iter()
                .any(|message| message.text().contains("new")),
            "the reattached live projection keeps the new turn: {:?}",
            original.messages
        );
        let after = client.transcript("thread-1").await.expect("live transcript");
        assert!(
            after
                .messages
                .iter()
                .any(|message| message.text().contains("new")),
            "the delayed history page did not overwrite the live turn: {:?}",
            after.messages
        );
    }

    /// Issue #1495: an idle detach makes the next read rebuild the projection
    /// from `thread/turns/list`. For a large MCP result that persisted history
    /// is a 64 KiB truncation preview, so the detached read must keep the live
    /// completed result rather than report a changed tool panel.
    #[tokio::test]
    async fn an_idle_detach_resync_keeps_a_large_live_mcp_result() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "large mcp result",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        let arguments = json!({ "code": "await sky.get_window_state()" });
        let (live_result, preview) = crate::codex::test_server::large_mcp_result_fixture();
        assert_eq!(
            server.push_to_thread(
                "thread-1",
                "item/started",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "startedAtMs": 1_700_000_000_500_i64,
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
                }),
            ),
            1
        );
        assert_eq!(
            server.push_to_thread(
                "thread-1",
                "item/completed",
                json!({
                    "threadId": "thread-1",
                    "turnId": "turn-1",
                    "completedAtMs": 1_700_000_000_700_i64,
                    "item": {
                        "type": "mcpToolCall",
                        "id": "item-mcp",
                        "server": "cua_repl",
                        "tool": "js",
                        "status": "completed",
                        "arguments": arguments,
                        "result": live_result.clone(),
                        "error": null
                    }
                }),
            ),
            1
        );
        let tool_call = |transcript: &SessionTranscript| {
            transcript
                .messages
                .iter()
                .filter(|message| message.id.as_str() == "item-mcp")
                .flat_map(|message| message.parts.iter())
                .find_map(|part| match part {
                    crate::backend::Part::Tool(call) => Some(call.clone()),
                    _ => None,
                })
                .expect("the completed MCP item projects a tool part")
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let before = loop {
            let transcript = client.transcript("thread-1").await.expect("live read");
            if transcript
                .messages
                .iter()
                .any(|message| message.id.as_str() == "item-mcp")
            {
                break tool_call(&transcript);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the live MCP item never reached the transcript"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(before.output.raw, Some(live_result));

        server.set_turns(
            "thread-1",
            vec![json!({
                "id": "turn-1",
                "status": "completed",
                "startedAt": 1_700_000_000,
                "completedAt": 1_700_000_001,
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
            })],
        );
        assert!(
            client
                .release_idle_session("thread-1")
                .await
                .expect("idle detach")
        );
        server.wait_for_subscribers("thread-1", 0).await;

        let detached = client.transcript("thread-1").await.expect("detached read");
        let after = tool_call(&detached);
        assert_eq!(
            after, before,
            "the detached history resync must keep the live completed MCP result"
        );
    }

    /// Issue #1442 review: an active broadcast queued behind an idle release
    /// must not re-attach after a newer idle broadcast supersedes it.
    #[tokio::test]
    async fn a_queued_active_reattach_skips_after_a_newer_idle_broadcast() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        let adoption = client.projections.adoption_lock("thread-1");
        let guard = adoption.lock().await;
        let projection = client.projections.projection("thread-1");
        projection
            .lock()
            .expect("projection")
            .set_observed_status_at(Some(ThreadStatus::Active), u64::MAX - 1);
        Projections::spawn_reattach(
            client.threads().clone(),
            Arc::clone(&client.projections),
            "thread-1".to_string(),
        );
        tokio::task::yield_now().await;
        projection
            .lock()
            .expect("projection")
            .set_observed_status_at(Some(ThreadStatus::Idle), u64::MAX);
        drop(guard);

        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        while tokio::time::Instant::now() < deadline {
            assert_eq!(
                server.resume_calls(),
                1,
                "the stale queued reattach did not resume"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(server.subscribers("thread-1"), 0, "no subscriber was restored");
        assert!(
            client.projections.is_detached("thread-1"),
            "the queued stale reattach keeps the thread detached"
        );
    }

    /// Issue #1442 review: `/compact` holds the interaction guard from before
    /// its subscription check until the request is sent, so an idle release
    /// cannot detach underneath it.
    #[tokio::test]
    async fn an_in_flight_compact_blocks_idle_detach() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        let gate = server.hold_next_compact_response();
        let compacting = tokio::spawn({
            let client = client.clone();
            async move { client.compact("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.compact_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the compact request never reached the gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(
            !client
                .release_idle_session("thread-1")
                .await
                .expect("the detach check is not an error"),
            "an in-flight compact keeps the live subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0, "the compact prevents unsubscribe");
        assert_eq!(server.subscribers("thread-1"), 1, "the subscriber stays live");
        gate.add_permits(1);
        compacting
            .await
            .expect("join")
            .expect("the compact request completes");
        assert_eq!(server.resume_calls(), 1, "compact did not re-subscribe");
    }

    /// Issue #1442 review: an in-flight prompt holds the interaction guard so
    /// idle detach cannot release the subscription it is about to use.
    #[tokio::test]
    async fn an_in_flight_prompt_blocks_idle_detach() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        let gate = server.hold_next_turn_start_response();
        let prompting = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .prompt("thread-1", "start", &[], &[], None, None, None, None)
                    .await
            }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turn_start_gate_entered() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the prompt never reached turn/start"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "an in-flight prompt keeps the subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        gate.add_permits(1);
        prompting.await.expect("join").expect("the prompt completes");
    }

    /// Issue #1442 review: an ambiguous timed-out unsubscribe keeps the
    /// detached mark so the next resume carries no config overrides.
    #[tokio::test]
    async fn an_ambiguous_unsubscribe_timeout_preserves_the_desktop_config() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        server.seed_thread_config("thread-1", json!({ "model_reasoning_summary": "concise" }));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("initial attach");
        server.wait_for_subscribers("thread-1", 1).await;
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" }))
        );

        server.silence_unsubscribe(1);
        assert!(
            client
                .release_idle_session("thread-1")
                .await
                .expect_err("timeout is reported")
                .to_string()
                .contains("did not answer"),
            "the timeout names the unanswered unsubscribe"
        );
        assert!(
            client.projections.is_detached("thread-1"),
            "an ambiguous timeout keeps detached"
        );
        client
            .ensure_subscription("thread-1")
            .await
            .expect("re-attach after the ambiguous timeout");
        let last = server.resume_params().pop().expect("reattach resume");
        assert!(
            last.get("config").is_none(),
            "the retry carries no config override: {last:?}"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" })),
            "the Desktop config is preserved"
        );
    }

    /// Issue #1442 review: a later direct-unsubscribe retry after a timeout
    /// rechecks the fresh status, so an active Desktop turn is not unsubscribed.
    #[tokio::test]
    async fn a_direct_release_retry_keeps_an_active_turn_subscribed() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.silence_unsubscribe(1);
        client
            .release_idle_session("thread-1")
            .await
            .expect_err("the unanswered unsubscribe times out");
        server.set_thread_status("thread-1", json!({ "type": "active", "activeFlags": [] }));

        assert!(
            !client
                .release_idle_session("thread-1")
                .await
                .expect("the retry check is not an error"),
            "the retry skips release while the fresh read reports active"
        );
        assert_eq!(
            server.unsubscribe_calls(),
            1,
            "the active turn prevents a second unsubscribe"
        );
        assert_eq!(
            server.subscribers("thread-1"),
            1,
            "the server subscriber stays alive"
        );
        assert!(
            client.projections.is_detached("thread-1"),
            "the skipped retry keeps the detached mark for the re-attach"
        );
    }

    /// Issue #1442 review: clearing status while detached stays unknown if
    /// the recovery resume fails; the status read must not claim Idle.
    #[tokio::test]
    async fn a_failed_status_recovery_keeps_the_status_unknown() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        client.projections.clear_statuses(client.threads().inbound_seq());
        server.fail_turns_pages(1);

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            None,
            "unknown status must not report Idle when the fresh read fails"
        );
        assert!(
            client.projections.is_detached("thread-1"),
            "the failed recovery keeps detached"
        );
        assert!(
            client.projections.status_lost("thread-1"),
            "the failed recovery keeps status unknown"
        );
    }

    /// Issue #1442 review: a detached thread whose fresh `thread/read` says
    /// active re-attaches even when the turn list has not caught up yet.
    #[tokio::test]
    async fn a_fresh_active_thread_status_reattaches_without_listed_turns() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        server.set_thread_status("thread-1", json!({ "type": "active", "activeFlags": [] }));
        client.projections.clear_statuses(client.threads().inbound_seq());

        assert_eq!(
            client
                .session_status("thread-1", None)
                .await
                .expect("status read"),
            Some(crate::backend::types::SessionStatus::Busy),
            "the fresh active status is reported as busy"
        );
        assert_eq!(server.resume_calls(), 2);
        server.wait_for_subscribers("thread-1", 1).await;
        assert!(
            !client.projections.is_detached("thread-1"),
            "the active fresh status re-attached the thread"
        );
    }

    /// Issue #1442 review: a rejected unsubscribe leaves the server subscriber
    /// alive; a later idle sweep retries through a direct unsubscribe even
    /// though the local consumer channel is gone.
    #[tokio::test]
    async fn a_rejected_detach_is_cleaned_by_a_later_direct_unsubscribe() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.reject_unsubscribe(1);

        let error = client
            .release_idle_session("thread-1")
            .await
            .expect_err("the refusal is reported");
        assert!(error.to_string().contains("thread unsubscribe failed"), "{error}");
        assert_eq!(
            server.subscribers("thread-1"),
            1,
            "the rejected unsubscribe left the server subscriber alive"
        );

        assert!(
            client
                .release_idle_session("thread-1")
                .await
                .expect("the later sweep retries"),
            "the direct unsubscribe releases the stale server subscriber"
        );
        assert_eq!(server.unsubscribe_calls(), 2);
        assert_eq!(server.subscribers("thread-1"), 0);
        assert!(
            client.projections.is_detached("thread-1"),
            "the cleaned thread is detached"
        );
    }

    /// Issue #1442 review: a fresh server read closes the stale-status race;
    /// an in-progress turn the client has not folded yet blocks the detach.
    #[tokio::test]
    async fn a_fresh_read_of_an_active_turn_blocks_idle_detach() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        assert!(
            client.projections.observed_status("thread-1") != Some(ThreadStatus::Active),
            "the client's cached status is not active"
        );
        server.set_turns(
            "thread-1",
            vec![scripted_turn(
                "turn-live",
                "inProgress",
                1_700_000_000,
                "item-live",
                "working",
            )],
        );

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "the fresh read sees the live turn despite the cached idle state"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
    }

    /// Issue #1442: an idle mapped thread detaches with its cache retained;
    /// detached reads fetch persisted history through `thread/read` and
    /// `thread/turns/list` without sending `thread/resume`.
    #[tokio::test]
    async fn detaching_an_idle_thread_keeps_its_cache_and_reads_without_resubscribing() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "idle");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;
        let first = client.transcript("thread-1").await.expect("adopt");
        assert!(
            first
                .messages
                .iter()
                .any(|message| message.text().contains("one"))
        );
        server.wait_for_subscribers("thread-1", 1).await;

        assert!(
            client
                .release_idle_session("thread-1")
                .await
                .expect("idle detach"),
            "an idle subscribed thread is released"
        );
        assert_eq!(server.unsubscribe_calls(), 1);
        server.wait_for_subscribers("thread-1", 0).await;
        assert!(client.projections.is_detached("thread-1"));
        assert_eq!(
            client.projections.projection_count(),
            1,
            "the retained cache stays while detached"
        );

        server.set_turns(
            "thread-1",
            vec![
                scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
                scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            ],
        );
        let observed = client.transcript("thread-1").await.expect("detached read");
        assert!(
            observed
                .messages
                .iter()
                .any(|message| message.text().contains("two"))
        );
        assert_eq!(
            server.resume_calls(),
            1,
            "a detached read observes history without subscribing"
        );
        assert_eq!(server.subscribers("thread-1"), 0);
    }

    /// Issue #1442: an external turn whose active status broadcast arrives
    /// while detached re-attaches on demand and backfills the history.
    #[tokio::test]
    async fn an_active_broadcast_reattaches_a_detached_thread_and_backfills_history() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "idle");
        thread.turns = vec![scripted_turn(
            "turn-1",
            "completed",
            1_700_000_000,
            "item-1",
            "one",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;

        server.set_turns(
            "thread-1",
            vec![
                scripted_turn("turn-1", "completed", 1_700_000_000, "item-1", "one"),
                scripted_turn("turn-2", "completed", 1_700_000_010, "item-2", "two"),
            ],
        );
        server.push_notification(
            "thread/status/changed",
            json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] },
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let backfilled = client.transcript("thread-1").await.expect("reattach");
            if !client.projections.is_detached("thread-1")
                && backfilled
                    .messages
                    .iter()
                    .any(|message| message.text().contains("two"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the reattach never backfilled the history that changed while detached"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(server.resume_calls(), 2, "the active broadcast reattached");
        server.wait_for_subscribers("thread-1", 1).await;
    }

    /// Issue #1442: an active status broadcast on a detached thread triggers
    /// the best-effort re-attach itself, without waiting for a later read.
    #[tokio::test]
    async fn an_active_broadcast_reattaches_without_a_read() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;

        server.push_notification(
            "thread/status/changed",
            json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] },
            }),
        );
        server.wait_for_subscribers("thread-1", 1).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.projections.is_detached("thread-1") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the active broadcast never re-attached the detached thread"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(server.resume_calls(), 2);
    }

    /// Issue #1442: a live turn blocks idle detach.
    #[tokio::test]
    async fn an_active_turn_keeps_the_subscription() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "busy");
        thread.turns = vec![scripted_turn(
            "turn-live",
            "inProgress",
            1_700_000_000,
            "item-live",
            "working",
        )];
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        assert!(client.projections.live_turn("thread-1").is_some());

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "an active turn must keep its subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
    }

    /// Issue #1442: a pending approval blocks idle detach.
    #[tokio::test]
    async fn a_pending_approval_keeps_the_subscription() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.request_to_subscribers(
            "thread-1",
            "item/commandExecution/requestApproval",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-1",
                "command": "rm -rf build",
                "cwd": "/work/cola",
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.list_permissions(None).await.expect("list").is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "approval never arrived");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "a pending approval keeps the subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
    }

    /// Issue #1442: a pending question blocks idle detach.
    #[tokio::test]
    async fn a_pending_question_keeps_the_subscription() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.request_to_subscribers(
            "thread-1",
            "item/tool/requestUserInput",
            json!({
                "threadId": "thread-1",
                "turnId": "turn-1",
                "itemId": "item-1",
                "isBlocking": true,
                "questions": [{ "id": "q1", "question": "Continue?" }],
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client.list_questions(None).await.expect("list").is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "question never arrived");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "a pending question keeps the subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
    }

    /// Issue #1442: an observed active status blocks idle detach before any
    /// history page arrives.
    #[tokio::test]
    async fn an_observed_active_status_keeps_the_subscription() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.push_notification(
            "thread/status/changed",
            json!({
                "threadId": "thread-1",
                "status": { "type": "active", "activeFlags": [] },
            }),
        );
        wait_for_observed_status(&client, "thread-1", Some(ThreadStatus::Active)).await;

        assert!(
            !client.release_idle_session("thread-1").await.expect("check"),
            "an active status keeps the subscription"
        );
        assert_eq!(server.unsubscribe_calls(), 0);
        assert_eq!(server.subscribers("thread-1"), 1);
    }

    async fn desktop_resume_on(
        client: &CodexClient,
        thread_id: &str,
        summary: crate::config::ReasoningSummary,
    ) {
        client
            .connection()
            .request(
                "thread/resume",
                json!({
                    "threadId": thread_id,
                    "config": { "model_reasoning_summary": summary.as_str() },
                }),
            )
            .await
            .expect("desktop configured thread/resume");
    }

    async fn desktop_release(client: &CodexClient, thread_id: &str) {
        client
            .connection()
            .request("thread/unsubscribe", json!({ "threadId": thread_id }))
            .await
            .expect("desktop thread/unsubscribe");
    }

    /// Issue #1442: a zero-subscriber idle resume applies fresh config
    /// immediately; cola's later re-attach carries no config and preserves it,
    /// while another configured resume is still ignored behind an active
    /// subscriber.
    #[tokio::test]
    async fn a_zero_subscriber_resume_applies_config_and_cola_reattaches_without_overriding_it() {
        use crate::config::ReasoningSummary;

        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let desktop = connect(&url).await;
        desktop_resume_on(&desktop, "thread-1", ReasoningSummary::Detailed).await;
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "detailed" }))
        );
        desktop_release(&desktop, "thread-1").await;
        server.wait_for_subscribers("thread-1", 0).await;

        let cola = connect(&url).await;
        cola.transcript("thread-1").await.expect("cola attach");
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "detailed" })),
            "cola attaching with no config preserves the Desktop config"
        );

        let newer = connect(&url).await;
        desktop_resume_on(&newer, "thread-1", ReasoningSummary::Concise).await;
        assert_eq!(
            server.ignored_overrides(),
            1,
            "an override behind an active subscriber is ignored"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "detailed" }))
        );
        desktop_release(&newer, "thread-1").await;
        server.wait_for_subscribers("thread-1", 1).await;

        assert!(cola.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;
        desktop_resume_on(&newer, "thread-1", ReasoningSummary::Concise).await;
        assert_eq!(
            server.ignored_overrides(),
            1,
            "zero subscribers let the loaded idle thread apply the override without unload"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" }))
        );

        cola.ensure_subscription("thread-1").await.expect("cola reattach");
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" })),
            "cola re-attaching without config preserves the fresh Desktop config"
        );
        let last = server.resume_params().pop().expect("cola resume");
        assert!(
            last.get("config").is_none(),
            "cola re-attach sends no config: {last:?}"
        );
        assert_eq!(
            server.subscribers("thread-1"),
            2,
            "cola and Desktop now share the thread"
        );

        let desktop_again = connect(&url).await;
        desktop_resume_on(&desktop_again, "thread-1", ReasoningSummary::Detailed).await;
        assert_eq!(
            server.ignored_overrides(),
            2,
            "a new configured resume is still blocked while cola holds a subscriber"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" }))
        );
    }

    /// Issue #1442 review: a failed re-attach after an idle detach must keep
    /// the detached mark, so the retry still preserves Desktop's config.
    #[tokio::test]
    async fn a_failed_reattach_after_detach_keeps_config_preservation() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        server.seed_thread_config("thread-1", json!({ "model_reasoning_summary": "concise" }));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("initial attach");
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" }))
        );
        assert!(client.release_idle_session("thread-1").await.expect("detach"));
        server.wait_for_subscribers("thread-1", 0).await;

        server.reject_resume(1);
        client
            .ensure_subscription("thread-1")
            .await
            .expect("failed re-attach is recorded");
        assert!(
            client.projections.is_detached("thread-1"),
            "a failed re-attach restores the detached mark"
        );
        assert_eq!(server.resume_calls(), 2);
        assert!(
            server.resume_params()[1].get("config").is_none(),
            "the failed re-attach itself carried no config"
        );
        assert_eq!(server.subscribers("thread-1"), 0);

        client
            .ensure_subscription("thread-1")
            .await
            .expect("retry attach");
        assert_eq!(server.resume_calls(), 3);
        assert!(
            server.resume_params()[2].get("config").is_none(),
            "the retry after a failed re-attach still sends no config"
        );
        assert_eq!(
            server.thread_config("thread-1"),
            Some(json!({ "model_reasoning_summary": "concise" })),
            "the retry preserves the Desktop config instead of overriding it"
        );
        server.wait_for_subscribers("thread-1", 1).await;
    }

    /// Issue #1442 review: a rejected idle detach does not leave the thread
    /// detached; a later read re-adopts and a later idle sweep retries and
    /// succeeds.
    #[tokio::test]
    async fn a_rejected_idle_detach_stays_retryable() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.reject_unsubscribe(1);

        let error = client
            .release_idle_session("thread-1")
            .await
            .expect_err("the rejection is reported");
        assert!(error.to_string().contains("thread unsubscribe failed"), "{error}");
        assert!(
            !client.projections.is_detached("thread-1"),
            "a failed release must not leave the thread detached"
        );
        assert_eq!(
            client.projections.state("thread-1"),
            None,
            "the failed release dropped the local handle"
        );

        client
            .transcript("thread-1")
            .await
            .expect("re-adopt after refusal");
        assert!(
            client
                .release_idle_session("thread-1")
                .await
                .expect("retry detach"),
            "the retry releases the re-adopted idle subscription"
        );
        assert!(client.projections.is_detached("thread-1"));
        assert_eq!(server.unsubscribe_calls(), 2);
    }

    /// Issue #1442 review: a prompt's `ensure_subscription` must not return
    /// through the Live fast path while an idle unsubscribe is still queued;
    /// it waits for that release to finish and then attaches afresh.
    #[tokio::test]
    async fn ensure_subscription_waits_while_an_idle_release_is_in_flight() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "idle",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.silence_unsubscribe(1);

        let releasing = tokio::spawn({
            let client = client.clone();
            async move { client.release_idle_session("thread-1").await }
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.unsubscribe_calls() == 0 {
            assert!(tokio::time::Instant::now() < deadline, "release never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let early =
            tokio::time::timeout(Duration::from_millis(20), client.ensure_subscription("thread-1")).await;
        assert!(
            early.is_err(),
            "ensure_subscription must wait out an in-flight release"
        );
        let error = releasing
            .await
            .expect("join")
            .expect_err("the silent unsubscribe times out");
        assert!(error.to_string().contains("did not answer"), "{error}");
        assert!(
            client.projections.is_detached("thread-1"),
            "an ambiguous timed-out release stays detached to preserve config"
        );

        client
            .ensure_subscription("thread-1")
            .await
            .expect("re-attach after the timed-out release");
        assert!(
            !client.projections.is_detached("thread-1"),
            "the re-attach clears the detached mark"
        );
        assert!(
            client.projections.is_seeded("thread-1"),
            "the re-attach seeds a live subscription"
        );
    }

    /// A server that refuses `thread/unsubscribe` reports the failure to the
    /// caller, but the local teardown already happened: the next read adopts
    /// again rather than sitting on a phantom subscription.
    #[tokio::test]
    async fn a_refused_unsubscribe_is_reported_and_the_thread_re_adopts() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.reject_unsubscribe(1);

        let error = client
            .release_session("thread-1")
            .await
            .expect_err("the refusal is reported");
        assert!(error.to_string().contains("thread unsubscribe failed"), "{error}");

        client.transcript("thread-1").await.expect("re-adopt");
        assert_eq!(server.resume_calls(), 2);
        server.wait_for_subscribers("thread-1", 1).await;
    }

    /// Spec #930: creation carries the model only. `thread/start` has no
    /// `modelProvider` (a provider is a config fact), and creation performs no
    /// `config/read` pre-flight — there is no provider choice to validate.
    #[tokio::test]
    async fn create_session_sends_the_chosen_model_without_a_provider() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let client = connect(&url).await;

        let input = crate::backend::types::CreateSessionInput {
            id: None,
            agent: None,
            model: crate::backend::parsing::parse_model("deepseek/deepseek-v4-pro"),
            location: Some(crate::backend::types::Location {
                directory: "/work/cola".into(),
            }),
            origin: crate::config::ThreadOrigin::ColaCreated,
        };
        let session = Backend::create_session(&client, &input).await.expect("create");

        let params = server.start_params();
        assert_eq!(params.len(), 1, "one thread/start: {params:?}");
        assert_eq!(params[0]["cwd"], "/work/cola");
        assert_eq!(
            params[0]["model"], "deepseek-v4-pro",
            "the chosen model rides the creation: {params:?}"
        );
        assert!(
            params[0].get("modelProvider").is_none(),
            "a provider is a config fact, never a creation field: {params:?}"
        );
        assert_eq!(
            server.config_read_calls(),
            0,
            "creation performs no config pre-flight"
        );
        assert_eq!(
            client.projections.model(&session.id).map(|model| model.model_id),
            Some("deepseek-v4-pro".to_string()),
            "the created thread's ordered fact names the model"
        );
    }

    /// Issue #910 (extra finding): the subscription epoch counter never restarts,
    /// so a thread that was evicted and re-created cannot mint an epoch an old
    /// ack still owns.
    #[tokio::test]
    async fn subscription_epochs_are_monotonic_across_eviction() {
        let projections = Projections::default();
        let first = projections.begin_subscription("thread-1");
        projections.set_state("thread-1", SubscriptionState::Live);
        projections.evict("thread-1", true);
        let second = projections.begin_subscription("thread-1");
        assert!(
            second > first,
            "a re-created subscription must not reuse an evicted epoch"
        );
        projections.set_state("thread-1", SubscriptionState::Live);

        // A late ack from the evicted subscription is ignored.
        projections.released("thread-1", first, false, &Ok(()));
        assert_eq!(
            projections.state("thread-1"),
            Some(SubscriptionState::Live),
            "an old epoch cannot evict the re-created subscription"
        );
    }

    /// Spec #922 gate review: a deleted thread keeps no next-turn pending or
    /// applied effort. Nothing can consume them, and a re-created id must not
    /// inherit them.
    #[tokio::test]
    async fn deleting_a_thread_forgets_its_pending_and_applied_effort() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread to delete",
        ));
        let client = connect(&url).await;
        client
            .record_pending_model("thread-1", "openai/gpt-5.1", Some("high"))
            .await
            .expect("the pending model");
        client
            .projections
            .pending
            .record_applied_effort("thread-1", Some("high".into()));
        assert!(client.projections.pending.has_pending("thread-1"));
        assert_eq!(
            client.projections.pending.applied_effort("thread-1"),
            Some(Some("high".into()))
        );

        Backend::delete_session(&client, "thread-1")
            .await
            .expect("the delete");

        assert!(
            !client.projections.pending.has_pending("thread-1"),
            "a deleted thread keeps no pending"
        );
        assert_eq!(
            client.projections.pending.applied_effort("thread-1"),
            None,
            "a deleted thread keeps no applied effort"
        );
        assert_eq!(server.deleted_threads(), vec!["thread-1".to_string()]);
    }

    /// Ordinary subscription loss invalidates the model fact too: while cola
    /// holds no subscription, a peer may move the thread, so a cached provider
    /// must not classify a pick as per-turn and send its model to the peer's
    /// real provider (issue #910).
    #[tokio::test]
    async fn an_ordinary_subscription_loss_forgets_the_provider_fact() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        assert_eq!(
            client
                .projections
                .model("thread-1")
                .map(|model| model.provider_id),
            Some("openai".to_string())
        );

        client.projections.forget("thread-1");

        assert_eq!(
            client.projections.model("thread-1"),
            None,
            "a dead subscription leaves the provider unknown, not stale"
        );
        assert_eq!(
            Backend::known_thread_provider(&client, "thread-1").await,
            None,
            "no cached provider survives the subscription"
        );
    }

    /// Issue #910, item 6: `thread/settings/updated` is the server's own
    /// thread-level broadcast; consuming it moves the ordered provider/model
    /// fact without a read. The pinned daemon does not send it for a
    /// resume-over-provider to a just-resubscribed connection (measured), so the
    /// read-back never depends on it — but a server that does send it is
    /// followed.
    #[tokio::test]
    async fn a_thread_settings_broadcast_updates_the_model_fact() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a shared thread",
        ));
        server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        assert_eq!(
            client.projections.model("thread-1").map(|m| m.provider_id),
            Some("openai".to_string())
        );
        assert_eq!(
            server.push_thread_settings("thread-1", "deepseek-v4-pro", "deepseek", Some("high")),
            1,
            "the broadcast reaches the subscriber"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let held = client.projections.model("thread-1");
            if held.as_ref().map(|m| m.provider_id.as_str()) == Some("deepseek") {
                assert_eq!(held.unwrap().model_id, "deepseek-v4-pro");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the settings broadcast never reached the projection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Spec #922 acceptance 2: no `thread/resume` ever carries a provider — the
    /// provider is sent only by `thread/start` (a Pending Session's creation
    /// pair). Asserted over the adoption and the prompt that follows it.
    #[tokio::test]
    async fn thread_resume_never_carries_a_provider() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt the thread");
        let model = crate::backend::parsing::parse_model("deepseek/deepseek-v4-pro");
        Backend::prompt(
            &client,
            "thread-1",
            "hello",
            &[],
            &[],
            model.as_ref(),
            Some("high"),
            None,
            None,
        )
        .await
        .expect("prompt");

        let resumes = server.resume_params();
        assert!(!resumes.is_empty(), "the adoption resumed the thread");
        for params in &resumes {
            assert!(
                params.get("modelProvider").is_none(),
                "thread/resume must never carry a provider: {params}"
            );
        }
    }

    /// Issue #910 acceptance 5: no turn path ever carries a provider — the
    /// protocol has no such field on `turn/start`, and a picker's provider is
    /// a thread fact. Asserted over every recorded turn request.
    #[tokio::test]
    async fn turn_start_never_carries_a_provider() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a real thread",
        ));
        let client = connect(&url).await;
        // The bridge's lifecycle messages name the configured client, not the
        // adapter the sentence was first written for (#906 follow-up).
        assert_eq!(Backend::client_name(&client), "Codex");
        assert!(Backend::start_hint(&client).contains("codex app-server daemon start"));

        let model = crate::backend::parsing::parse_model("openai/gpt-5.1-codex");
        Backend::prompt(
            &client,
            "thread-1",
            "hello",
            &[],
            &[],
            model.as_ref(),
            Some("high"),
            None,
            None,
        )
        .await
        .expect("prompt");

        let params = server.turn_params("thread-1");
        assert!(!params.is_empty(), "the prompt really reached turn/start");
        for params in &params {
            for field in ["modelProvider", "provider", "model_provider"] {
                assert!(
                    params.get(field).is_none(),
                    "turn/start must never carry `{field}`: {params}"
                );
            }
        }
        assert_eq!(params[0]["model"], "gpt-5.1-codex");
        assert_eq!(params[0]["effort"], "high");
    }
    /// Codex publishes `mcpServerStatus/list` but has no location-owned form
    /// surface, so the full `/mcp` capability is **not applicable**: the trait
    /// default answers `None` without a connection or a request (ADR-0103).
    #[tokio::test]
    async fn mcp_surface_is_not_applicable_to_codex() {
        let (_server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let client = connect(&url).await;
        assert_eq!(
            client.mcp_server_statuses(Some("/work")).await.unwrap(),
            None,
            "Codex has no full MCP pull surface"
        );
    }

    /// Ticket #1467: an adopted Thread Origin never receives the capability
    /// provisioning plan at `thread/start`, even when Computer Use is enabled
    /// and available.
    #[tokio::test]
    async fn adopted_origin_creation_never_sends_a_provisioning_plan() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let plan = crate::codex::test_server::sample_computer_use_plan();
        let client = connect_with_computer_use(&url, plan).await;
        Backend::create_session(
            &client,
            &CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: Some(crate::backend::types::Location {
                    directory: "/work/cola".into(),
                }),
                origin: crate::config::ThreadOrigin::Adopted,
            },
        )
        .await
        .expect("create");
        let starts = server.start_params();
        assert_eq!(starts.len(), 1, "one thread/start: {starts:?}");
        assert_eq!(
            starts[0]["config"],
            json!({ "model_reasoning_summary": "detailed" }),
            "an adopted origin gets creation defaults but no cua_repl plan: {starts:?}"
        );
        assert!(
            !starts[0].to_string().contains("cua_repl"),
            "no capability override for adopted origin: {starts:?}"
        );
    }

    /// Ticket #1467: a cold-resumed cola thread carries no `thread/resume`
    /// config override (no silent re-provisioning) and reports the capability
    /// absent from the server's own status list.
    #[tokio::test]
    async fn cold_resumed_cola_thread_reports_computer_use_absent_without_reprovisioning() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_mcp_server_statuses(json!({
            "data": [{
                "name": "node_repl",
                "runtimeStatus": "connected",
                "toolsError": null,
            }],
            "nextCursor": null
        }));
        let plan = crate::codex::test_server::sample_computer_use_plan();
        let first = connect_with_computer_use(&url, plan.clone()).await;
        let session = Backend::create_session(
            &first,
            &CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: Some(crate::backend::types::Location {
                    directory: "/work/cola".into(),
                }),
                origin: crate::config::ThreadOrigin::ColaCreated,
            },
        )
        .await
        .expect("create");
        assert!(
            server.start_params()[0].to_string().contains("cua_repl"),
            "the cola-created start carried the plan: {:?}",
            server.start_params()
        );
        server.mark_history(&session.id);

        let cold = connect_with_computer_use(&url, plan).await;
        cold.transcript(&session.id).await.expect("cold resume");
        let resumes = server.resume_params();
        assert_eq!(resumes.len(), 1, "one cold resume: {resumes:?}");
        assert!(
            resumes[0].get("config").is_none() && !resumes[0].to_string().contains("cua_repl"),
            "a cold resume must not re-provision: {resumes:?}"
        );

        let capabilities = cold
            .session_capabilities(&session.id, Some("/work/cola"))
            .await
            .expect("capability read")
            .expect("Codex publishes session capabilities");
        assert!(
            capabilities.computer_use_enabled,
            "the enabled setting is reported for the absent explanation"
        );
        assert!(
            capabilities
                .servers
                .iter()
                .all(|server| server.name != "cua_repl"),
            "the cold-resumed thread lacks cua_repl: {:?}",
            capabilities.servers
        );
    }

    #[tokio::test]
    async fn session_capabilities_project_the_thread_scoped_mcp_status_fixture() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_mcp_server_statuses(json!({
            "data": [
                {
                    "name": "node_repl",
                    "runtimeStatus": "connected",
                    "toolsError": null,
                },
                {
                    "name": "artifact_session",
                    "runtimeStatus": "failed",
                    "toolsError": "MCP startup failed: spawn /old/runtime/artifact/run: os error 3",
                },
                {
                    "name": "codex_app",
                    "runtimeStatus": "disabled",
                    "toolsError": null,
                }
            ],
            "nextCursor": null
        }));
        let client = connect(&url).await;

        let capabilities = client
            .session_capabilities("thread-7", Some("/work"))
            .await
            .expect("the status read")
            .expect("Codex publishes session capabilities");

        assert_eq!(
            capabilities
                .servers
                .iter()
                .map(|server| (server.name.as_str(), server.state))
                .collect::<Vec<_>>(),
            vec![
                ("node_repl", crate::backend::types::McpServerState::Connected),
                ("artifact_session", crate::backend::types::McpServerState::Failed),
                ("codex_app", crate::backend::types::McpServerState::Disabled),
            ]
        );
        let failed = &capabilities.servers[1];
        assert_eq!(failed.runtime_status.as_deref(), Some("failed"));
        assert!(
            failed
                .tools_error
                .as_deref()
                .is_some_and(|error| error.contains("/old/runtime/artifact/run")),
            "the failed row keeps the stale path: {failed:?}"
        );

        let params = server.mcp_status_params();
        assert_eq!(params.len(), 1, "one request for one page: {params:?}");
        assert_eq!(params[0]["threadId"], "thread-7");
        assert_eq!(params[0]["detail"], "toolsAndAuthOnly");
    }

    #[test]
    fn unknown_codex_capability_status_stays_unknown() {
        use crate::backend::types::McpServerState;
        assert_eq!(
            crate::codex::capabilities::project_state(Some("somethingNew")),
            McpServerState::Unknown
        );
        assert_eq!(
            crate::codex::capabilities::project_state(None),
            McpServerState::Unknown
        );
        assert_eq!(
            crate::codex::capabilities::project_state(Some("authenticationRequired")),
            McpServerState::NeedsAuth
        );
    }

    #[tokio::test]
    async fn a_capability_response_without_data_is_an_error_not_an_empty_list() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_mcp_server_statuses(json!({ "nextCursor": null }));
        let client = connect(&url).await;
        let error = client
            .session_capabilities("thread-7", Some("/work"))
            .await
            .expect_err("a response without data must not read as empty");
        assert!(error.to_string().contains("mcpServerStatus/list"), "{error}");
    }

    #[tokio::test]
    async fn capability_pagination_reads_every_page_through_the_last_server() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let pages: Vec<Value> = (0..17)
            .map(|page| {
                let failed = page == 16;
                json!({
                    "data": [{
                        "name": format!("server-{page}"),
                        "runtimeStatus": if failed { "failed" } else { "connected" },
                        "toolsError": if failed { Some("boom") } else { None },
                    }],
                    "nextCursor": (page < 16).then(|| (page + 1).to_string()),
                })
            })
            .collect();
        server.set_mcp_server_status_pages(pages);
        let client = connect(&url).await;
        let capabilities = client
            .session_capabilities("thread-7", Some("/work"))
            .await
            .expect("all pages decode")
            .expect("Codex publishes session capabilities");
        assert_eq!(capabilities.servers.len(), 17);
        let last = capabilities.servers.last().expect("last page server");
        assert_eq!(last.name, "server-16");
        assert_eq!(last.state, crate::backend::types::McpServerState::Failed);
        assert_eq!(last.tools_error.as_deref(), Some("boom"));
        let params = server.mcp_status_params();
        assert_eq!(params.len(), 17);
        for (page, params) in params.iter().enumerate().skip(1) {
            assert_eq!(params["cursor"], page.to_string());
        }
    }

    #[tokio::test]
    async fn a_repeated_capability_cursor_is_an_error_not_a_partial_summary() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.set_mcp_server_status_pages(vec![
            json!({"data": [], "nextCursor": "same"}),
            json!({"data": [], "nextCursor": "same"}),
        ]);
        let client = connect(&url).await;
        let error = client
            .session_capabilities("thread-7", Some("/work"))
            .await
            .expect_err("a repeated cursor must fail the read");
        assert!(error.to_string().contains("repeated cursor"), "{error}");
        assert_eq!(server.mcp_status_params().len(), 2);
    }

    /// Acceptance 1: Codex's Backend Thread Settings read returns the two
    /// fields with their choices, current values and per-choice risk metadata;
    /// a pinned (older) server reports the mutation unavailable/read-only and
    /// refuses it without sending the optional method.
    #[tokio::test]
    async fn thread_settings_capability_reports_fields_choices_current_and_risk() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "workspaceWrite" }));
        server.seed_thread(thread);
        let client = connect(&url).await;

        let settings = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("the settings read")
            .expect("Codex publishes Thread Settings");
        assert_eq!(settings.fields.len(), 2);
        assert!(
            !settings.update_available,
            "the pinned public surface does not advertise thread/settings/update"
        );
        let approval = settings
            .field(ThreadSettingKind::ApprovalPolicy)
            .expect("approvalPolicy field");
        assert_eq!(approval.current.as_deref(), Some("on-request"));
        assert_eq!(
            approval
                .choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>(),
            ["untrusted", "on-request", "never"]
        );
        assert_eq!(
            approval
                .choices
                .iter()
                .find(|choice| choice.value == "never")
                .map(|choice| choice.risk),
            Some(ThreadSettingRisk::ConfirmationRequired)
        );
        assert!(
            !approval
                .choices
                .iter()
                .find(|choice| choice.value == "on-request")
                .expect("on-request choice")
                .risk
                .requires_confirmation()
        );
        let sandbox = settings.field(ThreadSettingKind::Sandbox).expect("sandbox field");
        assert_eq!(sandbox.current.as_deref(), Some("workspace-write"));
        assert_eq!(
            sandbox
                .choices
                .iter()
                .find(|choice| choice.value == "danger-full-access")
                .map(|choice| choice.risk),
            Some(ThreadSettingRisk::ConfirmationRequired)
        );
        assert!(
            !sandbox
                .current_choice()
                .expect("current sandbox choice")
                .risk
                .requires_confirmation()
        );

        server.clear_calls();
        let error = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: Some("never".into()),
                sandbox: None,
            },
            Some("/work/cola"),
        )
        .await
        .expect_err("the older server refuses mutation");
        assert!(error.to_string().contains(SETTINGS_UPDATE_METHOD), "{error}");
        assert!(server.settings_update_params().is_empty());
        assert!(
            server.call_log().is_empty(),
            "no optional-method call and no thread/resume fallback may be sent with a read-only \
             server: {:?}",
            server.call_log()
        );
    }

    /// Acceptance 1/2: a cola-created thread reads its settings from the
    /// authoritative `thread/start` response.
    #[tokio::test]
    async fn thread_settings_are_read_from_the_thread_start_response() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let options = CodexOptions::new(endpoint).with_new_thread_defaults(
            crate::codex::threads::ThreadCreationDefaults {
                sandbox: Some(crate::config::SandboxMode::WorkspaceWrite),
                approval_policy: Some(crate::config::ApprovalPolicy::OnRequest),
                reasoning_summary: None,
            },
        );
        let client = CodexClient::connect(&options, &PinnedProbe)
            .await
            .expect("attach");
        let session = Backend::create_session(
            &client,
            &CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: Some(crate::backend::types::Location {
                    directory: "/work/cola".into(),
                }),
                origin: crate::config::ThreadOrigin::ColaCreated,
            },
        )
        .await
        .expect("create");
        let settings = Backend::thread_settings(&client, &session.id, Some("/work/cola"))
            .await
            .expect("read")
            .expect("Codex publishes Thread Settings");
        assert_eq!(
            settings
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("on-request")
        );
        assert_eq!(
            settings
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("workspace-write")
        );
        assert_eq!(server.start_params().len(), 1);
    }

    /// Acceptance 2: missing/unknown settings fields stay unknown — never a
    /// fabricated daemon default.
    #[tokio::test]
    async fn missing_thread_settings_fields_stay_unknown() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        server.set_thread_settings("thread-1", None, None);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        let settings = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("read")
            .expect("Codex publishes Thread Settings");
        for kind in [ThreadSettingKind::ApprovalPolicy, ThreadSettingKind::Sandbox] {
            assert_eq!(
                settings.field(kind).expect("field").current,
                None,
                "{kind:?} missing from the response stays unknown"
            );
        }
    }

    /// Gate regression: a cached `thread/start` response is not a subscription.
    /// If another client changes the thread's settings before cola's first
    /// settings read, that read must resume and see the new authoritative
    /// values — without sending settings/config overrides.
    #[tokio::test]
    async fn a_first_settings_read_after_start_sees_a_peers_change() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let options = CodexOptions::new(endpoint).with_new_thread_defaults(
            crate::codex::threads::ThreadCreationDefaults {
                sandbox: Some(crate::config::SandboxMode::ReadOnly),
                approval_policy: Some(crate::config::ApprovalPolicy::OnRequest),
                reasoning_summary: None,
            },
        );
        let client = CodexClient::connect(&options, &PinnedProbe)
            .await
            .expect("attach");
        let session = Backend::create_session(
            &client,
            &CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: Some(crate::backend::types::Location {
                    directory: "/work/cola".into(),
                }),
                origin: crate::config::ThreadOrigin::ColaCreated,
            },
        )
        .await
        .expect("create");
        // Another client gives the thread a rollout and changes its settings
        // while cola has not subscribed yet.
        server.mark_history(&session.id);
        server.set_thread_settings(
            &session.id,
            Some(json!("never")),
            Some(json!({ "type": "dangerFullAccess" })),
        );

        let settings = Backend::thread_settings(&client, &session.id, Some("/work/cola"))
            .await
            .expect("first read")
            .expect("Codex publishes Thread Settings");
        assert_eq!(
            settings
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("never"),
            "the first read must see the server's current settings, not cached start values"
        );
        assert_eq!(
            settings
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("danger-full-access")
        );
        // Repeated reads stay served by the live subscription.
        let again = Backend::thread_settings(&client, &session.id, Some("/work/cola"))
            .await
            .expect("second read")
            .expect("Codex publishes Thread Settings");
        assert_eq!(again, settings);
        assert_eq!(
            server.resume_params(),
            vec![json!({ "threadId": session.id })],
            "read-only resume must carry no settings or config overrides"
        );
    }

    /// Gate regression: when initial history paging delays adoption beyond the
    /// bounded first-read wait, the first settings read must not serve cached
    /// start values as current; once adoption settles it returns the resume
    /// response's fresh values.
    #[tokio::test]
    async fn a_first_settings_read_during_slow_paging_reports_unknown_then_fresh_values() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let options = CodexOptions::new(endpoint).with_new_thread_defaults(
            crate::codex::threads::ThreadCreationDefaults {
                sandbox: Some(crate::config::SandboxMode::ReadOnly),
                approval_policy: Some(crate::config::ApprovalPolicy::OnRequest),
                reasoning_summary: None,
            },
        );
        let client = CodexClient::connect(&options, &PinnedProbe)
            .await
            .expect("attach");
        let session = Backend::create_session(
            &client,
            &CreateSessionInput {
                id: None,
                agent: None,
                model: None,
                location: Some(crate::backend::types::Location {
                    directory: "/work/cola".into(),
                }),
                origin: crate::config::ThreadOrigin::ColaCreated,
            },
        )
        .await
        .expect("create");
        server.mark_history(&session.id);
        server.set_thread_settings(
            &session.id,
            Some(json!("never")),
            Some(json!({ "type": "dangerFullAccess" })),
        );
        server.set_turns_page_delay(&session.id, 500);

        let during = Backend::thread_settings(&client, &session.id, Some("/work/cola"))
            .await
            .expect("first read")
            .expect("Codex publishes Thread Settings");
        for kind in [ThreadSettingKind::ApprovalPolicy, ThreadSettingKind::Sandbox] {
            assert_eq!(
                during.field(kind).and_then(|field| field.current.as_deref()),
                None,
                "an unresolved adoption must not serve cached start {kind:?}"
            );
        }
        assert_eq!(
            crate::feishu::card::thread_settings::mode_line(Some(&during)),
            None,
            "the Session Card omits the mode line while adoption is unresolved"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while client.projections.is_adopting(&session.id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the delayed adoption did not settle"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let after = Backend::thread_settings(&client, &session.id, Some("/work/cola"))
            .await
            .expect("settled read")
            .expect("Codex publishes Thread Settings");
        assert_eq!(
            after
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("never")
        );
        assert_eq!(
            after
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("danger-full-access")
        );
        assert_eq!(
            server.resume_params(),
            vec![json!({ "threadId": session.id })],
            "the read resume must carry no settings or config overrides"
        );
    }

    /// Gate regression: a settings update acked while initial history paging
    /// is still running must wait for paging to settle instead of timing out
    /// before its queued confirming broadcast is folded.
    #[tokio::test]
    async fn a_settings_update_confirms_through_slow_initial_paging() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        server.set_turns_page_delay("thread-1", 2_200);
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint),
            &ExperimentalProbe(experimental_update_surface()),
        )
        .await
        .expect("attach");
        // The first read starts adoption; its history page stays pending
        // longer than CONFIRM_TIMEOUT.
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        let updated = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: Some("never".into()),
                sandbox: None,
            },
            Some("/work/cola"),
        )
        .await
        .expect("the queued confirmation must arrive after paging settles")
        .expect("Codex");
        assert_eq!(
            updated
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("never")
        );
        assert_eq!(
            updated
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("read-only")
        );
        assert_eq!(server.settings_update_params().len(), 1);
        assert_eq!(server.resume_calls(), 1, "the update must not resume again");
        assert_eq!(
            server.resume_params(),
            vec![json!({ "threadId": "thread-1" })],
            "resume carries no settings or config overrides"
        );
    }

    /// Gate regression: a lagged subscription can drop a peer's
    /// `thread/settings/updated`; recovery must clear the cached mode fact so
    /// a later read does not present the pre-change values as current.
    #[tokio::test]
    async fn a_lagged_subscription_clears_stale_thread_settings() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        let initial = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("initial read")
            .expect("settings");
        assert_eq!(
            initial
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("on-request")
        );

        // Another client changes the settings while the subscriber lags and
        // the broadcast is dropped.
        server.set_thread_settings(
            "thread-1",
            Some(json!("never")),
            Some(json!({ "type": "dangerFullAccess" })),
        );
        let pages_before = server.turns_calls();
        client.threads().simulate_lag(4);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.turns_calls() == pages_before || client.projections.thread_settings("thread-1").is_some()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the lag resync did not clear the stale settings fact"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let after = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("post-lag read")
            .expect("settings");
        for kind in [ThreadSettingKind::ApprovalPolicy, ThreadSettingKind::Sandbox] {
            assert_eq!(
                after.field(kind).and_then(|field| field.current.as_deref()),
                None,
                "a dropped broadcast must leave {kind:?} unknown, not stale"
            );
        }
        assert_eq!(
            crate::feishu::card::thread_settings::mode_line(Some(&after)),
            None,
            "the Session Card omits the mode line after a lag recovery"
        );
    }

    /// Gate regression: a detached idle thread's cache holds A, another client
    /// changes the server facts to B, and a detached settings read must not
    /// present A (or B) as current without resuming; `/card` therefore omits
    /// the mode line (issue #1442).
    #[tokio::test]
    async fn a_detached_thread_settings_read_reports_unknown_without_resuming() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        assert!(
            Backend::release_idle_session(&client, "thread-1")
                .await
                .expect("release idle")
        );
        assert!(client.projections.is_detached("thread-1"));
        // Another client changes the server's settings while cola is detached.
        server.set_thread_settings(
            "thread-1",
            Some(json!("never")),
            Some(json!({ "type": "dangerFullAccess" })),
        );
        server.clear_calls();

        let settings = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("detached read")
            .expect("Codex publishes Thread Settings");
        for kind in [ThreadSettingKind::ApprovalPolicy, ThreadSettingKind::Sandbox] {
            assert_eq!(
                settings.field(kind).and_then(|field| field.current.as_deref()),
                None,
                "detached read must not present stale or unverified {kind:?} facts"
            );
        }
        assert_eq!(
            crate::feishu::card::thread_settings::mode_line(Some(&settings)),
            None,
            "the Session Card omits the mode line when the detached read is unknown"
        );
        assert!(
            !server.call_log().iter().any(|method| method == "thread/resume"),
            "a detached read must not resume the subscription: {:?}",
            server.call_log()
        );
    }

    /// Acceptance 2: `thread/settings/updated` folds the broadcast into the
    /// read projection; the later broadcast wins.
    #[tokio::test]
    async fn thread_settings_broadcast_updates_the_mode_fact() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("untrusted"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        assert_eq!(
            server.push_thread_settings_mode(
                "thread-1",
                Some("on-request"),
                Some(json!({ "type": "workspaceWrite" })),
            ),
            1
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let settings = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
                .await
                .expect("read")
                .expect("settings");
            if settings
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref())
                == Some("on-request")
            {
                assert_eq!(
                    settings
                        .field(ThreadSettingKind::Sandbox)
                        .and_then(|field| field.current.as_deref()),
                    Some("workspace-write")
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the settings broadcast never reached the projection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Adversarial regression: a model-only `thread/settings/updated` broadcast
    /// carries no approval/sandbox keys and must preserve the known mode so
    /// `/card` keeps its mode line.
    #[tokio::test]
    async fn a_model_only_settings_broadcast_preserves_known_mode_and_card_line() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        server.set_thread_model("thread-1", Some("gpt-5.1-codex"), Some("openai"));
        let client = connect(&url).await;
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;

        assert_eq!(
            server.push_thread_settings("thread-1", "deepseek-v4-pro", "deepseek", Some("high")),
            1
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while client
            .projections
            .model("thread-1")
            .is_none_or(|model| model.provider_id != "deepseek")
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the model-only settings broadcast never folded"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let settings = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("read")
            .expect("settings");
        assert_eq!(
            settings
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("on-request"),
            "a model-only broadcast preserves approvalPolicy"
        );
        assert_eq!(
            settings
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("read-only"),
            "a model-only broadcast preserves sandbox"
        );
        let line = crate::feishu::card::thread_settings::mode_line(Some(&settings))
            .expect("the mode line stays rendered");
        assert!(
            line.contains("on-request") && line.contains("read-only"),
            "{line}"
        );
    }

    /// Acceptance 3: the optional settings method is detected, never required;
    /// the initialize handshake opts into `experimentalApi` only when the
    /// surface actually advertises that optional method.
    #[tokio::test]
    async fn experimental_handshake_is_sent_only_when_the_settings_surface_is_detected() {
        let (old_server, old_url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        old_server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let old_client = connect(&old_url).await;
        assert!(
            old_server.initialize_params()[0].get("capabilities").is_none(),
            "an older surface must not receive experimentalApi: {:?}",
            old_server.initialize_params()
        );
        let old_settings = Backend::thread_settings(&old_client, "thread-1", Some("/work/cola"))
            .await
            .expect("read")
            .expect("Codex publishes read-only Thread Settings");
        assert!(!old_settings.update_available);

        let (new_server, new_url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        new_server.seed_thread(ScriptedThread::adopted(
            "thread-1",
            "session-root",
            "/work/cola",
            "a thread",
        ));
        let mut surface = Surface::pinned();
        surface
            .optional_client_requests
            .insert(SETTINGS_UPDATE_METHOD.to_string());
        let endpoint = Endpoint::parse(&new_url).expect("endpoint");
        let new_client = CodexClient::connect(&CodexOptions::new(endpoint), &ExperimentalProbe(surface))
            .await
            .expect("attach");
        assert_eq!(
            new_server.initialize_params()[0]["capabilities"]["experimentalApi"],
            json!(true),
            "the detected optional surface gates the experimental handshake"
        );
        let new_settings = Backend::thread_settings(&new_client, "thread-1", Some("/work/cola"))
            .await
            .expect("read")
            .expect("settings");
        assert!(new_settings.update_available);
    }

    /// Partial update sends only the changed field and leaves a loaded
    /// per-thread config override intact.
    #[tokio::test]
    async fn thread_settings_update_sends_only_the_changed_field_and_confirms() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        let loaded_config = json!({ "mcp_servers": { "node_repl": { "command": "node" } } });
        server.seed_thread_config("thread-1", loaded_config.clone());
        let mut surface = Surface::pinned();
        surface
            .optional_client_requests
            .insert(SETTINGS_UPDATE_METHOD.to_string());
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let client = CodexClient::connect(&CodexOptions::new(endpoint), &ExperimentalProbe(surface))
            .await
            .expect("attach");
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.clear_calls();

        let updated = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: Some("never".into()),
                sandbox: None,
            },
            Some("/work/cola"),
        )
        .await
        .expect("update")
        .expect("Codex");
        assert_eq!(
            updated
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("never")
        );
        assert_eq!(
            updated
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("read-only")
        );
        let params = server.settings_update_params();
        assert_eq!(params.len(), 1, "one update request: {params:?}");
        assert_eq!(params[0]["threadId"], "thread-1");
        assert_eq!(params[0]["approvalPolicy"], "never");
        assert!(params[0].get("sandboxPolicy").is_none(), "{params:?}");
        assert!(params[0].get("config").is_none(), "{params:?}");
        assert_eq!(server.thread_config("thread-1"), Some(loaded_config));
        assert!(
            !server.call_log().iter().any(|method| method == "thread/resume"),
            "the update must not fall back to a resume override: {:?}",
            server.call_log()
        );
    }

    /// Sandbox-only partial update sends only `sandboxPolicy`, preserves the
    /// loaded per-thread config override and the unchanged approval policy, and
    /// confirms from `thread/settings/updated`.
    #[tokio::test]
    async fn thread_settings_sandbox_only_update_sends_only_sandbox_policy_and_confirms() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        let loaded_config = json!({ "mcp_servers": { "node_repl": { "command": "node" } } });
        server.seed_thread_config("thread-1", loaded_config.clone());
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint),
            &ExperimentalProbe(experimental_update_surface()),
        )
        .await
        .expect("attach");
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.clear_calls();

        let updated = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: None,
                sandbox: Some("workspace-write".into()),
            },
            Some("/work/cola"),
        )
        .await
        .expect("update")
        .expect("Codex");
        assert_eq!(
            updated
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("workspace-write")
        );
        assert_eq!(
            updated
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("on-request")
        );
        let params = server.settings_update_params();
        assert_eq!(params.len(), 1, "one update request: {params:?}");
        assert_eq!(params[0]["threadId"], "thread-1");
        assert_eq!(params[0]["sandboxPolicy"], json!({ "type": "workspaceWrite" }));
        assert!(params[0].get("approvalPolicy").is_none(), "{params:?}");
        assert!(params[0].get("config").is_none(), "{params:?}");
        assert_eq!(server.thread_config("thread-1"), Some(loaded_config));
        assert!(
            !server.call_log().iter().any(|method| method == "thread/resume"),
            "the update must not fall back to a resume override: {:?}",
            server.call_log()
        );
        let again = Backend::thread_settings(&client, "thread-1", Some("/work/cola"))
            .await
            .expect("read after update")
            .expect("Codex");
        assert_eq!(
            again
                .field(ThreadSettingKind::Sandbox)
                .and_then(|field| field.current.as_deref()),
            Some("workspace-write")
        );
        assert_eq!(
            again
                .field(ThreadSettingKind::ApprovalPolicy)
                .and_then(|field| field.current.as_deref()),
            Some("on-request")
        );
    }

    fn experimental_update_surface() -> Surface {
        let mut surface = Surface::pinned();
        surface
            .optional_client_requests
            .insert(SETTINGS_UPDATE_METHOD.to_string());
        surface
    }

    /// A `thread/settings/update` RPC that never answers is bounded by its own
    /// timeout and fails with the method named.
    #[tokio::test]
    async fn an_unanswered_settings_update_times_out_by_name() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        server.silence_next_settings_update();
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint),
            &ExperimentalProbe(experimental_update_surface()),
        )
        .await
        .expect("attach");
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.clear_calls();

        let error = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: Some("never".into()),
                sandbox: None,
            },
            Some("/work/cola"),
        )
        .await
        .expect_err("an unanswered update must time out");
        let message = error.to_string();
        assert!(message.contains(SETTINGS_UPDATE_METHOD), "{message}");
        assert!(message.contains("timed out"), "{message}");
        assert!(
            !server.call_log().iter().any(|method| method == "thread/resume"),
            "the timed-out update must not send a resume override: {:?}",
            server.call_log()
        );
    }

    /// An acknowledged update whose `thread/settings/updated` never arrives is
    /// bounded by the confirmation timeout and fails with the method named.
    #[tokio::test]
    async fn an_unconfirmed_settings_update_times_out_by_name() {
        let (server, url) = FakeServer::tcp("codex-tui/0.166.0 (test)").await;
        let mut thread = ScriptedThread::adopted("thread-1", "session-root", "/work/cola", "a thread");
        thread.approval_policy = Some(json!("on-request"));
        thread.sandbox = Some(json!({ "type": "readOnly" }));
        server.seed_thread(thread);
        server.ack_next_settings_update_without_broadcast();
        let endpoint = Endpoint::parse(&url).expect("endpoint");
        let client = CodexClient::connect(
            &CodexOptions::new(endpoint),
            &ExperimentalProbe(experimental_update_surface()),
        )
        .await
        .expect("attach");
        client.transcript("thread-1").await.expect("adopt");
        server.wait_for_subscribers("thread-1", 1).await;
        server.clear_calls();

        let error = Backend::update_thread_settings(
            &client,
            "thread-1",
            &ThreadSettingsPatch {
                approval_policy: Some("never".into()),
                sandbox: None,
            },
            Some("/work/cola"),
        )
        .await
        .expect_err("an unconfirmed update must time out");
        let message = error.to_string();
        assert!(message.contains(SETTINGS_UPDATE_METHOD), "{message}");
        assert!(
            message.contains("no confirming thread/settings/updated"),
            "{message}"
        );
        assert_eq!(server.settings_update_params().len(), 1);
    }
}
