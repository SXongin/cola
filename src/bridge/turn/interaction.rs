//! The card's Interaction Block surface (ADR-0038): the inline Permission and
//! Question blocks a live card carries, the one resolution path, and the
//! vanished sweep that ends a block whose request disappeared.
//!
//! These operations were moved verbatim out of the Turn module so the
//! accumulator's interaction surface has one home; the card session map still
//! lives in [`super::state`] and every call takes the same narrow
//! [`CardsHandle`] the rest of the Turn layer uses. Behaviour is unchanged.

use std::collections::HashSet;

use crate::bridge::handles::CardsHandle;

use super::{InlineResidue, Turn, TurnPinSource, state};

/// How long a card callback may wait for the session's card write lock to
/// reserve or drop a receipt's position (issue #1023). The click handler runs on
/// Feishu's card-ack deadline, and a concurrent flush holds that lock across a
/// network PATCH, so the reservation is best-effort under contention: a missing
/// reservation only leaves the receipt at its default position.
const RESERVATION_LOCK_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

/// The ack result of a deferred terminal ending after its typed box resolves.
pub(crate) enum DeferredEndingAck {
    /// The full terminal body fits one card and rides the callback ack.
    Card(serde_json::Value),
    /// The body needs a split: drop the ack and let the normal flush land it.
    Split,
}

impl Turn {
    /// Whether ANY card session still carries a block for `request_id` (the
    /// already-surfaced probe, ADR-0038).
    pub(crate) async fn has_interaction(cards: &CardsHandle, request_id: &str) -> bool {
        cards
            .with_map(|live| live.values().any(|c| c.acc.interaction(request_id).is_some()))
            .await
    }

    /// Whether `session_id`'s card carries a block (live or tombstone) for
    /// `request_id` — the re-host's "nothing to move" probe (ADR-0038, rule 1).
    pub(crate) async fn has_interaction_in(cards: &CardsHandle, session_id: &str, request_id: &str) -> bool {
        cards
            .card(session_id)
            .await
            .is_some_and(|c| c.acc.interaction(request_id).is_some())
    }

    /// The asking tool's server time carried by `session_id`'s block for
    /// `request_id` — the test seam for the re-host's anchor retention (issue
    /// #1023).
    #[cfg(test)]
    pub(crate) async fn interaction_asked_at_in(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
    ) -> Option<i64> {
        let card = cards.card(session_id).await?;
        card.acc
            .interaction(request_id)
            .and_then(|block| block.asked_at())
    }

    /// The Instant Reminder source facts of a cola Turn's live card (ADR-0043).
    /// `None` when no cola turn registered one — an external turn, or a request
    /// pending across a restart.
    pub(crate) async fn pin_source(cards: &CardsHandle, session_id: &str) -> Option<TurnPinSource> {
        let card = cards.card(session_id).await?;
        let generation = card.acc.turn_generation()?;
        let requester_open_id = card.acc.requester_open_id().map(str::to_string)?;
        if requester_open_id.is_empty() {
            return None;
        }
        Some(TurnPinSource {
            generation,
            requester_open_id,
            is_group: card.acc.is_group(),
        })
    }

    /// Add a permission's inline block to `session_id`'s card. Returns false
    /// when the card already carries the request, or the card session is gone.
    /// The ordinary (in-budget) insert, kept for tests and callers with no
    /// companion lane.
    #[cfg(test)]
    pub(crate) async fn add_permission(
        cards: &CardsHandle,
        session_id: &str,
        p: &crate::backend::types::PermissionRequest,
        directory: &str,
    ) -> bool {
        Self::add_permission_with_companion(cards, session_id, p, directory, None, None).await
    }

    /// [`Self::add_permission`] for an over-budget request whose full target a
    /// companion delivered: the block renders the summary naming that lane
    /// (ADR-0102).
    pub(crate) async fn add_permission_with_companion(
        cards: &CardsHandle,
        session_id: &str,
        p: &crate::backend::types::PermissionRequest,
        directory: &str,
        companion: Option<crate::bridge::surfaces::CompanionDelivery>,
        asked_at: Option<i64>,
    ) -> bool {
        // Inserting a block is a card-surface mutation that must not interleave
        // with a flush: a background write that already passed its typed-answer
        // check would otherwise build between the insert and the flow's own
        // flush, repainting a form the Host is about to type into (issue
        // #917). The write lock is the flush's own, so the pair is ordered.
        let write_lock = cards.write_lock(session_id).await;
        let _guard = write_lock.lock().await;
        Self::add_permission_with_companion_locked(cards, session_id, p, directory, companion, asked_at).await
    }

    /// [`Self::add_permission_with_companion`] for a caller that already holds
    /// the Session's card write lock: the sweep's surfacing decision takes it
    /// across the inline-host check, the block insert and the flush
    /// (ADR-0100). `asked_at` is the asking tool part's server time from the
    /// surfacing drain (issue #1023); the block keeps it as the Interaction
    /// Receipt's server-time cut.
    pub(crate) async fn add_permission_with_companion_locked(
        cards: &CardsHandle,
        session_id: &str,
        p: &crate::backend::types::PermissionRequest,
        directory: &str,
        companion: Option<crate::bridge::surfaces::CompanionDelivery>,
        asked_at: Option<i64>,
    ) -> bool {
        let summary = crate::bridge::request::kind::permission_target(p);
        let body = crate::bridge::request::companion::describe_permission_card_body(p, companion.as_ref());
        let block = state::InteractionBlock::Permission(state::PendingPermission {
            session_id: p.session_id.clone().unwrap_or_default(),
            request_id: p.request_id.clone(),
            summary: summary.clone(),
            body: crate::feishu::card::permission::strip_summary_head(&summary, &body).to_string(),
            target: crate::bridge::request::kind::permission_receipt_target(p, companion.as_ref()),
            directory: directory.to_string(),
            options: p.options.clone(),
            decision: p.decision,
            option_page: 0,
            summary_digest: companion
                .as_ref()
                .map(|_| crate::bridge::request::companion::patterns_target_digest(p)),
            asked_at,
        });
        match cards.card(session_id).await {
            Some(mut card) => card.acc.add_interaction(block),
            None => false,
        }
    }

    /// Add a question's inline block to `session_id`'s card, carrying the
    /// display state the flow restored for it (ADR-0038, rule 1). Returns false
    /// when the card already carries the request, or the card session is gone.
    pub(crate) async fn add_question(
        cards: &CardsHandle,
        session_id: &str,
        q: &crate::backend::types::QuestionRequest,
        directory: &str,
        paint: &crate::bridge::question::QuestionPaint,
        asked_at: Option<i64>,
    ) -> bool {
        // Same lock as `add_permission`: the block's arrival and the flow's
        // flush are one ordered step against every card write (issue #917).
        let write_lock = cards.write_lock(session_id).await;
        let _guard = write_lock.lock().await;
        Self::add_question_locked(cards, session_id, q, directory, paint, asked_at).await
    }

    /// [`Self::add_question`] for a caller that already holds the Session's
    /// card write lock (ADR-0100's one surfacing decision). `asked_at` is the
    /// asking tool part's server time from the surfacing drain (issue #1023).
    pub(crate) async fn add_question_locked(
        cards: &CardsHandle,
        session_id: &str,
        q: &crate::backend::types::QuestionRequest,
        directory: &str,
        paint: &crate::bridge::question::QuestionPaint,
        asked_at: Option<i64>,
    ) -> bool {
        let block = state::InteractionBlock::Question(state::PendingQuestion {
            request_id: q.id.clone(),
            session_id: q.session_id.clone(),
            title: q.title.clone(),
            questions: q.questions.clone(),
            uncollectable: q.uncollectable,
            directory: directory.to_string(),
            answers: paint.display.clone(),
            done: paint.done.clone(),
            open: paint.open,
            option_pages: paint.option_pages.clone(),
            drafts: paint.drafts.clone(),
            supports_cancel: q.supports_cancel || q.is_request(),
            asked_at,
        });
        match cards.card(session_id).await {
            Some(mut card) => {
                // A card already guarding another question's typed box must
                // keep the freeze: this block's arrival write still runs (the
                // flow flushes it out of band), but a retry would repaint the
                // box the Host is typing into (#917).
                let guarded = card.acc.awaits_typed_answer();
                let added = card.acc.add_interaction(block);
                if added && !guarded && !card.acc.block_arrival_owed() {
                    // The block is in the card's next build but not on the
                    // card: its arrival write is the only writer, so arm the
                    // bounded retry a refused write spends (issue #1103). An
                    // arrival already owed keeps its remaining budget instead
                    // of re-arming, so a run of questions cannot hold the
                    // freeze open.
                    card.acc.owe_block_arrival(&q.id);
                }
                added
            }
            None => false,
        }
    }

    /// Replace a question block's display state (the live 已选/✅ markers, the
    /// open question and its typed drafts) in place. Returns false when the
    /// card has no question block for the request or the card session is gone.
    pub(crate) async fn update_question_state(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
        paint: &crate::bridge::question::QuestionPaint,
    ) -> bool {
        match cards.card(session_id).await {
            Some(mut card) => card.acc.update_question_state(request_id, paint),
            None => false,
        }
    }

    /// Move a live permission block to option page `option_page`. Returns the
    /// page now shown, or `None` when the card/block is gone.
    pub(crate) async fn update_permission_page(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
        option_page: usize,
    ) -> Option<usize> {
        let mut card = cards.card(session_id).await?;
        card.acc.update_permission_page(request_id, option_page)
    }

    /// Resolve every live permission block whose request vanished into its
    /// Interaction Receipt — `dead` names the owning sessions whose run is
    /// over, which get the interrupted line; every other session keeps the
    /// neutral "another client" one. An item owned by a directory whose list
    /// failed, or that cola itself is answering, stays live (#130, #144).
    /// Returns the affected session ids — the sweep repaints each affected card
    /// so the receipt lands within one poll (ADR-0038).
    pub(crate) async fn resolve_vanished_permissions(
        cards: &CardsHandle,
        pending: &HashSet<String>,
        failed_dirs: &HashSet<String>,
        cola_claimed: &HashSet<String>,
        dead: &HashSet<String>,
    ) -> Vec<String> {
        Self::resolve_vanished(cards, pending, failed_dirs, cola_claimed, dead, |block| {
            state::block_of_kind(crate::bridge::request::kind::InteractionKind::Permission, block)
        })
        .await
    }

    /// [`Self::resolve_vanished_permissions`] for the question kind.
    pub(crate) async fn resolve_vanished_questions(
        cards: &CardsHandle,
        pending: &HashSet<String>,
        failed_dirs: &HashSet<String>,
        cola_claimed: &HashSet<String>,
        dead: &HashSet<String>,
    ) -> Vec<String> {
        Self::resolve_vanished(cards, pending, failed_dirs, cola_claimed, dead, |block| {
            state::block_of_kind(crate::bridge::request::kind::InteractionKind::Question, block)
        })
        .await
    }

    /// The owning sessions (with their directory) of the live blocks a kind's
    /// vanished pass would resolve — the sweep classifies these before choosing
    /// the receipt line. One predicate with the resolver below, so the
    /// classifier and the resolution can never disagree.
    pub(crate) async fn vanished_block_sessions(
        cards: &CardsHandle,
        kind: crate::bridge::request::kind::InteractionKind,
        pending: &HashSet<String>,
        failed_dirs: &HashSet<String>,
        cola_claimed: &HashSet<String>,
    ) -> Vec<(String, String)> {
        let own = move |block: &state::InteractionBlock| state::block_of_kind(kind, block);
        cards
            .with_map(|live| {
                let mut sessions = Vec::new();
                for card in live.values() {
                    sessions.extend(state::vanished_block_sessions(
                        &card.acc,
                        pending,
                        failed_dirs,
                        cola_claimed,
                        own,
                    ));
                }
                sessions
            })
            .await
    }

    /// The shared sweep body: resolve every live block `own` accepts whose
    /// request vanished, over every card session, picking the interrupted line
    /// for a block whose owning session is in `dead`. Returns the affected
    /// session ids.
    async fn resolve_vanished(
        cards: &CardsHandle,
        pending: &HashSet<String>,
        failed_dirs: &HashSet<String>,
        cola_claimed: &HashSet<String>,
        dead: &HashSet<String>,
        own: impl Fn(&state::InteractionBlock) -> bool,
    ) -> Vec<String> {
        cards
            .with_map(|live| {
                let mut affected = Vec::new();
                for (session_id, card) in live.iter_mut() {
                    let line = |block: &state::InteractionBlock| {
                        crate::bridge::request::delivery::vanished_receipt(
                            block.session_id(),
                            &block.receipt_target(),
                            dead,
                        )
                    };
                    if state::resolve_vanished_blocks(
                        &mut card.acc,
                        pending,
                        failed_dirs,
                        cola_claimed,
                        &own,
                        line,
                    ) > 0
                    {
                        affected.push(session_id.clone());
                    }
                }
                affected
            })
            .await
    }

    /// Reserve the timeline key `request_id`'s Interaction Receipt will take,
    /// at CLICK time (issue #1023) — the click path replies to the backend
    /// before `resolve_interactions` writes the receipt, and a render poll can
    /// deliver post-click content in that gap. Floors future inserts past the
    /// reserved position. Best-effort: a standalone card, a block without an
    /// anchor, or a repeat click is a no-op.
    pub(crate) async fn reserve_interaction_cut(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
    ) -> Option<u64> {
        Self::reserve_locked(cards, session_id, |acc| acc.reserve_receipt(request_id)).await
    }

    /// [`Self::reserve_interaction_cut`] for a mode change: the reservation's
    /// cut is the latest ask among the live blocks of the CLICKED block's
    /// session — the blocks the toggle's one receipt covers. A sibling
    /// session's block on the same host card does not raise it.
    pub(crate) async fn reserve_interaction_cut_for_session(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
    ) -> Option<u64> {
        Self::reserve_locked(cards, session_id, |acc| {
            acc.reserve_receipt_for_session(request_id)
        })
        .await
    }

    async fn reserve_locked(
        cards: &CardsHandle,
        session_id: &str,
        reserve: impl FnOnce(&mut crate::bridge::turn::state::StreamAccumulator) -> Option<u64>,
    ) -> Option<u64> {
        let write_lock = cards.write_lock(session_id).await;
        let Ok(_guard) = tokio::time::timeout(RESERVATION_LOCK_BUDGET, write_lock.lock()).await else {
            return None;
        };
        cards
            .card(session_id)
            .await
            .and_then(|mut card| reserve(&mut card.acc))
    }

    /// Drop a click's reservation for `request_id` without writing its receipt
    /// (issue #1023) — the reply failed or the mode flag did not persist, so the
    /// request stays pending. Content rendered after that failed click must not
    /// be cut against a receipt that never lands; the retry takes a fresh key.
    pub(crate) async fn forget_interaction_reservation(
        cards: &CardsHandle,
        session_id: &str,
        request_id: &str,
        token: u64,
    ) {
        let write_lock = cards.write_lock(session_id).await;
        let Ok(_guard) = tokio::time::timeout(RESERVATION_LOCK_BUDGET, write_lock.lock()).await else {
            return;
        };
        if let Some(mut card) = cards.card(session_id).await {
            card.acc.forget_reservation(request_id, token);
        }
    }

    /// Drop the reservations of `request_ids` under ONE lock acquisition
    /// (issue #1023) — a mode change resolves those blocks through its SHARED
    /// receipt, so their per-click reservations must not survive it. One
    /// acquisition keeps the card callback's latency from growing with the
    /// number of pending permissions.
    pub(crate) async fn drop_interaction_reservations(
        cards: &CardsHandle,
        session_id: &str,
        request_ids: &[String],
    ) {
        let write_lock = cards.write_lock(session_id).await;
        let Ok(_guard) = tokio::time::timeout(RESERVATION_LOCK_BUDGET, write_lock.lock()).await else {
            return;
        };
        if let Some(mut card) = cards.card(session_id).await {
            for request_id in request_ids {
                card.acc.consume_reservation(request_id);
            }
        }
    }

    /// Resolve `ids` on `session_id`'s accumulator (ADR-0038, rule 4): each
    /// block becomes a tombstone and its receipt joins the timeline keyed at
    /// the resolution moment; a mode change (`Single`) leaves ONE receipt for
    /// everything it resolved. Returns the post-resolution header
    /// `(title, template)` when a block was actually resolved here, so the
    /// caller can restamp the cards it edits in the click's ack.
    pub(crate) async fn resolve_interactions(
        cards: &CardsHandle,
        session_id: &str,
        ids: &[String],
        residue: &InlineResidue<'_>,
        reuse_reservation: bool,
    ) -> Option<(String, &'static str)> {
        let mut card = cards.card(session_id).await?;
        let acc = &mut card.acc;
        let mut resolved_here = false;
        // The latest ask among the blocks a mode change resolves: its receipt
        // sits after every one of them, so content written after this click is
        // after that ask too (issue #1023).
        let mut mode_asked_at: Option<i64> = None;
        let mut mode_reserved: Option<crate::bridge::turn::state::ReservedReceipt> = None;
        for id in ids {
            let resolved = match residue {
                InlineResidue::PerBlock(line) => {
                    acc.resolve_interaction(id, |block| line(&block.receipt_target()), reuse_reservation)
                }
                InlineResidue::Single(_) => {
                    let asked = acc.interaction(id).and_then(|block| block.asked_at());
                    let resolved = acc.dismiss_interaction(id);
                    if resolved {
                        if let Some(at) = asked {
                            mode_asked_at = Some(mode_asked_at.map_or(at, |seen: i64| seen.max(at)));
                        }
                        // The click that started this mode change reserved its
                        // own receipt key (issue #1023): use it, and drop the
                        // other blocks' reservations (one receipt covers them).
                        // A command (`reuse_reservation == false`) has no click
                        // to inherit: discard any stale reservation instead.
                        if reuse_reservation {
                            match acc.take_reserved_receipt(id) {
                                Some(reserved) if mode_reserved.is_none() => mode_reserved = Some(reserved),
                                Some(reserved) => acc.forget_reserved_cut(reserved.keys.floor_key),
                                None => {}
                            }
                        } else {
                            acc.consume_reservation(id);
                        }
                    } else {
                        // Nothing resolved under this id: its reservation must
                        // not outlive the click that made it.
                        acc.consume_reservation(id);
                    }
                    resolved
                }
            };
            resolved_here |= resolved;
        }
        if let InlineResidue::Single(text) = residue
            && resolved_here
        {
            match mode_reserved {
                // A reservation already floored the messages written during the
                // reply; the receipt takes the reserved key below them. Its cut
                // is retuned to the latest ask among the resolved blocks, so a
                // message written between an earlier ask and the click (which
                // the Host saw) is not floored.
                Some(reserved) => {
                    if let Some(asked_at) = mode_asked_at {
                        acc.retune_receipt_cut(reserved.keys.floor_key, asked_at);
                    }
                    acc.push_receipt_at(Some(reserved.keys.receipt_key), text);
                }
                None => {
                    let key = acc.push_receipt(text);
                    // No reservation: cut FUTURE messages at this receipt. The
                    // toggle's click precedes the receipt, so anything created
                    // later follows it.
                    if let Some(asked_at) = mode_asked_at {
                        acc.record_receipt_cut(asked_at, key);
                    }
                }
            };
        }
        resolved_here.then(|| acc.header_title_and_template())
    }

    /// Advance the render gate's header cache after a resolution restamped the
    /// cards itself: `resolve_interactions` returns the accumulator's
    /// post-resolution header and every card the resolution edits (the click's
    /// ack, another card's eager PATCH) is restamped with it, so the cache must
    /// follow. A stale cache made the next render tick re-send the identical
    /// body — which wipes an unsubmitted form answer (issue #917).
    ///
    /// Only the header: a surgical edit re-renders a block and the header, not
    /// the footer's context segment, so that half's cache stays the flush's.
    pub(crate) async fn mark_header_shown(cards: &CardsHandle, session_id: &str, card_id: &str) {
        if let Some(mut card) = cards.card(session_id).await
            && card.card_message_id.as_deref() == Some(card_id)
        {
            card.last_header_sig = card.acc.header_sig();
        }
    }

    /// Once the last typed answer box on a deferred-ending card resolves,
    /// probe the full terminal body from the accumulator (ADR-0144). `None`
    /// while another typed box is open or no ending was deferred; `Split` when
    /// the body exceeds the card budget so the caller drops the ack and lets
    /// the split-capable flush land the terminal continuation, exactly like
    /// [`Self::ack_card`] does for an oversized card.
    pub(crate) async fn take_deferred_ending_ack(
        cards: &CardsHandle,
        session_id: &str,
    ) -> Option<DeferredEndingAck> {
        let mut card = cards.card(session_id).await?;
        if !card.acc.has_deferred_ending() || card.acc.has_open_typed_answer() {
            return None;
        }
        let (body, full) = {
            let mut probe = card.acc.clone();
            probe.build_card_with_split()
        };
        card.acc.clear_ending_deferred();
        Some(if full {
            DeferredEndingAck::Split
        } else {
            DeferredEndingAck::Card(body)
        })
    }

    /// The clicked card's updated JSON, built from a CLONE of the session's
    /// accumulator — a split probe that cannot advance the live `render_from`
    /// from inside a click handler (the flush owns that flow). `None` when the
    /// card needs a split or no accumulator exists.
    pub(crate) async fn ack_card(cards: &CardsHandle, session_id: &str) -> Option<serde_json::Value> {
        cards
            .card(session_id)
            .await
            .map(|card| {
                let mut probe = card.acc.clone();
                probe.build_card_with_split()
            })
            .and_then(|(card, full)| (!full).then_some(card))
    }
}
