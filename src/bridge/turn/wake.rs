//! The Wake continuation and projection surface (ADR-0059, ADR-0071): the
//! card operations Session Sync arms a Wake's continuation with, the
//! projection's successor chain, and the one settle loop a continuation's
//! ending runs through.
//!
//! Moved verbatim out of the Turn module so the Wake/projection interface has
//! one home; the types it owns ([`WakeContinuation`], [`ContinuationLine`],
//! [`ContinuationFacts`], [`ProjectedCard`], [`ProjectedSlice`],
//! [`ArmedTakeover`]) are re-exported from [`super`] so every external
//! `turn::…` path is unchanged. Behaviour is unchanged.

use std::sync::Arc;

use crate::backend::{MessageId, SessionTranscript, TurnAnchor, WakeSource};
use crate::bridge::chain::{ChainRecord, DeliveredCompaction, EndingKey, RenderedCursor};
use crate::bridge::handles::{CardsHandle, FlowHandles, TurnHandles};
use crate::bridge::turn::state::StreamAccumulator;

use super::{Disposition, SettleTiming, Turn, WAKE_RECEIPT, ownership, render, settle, state};

/// What an armed external card opens with, above the Turn's parts (ADR-0028):
/// the External Message is the user's own text and reads as a user block. A
/// busy follow's static prefix (its identity line plus the 最近对话 tail)
/// is cola's own composition and is set later, once its seed count is final.
pub(crate) enum ExternalCardLead<'a> {
    /// The External Message the run answers: rendered as a distinct, quoted
    /// user block ([`crate::feishu::card::user_message_block`]). A busy
    /// follow's static lead is set later, under its write lock, through
    /// [`PreparedExternalRender::set_static_lead`].
    UserMessage(&'a str),
}

/// An external renderer's accumulator built off the card map (ADR-0100): the
/// turn anchor, work context and variant are all in place, and only the card
/// id a send returns, the durable seed and (for `/card`) the static lead —
/// whose pointer names the seed set decided under the write lock — are
/// missing. The post-and-arm holds it across its send and consumes it under
/// that lock.
pub(crate) struct PreparedExternalRender {
    acc: StreamAccumulator,
    /// The Session's directory, for the chain record's read routing.
    session_dir: String,
    /// The turn's server time: a lead is pushed just before it so the run's
    /// parts always insert below.
    anchor_ms: i64,
}

impl PreparedExternalRender {
    /// Push the static lead a caller only knows after it has the write lock —
    /// `/card`'s seed filter decides the pointer's count there, so the lead is
    /// composed at the same moment.
    pub(crate) fn set_static_lead(&mut self, text: &str) {
        if !text.is_empty() {
            self.acc.push_lead(Some(self.anchor_ms - 1), text);
        }
    }
}

/// What Session Sync owes for one read (ADR-0059): the decision carries
/// everything the caller needs to act on it, so the same lock acquisition
/// that found the chain also says which handoff to use — nothing is
/// re-derived under a second look.
pub(crate) enum WakeContinuation {
    /// A card chain exists whose card is an OPEN yielded card (「⏳ 等待后台任务」)
    /// and has unrendered content: resume that card IN PLACE (ADR-0066) — no new
    /// card, no 承接 line. Two resumption shapes reach it (spec #602):
    ///
    /// - the newest placeable Wake is a shell/subagent completion this chain has
    ///   not TAKEN OVER yet — the task-completion handoff: its completion entry
    ///   and the remaining live list land on the card the task lived on, and the
    ///   shared out-of-turn settle loop streams the resumed work into it;
    /// - the chain already handed a Wake over (a 承接 line's split or an earlier
    ///   resume) and further content arrived — a Wake-less tail, or the same
    ///   Wake's still-streaming work. It renders onto this same card, never a
    ///   second continuation: exactly one Card per resumption, the receipt
    ///   pushed once.
    ///
    /// `wake_id` is the completion this resume takes over, when there is one,
    /// marked as such under the delivery's own write lock and only once the
    /// resume's flush is accepted — so a later tail past it keeps resuming this
    /// card, while a refused write leaves the completion owed for the next
    /// card. A Wake-less tail carries `None`. Decided only for the state this
    /// delivery admits ([`ownership::admits_ledger_refresh`]), so a decision
    /// and its write can never disagree about which card resumes.
    ResumeInPlace { wake_id: Option<String> },
    /// A card chain exists: a GENUINE resumption the chain has not handed over
    /// yet (a restart, an interruption, a shell/subagent completion on a card
    /// past its wait) continues it by split (spec #602). Only the content the
    /// chain has not rendered lands on the continuation, and the accumulator's
    /// own anchor scopes the settle decision. `line` is the new card's opening
    /// 承接 line, whose key sits just before the work this continuation will
    /// render (that work is already in the past at poll time, so a key at
    /// cola's "now" would sort the receipt after it — the live order bug).
    ContinueChain { line: ContinuationLine },
    /// A card chain exists but its card is past its wait (terminal or
    /// restart-stamped) and unrendered content remains that no un-handed-over
    /// genuine Wake announced — the RESIDUAL floor (spec #602, ticket #606).
    /// The Backend wrote a Wake-less part after the run already reported idle;
    /// cola renders it honestly on ONE neutrally-labeled continuation card
    /// (「📄 还有更新」), never 「已恢复执行」. `line` carries the neutral
    /// receipt's key and no Wake (`wake: None`), so it writes no 承接 line and
    /// marks nothing as handed over. The chain's own `residual_card_posted`
    /// marker bounds it to one per request, and the same-snapshot ending rule
    /// (#604) makes the whole arm near-unreachable.
    Residual { line: ContinuationLine },
    /// A card chain whose card is past its wait and has ALREADY posted its one
    /// neutral residual card (spec #602, ticket #606): a later Wake-less tail
    /// renders IN PLACE on that same neutral card — no second card, no receipt,
    /// no resumption — keeping the ending the card already carries (ADR-0074:
    /// a terminal card's recorded ending is never rewritten, but the content a
    /// user is owed is never dropped either). The card may have settled to a
    /// terminal state by the time the tail arrives; the tail still lands on it,
    /// rendered against a freshly restored copy of that ending. This is the
    /// "content is never dropped" half of #606, paired with [`Self::Residual`]'s
    /// "at most one such card per request" half.
    RenderResidualInPlace,
    /// No chain this process holds — a cola restart that left nothing behind,
    /// or a map entry that is a one-shot **Idle Session Card** (ADR-0100,
    /// which joins no chain and is never continued or repainted): arm a fresh
    /// card, scoped at the newest Wake's own anchor so the lost card's content
    /// is never replayed. A durable record an idle read left behind is not a
    /// chain this process holds either; the fresh card re-points it on take-over.
    Fresh { anchor: TurnAnchor },
}

/// The opening receipt line of a continuation card (ADR-0059): the timeline
/// key the line takes — just before the work the continuation renders — and,
/// when the continuation answers a Wake, the Wake whose completion the line
/// already announces, with its own server time (the durable Wake Watermark's
/// value once the line's card sends, ADR-0061), so the merged-path receipt (the
/// render pass's) cannot double it. A [`WakeContinuation::ContinueChain`] line
/// always names its Wake; the neutral residual
/// ([`WakeContinuation::Residual`], spec #602/#606) carries `wake: None` — it
/// announces no resumption — and [`WakeContinuation::ResumeInPlace`] carries no
/// line at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContinuationLine {
    pub(crate) at: i64,
    pub(crate) wake: Option<(String, i64)>,
}

/// What [`Turn::arm_projected_card`] armed and what the caller must confirm
/// after the successor's create lands (spec #561).
pub(crate) struct ProjectedCard {
    /// The successor card to send (create semantics, never outbox-retried).
    pub(crate) card: serde_json::Value,
    /// Whether any content actually entered the successor. `false` means the
    /// cursor covered the whole read: nothing was missed, so the ended
    /// projection keeps today's in-place settle instead of posting an empty
    /// successor, while a waiting projection still sends — the wait's card is
    /// the one its completion Wake resumes in place (#583). The live adoption
    /// sends either way — the run is live and the follow streams what it
    /// produces next (ticket #564).
    pub(crate) rendered: bool,
    /// The armed [`state::CardSession::chain_id`] — the identity
    /// [`Turn::take_over_armed_card`] verifies inside its one cards-map
    /// critical section: a fresh Turn that replaced the armed session
    /// meanwhile owns the chain, so the projection must leave the session and
    /// the record alone (spec #561, review #569).
    pub(crate) chain_id: u64,
    /// The exact staged Rendered Cursor the armed body carries (spec #561,
    /// review #569): the confirmation after the create names this stage, so a
    /// body staged since — or a replaced session — is never advanced by the
    /// projection's late create.
    pub(crate) cursor_stage: state::StagedCursorId,
    /// The Task Endings this body rendered (ADR-0080): the create landed, so
    /// their shown bits are owed — flipped by the re-point, or, when the armed
    /// session was replaced meanwhile, by the takeover's own refused-path
    /// write.
    pub(crate) rendered_endings: Vec<EndingKey>,
    /// The Compaction revisions this body showed (issue #1049): the create
    /// landed, so they are delivered even when the armed session was replaced.
    pub(crate) rendered_compactions: Vec<DeliveredCompaction>,
    /// The stage generation of the Wake Watermark the armed body carries, if
    /// any: the create's drain names it, so a watermark staged since is left
    /// untouched.
    pub(crate) watermark_stage: Option<u64>,
    /// Whether MORE content remains after this body (spec #561, review #569):
    /// the delta overflowed one card, so the caller continues the chain with
    /// [`Turn::next_projected_slice`] until a slice fits.
    pub(crate) full: bool,
}

/// One continuation slice of a projection's successor chain (spec #561, review
/// #569): a bounded card built by the normal splitter, with the stage
/// identities its create must confirm.
pub(crate) struct ProjectedSlice {
    pub(crate) card: serde_json::Value,
    pub(crate) cursor_stage: state::StagedCursorId,
    /// The Task Endings this slice rendered (ADR-0080): the create landed, so
    /// they owe their shown bits even when a fresh Turn took the session over
    /// before the re-point.
    pub(crate) rendered_endings: Vec<EndingKey>,
    /// The Compaction revisions this slice showed (issue #1049): a landed
    /// create delivers them even when a fresh Turn took the session over.
    pub(crate) rendered_compactions: Vec<DeliveredCompaction>,
    pub(crate) watermark_stage: Option<u64>,
    /// More content remains after this slice.
    pub(crate) full: bool,
}

/// Flip the endings a LANDED projection create rendered, for the one path that
/// cannot carry them into a record write — a takeover whose armed session a
/// fresh Turn replaced meanwhile (ADR-0080). The create is what put the body on
/// a card, so the shown bit is owed; it is session-scoped, so it needs no
/// record.
///
/// The live accumulator takes the pairs into its announce gate as well when the
/// caller has one: a chain that SEEDED before this landing (a fresh Turn that
/// started while the create was in flight) holds the older, empty set, so
/// without this its next read would re-plan and re-render the very entry this
/// card just showed.
pub(super) fn record_landed_rendered(
    cards: &CardsHandle,
    live: Option<&mut state::CardSession>,
    session_id: &str,
    rendered: &[EndingKey],
    delivered: &[crate::bridge::chain::DeliveredCompaction],
    stage_id: Option<u64>,
) {
    if rendered.is_empty() && delivered.is_empty() {
        return;
    }
    cards
        .chains
        .record_shown(session_id, rendered, delivered, stage_id);
    if let Some(card) = live {
        for (run, class) in rendered {
            card.acc.announce_ending(run, *class);
        }
    }
}

/// The outcome of [`Turn::take_over_armed_card`] (spec #561, review #569): the
/// armed session was still current — the successor attached and the record
/// re-pointed inside one cards-map critical section — or a fresh Turn had
/// replaced it, in which case nothing was touched.
#[derive(Debug)]
pub(crate) enum ArmedTakeover {
    /// The session is no longer the armed one: the caller must not touch the
    /// session or the record, and collects only its late card.
    Lost,
    /// The takeover landed. The predecessor record is handed back when the
    /// record named a different card (the caller's deferred collect target).
    Took(Option<Box<ChainRecord>>),
}

/// The destination and identity a Wake continuation card is armed with:
/// where it replies, its subtitle, the session's work directory (the Turn
/// Footer), the `/think` variant captured at arm time (ADR-0019) and the
/// Chat a top-level card's later continuations fall back to. Grouped so the
/// arming call stays readable.
pub(crate) struct ContinuationFacts<'a> {
    /// The Feishu message the card replies to. `None` lets the caller send at
    /// the chat top level (a restart leaves no reply target to recover); the
    /// split path needs one and resolves it before choosing that branch.
    pub(crate) reply_to: Option<&'a str>,
    /// The Chat the card belongs to: the top-level target a size split of
    /// this card continues into when `reply_to` is `None`.
    pub(crate) chat_id: &'a str,
    pub(crate) subtitle: &'a str,
    pub(crate) directory: &'a str,
    pub(crate) variant: Option<String>,
}

/// Whether this read makes the chain owe a render: the Turn window's own diff,
/// or the newest Wake's OWN content (issue #1229) — a job's `synthetic`
/// `<background-result>` notice is in no Turn window, so without it an open
/// yielded card with no assistant follow-up reads as "nothing new" and drops the
/// notice. A Wake the card already announced or took over never counts twice,
/// and neither does a notice whose completion entry the run's recorded
/// **Evidence** ending suppresses — no entry means no content, so no empty
/// resume.
fn continuation_owes_render(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    anchor: &TurnAnchor,
    positions: &std::collections::HashMap<&str, usize>,
    facts: &crate::bridge::chain::EndingFacts,
    newest_wake: Option<&crate::backend::Wake>,
    delivery: &render::CompactionDelivery,
) -> bool {
    let wake_renders = newest_wake.is_some_and(|wake| {
        render::wake_renders_new_content(acc, transcript, positions, facts, wake, delivery)
    });
    wake_renders || render::renders_new_content(acc, transcript, anchor, delivery)
}

/// The Fresh (no-card) Wake gate's content probe, bounded by the Session's
/// **durable delivered frontier** (issue #1089).
///
/// A Fresh post exists only when this process holds no card for the Session and
/// no Chain Record owns it — normally because the chain reached a terminal and
/// the release spent the record (ADR-0063). That release keeps the Session's
/// delivered position (`note_delivered`, ADR-0082 §3), so what a
/// confirmed card write already surfaced is still known after a restart, while
/// the chain's in-memory `handed_over_wakes` is not. #659 suppresses an absorbed
/// completion Wake's own entry — and with it the durable Wake Watermark — so
/// without this bound nothing durable says the terminal card showed the work,
/// and the empty probe reads it as a Fresh continuation and re-posts it.
///
/// A message at or below the frontier was surfaced by a confirmed card write,
/// so a restart owes it nothing. Deliberately scoped to this call site: the
/// live-chain and settled-read probes may still owe the frontier message's own
/// tail, which a message-granular skip would swallow.
pub(super) fn fresh_renders_new_content(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    positions: &std::collections::HashMap<&str, usize>,
    anchor: &TurnAnchor,
    delivery: &render::CompactionDelivery,
) -> bool {
    if render::renders_compactions(acc, transcript, delivery) {
        return true;
    }
    transcript.turn_for_user(anchor).messages.iter().any(|message| {
        // Delivered by a confirmed card write: a restart owes none of it, even
        // though this empty accumulator cannot dedupe it.
        let delivered = delivery.bound.is_some_and(|bound| {
            positions
                .get(message.id.as_str())
                .is_some_and(|position| *position <= bound)
        });
        !delivered && render::message_owes_render(acc, message)
    })
}

/// The Wake-continuation interface (ADR-0059): the decision Session Sync asks,
/// the card operations it arms the continuation with, and the out-of-turn loop
/// its ending runs through. The accumulator and the chain's identity stay
/// private to the Turn module; Session Sync only learns what is owed and which
/// anchor scopes it.
impl Turn {
    /// The turn anchor of the session's armed renderer, if one is armed: the
    /// renderer identity both external arming paths compare their own turn's
    /// anchor against. The full anchor is the identity — message id together
    /// with server time — because two user messages can share a millisecond,
    /// so the time alone cannot tell two turns apart.
    pub(crate) async fn armed_turn_anchor(cards: &CardsHandle, session_id: &str) -> Option<TurnAnchor> {
        cards
            .card(session_id)
            .await
            .and_then(|c| c.acc.turn_anchor().cloned())
    }

    /// Arm a projection's successor card (spec #561): a fresh accumulator
    /// seeded from the chain's Rendered Cursor renders the transcript's delta
    /// once — the cut tail with its markdown lead, the live set resolved by
    /// identity — takes the ledger and work context, applies `ending` when the
    /// run is over (the ended-while-down projection, ticket #563) and is
    /// inserted as the session's live card, ready for the caller's create.
    /// `None` when the session already has a **chain card** (one appeared
    /// meanwhile) — the caller must send nothing. An Idle Session Card does not
    /// refuse it: it is a one-shot read (ADR-0100) that joins no chain, so the
    /// projection replaces it in the map while the read's message stays
    /// untouched.
    ///
    /// With `ending: None` the successor follows a still-live run (ticket
    /// #564): it wears a working header from its first send — never an initial
    /// 「waiting」, the run it continues is not starting — and the caller arms
    /// the external follow on this same accumulator.
    ///
    /// The first send itself stays with the caller (the reap's apply): the
    /// successor replies to the original Turn anchor, the recorded card, or
    /// the chain's top-level chat, and its create is never outbox-retried.
    /// The accumulator's own reply target is the Turn anchor, so a later size
    /// split of the successor continues from the user's message. The returned
    /// [`ProjectedCard`] carries what the caller confirms after the create:
    /// whether any content actually rendered (nothing missed keeps today's
    /// settle path), and whether a live-set call settled (the old card then
    /// drops the running panels the successor resolved, ADR-0068's
    /// generalized collect).
    #[allow(clippy::too_many_arguments)] // the successor's whole arming fixture
    pub(crate) async fn arm_projected_card(
        cards: &CardsHandle,
        backend: &Arc<dyn crate::backend::Backend>,
        session_id: &str,
        anchor: &TurnAnchor,
        cursor: &RenderedCursor,
        seed: &state::CursorSeed,
        gap: Option<&crate::bridge::chain::PendingGap>,
        transcript: &SessionTranscript,
        ending: Option<&Disposition>,
        title: &str,
        directory: &str,
        fallback_chat: Option<&str>,
        variant: Option<String>,
    ) -> Option<ProjectedCard> {
        let work_context = StreamAccumulator::capture_work_context(directory).await;
        // Build the successor's accumulator first, OUTSIDE the cards lock: the
        // completion entries it owes are planned on it and their output tails
        // read before the lock is taken (spec #593; the reads are network).
        let mut acc = StreamAccumulator::new(title);
        acc.set_capabilities(backend.capabilities());
        acc.adopt_turn_anchor(anchor);
        // The recorded anchor may be a Wake's synthetic message for a
        // continuation chain; the diff read needs the user message it continues
        // (#1210).
        acc.arm_diff_scope(transcript, anchor);
        acc.set_session(session_id);
        // The chain's reply target (issue #580) is the target the successor's
        // create actually lands on — the durable reply target, or the recorded
        // card a refused target falls back to. `take_over_armed_card` sets it
        // under the takeover's own critical section; an OpenCode message id is
        // never a deliverable Feishu target, so the anchor is not one.
        acc.set_variant(variant);
        // The successor continues a chain: it carries no question to re-ask,
        // so an Error ending never offers Retry (ADR-0059).
        acc.mark_wake_continuation();
        acc.apply_work_context(work_context);
        acc.seed_projection(cursor, seed.clone());
        // A pending orphan gap renders first (spec #561, review #569): its
        // content was never on a card, while the chain's cursor has already
        // advanced past the delivered content that follows it. The seed then
        // governs the successor's own window — the delivered content is never
        // re-rendered.
        if let Some(gap) = gap {
            acc.set_pending_gap(gap.clone());
        }
        let mut plans = cards
            .with_map(|live| {
                if live
                    .get(session_id)
                    .is_some_and(state::CardSession::is_chain_card)
                {
                    return None;
                }
                // The durable seed is read HERE, in the same critical section that
                // checks the session is still chain-card-less (issue #671, ticket
                // #672): `read_planned_outputs` below awaits outside the lock, so a
                // seed read before it could miss a fact a landed body wrote
                // meanwhile. Together with the check the two are one decision — no
                // chain card, so no chain writer — and the second check guards the
                // install.
                Self::seed_durable_announcements(cards, session_id, &mut acc);
                Some(render::plan_ledger_entries(
                    &acc,
                    transcript,
                    Some(anchor),
                    render::Endings::of(cards, session_id),
                ))
            })
            .await?;
        render::read_planned_outputs(backend, &mut plans).await;
        cards
            .with_map(|live| {
                if live
                    .get(session_id)
                    .is_some_and(state::CardSession::is_chain_card)
                {
                    return None;
                }
                // `read_planned_outputs` awaited outside the lock: a queued card update
                // can have delivered and flipped an ending's shown bit in that window
                // (ADR-0080), which the seed above predates. Re-read the durable endings
                // here, under the install lock, and hand them to the commit, which drops
                // any planned entry they now cover — so the successor never re-shows one
                // the delivered body already showed.
                let endings = render::Endings::of(cards, session_id);
                let delivery = render::compaction_delivery(cards, session_id, transcript);
                let rendered = render::render_turn_parts(&mut acc, transcript, &delivery);
                render::apply_ledger_read(
                    &mut acc,
                    transcript,
                    &std::collections::HashMap::new(),
                    &std::collections::HashSet::new(),
                    chrono::Utc::now().timestamp_millis(),
                    state::LedgerCadence::Minute,
                    endings,
                    plans,
                    backend.reports_live_runs(),
                );
                match ending {
                    Some(ending) => acc.apply_ending_with_transcript(ending, transcript),
                    None => {
                        // A live adoption follows a run already in flight: the
                        // successor is a working card from its first send, never an
                        // initial 「waiting」.
                        acc.mark_adopted_live();
                    }
                }
                // The successor's body goes through the SAME splitter the flush uses
                // (spec #561, review #569): an oversized missed delta must become a
                // bounded chain of cards, never one over-limit create that fails and
                // loses the tail. A finalized slice wears 「部分完成」 even when the
                // ending is terminal; the final slice wears the ending.
                let built = acc.build_card_with_info();
                // Stage the body's cursor exactly like a flush does: only the
                // confirmed create drains it into the Chain Record. The stage
                // identities travel on the [`ProjectedCard`], so the confirmation can
                // name the exact body the create carried (spec #561, review #569).
                let cursor_stage = state::StagedCursorId {
                    id: acc.stage_cursor(
                        None,
                        built.cursor.clone(),
                        built.gap.clone(),
                        built.rendered_endings.clone(),
                        built.rendered_compactions.clone(),
                    ),
                    awaiting_seq: None,
                };
                let watermark_stage = acc.pending_watermark_id();
                let mut session = state::CardSession::new(acc, None);
                // A finalized first slice is not the chain's live card: the caller
                // continues the chain on a new card.
                session.card_is_live = !built.full;
                session.fallback_chat = fallback_chat.map(str::to_string);
                // The caller re-checks this identity after its awaited create: a fresh
                // Turn that replaced the armed session meanwhile owns the chain (spec
                // #561, review #569).
                let chain_id = session.chain_id();
                live.insert(session_id.to_string(), session);
                Some(ProjectedCard {
                    card: built.card,
                    rendered,
                    chain_id,
                    cursor_stage,
                    rendered_endings: built.rendered_endings,
                    rendered_compactions: built.rendered_compactions,
                    watermark_stage,
                    full: built.full,
                })
            })
            .await
    }

    /// Arm an external renderer's card: build the turn's accumulator, attach
    /// the work context, push the lead (the External Message's user block, or a
    /// snapshot's static identity text) just before the turn's server-time
    /// anchor so the reply's parts always insert below it, and insert the card
    /// session the render loop streams into. `anchor` is the external message's
    /// identity together with its server time, one fact; `variant` is the
    /// session's `/think` override captured at ARM time (ADR-0019).
    #[allow(clippy::too_many_arguments)] // the card's whole arming fixture
    pub(crate) async fn arm_external_render(
        cards: &CardsHandle,
        session_id: &str,
        card_id: &str,
        anchor: &TurnAnchor,
        subtitle: &str,
        session_dir: &str,
        variant: Option<String>,
        lead: Option<ExternalCardLead<'_>>,
        capabilities: crate::backend::AgentCapabilities,
    ) {
        let prepared = Self::prepare_external_render(
            session_id,
            anchor,
            subtitle,
            session_dir,
            variant,
            lead,
            capabilities,
        )
        .await;
        let write_lock = cards.write_lock(session_id).await;
        let _guard = write_lock.lock().await;
        Self::commit_external_render_locked(cards, session_id, card_id, prepared, false).await;
    }

    /// Build an external renderer's accumulator OFF the card map (ADR-0100):
    /// the anchor, work context, variant and lead are ready, and only the card
    /// id (which the send returns) and the durable seed are missing. The
    /// work-context read runs here, before any write lock, so `/card`'s
    /// post-and-arm critical section is only the send, the insert and the
    /// chain record.
    pub(crate) async fn prepare_external_render(
        session_id: &str,
        anchor: &TurnAnchor,
        subtitle: &str,
        session_dir: &str,
        variant: Option<String>,
        lead: Option<ExternalCardLead<'_>>,
        capabilities: crate::backend::AgentCapabilities,
    ) -> PreparedExternalRender {
        let mut acc = state::StreamAccumulator::new(subtitle);
        // The attachment's declaration must be on the accumulator BEFORE the
        // first card is built: this render can post its initial card before any
        // render pass installs one (the busy-follow's external accumulator).
        acc.set_capabilities(capabilities);
        // The external message's anchor — identity plus server time — is the
        // turn's anchor: header date, turn filter and renderer replacement
        // guard all read it, and cola's clock is never part of the card
        // (#183, #190).
        acc.adopt_turn_anchor(anchor);
        acc.set_session(session_id);
        acc.attach_work_context(session_dir).await;
        acc.set_variant(variant);
        if let Some(ExternalCardLead::UserMessage(text)) = lead {
            acc.push_user_message(Some(anchor.created_ms - 1), text);
        }
        PreparedExternalRender {
            acc,
            session_dir: session_dir.to_string(),
            anchor_ms: anchor.created_ms,
        }
    }

    /// The post-and-arm's commit (ADR-0100): the caller holds the Session's
    /// card write lock across its send and this insert, so the two are one
    /// critical section. `prepared` was built off the map; its reply target is
    /// the sent card id. With `refuse_if_running`, a live card that appeared
    /// while the caller was sending wins — nothing is inserted, no chain
    /// record is written, and the caller keeps its just-sent card as a static
    /// read. Returns whether the arm committed.
    pub(crate) async fn commit_external_render_locked(
        cards: &CardsHandle,
        session_id: &str,
        card_id: &str,
        prepared: PreparedExternalRender,
        refuse_if_running: bool,
    ) -> bool {
        let Some((chain_id, session_dir)) =
            Self::insert_external_render_locked(cards, session_id, card_id, prepared, refuse_if_running)
                .await
        else {
            return false;
        };
        // An adopted run's card is the session's live card: take the chain over
        // (the anchor is known here, so the record needs no transcript probe,
        // and the arm carries the directory its reads route under). The guarded
        // takeover only records while the map still holds THIS card, so a Turn
        // that interleaved after the insert can never be re-pointed at — or
        // have its record replaced by — a read that is no longer the Session's
        // card.
        Self::record_external_render_locked(cards, session_id, card_id, chain_id, &session_dir).await
    }

    /// The insert half of [`Self::commit_external_render_locked`]: the durable
    /// seed and the render-owned `CardSession` in one cards-map critical
    /// section. Returns the card's chain identity and directory for the record
    /// write, or `None` when the CAS refuses.
    pub(crate) async fn insert_external_render_locked(
        cards: &CardsHandle,
        session_id: &str,
        card_id: &str,
        mut prepared: PreparedExternalRender,
        refuse_if_running: bool,
    ) -> Option<(u64, String)> {
        prepared.acc.set_reply_target(Some(card_id.to_string()));
        let session_dir = prepared.session_dir.clone();
        // The durable seed and the insert share ONE cards-map critical section
        // (issue #671, ticket #672): a landed mark must not slip past a seed
        // read taken before it, leaving this render to re-show the retirement.
        cards
            .with_map(|live| {
                // The render-owned arm's commit is also a compare-and-swap for the
                // `/card` post (ADR-0100): a Turn installed during the send owns the
                // card; a terminal card that still keeps its live controls
                // (`LostContact`: the run may be alive and its Permission/Question
                // still answerable) must keep them; and a card that still owes a
                // continuation must keep that queue and its reply target, so none of
                // them is overwritten. Every other ending retired those controls to
                // prose (#1241), so its stale request ids do not block the swap.
                if refuse_if_running
                    && live.get(session_id).is_some_and(|card| {
                        let keeps_live_controls = card.acc.card_state().keeps_live_controls();
                        card.is_running()
                            || (keeps_live_controls && !card.acc.live_request_ids().is_empty())
                            || card.owes_continuation()
                    })
                {
                    return None;
                }
                Self::seed_durable_announcements(cards, session_id, &mut prepared.acc);
                let session = state::CardSession::new(prepared.acc, Some(card_id.to_string()));
                let chain_id = session.chain_id();
                live.insert(session_id.to_string(), session);
                Some((chain_id, session_dir))
            })
            .await
    }

    /// The record half of [`Self::commit_external_render_locked`], split out so
    /// the `/card` arm can spawn its render loop before this await.
    pub(crate) async fn record_external_render_locked(
        cards: &CardsHandle,
        session_id: &str,
        card_id: &str,
        chain_id: u64,
        session_dir: &str,
    ) -> bool {
        Self::take_over_card_if_current(cards, session_id, card_id, chain_id, Some(session_dir)).await
    }

    /// What Session Sync owes for this read: `None` when the chain has
    /// nothing unrendered, `Some([`WakeContinuation`])` otherwise. The caller
    /// owns the scope predicates: the Session must be the thread's Active
    /// Session, its newest user message must be a Cola-Authored Message, and
    /// no live Turn/follow/renderer may own the card
    /// ([`CardOwnership::routing_label`]).
    ///
    /// The decision is a content diff over the Session Transcript (ADR-0059),
    /// never a terminal step:
    ///
    /// - **A card chain exists.** The only question is whether the chain
    ///   missed anything: rendering the Turn into the chain's own rendered
    ///   state must produce a part — a Wake's resumed work, the Wake's own
    ///   completion notice (issue #1229), or content that
    ///   landed after the card was finalized. Nothing new renders -> nothing
    ///   is owed, which is also what keeps a rendered Wake from being
    ///   re-posted on every poll. What it owes then obeys spec #602: an open
    ///   yielded card resumes in place ([`WakeContinuation::ResumeInPlace`],
    ///   ADR-0066) — for a task-completion handoff, or for a Wake-less tail on a
    ///   chain that already took a Wake over — and only a GENUINE resumption the
    ///   chain has not handed over yet (a shell/subagent completion past its
    ///   wait, a restart, an interrupt) continues the chain by split. A
    ///   Wake-less content diff on an OPEN yielded card resumes in place; on a
    ///   card PAST its wait it is the RESIDUAL floor ([`WakeContinuation::Residual`],
    ///   spec #602/#606): it renders on one neutral card, never a 「已恢复执行」
    ///   receipt, and never a second one.
    /// - **No chain in this process (a cola restart, or an idle read).** A Wake
    ///   continues the Session's Card Chain, but an **Idle Session Card** is a
    ///   one-shot read that joins no chain (ADR-0100): it must never be
    ///   continued, split or repainted, so the decision falls through to the
    ///   Fresh arm — a late Wake (or a shell/subagent completion) opens a fresh
    ///   continuation card instead of the work being dropped. The durable Chain
    ///   Record an idle read leaves in place is bypassed here for the same
    ///   reason: it still names the terminal card the read replaced, not a
    ///   chain this process holds. For a real restart, a durable Chain Record
    ///   means the projection — or, cursorless, the reap's one-release
    ///   fallback — owns the chain's Wake, so the Fresh path owes nothing
    ///   (spec #561, ticket #566). Only a recordless post reaches the Fresh
    ///   gate: the newest placeable Wake's own work may be rendered, scoped at
    ///   the Wake's anchor — the whole Turn is never replayed. A Wake-less read
    ///   owes nothing. A TERMINAL chain card is no chain for a Wake either, but
    ///   it is not a restart: when its rendered scope already carries the Wake's
    ///   work, the card took that work over when it showed it (a completion
    ///   absorbed mid-run), so the handoff is recorded and the Fresh arm posts
    ///   nothing (issue #1087) — only genuinely unrendered work opens a card.
    pub(crate) async fn wake_continuation(
        cards: &CardsHandle,
        session_id: &str,
        transcript: &SessionTranscript,
        turn_anchor: &TurnAnchor,
        capabilities: crate::backend::AgentCapabilities,
    ) -> Option<WakeContinuation> {
        let newest_wake = transcript
            .wakes
            .iter()
            .filter(|wake| wake.created_ms.is_some())
            .max_by_key(|wake| wake.created_ms);
        // The diff is a sync read of the accumulator's dedup state, so the
        // cards lock is held only for its scan — no clone of the chain (whose
        // rendered content can be a card's worth) is built to run it off-lock.
        //
        // An Idle read is not the session's chain. A terminal chain card is
        // no longer a live chain for a WAKE: a genuine un-handed-over Wake
        // falls through to the Fresh gate, which opens the continuation on the
        // topic anchor or top level, where a split cannot go. Its Wake-less
        // residual tails still take the chain's residual arms, on the card
        // that holds the chain's own reply target.
        // The read's content positions and the chain's durable delivered
        // frontier, both read once: the Fresh floor below and the chain arms
        // judge the same read, and the bound is a sync read of the store.
        let positions = render::read_position_map(transcript);
        let delivery = render::compaction_delivery(cards, session_id, transcript);
        let mut not_live = false;
        if let Some(mut card) = cards.card(session_id).await {
            // Issue #1087's floor: a terminal chain card that already SHOWS the
            // newest COMPLETION Wake's work was handed it over when that work
            // rendered ([`render::hand_over_absorbed_wakes`]); re-asking the
            // same content diff here records the handoff for any card the
            // render walk never marked (one written before that mark existed,
            // or whose work reached it through a venue that placed no part).
            // Without it the card would read as a genuine un-handed-over
            // resumption and the Fresh arm would re-post work the card already
            // carries. A restart/interrupt Wake is deliberately outside this
            // floor: ADR-0066 keeps its 承接 split, rendered work or not.
            render::hand_over_absorbed_wake(&mut card, transcript, &positions, newest_wake, &delivery);
            not_live = !card.is_running();
            // A terminal card with a genuine un-handed-over Wake is not the
            // chain this Wake continues: skip the chain arms and let the Fresh
            // gate below open the continuation.
            let fresh_wake = card.is_chain_card()
                && !card.is_running()
                && newest_wake.is_some_and(|wake| {
                    wake.source.is_genuine_resumption() && !card.acc.has_handed_over_wake(wake.id.as_str())
                });
            if card.is_chain_card() && !fresh_wake {
                // The probe judges the chain's OWN rendered scope, not the
                // newest user message's: a restart continuation is anchored at
                // the Wake (`arm_wake_continuation`), and the pre-Wake content
                // the lost card showed is outside that scope. Judging it by the
                // user anchor read that content as unrendered on every pass and
                // looped a fresh 承接 card each Sync tick (live 2026-09-30). A
                // same-life card's anchor is the user message's, so the common
                // path is unchanged.
                let anchor = card.acc.turn_anchor().unwrap_or(turn_anchor);
                // The probe and the entry plan share the Evidence gate pair and
                // the run key (#1229); the plan reads the facts again under the
                // write lock, so an ending recorded in that gap can still
                // suppress the entry after this probe passed — a bounded
                // residue, not a divergence in the gate logic.
                if !continuation_owes_render(
                    &card.acc,
                    transcript,
                    anchor,
                    &positions,
                    &render::Endings::of(cards, session_id).facts(),
                    newest_wake,
                    &delivery,
                ) {
                    return None;
                }
                // An OPEN yielded card resumes IN PLACE (ADR-0066), so no second
                // card ever opens on it (spec #602). Precedence matters:
                //
                // 1. The newest placeable Wake is a shell/subagent completion
                //    this chain has not TAKEN OVER yet — the task-completion
                //    handoff. One card per request: the entry, the resumed work
                //    and the ending all stay on the card the task lived on. The
                //    gate reads the HANDOFF, not the announcement: a yielded
                //    card's ledger refresh places the completion entry while the
                //    Wake's work is still unrendered (live 2026-10-01), and that
                //    entry must not masquerade as a handoff.
                if ownership::admits_ledger_refresh(&card)
                    && let Some(wake) = newest_wake
                    && matches!(wake.source, WakeSource::Shell | WakeSource::Subagent)
                    && !card.acc.has_handed_over_wake(wake.id.as_str())
                {
                    return Some(WakeContinuation::ResumeInPlace {
                        wake_id: Some(wake.id.to_string()),
                    });
                }
                // 2. A chain continuation opens a NEW card ONLY for a genuine
                //    resumption this chain has not handed over yet: a restart or
                //    an interruption (a shell/subagent completion on a card past
                //    its wait reached the same branch). Key the 承接 receipt just
                //    before the work the continuation will render: the Wake's own
                //    server time (that work's parts are already in the past at
                //    poll time, so they sort after this key). The covered Wake is
                //    marked too, so its completion is announced by this line,
                //    never doubled by the merged-path entry — and, once marked, a
                //    later tail resumes the continuation in place instead of
                //    splitting again.
                if let Some(wake) = newest_wake
                    && wake.source.is_genuine_resumption()
                    && !card.acc.has_handed_over_wake(wake.id.as_str())
                    && let Some(anchor) = wake.anchor()
                {
                    return Some(WakeContinuation::ContinueChain {
                        line: ContinuationLine {
                            at: anchor.created_ms.saturating_sub(1),
                            wake: Some((anchor.message_id.to_string(), anchor.created_ms)),
                        },
                    });
                }
                // 3. Any other OPEN yielded card with unrendered content resumes
                //    IN PLACE: a Wake-less tail, the same Wake's still-
                //    streaming work past a handoff, or a job completion notice
                //    that arrives alone while the model is idle (#1229,
                //    ADR-0118's in-place notice). It renders onto the SAME
                //    card — the restart double-Card fix (spec #602,
                //    `ses_ee3f19fc4ffefrgIFcTk6zV8yH`) — so it never opens a
                //    second continuation and never writes a receipt for work no
                //    Wake announced. The newest Wake is usually already handed
                //    over, so re-marking it is a no-op; a job notice is the
                //    exception — this arm takes its FIRST handover mark
                //    (`wake_id` below), which is what keeps the next poll from
                //    re-firing it. A Wake-less tail (`None`) marks nothing. This
                //    is also why a Wake-less tail is not dropped: an open
                //    yielded card renders it.
                if ownership::admits_ledger_refresh(&card) {
                    return Some(WakeContinuation::ResumeInPlace {
                        wake_id: newest_wake.map(|wake| wake.id.to_string()),
                    });
                }
                // 4. A card past its wait (terminal or restart-stamped) with
                //    unrendered content and no un-handed-over genuine Wake is
                //    the RESIDUAL floor (spec #602, ticket #606): the Backend
                //    wrote a Wake-less part after the run reported idle. The
                //    same-snapshot rule (#604) makes it near-unreachable; as a
                //    floor it renders honestly on ONE neutral continuation card,
                //    never a 「已恢复执行」 receipt, and the content is never
                //    dropped. The chain's own marker bounds it to one per
                //    request — once the floor has fired, later late content
                //    renders IN PLACE on that one neutral card (a second neutral
                //    card would break one-card-per-request; dropping the content
                //    would break "never dropped").
                if !card.acc.residual_card_posted() {
                    return Some(WakeContinuation::Residual {
                        line: ContinuationLine {
                            // Key the neutral receipt just before the missed
                            // work: the chain's own anchor precedes everything
                            // the card renders, so the receipt sorts to the top
                            // of the continuation's live slice (the same
                            // live-order rule the Wake's 承接 line follows).
                            at: anchor.created_ms.saturating_sub(1),
                            wake: None,
                        },
                    });
                }
                return Some(WakeContinuation::RenderResidualInPlace);
            }
        }
        // No chain in this process (a cola restart). The Fresh gate is the
        // Chain Record module's second decision entry (ADR-0069): it shares
        // this store's durable facts — the Chain Record itself and the Wake
        // Watermark — and the Keep / NoDecision vocabulary, and owns the rules
        // the read facts are judged by. The corroboration the gate cannot
        // decide — the in-process inbound claim and the anchor re-read — stays
        // with `render_wake_continuation`'s caller.
        // Only a GENUINE resumption may open a continuation Card (spec #602):
        // a Wake whose source this build cannot classify (an `Other(_)` marker,
        // or `Unknown` on a payload that named none) is not a resumption, so it
        // reads as no Wake here — the Fresh gate then decides NoDecision/Keep
        // and opens nothing. The live-card path gates on the same predicate
        // (#605); this is the Fresh-path half of one rule.
        let wake = newest_wake
            .filter(|wake| wake.source.is_genuine_resumption())
            .and_then(|wake| wake.anchor());
        // A Wake older than the newest user message is STALE: the conversation
        // has moved past it — a later cola life already saw or superseded it —
        // and re-posting it after a restart would replay every turn that
        // followed (the live 102k-char replay). The genuine restart case (the
        // Wake's run is still pending, or it finished while cola was down) has
        // no newer user message and still posts. Only the Fresh path needs
        // this: a chain continuation renders just what the chain missed, so a
        // stale Wake can never replay history through it, and the content-diff
        // fallback (which also fires with a chain) stays untouched.
        let stale = wake.as_ref().is_some_and(|anchor| {
            transcript
                .newest_user()
                .and_then(|message| message.time)
                .is_some_and(|time| time.created > anchor.created_ms)
        });
        let mut reads = crate::bridge::chain::FreshReads {
            announced: cards.chains.announced(session_id),
            // A durable record owns this chain's Wake: the projection (or, for
            // a cursorless record, the reap's fallback) supersedes the Fresh
            // post (spec #561, ticket #566). Only a recordless post survives.
            //
            // A non-live entry is the exception: an Idle read wrote no Chain
            // Record, and a terminal Turn card is no longer a chain this
            // process renders. The record present in either case names a card
            // the Wake must supersede on a Fresh card (ADR-0100), never be
            // dropped because that stale record "owns" it.
            recorded: !not_live && cards.chains.recorded(session_id),
            wake,
            stale,
            renders: false,
        };
        // The Wake's own work, scoped at its anchor, against an empty
        // accumulator: a restart never replays the whole Turn. The probe is a
        // full transcript scan, so it runs only when the plan warrants it — an
        // already-announced or stale Wake owes nothing regardless.
        if reads.needs_render_probe() {
            let mut probe = StreamAccumulator::new("");
            // The probe answers what THIS attachment would render: a Compaction
            // row or a `todowrite` part is not new content for a client that
            // declares the surface absent, so it must not arm a Wake that then
            // renders nothing (ADR-0106).
            probe.set_capabilities(capabilities);
            let delivery = render::compaction_delivery(cards, session_id, transcript);
            reads.renders = reads.wake.as_ref().is_some_and(|anchor| {
                fresh_renders_new_content(&probe, transcript, &positions, anchor, &delivery)
            });
        }
        match crate::bridge::chain::fresh(&reads) {
            crate::bridge::chain::FreshDisposition::Announce(anchor) => {
                Some(WakeContinuation::Fresh { anchor })
            }
            crate::bridge::chain::FreshDisposition::Keep
            | crate::bridge::chain::FreshDisposition::NoDecision => None,
        }
    }

    /// Whether the Session's card already HANDED `wake_id`'s resumed work over
    /// (ADR-0066): the render walk's mark, or the Wake step's own floor. A test
    /// surface only — production reads it where the decision is taken.
    #[cfg(test)]
    pub(crate) async fn has_handed_over_wake(cards: &CardsHandle, session_id: &str, wake_id: &str) -> bool {
        cards
            .card(session_id)
            .await
            .is_some_and(|card| card.acc.has_handed_over_wake(wake_id))
    }

    /// The submitted user message's cola id on `session_id`'s card (ADR-0026),
    /// when the card carries one — the id the unreceived watch's anchor
    /// capture matches on (`capture_turn_anchor`). `None` when the session has
    /// no card, or the card never carried a submitted message (an external
    /// render's, a Wake continuation's): the watch has nothing to look for.
    pub(crate) async fn submitted_message_id(cards: &CardsHandle, session_id: &str) -> Option<String> {
        cards
            .card(session_id)
            .await
            .and_then(|card| card.acc.cola_message_id().map(str::to_string))
    }

    /// Arm a FRESH Wake continuation card: the path with neither a chain in
    /// this process nor a durable record (a cola restart that left nothing
    /// behind), so there is nothing to hand over. The new accumulator renders
    /// only the Wake's own work — scoped at
    /// `anchor` — opens with the 承接 line, carries the session's work context,
    /// answers to `facts.reply_to` and is marked a continuation (it offers no
    /// Continue). `transcript` is the read that decided the continuation: the
    /// card's Turn Diff scope is the user message that read places before the
    /// Wake (#1210), because the Wake's own message can never be `session.diff`'s
    /// `from`. Returns the card to send; the caller attaches its id with
    /// [`Self::take_over_card`]. `None` when the current card is not
    /// supersedable — it is still running, still owes a queued continuation, or
    /// is a `LostContact` card that keeps a live Permission/Question answerable
    /// (ADR-0100, amended by ADR-0120's §4) — because replacing it would drop
    /// work or strand the only answerable controls; the caller sends nothing and
    /// the next poll re-decides. A terminal card that still offers Continue or
    /// 重新发起 does **not** block the arm: its step is over, its old controls are
    /// replaced with this continuation, and a later click is answered with a
    /// typed refusal — Continue's `WrongState` toast, 重新发起's own “no longer
    /// resumable” toast — never the silent ack a `None` ack would send. An
    /// **Idle Session Card** or a clean terminal chain card does not block the
    /// arm either: neither owns a chain any more, and the fresh continuation
    /// replaces the entry in the map while the old message stays untouched in
    /// the chat.
    pub(crate) async fn arm_wake_continuation(
        cards: &CardsHandle,
        session_id: &str,
        anchor: &TurnAnchor,
        transcript: &SessionTranscript,
        facts: ContinuationFacts<'_>,
        capabilities: crate::backend::AgentCapabilities,
    ) -> Option<serde_json::Value> {
        let work_context = StreamAccumulator::capture_work_context(facts.directory).await;
        cards
            .with_map(|live| {
                // The same not-supersedable predicate as the follow CAS and
        // `record_idle_card` (ADR-0100, amended by ADR-0120): a card that is
        // still running, still keeps a live Permission/Question answerable
        // (`LostContact` alone — every other ending retired those controls to
        // prose, #1241), or still owes a queued continuation is the chain's only
        // record of that work. A terminal `Done`/`Error` card can be several of
        // these (a failed continuation create keeps its `pending_split`;
        // `LostContact` ends with a live block, the one ending whose controls
        // must survive). Replacing it here would drop the queue, its reply
        // target and the unrendered content, or strip the only answerable
        // controls. An `Error`/`Interrupted`/`Unreceived` card's Continue or
        // 重新发起 button does NOT defer the Wake: its step is over, the button
        // is replaced by this continuation's card and a later click is answered
        // with a typed refusal (Continue's `WrongState`, 重新发起's own
        // “no longer resumable” toast) — never silence and never a lost
        // completion. A failed Wake send would drop the new entry without
        // restoring this one, so the card is left current and the next poll
        // retries the Wake once the continuation is served or the block
        // answered.
        if let Some(card) = live.get(session_id)
            && (card.is_running()
                || card.owes_continuation()
                || (card.acc.card_state().keeps_live_controls()
                    && !card.acc.live_request_ids().is_empty()))
        {
            tracing::info!(
                session = %session_id,
                "wake continuation deferred: the current card still owes a continuation or keeps live controls"
            );
            return None;
        }
        let mut acc = StreamAccumulator::new(facts.subtitle);
        // Seed BEFORE the initial send: this probe builds the card that is
        // posted right after the insert, and no render pass has run yet to
        // install the declaration.
        acc.set_capabilities(capabilities);
        // The durable seed and the insert below share this one cards-map
        // critical section already: no await separates them (issue #671,
        // ticket #672).
        Self::seed_durable_announcements(cards, session_id, &mut acc);
        acc.adopt_turn_anchor(anchor);
        // The Wake's own message is synthetic and can never be the diff read's
        // `from`; scope the index at the user message it continues (#1210).
        acc.arm_diff_scope(transcript, anchor);
        acc.set_session(session_id);
        acc.set_reply_target(facts.reply_to.map(str::to_string));
        acc.set_variant(facts.variant);
        acc.mark_wake_continuation();
        // The 承接 line announces this Wake's completion and hands its work to
        // this fresh card: mark both, so the merged-path entry never doubles
        // the line when the work renders, and a later tail past the Wake still
        // splits (ADR-0059) instead of resuming this card in place.
        acc.announce_wake(anchor.message_id.as_str(), anchor.created_ms);
        acc.hand_over_wake(anchor.message_id.as_str());
        acc.apply_work_context(work_context);
        // The 承接 line is keyed just before the Wake's own work so the
        // resumed parts — whose server times are at or after the anchor —
        // always insert below it.
        acc.push_lead(Some(anchor.created_ms.saturating_sub(1)), WAKE_RECEIPT);
        let card = {
            // The initial send is a probe: building it must not advance the
            // live card's render boundary.
            let mut probe = acc.clone();
            probe.build_card_with_split().0
        };
        let mut session = state::CardSession::new(acc, None);
        // A top-level card must be able to continue top-level when its run
        // overflows one card (there is no reply target to hand over to).
        session.fallback_chat = Some(facts.chat_id.to_string());
        live.insert(session_id.to_string(), session);
                Some(card)
            })
            .await
    }

    /// Run the Wake continuation's out-of-turn settle loop (ADR-0059) on the
    /// caller's own task: the shared out-of-turn loop under the
    /// continuation's chain identity, then its ending applied through the one
    /// shared, ownership-checked application
    /// ([`ownership::Ticket::apply_ending_if_owned`], #539). Returns the ending
    /// disposition the loop
    /// reached and applied together with the identity of the card it landed on,
    /// or `None` when it stopped owning the card (its
    /// accumulator vanished or a successor took it over) and stamped nothing;
    /// the caller owns the announcement and passes that card id so the notice
    /// is bound to the card the ending landed on (spec #602, review finding 6).
    /// A split continuation needs no notice — its
    /// own card send was the notification — while an in-place resume, which
    /// never sends, notifies at the true end (ADR-0066); the caller holds the
    /// notice rules this module has no config for.
    pub(crate) async fn wake_settle_loop(
        flow: &FlowHandles,
        session_id: &str,
        directory: &str,
        anchor: &TurnAnchor,
        chain: u64,
        timing: SettleTiming,
    ) -> Option<(Disposition, String)> {
        let ticket = ownership::Ticket::Chain {
            chain,
            anchor: anchor.clone(),
        };
        let disposition = settle::run(flow, session_id, directory, timing, &ticket).await?;
        // The terminal card's change index, from the artifact's own source
        // (ADR-0087), before the ownership-checked stamp below — scoped at the
        // card's resolved user message (#1210).
        let diff_anchor = super::card_diff_anchor(&flow.cards, session_id).await;
        let index = super::terminal_change_index(
            flow.backend.as_ref(),
            session_id,
            &disposition,
            diff_anchor.as_ref(),
        )
        .await;
        // The same post-run gap as the follow's: the loop's last probe may be
        // stale by now, so the ending is applied atomically with a fresh
        // ownership check. Ownership lost is a loop that ended nothing — the
        // same `None` `run` returns. The returned id is the card the ending
        // landed on, so the caller's notice is bound to it.
        let card_id = ticket
            .apply_ending_if_owned(&flow.cards, session_id, &disposition, index)
            .await?;
        Some((disposition, card_id))
    }

    /// The request's original Turn start on `session_id`'s card, when it
    /// recorded one — the Completion Notice's long-task clock (ADR-0043). The
    /// quiet true end and the in-place resume's ending both measure the whole
    /// run from here, so the resumed work counts toward the threshold.
    pub(crate) async fn turn_started_at(cards: &CardsHandle, session_id: &str) -> Option<std::time::Instant> {
        cards
            .card(session_id)
            .await
            .and_then(|card| card.acc.turn_started_at())
    }

    /// Drop an armed continuation whose card never sent: the session must not
    /// stay owned by a phantom card, so the next poll retries. Only the exact
    /// armed anchor is dropped — a newer session that took over meanwhile is
    /// never removed.
    pub(crate) async fn drop_armed_card(cards: &CardsHandle, session_id: &str, anchor: &TurnAnchor) {
        cards
            .with_map(|live| {
                if live
                    .get(session_id)
                    .is_some_and(|card| card.acc.turn_anchor() == Some(anchor))
                {
                    live.remove(session_id);
                }
            })
            .await;
    }

    /// Drop an armed projection's phantom session — its card never sent — only
    /// while it is still `chain_id`'s, never-attached session (spec #561,
    /// review #569). One cards-map critical section: a fresh Turn that replaced
    /// the session takes this same lock to insert its own card, so it can
    /// never be removed here. Returns whether the armed session was dropped.
    pub(crate) async fn drop_armed_session(cards: &CardsHandle, session_id: &str, chain_id: u64) -> bool {
        cards
            .with_map(|live| {
                let is_armed = live
                    .get(session_id)
                    .is_some_and(|card| card.chain_id() == chain_id && card.card_message_id.is_none());
                if is_armed {
                    live.remove(session_id);
                }
                is_armed
            })
            .await
    }

    /// Take an armed projection's successor over — verify, attach and re-point
    /// — inside ONE cards-map critical section (spec #561, review #569). A
    /// projection's create is awaited, so a fresh Turn can insert its own
    /// [`state::CardSession`] at any moment; that insert takes this same map
    /// lock, so holding it across the check, the attach and the durable record
    /// write leaves the replacement no gap to interleave in. The chain store's
    /// operations are synchronous (their own std mutex plus a file write) and
    /// never touch the cards map, so cards → chains is the only nesting order;
    /// the session write-lock is deliberately NOT taken here ([`Self::flush_card`]
    /// takes it before the cards lock).
    ///
    /// `chain_id` is the armed session's [`state::CardSession::chain_id`].
    /// `reply_to` is the rung the successor's create actually landed on — a
    /// deliverable reply target, or `None` for the Chat's top level (an
    /// explicit clear; #580/#582). `cursor_stage` is the exact Rendered Cursor
    /// stage the create's body carried: it is confirmed in the SAME critical
    /// section as the re-point (review #569), so the record never names the
    /// successor with the predecessor's frontier. [`ArmedTakeover::Lost`] means
    /// the session was replaced or attached meanwhile: nothing was touched.
    /// Otherwise the successor id is attached, the record re-pointed carrying
    /// the confirmed cursor into the armed accumulator exactly as
    /// [`Self::track_live_card`] does, and the predecessor record handed back
    /// for the caller's deferred collect.
    #[allow(clippy::too_many_arguments)] // the takeover's whole fixture
    pub(crate) async fn take_over_armed_card(
        cards: &CardsHandle,
        session_id: &str,
        chain_id: u64,
        card_message_id: &str,
        reply_to: Option<&str>,
        directory: Option<&str>,
        cursor_stage: state::StagedCursorId,
        rendered: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> ArmedTakeover {
        match Self::attach_and_repoint(
            cards,
            session_id,
            chain_id,
            true,
            card_message_id,
            None,
            reply_to,
            directory,
            cursor_stage,
            rendered,
            delivered,
        )
        .await
        {
            Some(previous) => ArmedTakeover::Took(previous),
            None => ArmedTakeover::Lost,
        }
    }

    /// Attach a projection chain's just-created continuation (spec #561,
    /// review #569): verify the chain is still the armed one, attach the new
    /// card, mark whether it is the chain's LIVE card (the follow streams onto
    /// it), confirm the create's staged Rendered Cursor and re-point the record
    /// — one cards-map critical section, exactly like the armed takeover, so a
    /// fresh Turn that replaced the session is never touched and the record
    /// never names the new card with the previous slice's frontier. The chain
    /// continues (no predecessor collect). `reply_to` is the rung this slice's
    /// create actually landed on (#582) — a later slice may fall to a
    /// different rung than the first, so it rides the same re-point; `None` (a
    /// top-level slice) clears the durable target. Returns `false` when a
    /// fresh Turn owns the session now: the caller collects the late card and
    /// stops the chain.
    #[allow(clippy::too_many_arguments)] // the slice transition's whole fixture
    pub(crate) async fn track_projected_continuation(
        cards: &CardsHandle,
        session_id: &str,
        chain_id: u64,
        card_message_id: &str,
        card_is_live: bool,
        reply_to: Option<&str>,
        directory: Option<&str>,
        cursor_stage: state::StagedCursorId,
        rendered: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> bool {
        Self::attach_and_repoint(
            cards,
            session_id,
            chain_id,
            false,
            card_message_id,
            Some(card_is_live),
            reply_to,
            directory,
            cursor_stage,
            rendered,
            delivered,
        )
        .await
        .is_some()
    }

    /// The landing identity a card's accumulator carries: the cola message, its
    /// server time, the Session directory and the durable reply target — the
    /// tuple a projection's re-point records.
    fn landing_facts(
        card: &state::CardSession,
    ) -> (Option<MessageId>, Option<i64>, Option<String>, Option<String>) {
        (
            card.acc
                .cola_message_id()
                .map(MessageId::new)
                .or_else(|| card.acc.turn_anchor().map(|anchor| anchor.message_id.clone())),
            card.acc.turn_anchor().map(|anchor| anchor.created_ms),
            card.acc.directory().map(str::to_string),
            card.acc.reply_to_message_id().map(str::to_string),
        )
    }

    /// The shared projection transition (spec #561, review #569): under ONE
    /// cards-map lock, check the session is `chain_id`'s (and, for the armed
    /// case, never attached), attach `card_message_id`, mark the live/finalized
    /// state when the caller knows it, take the just-confirmed body's staged
    /// Rendered Cursor and re-point the durable record carrying it. `None`
    /// when the session is not ours; otherwise the predecessor record (handed
    /// back only for the armed case — a continuation's predecessor is the slice
    /// the chain just sent).
    #[allow(clippy::too_many_arguments)] // the projection transition's whole fixture
    async fn attach_and_repoint(
        cards: &CardsHandle,
        session_id: &str,
        chain_id: u64,
        require_unattached: bool,
        card_message_id: &str,
        card_is_live: Option<bool>,
        reply_to: Option<&str>,
        directory: Option<&str>,
        cursor_stage: state::StagedCursorId,
        rendered: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<Option<Box<ChainRecord>>> {
        cards
            .with_map(|live| {
                let Some(card) = live.get_mut(session_id) else {
                    // The session is gone entirely: no record to re-point, but the
                    // create landed, so the endings it rendered still get their shown
                    // bits (ADR-0080) — session-scoped, independent of the record.
                    record_landed_rendered(
                        cards,
                        None,
                        session_id,
                        rendered,
                        delivered,
                        Some(cursor_stage.id),
                    );
                    return None;
                };
                if card.chain_id() != chain_id || (require_unattached && card.card_message_id.is_some()) {
                    // A fresh Turn owns the session now: its record is not ours to
                    // re-point, but this body's create DID land, so its endings' shown
                    // bits are still flipped — the successor card showed them — and the
                    // Turn's own accumulator is told, so it cannot re-render them
                    // (ADR-0080).
                    record_landed_rendered(
                        cards,
                        Some(card),
                        session_id,
                        rendered,
                        delivered,
                        Some(cursor_stage.id),
                    );
                    return None;
                }
                if let Some(card_is_live) = card_is_live {
                    card.card_is_live = card_is_live;
                }
                // The armed successor's landing reply target (#580/#582): the target
                // its create actually reached — the durable reply target, or the
                // recorded card a refused target fell back to — and `None` when every
                // target was refused and the create landed at the Chat's top level.
                // Applied unconditionally so the accumulator and the record write
                // below agree on the rung, and an explicit None CLEARS both: the
                // landing adopts its rung in ONE write, never a second clear (which a
                // crash could lose, leaving a refused target persisted).
                card.acc.set_reply_target(reply_to.map(str::to_string));
                let (message_id, created_ms, context_directory, reply_to) = Self::landing_facts(card);
                card.card_message_id = Some(card_message_id.to_string());
                // The create landed: take its exact staged Rendered Cursor NOW, inside
                // this critical section (review #569). A confirmation after this lock —
                // however soon after — would leave the record naming the successor card
                // while it still carried the predecessor's frontier; a fresh Turn
                // snapshotting the record in that window seeds the already-delivered
                // tail onto its own card while the collected successor keeps its body:
                // the same text twice.
                let confirmed = card.acc.take_staged_cursor(card_message_id, cursor_stage);
                // The orphan gap this projection rendered is consumed with the
                // re-point; one it could NOT place stays owed and rides onto the new
                // record (spec #561, review #569), so a later read can still deliver
                // it.
                // The gap this projection's create carried (spec #561, review #569):
                // the re-point already carried it onto the new record, and its coverage
                // now consumes the fact (a body that reached the gap's end) or advances
                // it past what the successor card shows — so neither the continuation
                // nor a restart repeats delivered gap content. No coverage at all
                // leaves the durable fact untouched.
                // A card with no Turn message to scope a settle decision with cannot
                // be reaped: attached, but no record — `track_live_card`'s own rule. The
                // create still DELIVERED, though, so its endings are flipped and the
                // session's gate told (ADR-0080).
                let Some(message_id) = message_id else {
                    record_landed_rendered(
                        cards,
                        Some(card),
                        session_id,
                        rendered,
                        delivered,
                        Some(cursor_stage.id),
                    );
                    return Some(None);
                };
                let directory = directory
                    .map(str::to_string)
                    .filter(|directory| !directory.is_empty())
                    .or(context_directory);
                let previous = match &confirmed {
                    // The confirmed body's cursor rides the re-point in ONE chains
                    // write, so the record is never observable as (successor card,
                    // predecessor cursor) — not even between two chains operations —
                    // and the landing's reply target rides the same write (#582). The
                    // body's completion entries ride it too (ADR-0080), so the
                    // successor's arrival cannot make an entry re-render on a later
                    // card.
                    // A SUPERSEDED stage carries the base's own cursor (a no-op write),
                    // so its delivered endings still ride this one landing write.
                    Some(confirmed) => cards.chains.track_carrying_cursor_landing(
                        session_id,
                        card_message_id,
                        message_id,
                        created_ms,
                        directory.as_deref(),
                        reply_to.as_deref(),
                        &confirmed.cursor,
                        confirmed
                            .gap
                            .as_ref()
                            .map(|coverage| (&coverage.frontier, coverage.complete)),
                        &confirmed.rendered_endings,
                        &confirmed.rendered_compactions,
                    ),
                    // No staged cursor matched the create's stage (the cap evicted it,
                    // or a raced write consumed it): the body still DELIVERED, so its
                    // keys are written in the SAME one write as the re-point — with the
                    // base cursor as a no-op advance — so a crash cannot leave the mark
                    // apart from the cursor, and the successor's arrival never lets the
                    // entry re-render on a later card (issue #671, ticket #672).
                    _ => {
                        // No staged cursor matched the create's stage (the cap evicted
                        // it, or a raced write consumed it): the body still DELIVERED,
                        // so its endings ride the SAME one write as the re-point — a
                        // crash can never leave the bits apart from the cursor, and the
                        // successor's arrival never lets the entry re-render on a later
                        // card (ADR-0080).
                        let previous = cards.chains.track_landing(
                            session_id,
                            card_message_id,
                            message_id,
                            created_ms,
                            directory.as_deref(),
                            reply_to.as_deref(),
                            rendered,
                            delivered,
                        );
                        // The successor's own accumulator seeded before this landing:
                        // take the delivered keys into its gate too, or its next read
                        // re-plans the entry.
                        for (run, class) in rendered {
                            card.acc.announce_ending(run, *class);
                        }
                        previous
                    }
                };
                // The projection's take-over CONSUMES the write-ahead intent (spec
                // #561, review #569): the create the mark covered has landed — this
                // re-point is its confirmation — so no later life may treat it as
                // ambiguous. `track_carrying_cursor` builds a fresh record without the
                // mark (a no-op clear); the plain re-point branch must clear it, and
                // the clear is skipped when there is nothing to clear.
                cards.chains.clear_projection_intent(session_id, card_message_id);
                // A re-point within the chain carries the Rendered Cursor (spec #561):
                // seed the accumulator's empty base with the carried fact, so the
                // successor's first body does not clear the chain's frontier.
                if let Some(cursor) = previous.as_ref().and_then(|record| record.cursor.clone()) {
                    let card = live
                        .get_mut(session_id)
                        .expect("the cards map still holds the session");
                    card.acc.seed_cursor_if_empty(cursor);
                }
                match previous {
                    Some(previous) if previous.card_message_id != card_message_id => {
                        Some(Some(Box::new(previous)))
                    }
                    _ => Some(None),
                }
            })
            .await
    }

    /// Build a projection successor chain's next slice (spec #561, review
    /// #569): the remaining content from `render_from`, bounded by the SAME
    /// splitter the flush uses, with its Rendered Cursor staged for the
    /// create's confirmation. `None` when the session no longer carries the
    /// projection's chain (a fresh Turn owns it) — the caller stops.
    pub(crate) async fn next_projected_slice(
        cards: &CardsHandle,
        session_id: &str,
        chain_id: u64,
    ) -> Option<ProjectedSlice> {
        let mut card = cards.card(session_id).await?;
        if card.chain_id() != chain_id {
            return None;
        }
        let built = card.acc.build_card_with_info();
        let cursor_stage = state::StagedCursorId {
            id: card.acc.stage_cursor(
                None,
                built.cursor.clone(),
                built.gap.clone(),
                built.rendered_endings.clone(),
                built.rendered_compactions.clone(),
            ),
            awaiting_seq: None,
        };
        Some(ProjectedSlice {
            card: built.card,
            cursor_stage,
            rendered_endings: built.rendered_endings,
            rendered_compactions: built.rendered_compactions,
            watermark_stage: card.acc.pending_watermark_id(),
            full: built.full,
        })
    }

    /// Rebuild a projection's FIRST slice with the flush's fenced fallback
    /// (spec #561, review #569): a definite card-content rejection means the
    /// same payload can never land, so the same body is re-rendered with every
    /// model-markdown element fenced — exactly the flush's `RetryFenced` path —
    /// rewinding the arm's render boundary and staging the new body's cursor.
    /// `None` when the fenced retry was already refused (`Suspended`: the
    /// content can never land) or the chain is gone.
    pub(crate) async fn fenced_projected_slice(
        cards: &CardsHandle,
        session_id: &str,
        chain_id: u64,
    ) -> Option<ProjectedSlice> {
        let mut card = cards.card(session_id).await?;
        if card.chain_id() != chain_id {
            return None;
        }
        if !card.acc.advance_card_fallback() {
            return None;
        }
        // The arm built the first slice already: the fenced retry re-renders
        // the SAME body, so its render boundary rewinds.
        card.acc.rewind_render_boundary(0);
        let built = card.acc.build_card_with_info();
        let cursor_stage = state::StagedCursorId {
            id: card.acc.stage_cursor(
                None,
                built.cursor.clone(),
                built.gap.clone(),
                built.rendered_endings.clone(),
                built.rendered_compactions.clone(),
            ),
            awaiting_seq: None,
        };
        Some(ProjectedSlice {
            card: built.card,
            cursor_stage,
            rendered_endings: built.rendered_endings,
            rendered_compactions: built.rendered_compactions,
            watermark_stage: card.acc.pending_watermark_id(),
            full: built.full,
        })
    }
}

/// Release a session's busy guard. A free function so the phases' error paths
/// can release before any [`Turn`] state is settled; idempotent.
pub(super) async fn release_inflight(handles: &TurnHandles, session_id: &str) {
    // Lease-aware (ADR-0109): an out-of-turn renderer still in its window keeps
    // the guard; the release transfers it instead of removing it.
    handles.waits.release_guard(session_id).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::runs::{RunKey, TaskEnding as DurableEnding, TaskEndingClass, TaskRunIdentity};
    use crate::bridge::chain::EndingKey;
    use crate::bridge::test_support::{MockBackend, build_app, realistic_parts, test_config, test_work_dir};

    /// One delivered create's staged ending (ADR-0080), and the durable record
    /// its confirmation needs to have a bit to flip.
    fn landed(call_id: &str) -> EndingKey {
        (
            RunKey {
                key: call_id.to_string(),
                call_id: Some(call_id.to_string()),
                shell_id: None,
                child_id: None,
                job_id: None,
                wake_id: None,
            },
            TaskEndingClass::Evidence,
        )
    }

    fn record_landed(cards: &CardsHandle, call_id: &str) {
        cards.chains.record_ending(
            "ses_test",
            &landed(call_id).0,
            DurableEnding::owed(TaskEndingClass::Evidence, TaskRunIdentity::default()),
        );
    }

    /// An armed projection's takeover is ONE cards-map critical section (spec
    /// #561, review #569): the verify, the successor attach and the record
    /// re-point share one lock acquisition, so a fresh Turn's card insert —
    /// which takes the same lock — can only land entirely before (Lost,
    /// untouched) or entirely after, never between the check and the attach.
    ///
    /// The race is made deterministic with the map lock itself: while the test
    /// holds it, the takeover and the replacement queue on it in spawn order.
    /// A separate check-then-act implementation releases the lock between its
    /// check and its attach; the queued replacement then slips in first and
    /// the attach lands on the replacement's session — the assertion below
    /// pins that it never does. (The single-threaded test runtime makes the
    /// signal→lock sequence of each task uninterrupted, so the queue order is
    /// the spawn order; the queue itself is FIFO.)
    #[tokio::test]
    async fn the_armed_takeover_is_one_critical_section() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", None).await;
        Turn::set_turn_anchor(
            &cards,
            "ses_test",
            &crate::bridge::test_support::turn_anchor(1_000),
        )
        .await;
        let chain_id = cards
            .card("ses_test")
            .await
            .expect("the armed session")
            .chain_id();

        // Hold the map lock so both tasks queue on it, in spawn order.
        let held = cards.card("ses_test").await.expect("the armed session");
        let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let takeover = {
            let cards = cards.clone();
            let ready = ready_tx.clone();
            tokio::spawn(async move {
                ready.send(()).expect("the test is receiving");
                Turn::take_over_armed_card(
                    &cards,
                    "ses_test",
                    chain_id,
                    "om_late",
                    None,
                    Some("/work"),
                    // Nothing was staged: the id no stage matches.
                    state::StagedCursorId {
                        id: 0,
                        awaiting_seq: None,
                    },
                    &[],
                    &[],
                )
                .await
            })
        };
        let replacement = {
            let cards = cards.clone();
            let ready = ready_tx;
            tokio::spawn(async move {
                ready.send(()).expect("the test is receiving");
                let card = state::CardSession::new(state::StreamAccumulator::new("turn"), None);
                let chain_id = card.chain_id();
                cards.insert("ses_test".to_string(), card).await;
                chain_id
            })
        };
        // Both tasks signalled and parked on the map lock: the takeover first,
        // the fresh Turn's insert second.
        ready_rx.recv().await.expect("the takeover queued");
        ready_rx.recv().await.expect("the replacement queued");
        drop(held);

        assert!(
            matches!(takeover.await.unwrap(), ArmedTakeover::Took(_)),
            "the first-queued takeover wins its own critical section"
        );
        let replacement_chain_id = replacement.await.unwrap();
        assert_ne!(
            replacement_chain_id, chain_id,
            "the replacement really is a different chain"
        );
        let fresh = cards.card("ses_test").await.expect("the replacement session");
        assert_eq!(
            fresh.chain_id(),
            replacement_chain_id,
            "the replacement session is the one that remains"
        );
        assert!(
            fresh.card_message_id.is_none(),
            "the takeover never attached its card to a session it does not own"
        );
        // The record assertion reads the chain store, not the map: release the
        // guard first (the base test's explicit `drop(live)` scope).
        drop(fresh);
        assert_eq!(
            cards
                .chains
                .get("ses_test")
                .expect("the takeover tracked its successor")
                .card_message_id,
            "om_late",
            "the record carries the takeover the projection committed before the replacement"
        );
    }

    /// A session that is no longer the armed one is never taken over (spec
    /// #561, review #569): the replacement landing immediately before the
    /// takeover leaves the fresh Turn's session unattached, unseeded and the
    /// record where the Turn put it. The queued-race test above covers the
    /// same verify with lock contention.
    #[tokio::test]
    async fn a_replaced_armed_session_is_never_taken_over() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", None).await;
        record_landed(&cards, "call_1");
        Turn::set_turn_anchor(
            &cards,
            "ses_test",
            &crate::bridge::test_support::turn_anchor(1_000),
        )
        .await;
        let chain_id = cards
            .card("ses_test")
            .await
            .expect("the armed session")
            .chain_id();
        // The chain the previous life left: the fresh Turn owns it now.
        cards.chains.track(
            "ses_test",
            "om_turn",
            MessageId::new("msg_cola_new"),
            Some(2_000),
            Some("/work"),
            None,
        );

        // A fresh Turn replaced the armed session — its own insert, exactly as
        // `Turn::start` performs it.
        cards
            .insert(
                "ses_test".to_string(),
                state::CardSession::new(state::StreamAccumulator::new("turn"), None),
            )
            .await;

        assert!(
            matches!(
                Turn::take_over_armed_card(
                    &cards,
                    "ses_test",
                    chain_id,
                    "om_late",
                    None,
                    Some("/work"),
                    state::StagedCursorId {
                        id: 0,
                        awaiting_seq: None,
                    },
                    // The landed create's rendered endings (ADR-0080): a lost
                    // takeover must still flip them, because the create is what
                    // put the body on a card.
                    &[landed("call_1")],
                    &[],
                )
                .await,
                ArmedTakeover::Lost
            ),
            "a replaced armed session is lost, never taken over"
        );
        assert!(
            cards
                .chains
                .ending_shown("ses_test", &landed("call_1").0, TaskEndingClass::Evidence),
            "a lost takeover still flips its landed create's endings"
        );
        let fresh = cards.card("ses_test").await.expect("the replacement session");
        assert!(
            fresh.card_message_id.is_none(),
            "a replaced session is never attached"
        );
        assert_eq!(
            *fresh.acc.cursor(),
            RenderedCursor::default(),
            "no carried cursor is seeded into a replaced session"
        );
        // The replacement seeded its accumulator BEFORE the create landed, so
        // its ending set is empty — the landed endings must reach its announce
        // gate too, or its next read re-renders the very entry the successor
        // card just showed (ADR-0080).
        assert!(
            fresh
                .acc
                .ending_announced(&landed("call_1").0, TaskEndingClass::Evidence),
            "a replaced chain's gate takes the landed create's keys"
        );
        // The record assertion reads the chain store, not the map: release the
        // guard first (the base test's explicit `drop(live)` scope).
        drop(fresh);
        assert_eq!(
            cards
                .chains
                .get("ses_test")
                .expect("the Turn's record survives")
                .card_message_id,
            "om_turn",
            "a replaced session's record is never re-pointed"
        );
    }

    /// ADR-0080 (CI gate): a takeover whose create LANDED but whose staged
    /// cursor can no longer be taken — the cap evicted it, or a raced write
    /// consumed it — still flips the body's endings' shown bits and tells the
    /// session's gate. The stage's endings are not the fact's only copy, but this
    /// path must record what the create delivered (the flush's own
    /// accepted-write record does not cover a projection create).
    #[tokio::test]
    async fn a_takeover_without_its_stage_still_marks_its_endings() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", None).await;
        record_landed(&cards, "call_1");
        Turn::set_turn_anchor(
            &cards,
            "ses_test",
            &crate::bridge::test_support::turn_anchor(1_000),
        )
        .await;
        let chain_id = cards
            .card("ses_test")
            .await
            .expect("the armed session")
            .chain_id();

        // The create landed, but no stage matches (id 0 names none): the
        // takeover must still record the delivered keys.
        assert!(
            matches!(
                Turn::take_over_armed_card(
                    &cards,
                    "ses_test",
                    chain_id,
                    "om_late",
                    None,
                    Some("/work"),
                    state::StagedCursorId {
                        id: 0,
                        awaiting_seq: None,
                    },
                    &[landed("call_1")],
                    &[],
                )
                .await,
                ArmedTakeover::Took(_)
            ),
            "the armed session takes over without its stage"
        );
        assert!(
            cards
                .chains
                .ending_shown("ses_test", &landed("call_1").0, TaskEndingClass::Evidence),
            "a takeover without its stage still flips its endings"
        );
        let card = cards.card("ses_test").await.expect("the taken-over session");
        assert!(
            card.acc
                .ending_announced(&landed("call_1").0, TaskEndingClass::Evidence),
            "its gate takes the delivered endings"
        );
    }
}
