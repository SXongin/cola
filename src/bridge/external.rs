use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::backend::{FileContent, MessageRole, Part, SessionTranscript, TurnAnchor, TurnSettle};
use crate::bridge::handles::{CardsHandle, FlowHandles, NoticeRules};
use crate::bridge::turn::{
    CardClass, CardOwnership, ContinuationFacts, ContinuationLine, Disposition, ExternalCardLead,
    PreparedExternalRender, SettleTiming, Turn, WakeContinuation, YieldedUpdate,
};

/// The external-message flow: watches for user messages that were NOT sent by
/// cola (someone posted from OpenChamber or another client on the shared store)
/// and notifies the Feishu side with a small card. cola's own messages are
/// excluded by their self-identifying `msg_cola_` id (ADR-0026), never by a
/// timestamp baseline — authorship lives on the message, so a server crash
/// mid-turn cannot make cola's own round look external afterwards.
///
/// ADR-0059 grows this into **Session Sync**: the same per-thread pass over the
/// Active Session also renders **Wakes** (the Backend resuming the Session with
/// no user message) as Card Chain continuations, so work that happens after a
/// card was finalized reaches Feishu as a new message — its own notification.
pub struct ExternalFlow {
    /// session_id → Sync Watermark: the created time of the newest user message
    /// the poller has already accounted for (cola-authored or external). Owned
    /// by the poller alone — the prompt path no longer records it (ADR-0026).
    pub last_user_msg_epoch: Arc<Mutex<HashMap<String, i64>>>,
    /// External poll cadence (ms). Defaults to today's 8 s; tests store a small
    /// value so every loop branch runs without sleeping real seconds.
    pub poll_interval_ms: std::sync::atomic::AtomicU64,
    /// Test-only proof-of-pass: the sync passes this loop has completed, for
    /// `test_support::wait_for_poll_passes` (issue #958). Never read in
    /// production.
    #[cfg(test)]
    pub(crate) poll_passes: std::sync::atomic::AtomicUsize,
    /// How long (ms) one backend call in the poll loop may take before it is
    /// abandoned and retried on the next tick. Bounds a request stuck on a
    /// half-open connection (e.g. across a server restart) so one hung call
    /// cannot freeze the poller forever. Defaults to 30 s; tests store a small
    /// value so the timeout branch runs without sleeping.
    pub request_timeout_ms: std::sync::atomic::AtomicU64,
    /// External-reply render poll cadence (ms).
    pub render_poll_ms: std::sync::atomic::AtomicU64,
    /// The external renderer's IDLE bound (ms): how long a run may go without
    /// rendering anything new before the loop gives up. The deadline is
    /// renewed on every poll whose render adds or updates content (#457), so a
    /// producing run is never cut; a message posted in OpenChamber that never
    /// actually sends still idles out, and the card then simply stays the
    /// "有新消息" notification. Injected small in tests to exercise the idle
    /// branch.
    pub render_idle_timeout_ms: std::sync::atomic::AtomicU64,
    /// The Wake continuation's settle grace (ms): the shared out-of-turn
    /// settle loop's lost-contact / panel-grace bound. A different semantic
    /// from [`Self::render_idle_timeout_ms`] — "nobody can act" vs "nothing is
    /// produced" — so the two never share one value (#457).
    pub wake_settle_grace_ms: std::sync::atomic::AtomicU64,
    /// How often (ms) Session Sync reconciles every mapped session's directory
    /// through `session_info` (issue #1392). Defaults to 30 s; tests store a
    /// small value so the throttle branch runs without sleeping.
    pub location_reconcile_interval_ms: std::sync::atomic::AtomicU64,
    /// Idle temporary-subscription reclaim (issue #1442).
    pub(crate) idle_release: crate::bridge::idle_release::IdleRelease,
    /// The last backend event-stream reconnect epoch this flow observed, and
    /// when the last location reconcile ran.
    location_reconcile: std::sync::Mutex<LocationReconcile>,
    /// The Completion Notice's opt-in rules (ADR-0043), wired by the
    /// coordinator: this pass settles a yielded card's quiet true end (ADR-0060)
    /// and announces it with the same notice every other turn end sends.
    notice: NoticeRules,
    /// Test-only: parks `/card`'s follow arm after its map insert and renderer
    /// spawn, so a test can abort it before the seed/record awaits and prove
    /// the renderer survives.
    #[cfg(test)]
    pub(crate) arm_after_spawn_gate: Arc<Mutex<Option<ArmAfterSpawnGate>>>,
}

/// Test-only gate pair: `entered` fires after the arm's map insert + spawn;
/// `release` lets the arm continue to its seed and record.
#[cfg(test)]
pub(crate) type ArmAfterSpawnGate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

/// The Session Sync location reconcile's small piece of state: the last
/// event-stream reconnect epoch seen and the last `session_info` reconcile time.
#[derive(Default)]
struct LocationReconcile {
    seen_epoch: Option<u64>,
    last_reconcile: Option<std::time::Instant>,
    /// A drained move batch failed to apply, so a reconcile is due regardless
    /// of the throttle until one succeeds (ADR-0135).
    retry: bool,
}

/// A busy follow's prepared facts (ADR-0100): everything
/// [`ExternalFlow::arm_snapshot_follow_locked`] needs except the card id, which
/// only the send knows. `/card` builds this **off the card map** before its
/// post, so a command cancelled earlier leaves no card behind; the map insert
/// carrying the sent id is the commit.
pub(crate) struct SnapshotFollowPlan {
    /// The turn the follow streams, and the identity every renderer guard
    /// compares.
    anchor: TurnAnchor,
    /// The Session's thread, for the `external` span on its render task.
    session_thread_key: Option<crate::config::ThreadKey>,
    /// The directory the seeded requests route under.
    directory: String,
    /// Whether the server read the run as busy at prepare time (the Waiting
    /// copy is chosen from this and the read's `waiting`).
    busy_now: bool,
    /// The asking tool's server time from the follow's own bounded read (issue
    /// #1023): carried onto every block this follow seeds, so a receipt it
    /// later writes has the same cut the sweep would have captured.
    asked_at: Option<i64>,
    /// The read's requests, BEFORE the surface filter: the filter runs under
    /// the card write lock so the set the pointer names is exactly the set
    /// attached, with no sweep able to slip between.
    candidates: Vec<crate::bridge::request::kind::PendingRequest>,
    /// The subset of `candidates` this follow actually seeds, decided under the
    /// write lock by [`ExternalFlow::resolve_snapshot_follow_seeds`].
    seeds: Vec<crate::bridge::request::kind::PendingRequest>,
    /// The accumulator built off the map: the anchor, work context and variant.
    /// The commit consumes it when it has the sent card id; the static lead is
    /// set under the same write lock once the seed set is known.
    prepared: Option<PreparedExternalRender>,
}

impl ExternalFlow {
    pub fn new(notice: NoticeRules) -> Self {
        Self {
            last_user_msg_epoch: Arc::new(Mutex::new(HashMap::new())),
            poll_interval_ms: std::sync::atomic::AtomicU64::new(8_000),
            #[cfg(test)]
            poll_passes: std::sync::atomic::AtomicUsize::new(0),
            request_timeout_ms: std::sync::atomic::AtomicU64::new(30_000),
            render_poll_ms: std::sync::atomic::AtomicU64::new(1_500),
            render_idle_timeout_ms: std::sync::atomic::AtomicU64::new(600_000),
            wake_settle_grace_ms: std::sync::atomic::AtomicU64::new(600_000),
            location_reconcile_interval_ms: std::sync::atomic::AtomicU64::new(30_000),
            idle_release: crate::bridge::idle_release::IdleRelease::new(),
            location_reconcile: std::sync::Mutex::new(LocationReconcile::default()),
            notice,
            #[cfg(test)]
            arm_after_spawn_gate: Arc::new(Mutex::new(None)),
        }
    }

    /// Independent poller: detects user messages not sent by cola and notifies
    /// the Feishu side. Started once at App startup.
    ///
    /// The Sync Watermark is advanced on every poll that reads the session:
    /// over cola-authored messages (which never notify) and over external
    /// messages (which notify once, at the moment they first exceed the
    /// watermark). Authorship is authoritative (ADR-0026): a user message whose
    /// id starts with `msg_cola_` was submitted by cola. cola chooses that id
    /// at send time and the server persists it, so even when a server dies
    /// mid-turn and cola never reads back the message's created time, the
    /// poller still recognises it as cola's own on the first poll after a heal
    /// — it can never be mistaken for an external message.
    ///
    /// The pass returns `Ok(())` by design (ADR-0048): a per-session failure (a
    /// message read, a notify, a card send) is logged where it happens, under
    /// that session's `external` span, so there is no tick-level failure for
    /// the loop's keyless latch to name. That latch is consumed only by a pass
    /// that fails as a whole; the server-reconcile loop is the one such pass
    /// today. A future pass returns `Err` only when the tick itself could not
    /// do its job, never to relay a per-item condition.
    pub(crate) async fn poll_loop(&self, handles: &FlowHandles) -> crate::error::Result<()> {
        let mut poll = crate::bridge::poll::PollLoop::new(&self.poll_interval_ms, "external message sync");
        // The seam owns the cadence ([`Self::poll_interval_ms`], injectable),
        // the sleep and the serverless guard (Lazy Start hasn't attached or
        // spawned a server yet — nothing to watch on the store, so the pass is
        // skipped quietly). The pass is one sync over the active sessions.
        poll.poll(
            || !handles.backend.base_url().is_empty(),
            move || async move {
                self.sync_sessions(handles).await;
                // Proof-of-pass for the tests waiting on this loop (#958).
                #[cfg(test)]
                self.poll_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Per-session failures were logged inside `sync_sessions`;
                // nothing tick-level to latch (see the doc above).
                Ok(())
            },
        )
        .await
    }

    /// One sync pass: snapshot the sessions from ONE store view, then run each
    /// active one through [`Self::poll_session`].
    async fn sync_sessions(&self, handles: &FlowHandles) {
        // Follow any Session that moved itself (into a git worktree, #433)
        // BEFORE the snapshot below, so this pass's reads and the sweeps'
        // directory set already use the new location. The returned map is the
        // PRE-follow directory of every session this pass moved — the move
        // verdict's baseline for a record that carries no directory of its own
        // (#439).
        let moved_from = self.follow_locations(handles).await;
        // #450: a live card captured at the turn-start path follows the move
        // too, so the card that settles later shows the new checkout (its
        // footer's 📁/🌲/branch halves) rather than the pre-move state. This
        // is card presentation only — the Turn's own `directory` stays the
        // drain's routing key, and the next turn captures the new location.
        for (session_id, previous) in &moved_from {
            if let Some(directory) = handles.sessions.directory_for_session(session_id).await {
                crate::bridge::turn::Turn::follow_work_context(
                    &handles.cards,
                    session_id,
                    previous,
                    &directory,
                )
                .await;
            }
        }
        // Only each thread's ACTIVE session is synced (ADR-0017): a lobby
        // (p2p/group) can stack several sessions via /new and /switch, and
        // notifying for a historical one would interleave its cards with the
        // current conversation's. Historical sessions are skipped AND their
        // Sync Watermark cleared, so switching back to one re-syncs its
        // watermark silently (external messages received while it was
        // inactive are marked read, not replayed).
        //
        // `active` and `sessions` are derived from ONE store snapshot so a
        // session activated mid-poll can't slip through as active-but-unchecked.
        let (active, sessions): (
            std::collections::HashSet<String>,
            Vec<(String, crate::config::ThreadKey, String)>,
        ) = {
            let store = handles.sessions.store.lock().await;
            let mut active = std::collections::HashSet::new();
            let mut sessions = Vec::new();
            for e in store.all_entries() {
                if store
                    .get_active(&e.thread_key)
                    .map(|a| a.session_id == e.session_id)
                    .unwrap_or(false)
                {
                    active.insert(e.session_id.clone());
                }
                sessions.push((e.session_id.clone(), e.thread_key.clone(), e.directory.clone()));
            }
            (active, sessions)
        };
        // The same snapshot as a per-session lookup: the reap's records are
        // keyed by session id, not by the thread loop.
        let mapped: HashMap<String, (crate::config::ThreadKey, String)> = sessions
            .iter()
            .map(|(sid, thread_key, directory)| (sid.clone(), (thread_key.clone(), directory.clone())))
            .collect();
        for (sid, thread_key, directory) in sessions {
            // One `external` span per Session (ADR-0048): the observation,
            // the notification and the renderer it arms are all retrievable
            // by `rg 'session=ses_x'`.
            let span = crate::bridge::span::external(&sid, Some(&thread_key));
            self.poll_session(handles, &active, &sid, &thread_key, &directory)
                .instrument(span)
                .await;
        }
        self.idle_release.sweep_mapped(handles).await;
        // The durable Live Card reap (ADR-0063): every record is reconciled
        // against its Session's own reads on EVERY pass, after the sessions'
        // own steps — so a Wake continuation this pass posted is already
        // visible and the card it took the chain from is collected, never left
        // looking live. A record whose session is no longer mapped is still
        // reconciled (no directory to route its status read), so the sidecar
        // cannot keep a record nothing will ever settle.
        let read_timeout_ms = self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        for (sid, record) in handles.cards.chains.entries() {
            let mapping = mapped.get(&sid);
            let span = crate::bridge::span::external(&sid, mapping.map(|(thread_key, _)| thread_key));
            // The route is the followed directory; the move verdict's baseline
            // is where the card was tracked — the pre-follow directory when
            // this pass followed the session (#433), else the reap falls back
            // to the route itself.
            let baseline = moved_from.get(&sid).map(String::as_str);
            let follow = crate::bridge::chain::reconcile(
                handles,
                &sid,
                mapping.map(|(_, directory)| directory.as_str()),
                baseline,
                &record,
                read_timeout_ms,
            )
            .instrument(span)
            .await;
            // The live adoption (spec #561, ticket #564): the reap armed and
            // created the successor; the render loop that keeps it streaming
            // runs here, on this flow's own cadences.
            if let Some(follow) = follow {
                self.start_adopted_follow(handles, &sid, &follow).await;
            }
        }
        // Pending Card Updates (ADR-0067): every pass retries the card writes
        // Feishu refused since the last one — the reap's own endings included.
        // The decorator owns the per-entry backoff; the WS loop forces an
        // immediate drain on reconnect, since REST and WS reachability are
        // independent.
        handles
            .platform
            .delivery()
            .drain_pending_card_updates(false)
            .await;
        // The drain may have delivered a failed card body whose staged Rendered
        // Cursor (spec #561) was waiting on exactly that payload: confirm those
        // now, so a late delivery advances the chain's record exactly once. A
        // still-owed or refused payload advances nothing.
        crate::bridge::turn::reconcile_staged_cursors(&handles.cards).await;
    }

    /// Follow every mapped Session's server-reported location (#433, #1392): a
    /// Session can move itself into another directory mid-life (an agent
    /// creating and entering a git worktree), and the directory-routed reads
    /// — the permission/form sweeps, the next turn's work context, the reap's
    /// status read — must target the new directory. The V2 event stream's
    /// `session.moved` events are drained first (each is applied without a
    /// `list_sessions` call). The event stream reconnecting, or the periodic
    /// 30 s throttle, reconciles every mapped session through `session_info`
    /// instead of walking the whole store.
    ///
    /// Returns the PRE-follow directory of every session this pass moved
    /// (session id → directory) — the reap's move-verdict baseline for a
    /// record that carries no directory of its own (#439).
    async fn follow_locations(&self, handles: &FlowHandles) -> HashMap<String, String> {
        let read_timeout_ms = self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        let mut moved_from = HashMap::new();

        let pending: Vec<(String, String)> = handles
            .backend
            .take_session_moves()
            .into_iter()
            .filter(|(_, directory)| !directory.is_empty())
            .collect();
        if !pending.is_empty() && !Self::apply_locations(handles, &pending, &mut moved_from).await {
            self.location_reconcile
                .lock()
                .expect("location reconcile lock")
                .retry = true;
        }

        let epoch = handles.backend.event_stream_epoch();
        let interval = std::time::Duration::from_millis(
            self.location_reconcile_interval_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let reconcile = {
            let state = self.location_reconcile.lock().expect("location reconcile lock");
            let epoch_changed = state.seen_epoch.is_some_and(|seen| seen != epoch);
            let throttle_elapsed = state.last_reconcile.is_none_or(|last| last.elapsed() >= interval);
            epoch_changed || throttle_elapsed || state.retry
        };
        if !reconcile {
            return moved_from;
        }

        let mapped: Vec<(String, String)> = {
            let store = handles.sessions.store.lock().await;
            store
                .all_entries()
                .into_iter()
                .map(|entry| (entry.session_id.clone(), entry.directory.clone()))
                .collect()
        };
        let reads = mapped
            .into_iter()
            .filter(|(session_id, _)| !moved_from.contains_key(session_id))
            .map(|(session_id, directory)| {
                let backend = handles.backend.clone();
                async move {
                    let read = crate::bridge::bounded_call(
                        "session sync location reconcile",
                        read_timeout_ms,
                        backend.session_info(&session_id, Some(directory.as_str())),
                    )
                    .await;
                    (session_id, read)
                }
            });
        let results = futures_util::future::join_all(reads).await;
        let mut locations = Vec::new();
        let mut failed = false;
        for (session_id, read) in results {
            match read {
                Some(Ok(info)) if !info.directory.is_empty() => {
                    locations.push((session_id, info.directory));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    failed = true;
                    tracing::debug!(
                        "session sync: could not reconcile the location of session {session_id}: {e}"
                    );
                }
                None => failed = true,
            }
        }
        if !locations.is_empty() && !Self::apply_locations(handles, &locations, &mut moved_from).await {
            failed = true;
        }
        if !failed {
            // Only a completed reconcile starts the throttle window: a failed
            // or timed-out read retries on the next pass instead of waiting it
            // out on V1/Codex, which have no reconnect epoch (review on #1430).
            let mut state = self.location_reconcile.lock().expect("location reconcile lock");
            state.seen_epoch = Some(epoch);
            state.last_reconcile = Some(std::time::Instant::now());
            state.retry = false;
        }
        moved_from
    }

    /// Apply one batch of `(session id, directory)` moves to the store and fold
    /// the moved sessions' pre-follow directories into `moved_from`. Returns
    /// whether the mapping write succeeded.
    async fn apply_locations(
        handles: &FlowHandles,
        locations: &[(String, String)],
        moved_from: &mut HashMap<String, String>,
    ) -> bool {
        match handles.sessions.follow_locations(locations).await {
            Ok(moved) => {
                let listed: HashMap<&str, &str> = locations
                    .iter()
                    .map(|(session_id, directory)| (session_id.as_str(), directory.as_str()))
                    .collect();
                for (session_id, previous) in moved {
                    if let Some(directory) = listed.get(session_id.as_str()) {
                        tracing::info!(
                            "session {session_id} followed its move from {previous} to {directory}"
                        );
                    }
                    moved_from.insert(session_id, previous);
                }
                true
            }
            Err(e) => {
                tracing::warn!("session sync: could not follow the session locations: {e}");
                false
            }
        }
    }

    /// One Session's pass through the poll loop, run inside that Session's
    /// `external` span (ADR-0048): skip historical and in-flight sessions, read
    /// the newest user message, advance the Sync Watermark and — for a new
    /// External Message — notify Feishu and arm the reply renderer. Split out
    /// of [`Self::poll_loop`] so the whole pass is instrumented in one place.
    async fn poll_session(
        &self,
        handles: &FlowHandles,
        active: &std::collections::HashSet<String>,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
        directory: &str,
    ) {
        if !active.contains(sid) {
            // Historical (non-active) session: stop syncing it and drop
            // its Sync Watermark so a later /switch back re-syncs it
            // silently (first observation, no replay).
            self.last_user_msg_epoch.lock().await.remove(sid);
            return;
        }
        // While cola is answering this session, any new message is cola's own.
        if handles.waits.inflight.lock().await.contains(sid) {
            return;
        }
        // The newest user message comes from the Session Transcript's shared
        // `newest_user` projection, so selection and ordering live once
        // (ADR-0053). Its author is authoritative (ADR-0026): a `msg_cola_` id
        // means cola sent it — advance the watermark, never notify. Only a
        // message written by another shared-store client and newer than the
        // watermark is an External Message.
        let Some(Ok(mut transcript)) = crate::bridge::bounded_call(
            "external poll transcript",
            self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
            handles.backend.transcript(sid),
        )
        .await
        else {
            return;
        };
        // The shared Background Task runtime reconciliation (#589, issue
        // #454), on the same read the ledger paths below consume: a
        // shell/subagent whose completion record was lost is retired here (or
        // marked unconfirmed) so a Waiting card cannot be stranded on a task
        // that is not running. Spend the read only while a card can still
        // receive the ledger — the ownership verdict's yielded-card write
        // admission ([`CardOwnership::admits_ledger_refresh`], ADR-0060/0070):
        // the entry renders on the chain that observes the retirement, so
        // spending it with a settled chain — or no chain at all — would hide
        // the task with no entry ever rendered (found on a real restart,
        // 2026-10-01). The live paths observe under their own live card
        // instead; the throttle is the one process-wide gate they all share, a
        // read that lists no live task spends nothing, and a failed one changes
        // nothing.
        // The pass is NOT recorded here: it commits below, and only after the
        // flush that carried this read's entries was accepted (review, PR
        // #595) — a card the supersede path collects cannot render the
        // retirement, so recording it would hide the task with no entry ever
        // rendered. A dropped pass changes nothing.
        let ownership = CardOwnership::read(&handles.cards, &handles.waits, sid).await;
        let anchor = ownership.anchor().cloned();
        let pass = if ownership.admits_ledger_refresh() {
            handles
                .runtime_reconcile
                .observe(
                    &handles.backend,
                    sid,
                    directory,
                    &mut transcript,
                    self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
                    anchor.as_ref(),
                )
                .await
        } else {
            None
        };
        let Some(newest) = transcript.newest_user() else {
            return;
        };
        let Some(turn_anchor) = newest.anchor() else {
            return;
        };
        let cola_authored = handles.backend.is_cola_authored(newest.id.as_str()).await;
        // The Session Sync pass's clock (ADR-0060): the yielded refresh
        // compares the ledger's rendered elapsed at second granularity, and
        // the Wake decision and the yielded refresh of this same read must
        // stamp one moment, not two.
        let now_ms = jiff::Timestamp::now().as_millisecond();
        // The Wake steps serve any cola-held card chain (#568): a cola-authored
        // read as before, and an external one whose yielded card this newest
        // user message opened — a followed external Session's wait is served
        // exactly like a cola request's, instead of freezing at its yield. A
        // newer external message fails the identity check and stays with the
        // notify path below, which supersedes and collects the waiting card.
        if cola_authored || yielded_chain_held(handles, sid, &turn_anchor).await {
            // The Session Sync Wake step (ADR-0059): any work in this Session
            // that the card chain has not rendered was resumed by the Backend
            // (a Wake) or landed after its card was finalized — render it as a
            // continuation. Runs before the watermark's early returns on
            // purpose: a Wake's visibility must never depend on the Sync
            // Watermark, which accounts user messages only and is never moved
            // by a Wake (ADR-0026).
            //
            // Its answer is one of the read's two carriers: a successful
            // in-place resume or split handover renders this read's ledger —
            // the reconcile pass's retirement entries included — on an
            // accepted flush, exactly like the refresh below (review, PR
            // #595). A refused continuation (or a fresh restart card, which
            // opens at the newest Wake and carries none of this read's
            // entries) carries nothing.
            let mut carried = self
                .render_wake_continuation(
                    handles,
                    &transcript,
                    sid,
                    thread_key,
                    directory,
                    &turn_anchor,
                    now_ms,
                )
                .await;
            // The same read also keeps a yielded (Waiting) card's ledger fresh
            // in place — and settles the card when that read is its true end
            // (ADR-0060): the freeze's carve-out. Ordered after the Wake step on
            // purpose: a Wake that owes a continuation hands the ledger over
            // through its split and leaves no Waiting card behind, so only the
            // quiet retirement (no continuation to render) lands here, and a
            // read that changed nothing PATCHes nothing.
            let stopped = handles.waits.is_stopped(sid).await;
            match Turn::refresh_yielded_ledger(
                &handles.cards,
                &handles.backend,
                &handles.requests,
                sid,
                &transcript,
                now_ms,
                stopped,
                self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
            )
            .await
            {
                YieldedUpdate::Unchanged => {}
                YieldedUpdate::Refused => {
                    // The write was permanently refused (the card suspended):
                    // nothing will ever carry this read's entries, so the pass
                    // must not commit — the task stays live for a card that
                    // can render its entry (review, PR #595).
                    tracing::warn!("yielded ledger refresh refused: session {sid}");
                }
                YieldedUpdate::Refreshed => {
                    carried = true;
                    tracing::info!("yielded ledger refreshed: session {sid}");
                }
                YieldedUpdate::Settled {
                    disposition,
                    notice_at,
                    card_message_id,
                } => {
                    carried = true;
                    tracing::info!("yielded ledger settled the true end: session {sid}");
                    // The Completion Notice's existing rules (ADR-0043): groups
                    // per the opt-in, p2p per the long-task threshold. A Wake
                    // continuation carries the clock as `None` — its own card
                    // send was the notification (ADR-0059). The disposition is
                    // the one the settle decided and applied (#540), so the
                    // notice's classification and copy cannot disagree with the
                    // card. The `card_message_id` is the card the ending landed
                    // on, so the notice can never ride a newer Turn's card
                    // (spec #602, review finding 6).
                    if let Some(started_at) = notice_at {
                        crate::bridge::turn::announce_completion(
                            &handles.cards,
                            &handles.platform,
                            &self.notice,
                            sid,
                            started_at,
                            &disposition,
                            card_message_id.as_deref(),
                        )
                        .await;
                    }
                }
            }
            // The uniform record-after-flush invariant (review, PR #595): the
            // pass commits only now, after a carrier accepted the read. The
            // supersede path skips this block entirely, so a collected card
            // records nothing and the task stays live for the next card that
            // can render its entry.
            if carried && let Some(pass) = pass {
                pass.commit(handles.backend.runs(), sid, &transcript);
            }
        }
        let mut map = self.last_user_msg_epoch.lock().await;
        let watermark = map.get(sid).copied();
        if cola_authored {
            // cola's own message: never notify; just make sure the
            // watermark covers it so later external messages compare
            // against it.
            if watermark.is_none_or(|w| turn_anchor.created_ms > w) {
                map.insert(sid.to_string(), turn_anchor.created_ms);
            }
            return;
        }
        // First observation: establish the watermark, don't notify.
        // External messages received before cola ever polled are marked
        // read, not replayed (ADR-0017).
        let Some(prev) = watermark else {
            map.insert(sid.to_string(), turn_anchor.created_ms);
            return;
        };
        if turn_anchor.created_ms > prev {
            map.insert(sid.to_string(), turn_anchor.created_ms);
            let preview = message_preview(&transcript, &turn_anchor);
            drop(map);
            tracing::info!("External message on session {}: {}", sid, preview);
            // The card title is the server's session title (ADR-0007)
            // — fetched on demand, never a cola-side name. Bounded like
            // the poll's other calls so a hung read cannot freeze the
            // notify path either.
            let title = crate::bridge::bounded_call(
                "external poll session_info",
                self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
                handles.backend.clone().for_directory(directory).session_info(sid),
            )
            .await
            .and_then(|r| r.ok())
            .and_then(|i| i.title)
            .unwrap_or_default();
            let card = crate::feishu::card::notify::build_external_message_card(&title, &preview);
            // A topic session must be reached by replying to a
            // message INSIDE the topic (the create API rejects
            // `receive_id_type=thread_id`). Resolve an in-topic
            // anchor — the persisted `/topic` confirmation card, or
            // the newest bot message in the thread. Non-topic
            // sessions fall back to the chat top level.
            let anchor = crate::bridge::pollers::resolve_topic_anchor(
                &handles.sessions,
                &handles.platform,
                thread_key,
            )
            .await;
            let sent = match anchor {
                Some(anchor) => handles.platform.reply_card(&anchor, &card).await,
                None => {
                    handles
                        .platform
                        .send_card("chat_id", &thread_key.chat_id, &card)
                        .await
                }
            };
            match sent {
                Ok(card_id) => {
                    // Now render the model's reply INTO that card, so
                    // the Feishu side sees the answer, not just the
                    // notification.
                    self.start_reply_render(handles, sid, &turn_anchor, &card_id, &preview)
                        .await;
                }
                Err(e) => tracing::warn!("external message notify: {}", e),
            }
        }
    }

    /// Arm an incremental renderer that streams the model's reply to the
    /// external message INTO the notification card (update in place — no
    /// second card). The loop exits when the turn finishes, cola's own prompt
    /// (or a newer external message) replaces the accumulator, a newer EXTERNAL
    /// message starts a new turn, or the idle bound elapses with nothing new
    /// rendered (#457) — a cola-authored Supplement merges into the run it is
    /// already streaming (#451).
    pub(crate) async fn start_reply_render(
        &self,
        handles: &FlowHandles,
        session_id: &str,
        anchor: &TurnAnchor,
        card_id: &str,
        preview: &str,
    ) {
        // Guard: a renderer for THIS message is already armed (the accumulator
        // still carries the message's full anchor — id + server time). cola's
        // own prompts get a fresh accumulator, so a different anchor is NOT
        // this message — a new renderer replaces the old one (whose anchor no
        // longer matches, so it exits).
        if armed_turn_anchor(&handles.cards, session_id).await.as_ref() == Some(anchor) {
            return;
        }
        let (session_dir, session_thread_key) = {
            let store = handles.sessions.store.lock().await;
            match store.entry_for_session(session_id) {
                Some(e) => (e.directory.clone(), Some(e.thread_key.clone())),
                None => (String::new(), None),
            }
        };
        // Card subtitle: the server's live title (ADR-0007), or the id-tail.
        let subtitle = self.session_subtitle(handles, session_id, &session_dir).await;

        // Footer model@variant: capture the session's `/think` variant when the
        // turn is ARMED, not when it finalizes — a `/think` issued mid-render
        // must not retro-tag this card (same rule as the work-context half,
        // ADR-0019).
        let variant = handles
            .sessions
            .store
            .lock()
            .await
            .entry_for_session(session_id)
            .and_then(|e| e.variant.clone());
        // Keep the external message visible: the notification card is updated in
        // place, so its preview would otherwise vanish when the reply renders.
        // Keyed just before the turn's anchor so the reply's parts — whose
        // server times are at or after it — always insert BELOW the preview.
        // It rides as a USER BLOCK, not plain text: the reply's own text run
        // merges consecutive text, which made the TUI's message and the answer
        // read as one paragraph (live 2026-10-26).
        let lead = (!preview.is_empty()).then_some(ExternalCardLead::UserMessage(preview));
        // This render starts a NEW external run: a `/stop` from before it is
        // not this run's ending — the same rule a fresh Turn applies to the
        // sticky marker (ADR-0043). A stop landing after this point ends the
        // render promptly as ⏹ 已停止 (the loop's own check).
        handles.waits.stopped_sessions.lock().await.remove(session_id);
        Turn::arm_external_render(
            &handles.cards,
            session_id,
            card_id,
            anchor,
            &subtitle,
            &session_dir,
            variant,
            lead,
            handles.backend.capabilities(),
        )
        .await;
        tracing::info!("external reply render armed for session {}", session_id);

        let handles = handles.clone();
        let sid = session_id.to_string();
        let anchor = anchor.clone();
        let poll_ms = self.render_poll_ms.load(std::sync::atomic::Ordering::Relaxed);
        let read_timeout_ms = self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        let idle_timeout_ms = self
            .render_idle_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        // A spawn inherits no span, so the render loop is instrumented
        // explicitly with this Session's `external` span (ADR-0048) — rooted, so
        // its lines do not repeat the ambient chain of whoever armed it.
        let span = crate::bridge::span::external(session_id, session_thread_key.as_ref());
        tokio::spawn(
            async move {
                external_render_loop(&handles, sid, anchor, poll_ms, read_timeout_ms, idle_timeout_ms).await;
            }
            .instrument(span),
        );
    }

    /// Follow a still-live run a restart adoption just took over (spec #561,
    /// ticket #564): spawn the existing external render loop on the successor
    /// card the reap armed and created. The loop streams whatever the run
    /// produces into the successor and settles it by transcript truth, under
    /// the same guards and graces every external follow runs — the
    /// accumulator the reap inserted already carries the Turn anchor and the
    /// resolved seed, so the loop needs no other fact. The arm is the create
    /// the reap just confirmed: this spawn only keeps it moving.
    pub(crate) async fn start_adopted_follow(
        &self,
        handles: &FlowHandles,
        session_id: &str,
        follow: &crate::bridge::chain::AdoptedFollow,
    ) {
        let session_thread_key = handles.sessions.thread_for_session(session_id).await;
        let span = crate::bridge::span::external(session_id, session_thread_key.as_ref());
        tracing::info!(
            "adopted follow armed for session {session_id} on card {}",
            follow.card_message_id
        );
        let handles = handles.clone();
        let sid = session_id.to_string();
        let anchor = follow.anchor.clone();
        let poll_ms = self.render_poll_ms.load(std::sync::atomic::Ordering::Relaxed);
        let read_timeout_ms = self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        let idle_timeout_ms = self
            .render_idle_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        tokio::spawn(
            async move {
                external_render_loop(&handles, sid, anchor, poll_ms, read_timeout_ms, idle_timeout_ms).await;
            }
            .instrument(span),
        );
    }

    /// Decide and prepare a busy follow from a Session read (ADR-0028,
    /// ADR-0100), **without touching the card map**: the follow's anchor, the
    /// read's pending candidates and the accumulator. `None` when the read is
    /// not follow-worthy — not busy/waiting, no user message to follow, or a
    /// cola-authored newest message (that run's hand-off belongs to the Chain
    /// Record and Session Sync, never to a Session Card).
    ///
    /// The candidate filter and the static lead wait for the write lock: the
    /// set a sweep could have surfaced in the meantime must be excluded from
    /// BOTH the blocks and the pointer that names them.
    pub(crate) async fn prepare_snapshot_follow(
        &self,
        handles: &FlowHandles,
        data: &crate::bridge::snapshot::SnapshotData,
    ) -> Option<SnapshotFollowPlan> {
        // Race (ADR-0028): busy at gather but idle by now → the turn already
        // finished; keep the static read and never arm a renderer. A gathered
        // Waiting turn (server-idle with live Background Tasks, ADR-0059)
        // needs no fresh busy read to stay follow-worthy: its Execution
        // already ended, and the follow yields ⏳ on its first settle read
        // (#586).
        let busy_now = matches!(
            handles
                .backend
                .session_status(&data.session_id, Some(&data.directory))
                .await,
            Ok(Some(crate::backend::types::SessionStatus::Busy))
        );
        if !busy_now && !data.waiting {
            tracing::info!(
                "busy follow: session {} neither busy nor waiting; keeping static read",
                data.session_id
            );
            return None;
        }
        self.prepare_snapshot_follow_with_busy(handles, busy_now, data)
            .await
    }

    /// [`Self::prepare_snapshot_follow`] for a caller that already took the
    /// busy/waiting decision: the external-run guard, the anchor, the pending
    /// candidates and the accumulator.
    async fn prepare_snapshot_follow_with_busy(
        &self,
        handles: &FlowHandles,
        busy_now: bool,
        data: &crate::bridge::snapshot::SnapshotData,
    ) -> Option<SnapshotFollowPlan> {
        // ADR-0100's recorded #1005 carve-out: the follow needs the run's
        // anchor to scope what it streams. A newest user message the server
        // reports without a `created_ms` has no anchor, so the read stays
        // static rather than guessing a window for the renderer (the read is
        // still posted). An older timed message is never substituted: the
        // gather reports the actual newest user message.
        let Some(anchor) = data.newest_user_anchor.clone() else {
            tracing::warn!(
                "busy follow: session {} busy but has no user message to follow",
                data.session_id
            );
            return None;
        };
        if data.newest_user_is_cola_authored {
            tracing::info!(
                "busy follow: session {} busy on a cola-authored turn; keeping static read",
                data.session_id
            );
            return None;
        }
        let (session_dir, session_thread_key, variant) = {
            let store = handles.sessions.store.lock().await;
            match store.entry_for_session(&data.session_id) {
                // Directory and variant come from the SAME entry in one store
                // critical section: a force-adopt landing between two reads
                // could otherwise pair the old directory with the new entry's
                // variant.
                Some(e) => (e.directory.clone(), Some(e.thread_key.clone()), e.variant.clone()),
                None => (String::new(), None, None),
            }
        };
        // Build the accumulator OFF the card map (ADR-0100): the work-context
        // read happens here, before any write lock. The static lead joins it
        // later, under the lock, once the seed count is final.
        let prepared = Turn::prepare_external_render(
            &data.session_id,
            &anchor,
            "",
            &session_dir,
            variant,
            None,
            handles.backend.capabilities(),
        )
        .await;
        // One bounded read for the surfaces' receipt anchor (issue #1023) —
        // only when this follow will actually seed a request block; the follow
        // streams parts later, but the block's cut must be captured now.
        let asked_at = if data.pending.is_empty() {
            None
        } else {
            crate::bridge::request::flow::session_anchor(
                handles,
                &data.session_id,
                crate::bridge::request::flow::SURFACING_DRAIN_TIMEOUT_MS,
            )
            .await
        };
        Some(SnapshotFollowPlan {
            anchor,
            session_thread_key,
            directory: data.directory.clone(),
            busy_now,
            asked_at,
            candidates: data.pending.clone(),
            seeds: Vec::new(),
            prepared: Some(prepared),
        })
    }

    /// Filter the read's candidates down to the requests this follow seeds,
    /// under the caller's card write lock: `is_already_surfaced` decides, and
    /// the same set then feeds both the pointer and the attached blocks. No
    /// sweep can add a surface between this decision and the seed.
    pub(crate) async fn resolve_snapshot_follow_seeds(
        &self,
        handles: &FlowHandles,
        plan: &mut SnapshotFollowPlan,
    ) {
        plan.seeds.clear();
        for req in &plan.candidates {
            if is_already_surfaced(handles, req).await {
                tracing::info!(
                    "busy follow: {} on session {} is already surfaced; not seeded",
                    req.id(),
                    req.session_id()
                );
                continue;
            }
            plan.seeds.push(req.clone());
        }
    }

    /// Compose the follow's static lead from the FINAL seed set and attach it
    /// to the prepared accumulator. The caller holds the card write lock.
    pub(crate) fn compose_snapshot_follow_lead(
        &self,
        plan: &mut SnapshotFollowPlan,
        verb: &str,
        title: &str,
        data: &crate::bridge::snapshot::SnapshotData,
    ) {
        let seed_refs: Vec<&crate::bridge::request::kind::PendingRequest> = plan.seeds.iter().collect();
        // The read's identity rides as static text (same choice as the 👤
        // preview in `start_reply_render`): the header verb stays visible
        // while the turn streams, and the body below it is the ONE composition
        // the idle Session Card renders (ADR-0100). Its text form keeps
        // Compaction markers at their server position, exactly like the card
        // presentation; the live timeline may render the same row again, which
        // ADR-0082's 2026-11-07 amendment records as deliberate: the equal-body
        // contract permits this lead's copy, while the cursor's exactly-once
        // guarantee for the timeline's own render is unchanged.
        //
        // The body follows the ARM-TIME status: a gather that read Idle can be
        // followed by a prepare that read Busy (the run started in between).
        // The identity already says "continuing"; the body must not still say
        // 空闲. A Waiting read with a Busy arm-time read is the same window.
        let adjusted = plan.busy_now.then(|| {
            let mut read = (*data).clone();
            read.status = Some(crate::backend::types::SessionStatus::Busy);
            read.waiting = false;
            read
        });
        let read = adjusted.as_ref().unwrap_or(data);
        let static_text = snapshot_follow_lead(verb, title, read, &seed_refs, plan.busy_now);
        if let Some(prepared) = plan.prepared.as_mut() {
            prepared.set_static_lead(&static_text);
        }
    }

    /// The post-and-arm's commit (ADR-0100): insert the render-owned
    /// `CardSession` carrying the id the send returned, spawn its render loop,
    /// seed, and write the chain record, under one write-lock critical
    /// section. The caller holds the Session's card write lock across its send
    /// and this work. With `refuse_if_running`, a live card that appeared
    /// during the send wins and nothing is inserted.
    ///
    /// A cancellation AFTER the sync spawn but BEFORE the record write leaves
    /// an armed card with its renderer and a momentarily missing record; the
    /// loop's own flush re-points the record when it runs. That is a record
    /// lag for the reap, never a rendererless live card or a second card.
    pub(crate) async fn arm_snapshot_follow_locked(
        &self,
        handles: &FlowHandles,
        session_id: &str,
        card_id: &str,
        plan: &mut SnapshotFollowPlan,
        refuse_if_running: bool,
    ) -> bool {
        let prepared = plan.prepared.take().expect("a follow plan is armed exactly once");
        let Some((chain_id, session_dir)) = Turn::insert_external_render_locked(
            &handles.cards,
            session_id,
            card_id,
            prepared,
            refuse_if_running,
        )
        .await
        else {
            return false;
        };
        // The insert and the spawn are indivisible to cancellation: this is a
        // SYNC spawn, with no await between the map insert returning and the
        // renderer existing. The loop immediately waits on the session write
        // lock the caller still holds, so it cannot run before the seed below;
        // a cancellation at any later await (seed, chain record) drops the
        // guard but leaves the renderer alive.
        self.spawn_snapshot_follow(handles, session_id, plan);
        #[cfg(test)]
        {
            let gate = self.arm_after_spawn_gate.lock().await.take();
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
        }
        self.seed_snapshot_follow_locked(handles, session_id, plan).await;
        Turn::record_external_render_locked(&handles.cards, session_id, card_id, chain_id, &session_dir).await
    }

    /// Seed the resolved requests onto the armed card, under the caller's card
    /// write lock: the commit just inserted the card, and holding the lock
    /// through the seed means no sweep can observe a card whose pointer names
    /// blocks that have not landed yet. The set was filtered once, in
    /// [`Self::resolve_snapshot_follow_seeds`], so this never re-decides — a
    /// re-filter could attach fewer blocks than the pointer counted.
    pub(crate) async fn seed_snapshot_follow_locked(
        &self,
        handles: &FlowHandles,
        session_id: &str,
        plan: &SnapshotFollowPlan,
    ) {
        // The read's pending blocks ride as inline sections: the poll's inline
        // dedupe (the block is already present on the accumulator) prevents a
        // duplicate, and clicking one takes the normal inline path — resolved
        // sections are stripped and the run resumes into the same card.
        for req in &plan.seeds {
            let flow = handles.requests.flow_for(req.interaction_kind());
            // A refused add is the only way the blocks can differ from the
            // count the pointer was written from (the card session vanished
            // under the arm, or it already carries the request). Say so
            // instead of leaving the card overstating what it shows — and do
            // NOT remember it: no card carries its block, so the sweep must
            // still be free to surface it on its own.
            if !flow
                .add_initial_inline_locked(&handles.cards, session_id, req, &plan.directory, plan.asked_at)
                .await
            {
                tracing::warn!(
                    "busy follow: request {} was not seeded on the card for session {session_id}; leaving it to the sweep",
                    req.id()
                );
                continue;
            }
            // Remember the full request (like the static claim path): the poll
            // loop never sees follow-hosted requests, so `prepare()` never runs
            // for them and the block's buttons would resolve to nothing.
            flow.remember_surfaced(req, &plan.directory).await;
        }
        tracing::info!("busy follow armed for session {}", session_id);
    }

    /// Spawn the follow's render loop. Called while the arm still holds the
    /// card write lock, immediately after the map insert — a sync spawn with no
    /// await before it, so cancellation cannot leave a render-owned card with
    /// nothing flushing it. The loop's own render pass waits on the same write
    /// lock, so it starts only after the arm releases it.
    pub(crate) fn spawn_snapshot_follow(
        &self,
        handles: &FlowHandles,
        session_id: &str,
        plan: &SnapshotFollowPlan,
    ) {
        let handles = handles.clone();
        let sid = session_id.to_string();
        let anchor = plan.anchor.clone();
        let poll_ms = self.render_poll_ms.load(std::sync::atomic::Ordering::Relaxed);
        let read_timeout_ms = self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
        let idle_timeout_ms = self
            .render_idle_timeout_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        // The follow's render loop is its own task, so it is instrumented
        // explicitly with the adopted Session's `external` span (ADR-0048),
        // rooted like the plain reply renderer's.
        let span = crate::bridge::span::external(session_id, plan.session_thread_key.as_ref());
        tokio::spawn(
            async move {
                external_render_loop(&handles, sid, anchor, poll_ms, read_timeout_ms, idle_timeout_ms).await;
            }
            .instrument(span),
        );
    }

    /// The Session's display title for the `/card` follow's identity line —
    /// the same input the adoption line uses, read best-effort so a hung
    /// server degrades to the id tail instead of failing the read.
    pub(crate) async fn session_title(
        &self,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        session_dir: &str,
    ) -> String {
        crate::bridge::bounded_call(
            "session title read",
            self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
            backend
                .clone()
                .for_directory(session_dir)
                .session_info(session_id),
        )
        .await
        .and_then(|result| result.ok())
        .and_then(|info| info.title)
        .unwrap_or_default()
    }

    /// The card subtitle a continuation carries: the server's live session
    /// title (ADR-0007) plus the id tail, or the bare id tail when the server
    /// has no real title yet. Bounded like every other poll read, so a hung
    /// server degrades the subtitle instead of the send.
    async fn session_subtitle(&self, handles: &FlowHandles, session_id: &str, session_dir: &str) -> String {
        session_subtitle(
            &handles.backend,
            session_id,
            session_dir,
            self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
        )
        .await
    }

    /// Render a Wake's resumed work as a Card Chain continuation (ADR-0059) —
    /// the Session Sync observation with no user message behind it. The caller
    /// has already scoped it to the thread's Active Session whose newest user
    /// message is a Cola-Authored Message; this owns "is anything owed", "where
    /// does the card go" and "what does it reply to", then arms the
    /// continuation and spawns its settle loop.
    ///
    /// A chain that exists is continued by a SPLIT of that chain (the same
    /// handoff ADR-0043 defined for supplements): the previous card is
    /// finalized, the flush sends the new continuation card — the
    /// notification — replied to the Turn's own reply target, and only content
    /// the chain had not rendered lands on it. With no chain (a cola restart
    /// happened while the Wake was pending) a fresh card is armed, scoped at
    /// the newest Wake, and sent to the thread's reachable anchor — the Turn is
    /// never replayed onto it. Both paths are independent of any in-memory
    /// accumulator from before: the card-exists case diffs the chain's own
    /// rendered state, the restart case scopes by the Wake's server time.
    ///
    /// The answer is the caller's carrier signal (review, PR #595): `true` only
    /// when an accepted flush carried THIS read's ledger — the in-place
    /// resume's own flush, or the split's outgoing handover PATCH (which
    /// writes the remaining live list and the retirement entries). A refused
    /// resume or split carries nothing, and a fresh restart card opens at the
    /// newest Wake with none of this read's entries — both answer `false`, so
    /// the caller's reconcile pass records nothing. `now_ms` is this pass's
    /// clock, carried to the split's ledger handover so one read stamps one
    /// moment (ADR-0060).
    #[allow(clippy::too_many_arguments)] // the pass's read: handles + transcript + session/thread/directory + anchor + clock
    async fn render_wake_continuation(
        &self,
        handles: &FlowHandles,
        transcript: &SessionTranscript,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
        directory: &str,
        turn_anchor: &TurnAnchor,
        now_ms: i64,
    ) -> bool {
        // A live Turn/follow/renderer owns the session: it renders (or will
        // render) whatever arrives — never double-render into a second card.
        // The same ownership verdict's routing rule the prompt router reads
        // (ADR-0062, ADR-0070).
        let owned = CardOwnership::read(&handles.cards, &handles.waits, sid).await;
        if owned.routing_label().is_some() {
            return false;
        }
        let Some(continuation) = Turn::wake_continuation(
            &handles.cards,
            sid,
            transcript,
            turn_anchor,
            handles.backend.capabilities(),
        )
        .await
        else {
            return false;
        };
        // The Wake starts new work: a `/stop` from before it is not this run's
        // ending — the same rule a fresh Turn applies to the sticky marker
        // (ADR-0043). A stop landing after this point ends the continuation
        // promptly as ⏹ 已停止.
        handles.waits.stopped_sessions.lock().await.remove(sid);

        match continuation {
            WakeContinuation::ResumeInPlace { wake_id } => {
                // ADR-0066, the one-card-per-request handoff: the yielded card
                // resumes in place. Nothing is sent and nothing is replied to,
                // so this path needs no Feishu reply target — which is exactly
                // what closes the lobby/restart gap where a split had nowhere
                // to go and the work never rendered.
                if !Turn::resume_yielded_card(
                    &handles.cards,
                    &handles.backend,
                    sid,
                    wake_id.as_deref(),
                    transcript,
                    now_ms,
                )
                .await
                {
                    return false;
                }
                // Both facts are read AFTER the resume: its flush may split an
                // overgrown card onto a new chain (`SplitPolicy::Allow`), so
                // they describe the chain the resumed run actually continues
                // on. The chain identity is the ownership verdict's (ADR-0070);
                // the anchor stays on the Turn (arming/capture is not an
                // ownership question).
                let Some(anchor) = Turn::armed_turn_anchor(&handles.cards, sid).await else {
                    return true;
                };
                let Some(chain) = CardOwnership::read(&handles.cards, &handles.waits, sid)
                    .await
                    .chain_id()
                else {
                    return true;
                };
                tracing::info!(
                    "wake continuation: session {} resumes its yielded card in place",
                    sid
                );
                // The resumed run ends on the REQUEST's own card, which never
                // sent a notification: its true end notifies under the
                // ordinary rules (ADR-0066), unlike a split continuation —
                // whose card send was its own notification — so this arm
                // carries the notice rules the loop hands back to.
                self.spawn_wake_render(
                    handles,
                    sid,
                    thread_key,
                    anchor,
                    directory,
                    chain,
                    Some(self.notice.clone()),
                );
                true
            }
            WakeContinuation::ContinueChain { line } => {
                self.split_wake_continuation(
                    handles, sid, thread_key, directory, transcript, now_ms, line, false,
                )
                .await
            }
            WakeContinuation::Residual { line } => {
                self.split_wake_continuation(
                    handles, sid, thread_key, directory, transcript, now_ms, line, true,
                )
                .await
            }
            WakeContinuation::RenderResidualInPlace => {
                // The one neutral residual card already posted: a later
                // Wake-less tail lands on it in place — no second card, no
                // receipt, no resumption — keeping the ending the card carries.
                // It is a card write, so it is this pass's carrier.
                if Turn::render_residual_in_place(
                    &handles.cards,
                    &handles.sessions,
                    &handles.backend,
                    &handles.requests,
                    sid,
                    transcript,
                )
                .await
                {
                    tracing::info!(
                        "wake continuation: session {sid} lands a late tail on its one neutral residual card"
                    );
                    true
                } else {
                    false
                }
            }
            WakeContinuation::Fresh { anchor } => {
                // The Feishu reply target, the split path's own fallback order:
                // a restart leaves no reply target behind, and only a top-level
                // send can reach the thread then (`send_card` below).
                let reply_target = self.wake_reply_target(handles, sid, thread_key).await;
                // No chain (a cola restart): arm a fresh card scoped at the
                // newest Wake, so the lost card's content is never replayed.
                //
                // #424: the read that decided this predates any message that
                // arrived since, and a received message is invisible to the
                // transcript until its Turn admits it — so the in-process
                // claim is the check that closes the observed race, and the
                // re-read only corroborates it for messages another
                // shared-store client wrote.
                if handles.waits.inbound_pending(sid).await
                    || handles.waits.inflight.lock().await.contains(sid)
                {
                    return false;
                }
                let Some(Ok(fresh)) = crate::bridge::bounded_call(
                    "wake continuation recheck",
                    self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
                    handles.backend.transcript(sid),
                )
                .await
                else {
                    return false;
                };
                if fresh.newest_user().map(|message| message.id.as_str())
                    != Some(turn_anchor.message_id.as_str())
                {
                    return false;
                }
                let subtitle = self.session_subtitle(handles, sid, directory).await;
                let variant = handles
                    .sessions
                    .store
                    .lock()
                    .await
                    .entry_for_session(sid)
                    .and_then(|e| e.variant.clone());
                let Some(card) = Turn::arm_wake_continuation(
                    &handles.cards,
                    sid,
                    &anchor,
                    transcript,
                    ContinuationFacts {
                        reply_to: reply_target.as_deref(),
                        chat_id: &thread_key.chat_id,
                        subtitle: &subtitle,
                        directory,
                        variant,
                    },
                    handles.backend.capabilities(),
                )
                .await
                else {
                    return false;
                };
                let sent = match &reply_target {
                    Some(target) => handles.platform.reply_card(target, &card).await,
                    None => {
                        handles
                            .platform
                            .send_card("chat_id", &thread_key.chat_id, &card)
                            .await
                    }
                };
                match sent {
                    Ok(card_id) => {
                        // The continuation takes the chain over: attach its
                        // identity first, then collect whatever card a previous
                        // life left recorded and re-point the durable record at
                        // the continuation (ADR-0063) — a chain handover never
                        // leaves the old card looking live.
                        Turn::take_over_card(&handles.cards, sid, &card_id, Some(directory)).await;
                        // The card carried the 承接 line: the Wake is now
                        // user-visible, so the durable Wake Watermark advances
                        // (ADR-0061).
                        handles
                            .cards
                            .chains
                            .advance(sid, anchor.message_id.as_str(), anchor.created_ms);
                        if handles.waits.inbound_pending(sid).await
                            || handles.waits.inflight.lock().await.contains(sid)
                        {
                            // The accepted residual window: the claim landed
                            // between the pre-send check and the send. Logged,
                            // never recalled — a destructive API for a
                            // sub-second window is worse than the rare stray
                            // card.
                            tracing::warn!(
                                "wake continuation: session {sid} posted while an inbound message was being admitted"
                            );
                        }
                        let Some(chain) = CardOwnership::read(&handles.cards, &handles.waits, sid)
                            .await
                            .chain_id()
                        else {
                            return false;
                        };
                        tracing::info!("wake continuation: session {} continues after a restart", sid);
                        self.spawn_wake_render(handles, sid, thread_key, anchor, directory, chain, None);
                    }
                    Err(e) => {
                        tracing::warn!("wake continuation send: {}", e);
                        Turn::drop_armed_card(&handles.cards, sid, &anchor).await;
                    }
                }
                // The fresh card opens at the newest Wake and carries none of
                // this read's ledger entries: never a carrier for the caller's
                // reconcile pass.
                false
            }
        }
    }

    /// Split an ended card chain for a continuation (ADR-0059): the Wake case
    /// (`residual == false`) and the neutral RESIDUAL floor (`residual ==
    /// true`, spec #602/#606) share everything but the receipt copy and the
    /// log. Resolve the Feishu reply target (a split needs one; a top-level
    /// send cannot reach a thread), hand the chain over through
    /// [`Turn::split_chain_for_continuation`], then re-read the loop's guard
    /// facts from the chain the continuation actually lives on and spawn its
    /// settle loop. A residual logs a WARN — it is a defensive floor, not a
    /// normal path — while a Wake logs the ordinary INFO.
    #[allow(clippy::too_many_arguments)] // the pass's facts + the chain it continues + the cause
    async fn split_wake_continuation(
        &self,
        handles: &FlowHandles,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
        directory: &str,
        transcript: &SessionTranscript,
        now_ms: i64,
        line: ContinuationLine,
        residual: bool,
    ) -> bool {
        // The Feishu reply target: the Turn's own when the chain still knows it
        // (the user's message the exchange continues from), else an in-topic
        // anchor — the external path's fallback order. `None` means only a
        // top-level send could reach the thread, which a split cannot do.
        // The residual floor is NOT a Wake: it continues the chain's own late
        // tail, so a terminal chain card's reply target is still the chain's
        // message and may carry the one neutral card. A genuine Wake never
        // takes this path (it falls to Fresh).
        let reply_target = if residual {
            self.residual_reply_target(handles, sid, thread_key).await
        } else {
            self.wake_reply_target(handles, sid, thread_key).await
        };
        let Some(reply_to) = reply_target else {
            // The RESIDUAL floor must never drop content (#606): with no
            // reachable target a split cannot open a card, so a Wake-less tail
            // lands IN PLACE on the chain's existing card instead — no receipt,
            // neutral labeling, the card's ending preserved. A genuine
            // resumption Wake may still bail as today (a Fresh card without a
            // chain has its own top-level path).
            if residual
                && Turn::render_residual_in_place(
                    &handles.cards,
                    &handles.sessions,
                    &handles.backend,
                    &handles.requests,
                    sid,
                    transcript,
                )
                .await
            {
                tracing::warn!(
                    "wake continuation: session {sid} has no reachable reply target; its neutral residual tail lands in place"
                );
                return true;
            }
            tracing::warn!(
                "wake continuation: session {} has a chain but no reachable reply target",
                sid
            );
            return false;
        };
        // The ledger handover (ADR-0060) rides the split: writing it, queueing
        // the split and flushing are one write-lock-held sequence inside
        // `split_chain_for_continuation`, so the outgoing card's finalize PATCH
        // carries the read's remaining list and the retiring Wakes' entries,
        // and the continuation — whose slice starts after both — opens with
        // only its receipt and the remaining list. The split's answer is
        // exactly "did that handover write this read's entries": a card the
        // handover cannot scope (an anchorless one) still splits, but carries
        // nothing, so the caller's pass must not record.
        let Some(handover) = Turn::split_chain_for_continuation(
            &handles.cards,
            &handles.backend,
            sid,
            &reply_to,
            line,
            transcript,
            now_ms,
        )
        .await
        else {
            return false;
        };
        if residual {
            tracing::warn!(
                "wake continuation: session {} posts its one neutral residual card for content written after the run went idle",
                sid
            );
        } else {
            tracing::info!("wake continuation: session {} continues its card chain", sid);
        }
        // The loop's guard facts are read AFTER the split, so they describe the
        // chain the continuation actually lives on. The chain identity is the
        // ownership verdict's (ADR-0070); the anchor stays on the Turn
        // (arming/capture is not an ownership question).
        let Some(anchor) = Turn::armed_turn_anchor(&handles.cards, sid).await else {
            return handover;
        };
        let Some(chain) = CardOwnership::read(&handles.cards, &handles.waits, sid)
            .await
            .chain_id()
        else {
            return handover;
        };
        self.spawn_wake_render(handles, sid, thread_key, anchor, directory, chain, None);
        handover
    }

    /// The Feishu message a Wake continuation card replies to: the Turn's own
    /// when the chain still knows it (the user's message the exchange continues
    /// from), else an in-topic anchor — the external path's fallback order.
    /// `None` means only a top-level send can reach the thread, which a split
    /// cannot do: the Fresh path sends top-level instead, and the in-place
    /// resume (ADR-0066) PATCHes the card the chain already has, so it asks for
    /// no target at all.
    async fn wake_reply_target(
        &self,
        handles: &FlowHandles,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
    ) -> Option<String> {
        // Only a LIVE card supplies a reply target (ADR-0100): a Wake continues
        // the Session's chain on a Fresh card, so a terminal or idle entry must
        // fall through to the topic anchor (or top-level). A terminal chain card
        // remains in the map but no longer renders, and reusing its reply target
        // would put the continuation on a card whose `is_running` is false.
        if Turn::is_running(&handles.cards, sid).await
            && let Some(target) = Turn::reply_target(&handles.cards, sid).await
        {
            return Some(target);
        }
        crate::bridge::pollers::resolve_topic_anchor(&handles.sessions, &handles.platform, thread_key).await
    }

    /// The residual floor's reply target: a Wake-less late tail is not a Wake,
    /// so a terminal chain card's own reply message can still carry its one
    /// neutral continuation (rather than rebuilding the finalized card in
    /// place). Falls back to the topic anchor, then top level.
    async fn residual_reply_target(
        &self,
        handles: &FlowHandles,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
    ) -> Option<String> {
        if Turn::is_chain_card(&handles.cards, sid).await
            && let Some(target) = Turn::reply_target(&handles.cards, sid).await
        {
            return Some(target);
        }
        crate::bridge::pollers::resolve_topic_anchor(&handles.sessions, &handles.platform, thread_key).await
    }

    /// Spawn the Wake continuation's out-of-turn settle loop with this flow's
    /// injectable cadences: the render poll, the per-read bound, and the
    /// lost-contact grace (the external render timeout's second reading).
    /// `notice` carries the Completion Notice's rules for a continuation that
    /// must announce its own ending — the in-place resume, whose card never
    /// sent (ADR-0066) — and `None` for a split continuation, whose card send
    /// was the notification.
    #[allow(clippy::too_many_arguments)] // the loop's fixture: the pass's facts + the chain it watches + the notice rules
    fn spawn_wake_render(
        &self,
        handles: &FlowHandles,
        sid: &str,
        thread_key: &crate::config::ThreadKey,
        anchor: TurnAnchor,
        directory: &str,
        chain: u64,
        notice: Option<NoticeRules>,
    ) {
        let flow = handles.clone();
        let session_id = sid.to_string();
        let directory = directory.to_string();
        let timing = SettleTiming {
            poll_ms: self.render_poll_ms.load(std::sync::atomic::Ordering::Relaxed),
            read_timeout_ms: self.request_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
            grace_ms: self
                .wake_settle_grace_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        };
        // A spawn inherits no span: instrument the loop with this Session's
        // `external` span (ADR-0048), rooted like the other render loops'.
        let span = crate::bridge::span::external(sid, Some(thread_key));
        tokio::spawn(
            async move {
                // The Wake continuation's **guard lease** (ADR-0109): the
                // resumed run is a live renderer, so a message arriving during
                // it is a Supplement (ADR-0066) and a card with no loop is not
                // mistaken for one (#1056). Reference-counted, so a
                // replacement renderer keeps the guard with the survivor.
                let lease = flow.waits.lease_render(&session_id).await;
                let ending =
                    Turn::wake_settle_loop(&flow, &session_id, &directory, &anchor, chain, timing).await;
                // The settle window is over: release BEFORE the notice, so a
                // message arriving during the announcement is not a Supplement.
                drop(lease);
                let Some((disposition, card_id)) = ending else {
                    // The loop stopped owning the card (a new Turn, another
                    // arm) or its accumulator vanished: nothing ended here, so
                    // nothing is announced.
                    return;
                };
                let Some(rules) = notice else { return };
                // The in-place resume's ending is the request's true end: it
                // notifies under the ordinary rules, with the clock the quiet
                // true end reads (ADR-0066). The disposition's own
                // classification declines an ending that is not a true end, so
                // a yield back to 「⏳」 stays silent and the quiet true end that
                // follows owns the one notice. `card_id` binds the notice to the
                // card the ending landed on (spec #602, review finding 6).
                let Some(started_at) = Turn::turn_started_at(&flow.cards, &session_id).await else {
                    return;
                };
                crate::bridge::turn::announce_completion(
                    &flow.cards,
                    &flow.platform,
                    &rules,
                    &session_id,
                    started_at,
                    &disposition,
                    Some(&card_id),
                )
                .await;
            }
            .instrument(span),
        );
    }
}

/// Whether a pending request is already surfaced elsewhere — a standalone card
/// in a flow's `sent_cards`, an inline section on a live streaming card (its
/// accumulator, or the card handle that outlives it — e.g. a re-adopted card
/// after a restart). Such a request must NOT be seeded onto a busy follow: the
/// existing card stays authoritative (ADR-0038).
async fn is_already_surfaced(
    handles: &FlowHandles,
    req: &crate::bridge::request::kind::PendingRequest,
) -> bool {
    if handles
        .requests
        .flow_for(req.interaction_kind())
        .sent_cards
        .lock()
        .await
        .contains_key(req.id())
    {
        return true;
    }
    if handles
        .cards
        .card_handles
        .lock()
        .await
        .message_of(req.id())
        .is_some()
    {
        return true;
    }
    Turn::has_interaction(&handles.cards, req.id()).await
}

/// The busy follow's static lead (ADR-0100): the takeover identity line and the
/// Session Card body this read composes. Both are static text at the top of the
/// live card (the same representation choice as the 👤 preview in
/// [`ExternalFlow::start_reply_render`]), above the run's streamed parts.
///
/// A Waiting adoption (#586) names the wait instead of claiming a turn is being
/// continued; a busy run that started after a waiting gather keeps the
/// continuing copy. `seeds` is the read's requests this follow puts on the card
/// (already filtered by `is_already_surfaced`); the body's count-only pointer
/// names exactly them, so the caller decides the set rather than the
/// composition inferring it.
///
/// The count is the SEND-TIME fact and deliberately stays there: this lead is
/// static text, and renumbering it after a request resolves would need a
/// resolution-aware repaint the shared composition does not have. The live
/// timeline below carries each block's own receipt, so the pointer is allowed
/// to age while the blocks — its subject — stay truthful. (Accepted in the
/// #1005 review; a cheap resolution-aware path was not found without forking
/// the composition.)
///
/// The 最近对话 tail's Compaction markers ride here at their server position,
/// exactly as the static card's `tail_elements` renders them (#1002). ADR-0082's
/// "the live timeline renders the marker itself" note yields to that explicit
/// body-equality contract: the same read must not render two bodies, and the
/// live timeline's own rows are not a licence to drop the read's marker.
///
/// No overflow notice renders here (ADR-0100): overflow is no longer a
/// decision the card makes, and that notice would name requests THIS card never
/// carries (they live on their own cards). The count-only pointer above is a
/// different fact: it is the exact seed set this card carries at send, so it
/// may age as a block resolves — the blocks below carry their own receipts and
/// stay truthful.
pub(crate) fn snapshot_follow_lead(
    verb: &str,
    title: &str,
    data: &crate::bridge::snapshot::SnapshotData,
    seeds: &[&crate::bridge::request::kind::PendingRequest],
    busy_now: bool,
) -> String {
    let title = crate::feishu::card::session::display_title(title, &data.session_id);
    let hint = crate::feishu::card::session::FOLLOW_HINT;
    let mut text = if data.waiting && !busy_now {
        format!("已{verb} {title}（等待后台任务完成，{hint}）")
    } else {
        format!("已{verb} {title}（正在继续该会话的回合，{hint}）")
    };
    let body = crate::feishu::card::session::session_card_body(
        data,
        &data.tail,
        0,
        crate::feishu::card::session::PendingFacts {
            on_card: seeds.len(),
            blocks_here: true,
        },
    )
    .lead_text();
    if !body.is_empty() {
        text.push_str("\n\n");
        text.push_str(&body);
    }
    text
}

/// The full anchor of the session's armed renderer, if one is armed: the
/// renderer identity both external arming paths compare against, so a
/// duplicate arm is a no-op and a different turn replaces it. The identity is
/// the message id together with its server time — a time-only comparison
/// would confuse two messages that share a millisecond.
async fn armed_turn_anchor(cards: &CardsHandle, session_id: &str) -> Option<TurnAnchor> {
    Turn::armed_turn_anchor(cards, session_id).await
}

/// The card subtitle a continuation carries: the server's live session title
/// (ADR-0007) plus the id tail, or the bare id tail when the server has no
/// real title yet. Bounded by the caller's read timeout, so a hung server
/// degrades the subtitle instead of the send. Shared by the external
/// renderer's arms and the reap's ended-while-down projection (spec #561), so
/// every continuation card reads the same way.
pub(crate) async fn session_subtitle(
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    session_dir: &str,
    read_timeout_ms: u64,
) -> String {
    let title = crate::bridge::bounded_call(
        "session subtitle read",
        read_timeout_ms,
        backend
            .clone()
            .for_directory(session_dir)
            .session_info(session_id),
    )
    .await
    .and_then(|result| result.ok())
    .and_then(|info| info.title)
    .unwrap_or_default();
    let clean = crate::feishu::card::clean_session_label(&title);
    let id_tail: String = session_id
        .strip_prefix("ses_")
        .unwrap_or(session_id)
        .chars()
        .take(7)
        .collect();
    if clean.is_empty() {
        id_tail
    } else {
        format!("{} · {}", clean, id_tail)
    }
}

/// Incremental renderer for an external message's reply: poll the session,
/// stream reasoning/tool/text into the notification card, then finalize it as
/// Done when the model finishes — or ⏹ 已停止 when a deliberate `/stop` lands
/// on the run it renders (#394). Exits when the turn completes, the accumulator
/// was replaced (cola's own prompt or a newer external message), a newer
/// EXTERNAL user message starts a new turn, or the idle bound elapses with no
/// observable progress (#457) — a cola-authored Supplement merges into the
/// run this loop is already streaming (#451).
/// The external renderer's **guard lease** (ADR-0109): the loop holds the
/// Session's in-flight guard for its whole window — as the out-of-turn follow
/// already does — so a message arriving during the run is a Supplement
/// (ADR-0062) and a card left behind with no loop is not mistaken for a
/// renderer (#1056). The lease is reference-counted, so a replacement loop that
/// starts while this one retires keeps the guard with the surviving renderer.
async fn external_render_loop(
    handles: &FlowHandles,
    session_id: String,
    anchor: TurnAnchor,
    poll_ms: u64,
    read_timeout_ms: u64,
    idle_timeout_ms: u64,
) {
    // RAII: a panic in the renderer releases the lease (ADR-0113), so a
    // waiting message is never stranded by a dead loop.
    let lease = handles.waits.lease_render(&session_id).await;
    // The chain this renderer owns, captured with the lease held (ADR-0113): a
    // takeover can only land after this lease yields, so every render pass is
    // scoped to the chain that was here when the window opened. A card that has
    // no chain left to render ends the loop instead.
    let Some(chain) = Turn::card_chain_id(&handles.cards, &session_id).await else {
        return;
    };
    external_render_loop_inner(
        handles,
        session_id.clone(),
        anchor,
        chain,
        poll_ms,
        read_timeout_ms,
        idle_timeout_ms,
    )
    .await;
    drop(lease);
}

/// Renew the renderer's idle clock when the last pass advanced the card's
/// progress mark (#457). A cancelled pass can never return its stats, so the
/// mark — advanced the moment a stage renders — is what proves progress.
async fn renew_idle_clock(
    handles: &FlowHandles,
    session_id: &str,
    last_mark: &mut u64,
    last_progress: &mut tokio::time::Instant,
) {
    if let Some(mark) = Turn::progress_mark(&handles.cards, session_id).await
        && mark != *last_mark
    {
        *last_mark = mark;
        *last_progress = tokio::time::Instant::now();
    }
}

/// The renderer itself; [`external_render_loop`] owns its guard lease.
async fn external_render_loop_inner(
    handles: &FlowHandles,
    session_id: String,
    anchor: TurnAnchor,
    chain: u64,
    poll_ms: u64,
    read_timeout_ms: u64,
    idle_timeout_ms: u64,
) {
    // The IDLE bound (#457): every poll whose render made observable progress
    // resets the clock, so a running model that keeps producing is never cut
    // at 10 minutes; only a run whose card shows nothing new for the whole
    // window gives up. A failed or timed-out read is no progress either, so a
    // wedged Backend idles out too — EXCEPT while the settlement is undecided
    // (`undecided` below): the wait for a fired Wake's Execution boundary has
    // no time bound (ADR-0059, #568), so nothing may end it, not even an
    // unreadable Backend. The header's per-second tick and other footer churn
    // are not progress — reading them as such would make the bound never fire.
    let idle_bound = tokio::time::Duration::from_millis(idle_timeout_ms);
    let mut last_progress = tokio::time::Instant::now();
    let mut last_mark = Turn::progress_mark(&handles.cards, &session_id)
        .await
        .unwrap_or(0);
    // Whether the LAST successful read still owed a Wake's Execution boundary
    // (#568) — remembered across ticks, so a failed or timed-out read cannot
    // let the no-progress bound end the wait through its own blind spot.
    let mut undecided = false;
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(poll_ms)).await;
        // A waiting user message asked this renderer to yield its chain
        // (ADR-0113): stop BEFORE writing, so its Turn takes the chain over
        // without a second writer. The lease release is the caller's.
        if handles.waits.should_yield(&session_id, "external render").await {
            break;
        }
        // Completion, the newer-turn boundary and the streaming render all
        // come from the one Session Transcript read (ADR-0053). The read is
        // BOUNDED: a half-open connection must not park the loop past its
        // idle bound — a timed-out read is just another failed one.
        let read = crate::bridge::bounded_call(
            "external render transcript",
            read_timeout_ms,
            handles.backend.transcript(&session_id),
        )
        .await;
        let transcript = match read {
            Some(Ok(transcript)) => Some(transcript),
            Some(Err(e)) => {
                tracing::warn!("external render poll transcript: {}", e);
                None
            }
            // `bounded_call` already logged the timeout.
            None => None,
        };
        let Some(transcript) = transcript else {
            // A failed or timed-out read is the "nothing observable is
            // happening" state: the stalled-poll rule owns what happens next
            // (a replacement ends this renderer silently; otherwise the idle
            // bound may end the card — unless the last readable state was an
            // undecided settlement).
            if !stalled_poll(
                handles,
                &session_id,
                &anchor,
                last_progress,
                idle_bound,
                undecided,
            )
            .await
            {
                break;
            }
            continue;
        };
        // The shared settle decision, read once per successful poll (#568): it
        // decides the ending below, and its `Running` state (a fired Wake's
        // Execution boundary still owed) carries into this tick's stalled arms
        // so no bound can end the wait. A Turn that has not wrapped up is
        // never undecided: the ordinary bound still guards a stream that
        // never lands.
        let settle = transcript
            .turn_for_user(&anchor)
            .complete
            .then(|| transcript.settle_with(Some(&anchor), handles.backend.capabilities().can_retire_runs()));
        undecided = matches!(settle, Some(TurnSettle::Running));
        // The accumulator was replaced (cola's own `run_prompt` inserted a fresh
        // one, or a newer external message's renderer took over): exit so this
        // turn isn't double-rendered into two cards. The full anchor is the
        // identity — a same-millisecond message from another turn must not
        // pass as this one.
        let replaced = Turn::armed_turn_anchor(&handles.cards, &session_id)
            .await
            .as_ref()
            != Some(&anchor);
        if replaced {
            break;
        }
        // A deliberate `/stop` on this run owns the ending (#394): the render
        // below first reconciles the abort's settled tool states, then the
        // card stamps ⏹ 已停止 — never the ✅ at the bottom of the tick. The
        // arm cleared any earlier marker, so only a stop landing on THIS run
        // lands here.
        let stopped = handles.waits.is_stopped(&session_id).await;
        // Stream the reply's reasoning/tools/text into the notification card.
        // The WHOLE pass is bounded (#457): the liveness gather reads child
        // transcripts and the footer refresh reads the server, so a wedged
        // read anywhere inside must not park the loop past its idle bound —
        // an abandoned pass is just another no-progress poll.
        let rendered = tokio::time::timeout(
            std::time::Duration::from_millis(read_timeout_ms),
            render_or_yield(handles, &session_id, &transcript, chain),
        )
        .await;
        let gained_parts = match rendered {
            Ok(PassYield::Rendered { gained_parts }) => Some(gained_parts),
            // A waiting message asked this renderer to yield, or the
            // accumulator vanished: nothing more to render here.
            Ok(PassYield::Yielded | PassYield::Gone) => break,
            Err(_) => {
                tracing::warn!("external render: pass timed out after {} ms", read_timeout_ms);
                None
            }
        };
        // Renew on the accumulator's progress mark (#457): content a pass had
        // already rendered before its timeout abandoned it still counts.
        renew_idle_clock(handles, &session_id, &mut last_mark, &mut last_progress).await;
        let Some(gained_parts) = gained_parts else {
            if !stalled_poll(
                handles,
                &session_id,
                &anchor,
                last_progress,
                idle_bound,
                undecided,
            )
            .await
            {
                break;
            }
            continue;
        };
        if gained_parts {
            tracing::info!("external render: session {} gained parts", session_id);
        }
        if stopped {
            if Turn::finalize_stopped_if_anchor(
                handles.backend.as_ref(),
                &handles.cards,
                &session_id,
                &anchor,
            )
            .await
            {
                tracing::info!("external reply render stopped: session {}", session_id);
            }
            break;
        }
        // The model finished answering this turn: the transcript's turn
        // projection says so. The ending is the shared settle decision (#568),
        // never the bare terminal step: the read may still owe a Wake's
        // Execution boundary (keep observing — an adopted follow's anchor turn
        // is already complete while the pending Wake's run has not landed), or
        // it may idle with live Background Tasks (yield ⏳ in place and stop —
        // Session Sync serves the wait), or settle Done/Failed. The guarded
        // apply re-checks the anchor under the stamp's own lock, so a successor
        // that replaced the accumulator during the render keeps its own card
        // (#457).
        // The ending (if the read decided one) is the shared settle decision
        // (#568); `true` keeps observing, `false` ends this renderer.
        if !settle_if_decided(handles, &session_id, &anchor, settle).await {
            break;
        }
        // A NEWER EXTERNAL user message is a turn boundary — the poller
        // notifies and arms a fresh renderer for it (ADR-0028). A message cola
        // authored itself is NOT: a Supplement merges into THIS run and keeps
        // streaming into this card (#451), while a genuine new Turn replaces
        // the accumulator and is already caught by the `replaced` guard above.
        // Both this boundary and the poller key on the session's newest user
        // message, so the two agree on which message is the boundary. The
        // boundary stays time-based (the pre-migration rule: strictly greater
        // server time wins) because a same-millisecond message cannot be
        // ordered by server time; the armed-renderer guards above use
        // full-anchor identity instead.
        let newest_external = match transcript.newest_user() {
            Some(message) if !handles.backend.is_cola_authored(message.id.as_str()).await => message.anchor(),
            _ => None,
        };
        let newer_turn = newest_external.is_some_and(|newest| newest.created_ms > anchor.created_ms);
        if newer_turn {
            break;
        }
        // Safety net for messages that never trigger a run, and for a run that
        // goes quiet: if a partial reply was rendered, finalize it so the card
        // never sits on an eternal spinner; otherwise leave the "有新消息"
        // notification as-is. An UNDECIDED settlement is exempt (#568): the
        // pending Wake's wait has no time bound (ADR-0059), so a ✅ here would
        // be the premature ending this change exists to remove, one grace later.
        if !undecided && last_progress.elapsed() >= idle_bound {
            idle_bound_reached(handles, &session_id, &anchor).await;
            break;
        }
    }
}

/// Whether Session Sync owes the Wake steps for a read whose newest user
/// message is external (#568): cola still holds the Session's yielded card
/// chain — the card waits (⏳) and its Turn anchor is this read's newest user
/// message, so the wait is this chain's own and not a superseded one's. A
/// newer external message fails the identity check: that read belongs to the
/// notify path, which collects the waiting card as 已由新消息接管 and arms the
/// fresh renderer. A terminal or render-owned card owes nothing here (the
/// Wake step's own ownership guard would filter the latter anyway, but the
/// gate keeps the pass's work off chains the wait does not own).
async fn yielded_chain_held(handles: &FlowHandles, session_id: &str, newest: &TurnAnchor) -> bool {
    let ownership = CardOwnership::read(&handles.cards, &handles.waits, session_id).await;
    matches!(ownership.card_class(), CardClass::Yielded { .. }) && ownership.anchor() == Some(newest)
}

/// What one renderer tick's pass did, as the loop needs it.
enum PassYield {
    /// The pass rendered into this renderer's chain.
    Rendered { gained_parts: bool },
    /// A waiting message asked the renderer to yield (ADR-0113): exit.
    Yielded,
    /// The chain moved to a successor (or the accumulator vanished): exit.
    Gone,
}

/// One render pass for this renderer, stopping first when a waiting message
/// asked it to yield (ADR-0113).
async fn render_or_yield(
    handles: &FlowHandles,
    session_id: &str,
    transcript: &crate::backend::SessionTranscript,
    chain: u64,
) -> PassYield {
    if handles.waits.should_yield(session_id, "external render").await {
        return PassYield::Yielded;
    }
    match Turn::render_and_flush_in_chain(
        &handles.cards,
        &handles.sessions,
        &handles.backend,
        &handles.requests,
        session_id,
        transcript,
        chain,
    )
    .await
    {
        Some(pass) => PassYield::Rendered {
            gained_parts: pass.stats.new_parts > 0,
        },
        None => PassYield::Gone,
    }
}

/// Apply a read's settle decision when it made one (ADR-0059, #568): `true`
/// keeps observing (the undecided running settlement), `false` ends the
/// renderer (Done, Failed or the waiting yield, through the one disposition
/// table). The guarded applies re-check the anchor under the stamp's own lock,
/// so a successor that replaced the accumulator during the render keeps its own
/// card (#457).
async fn settle_if_decided(
    handles: &FlowHandles,
    session_id: &str,
    anchor: &TurnAnchor,
    settle: Option<TurnSettle>,
) -> bool {
    let Some(settle) = settle else {
        return true;
    };
    match settle {
        // The undecided read keeps observing (`undecided` carries it to the
        // bound checks); whatever the resumed run produces next is rendered by
        // the ordinary pass.
        TurnSettle::Running => true,
        TurnSettle::Complete => {
            if Turn::finalize_done_if_anchor(handles.backend.as_ref(), &handles.cards, session_id, anchor)
                .await
            {
                tracing::info!("external reply rendered: session {session_id} done");
            }
            false
        }
        settle => {
            // The waiting yield and the settled failure, through the one
            // disposition table — the card state and failure line cannot
            // disagree with the other ending paths (ADR-0059).
            let disposition = Disposition::from(settle);
            if Turn::apply_disposition_if_anchor(
                handles.backend.as_ref(),
                &handles.cards,
                session_id,
                anchor,
                &disposition,
            )
            .await
            {
                tracing::info!(
                    "external reply rendered: session {session_id} {}",
                    disposition.log_line()
                );
            }
            false
        }
    }
}

/// A stalled poll's disposition (#457): `true` keeps the loop polling, `false`
/// stops it. A successor that replaced this renderer's accumulator ends it
/// silently — stamping by session id could hit the successor's live card. The
/// idle bound (checked second, so a replacement always wins) ends the card
/// through the anchor-guarded ending — unless the last successful read left
/// the settlement undecided (#568): the wait for a fired Wake's Execution
/// boundary has no time bound (ADR-0059), so a failed or timed-out read must
/// not become the blind spot that ends it; the loop keeps polling through the
/// stall, and a recovered read lands the boundary's own ending.
async fn stalled_poll(
    handles: &FlowHandles,
    session_id: &str,
    anchor: &TurnAnchor,
    last_progress: tokio::time::Instant,
    idle_bound: tokio::time::Duration,
    undecided: bool,
) -> bool {
    if Turn::armed_turn_anchor(&handles.cards, session_id).await.as_ref() != Some(anchor) {
        return false;
    }
    // A waiting message asked this renderer to yield (ADR-0113): a failed read
    // is no reason to keep the chain another tick.
    if handles.waits.should_yield(session_id, "external render").await {
        return false;
    }
    if !undecided && last_progress.elapsed() >= idle_bound {
        idle_bound_reached(handles, session_id, anchor).await;
        return false;
    }
    true
}

/// The idle bound's ending (#457): a card that rendered partial content is
/// finalized Done so it never sits on an eternal spinner; a card that never
/// rendered anything is left as the 有新消息 notification untouched. Shared by
/// the no-progress tick and the stalled-read arms; the Done stamp is
/// anchor-guarded, so a stale renderer can never finalize a successor.
async fn idle_bound_reached(handles: &FlowHandles, session_id: &str, anchor: &TurnAnchor) {
    let has_content = Turn::has_rendered_content(&handles.cards, session_id).await;
    if has_content {
        if Turn::finalize_done_if_anchor(handles.backend.as_ref(), &handles.cards, session_id, anchor).await {
            tracing::info!(
                "external reply render: idle bound reached; finalized session {}",
                session_id
            );
        }
    } else {
        tracing::info!(
            "external reply render: idle bound reached with no content; notification stays for session {}",
            session_id
        );
    }
}

/// Preview of the External Message for the notification card: every user
/// message the backend reported at the anchor's server time (typically one),
/// its text and reasoning parts concatenated verbatim with no separator, then
/// capped at 80 characters. A File Content the message carries is recorded as
/// its own line (`📎 name · mime · size`, ADR-0076) after the text — the bytes
/// are never previewed, and the short record line survives the text's cap.
/// This mirrors the pre-transcript preview, which folded every `text` string of
/// the newest-epoch user messages.
///
/// A part kind this build does not model ([`Part::Other`]) is not folded in:
/// that would mean indexing raw protocol fields, which the read model exists to
/// prevent. Such a part carrying top-level `text` does not occur in user
/// messages in practice.
fn message_preview(transcript: &SessionTranscript, anchor: &TurnAnchor) -> String {
    let mut text = String::new();
    let mut files: Vec<&FileContent> = Vec::new();
    for message in transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .filter(|message| message.time.is_some_and(|time| time.created == anchor.created_ms))
    {
        for part in &message.parts {
            match part {
                Part::Text(text_part) => text.push_str(&text_part.text),
                Part::Reasoning(reasoning) => text.push_str(&reasoning.text),
                // A File Content is recorded as a line of its own (ADR-0076):
                // its bytes are never re-delivered on the External Message path.
                Part::File(content) => files.push(content),
                _ => {}
            }
        }
    }
    // The text keeps the preview's 80-char cap; each File Content's record line
    // is short and always survives, so a long text never hides the attachment.
    let text: String = text.chars().take(80).collect();
    let records = FileContent::record_lines(files);
    FileContent::join_records(&text, &records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        FileContent, MessageRole, Part, ReasoningPart, SessionTranscript, TranscriptMessage,
    };
    use crate::bridge::test_support::{
        MockBackend, build_app, realistic_parts, seed_entry, seed_live_card, test_config, test_work_dir,
        text_part, turn_anchor, typed_message,
    };
    use crate::feishu::card::CardState;

    fn user(id: &str, created: i64, parts: Vec<Part>) -> TranscriptMessage {
        typed_message(id, MessageRole::User, Some(created), parts)
    }

    #[test]
    fn preview_joins_the_anchors_user_text_with_no_separator() {
        let anchor = turn_anchor(1_000);
        let transcript = SessionTranscript::new(vec![
            user("msg_u1", 1_000, vec![text_part("第一段"), text_part("第二段")]),
            // A same-epoch user message is folded in too (the old preview
            // gathered every user message created at the newest epoch).
            user("msg_u1b", 1_000, vec![text_part("第三段")]),
            // A different turn's message is not part of this preview.
            user("msg_other", 2_000, vec![text_part("别的回合")]),
        ]);
        assert_eq!(message_preview(&transcript, &anchor), "第一段第二段第三段");
    }

    #[test]
    fn preview_folds_text_and_reasoning_and_caps_at_80_chars() {
        let anchor = turn_anchor(1_000);
        let transcript = SessionTranscript::new(vec![user(
            "msg_u1",
            1_000,
            vec![
                text_part("问题"),
                Part::Reasoning(ReasoningPart {
                    text: "想想".into(),
                    started_at: None,
                }),
            ],
        )]);
        assert_eq!(message_preview(&transcript, &anchor), "问题想想");

        let long = "很长的内容".repeat(30);
        let transcript = SessionTranscript::new(vec![user("msg_u1", 1_000, vec![text_part(&long)])]);
        let preview = message_preview(&transcript, &anchor);
        assert_eq!(preview.chars().count(), 80, "preview must cap at 80 chars");
        assert_eq!(preview, long.chars().take(80).collect::<String>());
    }

    /// ADR-0076 (ticket #648): a user message's File Content is recorded in the
    /// External Message preview as `📎 name · mime · size` — on its own line
    /// after any text, and the whole preview for a files-only message. Its
    /// bytes are never part of the preview.
    #[test]
    fn preview_records_a_users_file_content_line() {
        let anchor = turn_anchor(1_000);
        let content = FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some("shot.png"))
            .expect("an inline payload is a File Content");

        let files_only =
            SessionTranscript::new(vec![user("msg_u1", 1_000, vec![Part::File(content.clone())])]);
        assert_eq!(
            message_preview(&files_only, &anchor),
            "📎 shot.png · image/png · 3 B"
        );

        let with_text = SessionTranscript::new(vec![user(
            "msg_u1",
            1_000,
            vec![text_part("看看"), Part::File(content.clone())],
        )]);
        assert_eq!(
            message_preview(&with_text, &anchor),
            "看看\n📎 shot.png · image/png · 3 B"
        );

        // A long text is still capped at 80 chars, but the record line survives:
        // a long message never hides its attachment.
        let long = "很长的内容".repeat(30);
        let long_with_file = SessionTranscript::new(vec![user(
            "msg_u1",
            1_000,
            vec![text_part(&long), Part::File(content)],
        )]);
        assert_eq!(
            message_preview(&long_with_file, &anchor),
            format!(
                "{}\n📎 shot.png · image/png · 3 B",
                long.chars().take(80).collect::<String>()
            )
        );
    }

    /// Only a LIVE card supplies a Wake's reply target (ADR-0100): a running
    /// Turn, `Waiting` and `Restarted` keep the chain's target; a terminal
    /// Done card and an Idle read fall back to the topic anchor, where the
    /// Fresh continuation lands.
    #[tokio::test]
    async fn only_a_live_card_is_the_wake_reply_target() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;

        let thread_key = crate::config::ThreadKey::new("chat_1".into(), "omt_topic".into());
        let mut entry = crate::config::SessionEntry::new(thread_key.clone(), "ses_test", "/work");
        entry.topic_anchor = Some("msg_anchor".into());
        seed_entry(&app, entry).await;

        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", Some("om_card")).await;
        Turn::set_reply_target(&cards, "ses_test", "msg_1").await;

        for live in [CardState::Streaming, CardState::Waiting, CardState::Restarted] {
            Turn::set_card_state(&cards, "ses_test", live.clone()).await;
            assert_eq!(
                app.external
                    .wake_reply_target(&app.flow_handles(), "ses_test", &thread_key)
                    .await
                    .as_deref(),
                Some("msg_1"),
                "{live:?} still owns the chain's reply target"
            );
        }
        // A terminal card no longer renders: the Wake opens Fresh on the
        // topic anchor instead of replying to the dead card.
        Turn::set_card_state(&cards, "ses_test", CardState::Done).await;
        assert_eq!(
            app.external
                .wake_reply_target(&app.flow_handles(), "ses_test", &thread_key)
                .await
                .as_deref(),
            Some("msg_anchor"),
            "a terminal card falls back to the topic anchor"
        );

        // An Idle Session Card joins no chain, so it must never be a target.
        Turn::set_card_state(&cards, "ses_test", CardState::Idle).await;
        assert_eq!(
            app.external
                .wake_reply_target(&app.flow_handles(), "ses_test", &thread_key)
                .await
                .as_deref(),
            Some("msg_anchor"),
            "an idle card must fall back to the topic anchor"
        );
    }

    /// A refused seed is left to the sweep: it must not be remembered as
    /// hosted when no card carries its block, or the sweep can never surface it.
    #[tokio::test]
    async fn a_refused_follow_seed_is_not_remembered() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        seed_live_card(&app, "ses_test", "om_live").await;

        let req =
            crate::bridge::request::kind::PendingRequest::Question(crate::backend::types::QuestionRequest {
                id: "q_1".into(),
                session_id: "ses_test".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "继续？".into(),
                    header: "继续".into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
        let plan = SnapshotFollowPlan {
            anchor: turn_anchor(1_000),
            session_thread_key: None,
            directory: "/work".into(),
            busy_now: false,
            asked_at: None,
            candidates: Vec::new(),
            seeds: vec![req.clone()],
            prepared: None,
        };
        let handles = app.flow_handles();
        let flow = handles.requests.flow_for(req.interaction_kind());
        let lock = handles.cards.write_lock("ses_test").await;
        let guard = lock.lock().await;
        // The card already carries the block, so the seed's add is refused.
        assert!(
            flow.add_initial_inline_locked(&handles.cards, "ses_test", &req, "/work", None)
                .await
        );
        app.external
            .seed_snapshot_follow_locked(&handles, "ses_test", &plan)
            .await;
        drop(guard);

        assert!(
            !app.question.has_question("q_1").await,
            "a refused seed must not be remembered as hosted"
        );
    }
}
