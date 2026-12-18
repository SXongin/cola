//! The Chain Record (ADR-0069): one module owns the durable per-Session facts
//! about a Card Chain, in one sidecar (`chain_records.json`).
//!
//! The sections share the file with independent lifetimes:
//!
//! - **records** — the live card record (ADR-0063): which card a Session is
//!   currently streaming into and the Turn it answers, plus the Session's
//!   directory and the per-process-life reconciliation marks. One entry owns
//!   its lifecycle: [`ChainRecords::track`] creates the record when a card
//!   becomes the Session's live card and re-points it when the chain
//!   continues, [`ChainRecords::release`] removes it once that card reaches a
//!   terminal or is collected, and [`release_spent`] carries the rule that
//!   decides the terminal case — release only once the ending write is
//!   confirmed (ADR-0063 amendment, ADR-0067).
//! - **announcements** — the Wake Watermark (ADR-0061): the newest Wake whose
//!   completion a card announced, advanced only after the carrying card write
//!   lands. Monotonic per Session and never removed, so a restart cannot
//!   re-announce a Wake a previous life already showed.
//! - **endings** — the per-run **Task Ending**s (ADR-0080): one
//!   [`TaskRunRecord`] per [`RunKey`], each carrying at most one ending per
//!   class and its entry's own state. Recorded where the ending is derived
//!   (never when a card write lands as the fact) — except a **Wake**
//!   completion's ending, recorded where its completion entry is committed to a
//!   card's render (as `owed`; the confirmation flips it to `shown`) — so a
//!   restart re-derives nothing. Like the watermark it is session-scoped —
//!   `release` drops only the chain's record — because the fact is about the
//!   run, not about the card that will show it.
//!   Bounded: the OLDEST record with no owed ending goes first, and past the
//!   owed cap the oldest owed entry is surrendered with a `WARN` (its fact
//!   kept). The pre-ADR-0080 `rendered` section an older build wrote is
//!   translated into it once, at load — a `serde`-only field on
//!   [`ChainRecordFile`], never kept nor written again.
//! - **delivered** — the Session's **delivered position** (ADR-0082's
//!   2026-10-15 amendment): the message of the newest content a confirmed card
//!   write surfaced for the Session, handed over by [`ChainRecords::release`]
//!   as it drops the record's own confirmed cursor (and by nothing else).
//!   Session-scoped for the same reason the watermark is: a fact that must not
//!   replay across Turns — a **Compaction** row — needs a bound that outlives
//!   the chain whose card showed it. Read only by the compaction walk's bound
//!   ([`crate::bridge::turn::render::rendered_bound`]); the chain cursor stays
//!   chain-level (ADR-0071).
//! - **delivered_compactions** — the Compaction **revisions** a confirmed card
//!   write delivered, one entry per part position (ADR-0122, issue #1049).
//!   Session-scoped like `delivered`: a positional bound cannot tell a
//!   `running` row's terminal update from a replay after a split or a restart,
//!   because the confirmed `running` write advances the bound too. Bounded to
//!   [`MAX_DELIVERED_COMPACTIONS`] positions, oldest-confirmed first out; an
//!   evicted position falls back to the positional bound. The section is the
//!   reason the file's format version is [`CHAIN_RECORD_FORMAT_VERSION`] rather
//!   than the shared one (ADR-0091's 2026-12-03 amendment).
//!
//! The load fails open (a missing or corrupt file reads as empty) and the
//! write is best-effort and atomic (the shared [`sidecar`] mechanics). The
//! one deviation from the sidecar convention: the file is **kept even when
//! every section is empty**, because its presence is the one-time migration
//! marker from the pre-ADR-0069 sidecars (`live_cards.json`,
//! `wake_watermarks.json`). When it is absent, [`ChainRecords::load`] folds
//! those legacy files into the two sections once and they are never written
//! again; removing an emptied file would fall back to them and resurrect
//! state that was deliberately removed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::backend::runs::{
    RunEndingStore, RunKey, TaskEnding, TaskEndingClass, TaskEndingEvidence, TaskEndingState,
    TaskRunIdentity, TaskRunRecord,
};
use crate::backend::{MessageId, TurnAnchor};
use crate::bridge::handles::CardsHandle;
use crate::bridge::sidecar;
use crate::bridge::turn::next_cursor_stage;
use crate::state::ClientScoped;

use super::delivered::{DeliveredCompaction, push_delivered_compactions};
use super::owed::OwedRendered;
use super::reply::{ReplyToUpdate, known_or_carry, resolved_reply_to};

/// The orphan gap a restart must still deliver (spec #561, review #569): the
/// message-first takeover's undelivered tail, recorded durably because the
/// chain's Rendered Cursor has already advanced past the delivered content that
/// follows it — one frontier cannot express "gap undelivered, later content
/// delivered".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingGap {
    /// The gap's own cursor: where the undelivered tail starts, inside the
    /// orphaned Turn's window — and, once a body covering part of the gap is
    /// confirmed, where the DELIVERED part ends, so a restart resumes after it.
    pub(crate) cursor: RenderedCursor,
    /// The orphaned Turn's anchor: the window the gap lives in.
    pub(crate) anchor: TurnAnchor,
    /// The user message that ENDS the gap's window — the Turn the chain moved
    /// to when the gap was recorded. Content from there on belongs to a later
    /// card the durable cursor already covers, while [`TurnAnchor`] membership
    /// has no upper end; the walk stops before this message. `None` when the
    /// successor's Turn message could not be named: a read-derived bound (the
    /// next user message after the gap's anchor) stands in.
    #[serde(default)]
    pub(crate) bound: Option<MessageId>,
}

/// The transcript kind of the part a [`CursorFrontier`] names: the two kinds
/// carrying renderable model content and a settled tool panel (spec #561,
/// review #569).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CursorPartKind {
    Text,
    Reasoning,
    /// A settled tool panel (spec #561, review #569): the frontier names its
    /// position so a restart never re-renders a panel the old card already
    /// showed. `CursorFrontier::delivered_chars` then belongs to the newest
    /// text/reasoning part at or before it — a tool has no extent of its own.
    Tool,
    /// A delivered **Compaction** (ADR-0082, ticket #722): the frontier names
    /// its position so a restart never re-renders a row the old card already
    /// showed. A compaction has no extent of its own either — it is a position,
    /// not a text: without this kind the frontier would park before a
    /// compaction-only tail and every restart projection would replay it. An
    /// older sidecar has no such frontier and reads as cursorless for it.
    Compaction,
}

/// The digest a Rendered Cursor frontier stores for a part's delivered prefix
/// (spec #561, review #569): a small, derived fingerprint of the prefix
/// CONTENT — never the content itself, and never the payload journal #505
/// rejected. It lets resolution tell a grown part (same prefix) from a
/// replacement in the same slot when both parts carry no server start time
/// (V2 decodes text parts without `time.start`), where identity alone cannot.
pub(crate) fn cursor_prefix_digest(prefix: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(prefix.as_bytes());
    u64::from_be_bytes(hash[..8].try_into().expect("sha256 is 32 bytes"))
}

/// The transcript position of the newest delivered content a Card Chain has
/// confirmed delivered (spec #561): the message identity, the part's position
/// and — for a text/reasoning frontier — the delivered character extent of
/// that part. A settled tool or a Compaction may be the frontier too (review
/// #569, ADR-0082) by position alone; for a tool the extent then belongs to
/// the newest text/reasoning part at or before it, so that part still renders
/// its growth, while a compaction has no extent at all. Position and identity
/// only, plus the prefix's derived digest — never content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorFrontier {
    /// The assistant message that carried the part.
    pub(crate) message_id: MessageId,
    /// The part's index in its message's typed `parts` vec, so a later read
    /// resolves the same part.
    pub(crate) part_index: usize,
    pub(crate) kind: CursorPartKind,
    /// The part's server start time, when it reported one.
    #[serde(default)]
    pub(crate) started_at: Option<i64>,
    /// Unicode characters of the part's text confirmed delivered.
    pub(crate) delivered_chars: usize,
    /// The delivered prefix's [`cursor_prefix_digest`] (spec #561, review
    /// #569): derived metadata, never content. `None` on a cursor written by
    /// an older release — or by a body whose entries carried no digest —
    /// resolution then falls back (no projection) rather than guess, the same
    /// one-release seam a cursorless record uses.
    #[serde(default)]
    pub(crate) prefix_digest: Option<u64>,
}

/// The **Rendered Cursor** (spec #561): how far a Card Chain's card has
/// confirmed rendered. The frontier is the newest delivered text/reasoning
/// position — or a settled tool's, or a Compaction's (ADR-0082); `live_calls`
/// is the set of tool call ids whose newest delivered state was `running`.
/// Stored on the [Chain Record](ChainRecord) and advanced only by a confirmed
/// card write; `None` on the record means cursorless — an older release, or a
/// chain whose first write has not been confirmed — which reads as the
/// existing fallback behavior.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RenderedCursor {
    #[serde(default)]
    pub(crate) frontier: Option<CursorFrontier>,
    #[serde(default)]
    pub(crate) live_calls: std::collections::BTreeSet<String>,
}

/// One Session's durable live-card facts. `card_message_id` is the Feishu
/// message the reap PATCHes; `message_id` is the Turn's own message (the
/// `msg_cola_` user message a cola Turn submitted, or the external message an
/// adopted run answers) and `created_ms` its server time, once a read carried
/// it — the two together are the [Turn anchor](TurnAnchor) the settle decision
/// is scoped with. `created_ms` stays `None` while the submitted message has
/// never been observed: the reap then probes the transcript with `message_id`,
/// and a read that still carries no such user message ends the card Unreceived
/// (ADR-0062), never ✅.
///
/// `directory` is the Session's working directory at track time: on a
/// generation whose reads route per directory (V1), the reap must ask the
/// instance the card belongs to, never the process's cwd — and an unmapped
/// Session has no mapping to fall back to (finding #438).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChainRecord {
    pub(crate) card_message_id: String,
    /// In-memory only: this chain's **Chain Generation** (spec #571, ticket
    /// #572) — a monotonic version of the tracked card identity, bumped
    /// whenever a track, a re-point or a takeover rewrites the record onto a
    /// DIFFERENT card. A decision captures it together with the snapshot it
    /// decided from, so a card write can submit with the state version it
    /// read. Never persisted: a fresh process life (and so a record loaded
    /// from disk) starts at zero, and the generation dies with the record it
    /// belongs to.
    #[serde(skip)]
    pub(crate) generation: u64,
    pub(crate) message_id: MessageId,
    #[serde(default)]
    pub(crate) created_ms: Option<i64>,
    #[serde(default)]
    pub(crate) directory: Option<String>,
    /// The Feishu message this chain's cards reply under (issue #580): the
    /// user message the Turn answered, as the accumulator's
    /// `reply_to_message_id` carried when the card was tracked. The
    /// projection's successor replies here first, then falls to
    /// `card_message_id`, then the Chat — an OpenCode message id (`msg_*`)
    /// is never a deliverable Feishu target. `None` on a record written by
    /// an older release, or one whose chain never knew a target: the
    /// projection falls back to the recorded card.
    #[serde(default)]
    pub(crate) reply_to: Option<String>,
    /// In-memory only: the reap already PATCHed this card into its waiting
    /// ending. A record that is rewritten (a new card becomes live) starts
    /// unmarked; the flag only suppresses PATCHing the same waiting card on
    /// every Session Sync tick, and never survives a restart.
    #[serde(skip)]
    pub(crate) waiting_reaped: bool,
    /// In-memory only: this chain's projection already attempted its successor
    /// create in this process life (spec #561, review #569). Feishu has no
    /// idempotency key (ADR-0067), so a create whose outcome is not a definite
    /// non-landing is never retried — it may have landed, and a retry would
    /// post a duplicate successor. The record stays for the reap's in-place
    /// state repair instead. A record rewritten for a new card starts
    /// unmarked, and the mark never survives a restart.
    #[serde(skip)]
    pub(crate) projection_attempted: bool,
    /// Durable (spec #561, review #569): a successor create is in flight for
    /// this chain. Persisted BEFORE the create — the projection's write-ahead
    /// intent — so a process that dies between the create and the takeover's
    /// re-point leaves the single-shot fact behind: the next life treats the
    /// create as ambiguous and never re-posts a duplicate, and the old card
    /// takes the state-repair path. Consumed when the projection succeeds (the
    /// takeover rewrites the record, and a fresh record starts unmarked) or
    /// cleared when a DEFINITE non-delivery proves no message was created, so a
    /// retry stays safe. Scoped to the record's generation by its own lifetime.
    #[serde(default)]
    pub(crate) projection_intent: bool,
    /// Durable (spec #561, review #569): the orphan gap this chain still owes —
    /// the message-first takeover's undelivered tail, whose start the Rendered
    /// Cursor can no longer express once the delivered content after it
    /// advanced the frontier. Rendered once by the projection that finds it (or
    /// by the fresh Turn that carries it), then consumed: a projection's
    /// re-point rewrites the record (while an unrendered gap is carried onto
    /// the new one), and a rendered gap's first confirmed write clears it.
    #[serde(default)]
    pub(crate) pending_gap: Option<PendingGap>,
    /// The Rendered Cursor (spec #561): how far this chain's card has
    /// confirmed rendered. `None` — cursorless — is an older release's record
    /// or a chain whose first confirmed write has not landed; both read as the
    /// existing fallback behavior.
    #[serde(default)]
    pub(crate) cursor: Option<RenderedCursor>,
    /// In-memory only: the stage stamp that wrote [`Self::cursor`] (issue
    /// #1186), in the process-global space [`next_cursor_stage`]
    /// mints. It is the durable half of the accumulator's own supersession
    /// guard: the accepted live PATCH advances the record directly, before its
    /// confirmation runs, so a stage the record has already overtaken must
    /// never move it back — whatever order the two writers happen to finish in.
    /// Never persisted: a stamp names an accumulator stage, and a fresh process
    /// life has neither.
    #[serde(skip)]
    pub(crate) cursor_stage: Option<u64>,
}

impl ChainRecord {
    pub(crate) fn new(
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
    ) -> Self {
        Self {
            card_message_id: card_message_id.into(),
            generation: 0,
            message_id,
            created_ms,
            directory: None,
            reply_to: None,
            waiting_reaped: false,
            projection_attempted: false,
            projection_intent: false,
            pending_gap: None,
            cursor: None,
            cursor_stage: None,
        }
    }

    /// Carry the Session's directory so the reap's reads route to the right
    /// instance. An empty directory is unknown, exactly like `None`.
    pub(crate) fn with_directory(mut self, directory: Option<String>) -> Self {
        self.directory = directory.filter(|directory| !directory.is_empty());
        self
    }

    /// The Turn anchor this record scopes a settle decision with, when the
    /// message's server time was captured. `None` means the submitted message
    /// was never observed in a transcript — the anchorless Unreceived scope.
    /// The message id travels with its time as one fact, like every anchor.
    pub(crate) fn anchor(&self) -> Option<TurnAnchor> {
        Some(TurnAnchor {
            message_id: self.message_id.clone(),
            created_ms: self.created_ms?,
        })
    }
}

/// The in-memory **Chain Generation** a record write leaves behind (spec #571,
/// ticket #572): a record replacing one that named the same card carries its
/// generation (a re-track is not an identity change), a record re-pointed onto
/// a different card bumps it by one, and a genuinely new chain starts at zero.
fn chain_generation(previous: Option<&ChainRecord>, card_message_id: &str) -> u64 {
    match previous {
        Some(previous) if previous.card_message_id == card_message_id => previous.generation,
        Some(previous) => previous.generation.saturating_add(1),
        None => 0,
    }
}

/// One session's newest announced Wake: its identity and server time travel
/// together, the same one-fact anchor rule as [`TurnAnchor`].
///
/// [`TurnAnchor`]: crate::backend::TurnAnchor
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WakeMark {
    pub(crate) wake_id: String,
    pub(crate) created_ms: i64,
}

/// One entry's ending as a built body stages it (ADR-0080): the run whose entry
/// it renders and that ending's class. The unit the Rendered Cursor's stage
/// carries, the owed mirror remembers and a confirmed write flips to SHOWN — so
/// exactly-once is the ending's own fact, never a bare "this was rendered"
/// claim.
pub(crate) type EndingKey = (RunKey, TaskEndingClass);

/// The durable **Task Ending** facts one render's exactly-once gates read
/// (ADR-0080) — the session's run records, plus the endings a recoverably-failed
/// body's delivered-but-unrecorded payload still owes (folded in as SHOWN: the
/// card really showed them, the drain just has not written the bit yet). One
/// snapshot per gate, so a plan and its re-check ask the same questions of one
/// instant.
#[derive(Clone, Debug, Default)]
pub(crate) struct EndingFacts {
    records: Vec<TaskRunRecord>,
    /// `(run, class)` pairs a delivered payload carries that the records below
    /// do not yet mark shown.
    owed: Vec<EndingKey>,
}

impl EndingFacts {
    /// A snapshot over bare run records — the gates' own entry and the unit
    /// tests'. The owed half starts empty (nothing delivered-but-unrecorded).
    pub(crate) fn new(records: Vec<TaskRunRecord>) -> Self {
        Self {
            records,
            owed: Vec::new(),
        }
    }

    /// Whether the run — resolved by the alias order — carries an ending of
    /// `class` in ANY state. The Wake's evidence gate (issue #659): an evidence
    /// ending claims the run ended, so a late Wake's completion entry is the
    /// same fact twice. A Cleanup claims nothing of the sort (#590), which is
    /// why this asks a class and not "has any ending".
    pub(crate) fn recorded(&self, run: &RunKey, class: TaskEndingClass) -> bool {
        self.ending(run, class).is_some()
    }

    /// Whether ANY ending of the run was SHOWN (ADR-0080) — the retirement's
    /// rule is one entry per run, whatever class wrote it. The **legacy** class
    /// the load-time translation mints is `shown` by construction, so a
    /// pre-#659 mark still covers a re-derived retirement and this is the only
    /// reader it has.
    pub(crate) fn shown_any(&self, run: &RunKey) -> bool {
        let shown = resolve_run(&self.records, run).is_some_and(|index| {
            self.records[index]
                .endings
                .iter()
                .any(|ending| ending.state == TaskEndingState::Shown)
        });
        shown
            || self
                .owed
                .iter()
                .any(|(owed_run, _)| run.ids().any(|id| owed_run.names(id)))
    }

    /// Whether the run's ending of `class` was SHOWN (ADR-0080) — by a
    /// confirmed card write, or by a delivered-but-unrecorded payload the
    /// records below do not yet mark. The **Wake**'s own exactly-once gate: a
    /// Wake whose ending a card already showed is not planned again, even when
    /// a crash between the confirmed write and the later Wake-Watermark write
    /// left the Watermark stale. Resolved by the alias order, so a caller
    /// holding any spelling of the run asks the same question.
    pub(crate) fn shown(&self, run: &RunKey, class: TaskEndingClass) -> bool {
        let recorded = resolve_run(&self.records, run).is_some_and(|index| {
            self.records[index]
                .endings
                .iter()
                .any(|ending| ending.class == class && ending.state == TaskEndingState::Shown)
        });
        recorded
            || self
                .owed
                .iter()
                .any(|(owed_run, owed_class)| *owed_class == class && run.ids().any(|id| owed_run.names(id)))
    }

    /// The run's ending of `class`, resolved by the alias order — the entry's
    /// identity, label and duration fall back to it when the read no longer
    /// carries the launch (compaction, a V2 page cap).
    pub(crate) fn ending(&self, run: &RunKey, class: TaskEndingClass) -> Option<&TaskEnding> {
        let record = resolve_run(&self.records, run)?;
        self.records[record]
            .endings
            .iter()
            .find(|ending| ending.class == class)
    }

    /// The identity a run's record carries, whatever class recorded it — the
    /// label, the start clock and the ids an entry falls back to when the read
    /// no longer carries the launch. Resolved PER FIELD, newest first (ADR-0080,
    /// CI gate): a partial identity can never drop a field a fuller ending
    /// already captured — a launchless Wake recorded with a label but no start
    /// clock still leaves the Cleanup's start clock in place, and an ending that
    /// captured only ids still yields them beside a later label-only ending.
    /// `None` only when no ending captured ANY field (nothing to fall back to).
    pub(crate) fn identity(&self, run: &RunKey) -> Option<TaskRunIdentity> {
        let record = resolve_run(&self.records, run)?;
        let mut identity = TaskRunIdentity::default();
        for ending in self.records[record].endings.iter().rev() {
            let held = &ending.identity;
            if identity.tool.is_none() {
                identity.tool = held.tool.clone();
            }
            if identity.call_id.is_none() {
                identity.call_id = held.call_id.clone();
            }
            if identity.shell_id.is_none() {
                identity.shell_id = held.shell_id.clone();
            }
            if identity.child_id.is_none() {
                identity.child_id = held.child_id.clone();
            }
            if identity.started_at.is_none() {
                identity.started_at = held.started_at;
            }
            if identity.label.is_none() {
                identity.label = held.label.clone();
            }
        }
        // Any captured field is a usable fallback — an ID-only ending must not
        // be dropped just because it named no label and no start clock.
        let any = identity.tool.is_some()
            || identity.call_id.is_some()
            || identity.shell_id.is_some()
            || identity.child_id.is_some()
            || identity.started_at.is_some()
            || identity.label.is_some();
        any.then_some(identity)
    }

    /// Fold a delivered-but-unrecorded body's pairs into the snapshot as SHOWN.
    pub(crate) fn note_owed(&mut self, shown: &[EndingKey]) {
        self.owed.extend_from_slice(shown);
    }
}

/// The persisted Chain Record; a wrapper so the on-disk shape can grow.
///
/// ADR-0091: version 2 since issue #1049 added `delivered_compactions`; every
/// other section is keyed by Agent Client first, then Session, so one bare
/// Session id can hold two clients' facts without either overwriting the other.
#[derive(Debug, Serialize, Deserialize)]
struct ChainRecordFile {
    version: u32,
    #[serde(default)]
    records: ClientScoped<ChainRecord>,
    #[serde(default)]
    announcements: ClientScoped<WakeMark>,
    /// session_id → the Session's run records, oldest first (ADR-0080).
    #[serde(default)]
    endings: ClientScoped<Vec<TaskRunRecord>>,
    /// session_id → the Session's **delivered position** (ADR-0082 §3): the
    /// newest content a confirmed card write surfaced for it, kept past the
    /// release of the chain's record. An older sidecar has no such section and
    /// reads as "nothing delivered", exactly as it read before.
    #[serde(default)]
    delivered: ClientScoped<MessageId>,
    /// session_id → the Compaction revisions a **confirmed** card write has
    /// delivered (issue #1049): one entry per part position, carrying the
    /// revision that reached a card. A restart or a split reads it to tell "this
    /// position's terminal revision was never delivered" from "an earlier card
    /// already showed it", which the positional `delivered` bound alone cannot.
    /// A version-1 file has no such section and reads as empty, falling back to
    /// the positional bound (the pre-#1049 rule).
    #[serde(default)]
    delivered_compactions: ClientScoped<Vec<DeliveredCompaction>>,
    /// session_id → the Session's current **Turn Record** (ADR-0127): its
    /// anchor and the Supplements it absorbed, outliving the live card record's
    /// release so a Continue click decides from the Turn. A version-2 file has
    /// no such section and reads as empty; every Turn started afterwards writes
    /// one.
    #[serde(default)]
    turn: ClientScoped<super::turn::TurnRecord>,
}

/// The Chain Record's own format version (ADR-0091, issue #1049, ADR-0127): the
/// file grew a `delivered_compactions` section (version 2), then a `turn` section
/// (version 3), so only this sidecar bumps. Both versions 1 and 2 migrate
/// directly to 3: no version-2 build ever shipped, because 0.16.3 wrote 1 and
/// 0.17.0 is the first release with a Chain-Record-specific version (ADR-0127
/// amendment).
pub(crate) const CHAIN_RECORD_FORMAT_VERSION: u32 = 3;

/// The first client-scoped Chain Record version (ADR-0091) — written by every
/// release before 0.17.0, which therefore cannot be skipped as "too old".
const CHAIN_RECORD_MIGRATABLE_FROM: u32 = 1;

/// The pre-ADR-0091 shape (version 0): one flat map per section, keyed by bare
/// Session id and read as the default client's. The `rendered` section is
/// migration input only (ADR-0073's amendment, issue #671).
#[derive(Debug, Default, Deserialize)]
struct ChainRecordFileV0 {
    #[serde(default)]
    records: HashMap<String, ChainRecord>,
    #[serde(default)]
    announcements: HashMap<String, WakeMark>,
    #[serde(default)]
    rendered: HashMap<String, Vec<String>>,
    #[serde(default)]
    endings: HashMap<String, Vec<TaskRunRecord>>,
    #[serde(default)]
    delivered: HashMap<String, MessageId>,
}

/// Follow a Session's re-key forwarding to its CURRENT id (issue #671, ticket
/// #672): a writer that captured the id before a recreate must still record
/// under the recreated Session. The visited set bounds a corrupt cycle without
/// capping the depth — a Session recreated repeatedly keeps forwarding past any
/// fixed limit.
pub(super) fn resolved_session(state: &State, session_id: &str) -> String {
    let mut current = session_id.to_string();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        match state.renamed.get(&state.client_id, &current) {
            Some(next) => current = next.clone(),
            None => break,
        }
    }
    current
}

/// Read a version-0 Chain Record (ADR-0091) into the current [`State`]:
/// translate the migration-only `rendered` marks and merge the file's own
/// `endings` into them (ADR-0080's oldest-shape rule), all under the default
/// client. `None` when the body does not parse; the caller fails open and
/// leaves the bytes untouched.
fn migrate_legacy(raw: &str, client_id: &str) -> Option<State> {
    let file: ChainRecordFileV0 = serde_json::from_str(raw).ok()?;
    let mut endings = translate_legacy_rendered(&file.rendered);
    for (session_id, records) in file.endings {
        if records.is_empty() {
            continue;
        }
        let kept = endings.entry(session_id.clone()).or_default();
        for record in records {
            for ending in record.endings {
                insert_ending(kept, &record.run, ending);
            }
            bound_run_records(&session_id, kept);
        }
    }
    Some(State {
        client_id: client_id.to_string(),
        records: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, file.records),
        announcements: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, file.announcements),
        delivered: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, file.delivered),
        delivered_compactions: ClientScoped::default(),
        endings: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, endings),
        owed: HashMap::new(),
        renamed: ClientScoped::default(),
        turn: ClientScoped::default(),
        pending_absorbed: ClientScoped::default(),
    })
}

/// Record the Session's **delivered position** (ADR-0082 §3) as a released
/// record hands it over: the message of the record's confirmed Rendered Cursor
/// frontier, when it has one. Session-scoped, so [`ChainRecords::release`] can
/// drop the record while the fact that a card surfaced that content — the bound
/// a Compaction row's exactly-once needs across Turns — survives. A cursorless
/// record is a no-op: nothing was ever delivered, and a later card must still be
/// free to surface the Session's first Compaction.
fn note_delivered(state: &mut State, session_id: &str, cursor: Option<&RenderedCursor>) {
    let Some(frontier) = cursor.and_then(|cursor| cursor.frontier.as_ref()) else {
        return;
    };
    // Under the Session's CURRENT id, like every other session-scoped write: a
    // release that ran with the id captured before a recreate must still land on
    // the recreated Session.
    let session_id = resolved_session(state, session_id);
    state
        .delivered
        .insert(&state.client_id, &session_id, frontier.message_id.clone());
}

/// Flip the delivered body's endings to SHOWN (ADR-0080) — the Rendered Cursor's
/// own half of the confirmation. The one funnel every record write that can
/// carry an entry runs through, so the bit always shares its write with the
/// cursor or the re-point it was confirmed with: a crash between two writes
/// would leave a card having shown an entry the durable record still owes, and
/// a restart would post it again. Reports whether anything changed; a pair the
/// section does not know is a no-op (a confirmation never mints a record), and
/// the flip is monotonic, so an older confirmation can never clear a newer bit.
pub(super) fn push_shown(state: &mut State, session_id: &str, shown: &[EndingKey]) -> bool {
    if shown.is_empty() {
        return false;
    }
    // Record under the Session's CURRENT id: a writer that captured the id
    // before a recreate must still land on the recreated Session, never the dead
    // one.
    let session_id = resolved_session(state, session_id);
    let Some(records) = state.endings.get_mut(&state.client_id, &session_id) else {
        return false;
    };
    mark_shown(records, shown)
}

/// Resolve `held` to the index of `records`' record for the SAME run, or `None`
/// (the caller mints one). Strongest identity first (ADR-0080): an exact run id;
/// else an exact **Wake** id already on a record; else the NEWEST record naming
/// any other id the writer holds (#552's newest-match rule). The first match
/// wins, so the arrival order of a launchless Wake and a launch-carrying
/// reconciliation read cannot matter — a writer mints only when nothing matched.
fn resolve_run(records: &[TaskRunRecord], held: &RunKey) -> Option<usize> {
    if let Some(index) = records.iter().position(|record| record.run.key == held.key) {
        return Some(index);
    }
    if let Some(wake_id) = held.wake_id.as_deref()
        && let Some(index) = records
            .iter()
            .position(|record| record.run.wake_id.as_deref() == Some(wake_id))
    {
        return Some(index);
    }
    records
        .iter()
        .rposition(|record| held.ids().any(|id| record.run.names(id)))
}

/// Whether an ending's entry is decided by the run's CLASS-AGNOSTIC gate — the
/// retirement's one-entry-per-run rule ([`EndingFacts::shown_any`]), so a shown
/// ending of ANY class gives this ending's entry up. The **Wake**'s completion
/// is the one exception (#590): its entry is per its OWN ending
/// ([`EndingFacts::shown`], class `Wake`), so a shown Cleanup never gives up a
/// later Wake's completion — which is why a Wake ending stays OWED beside a
/// shown one, and why its record stays unevictable until the Wake's own bit
/// lands.
fn gated_by_any_shown(class: TaskEndingClass) -> bool {
    !matches!(class, TaskEndingClass::Wake)
}

/// Settle a run's owed state against the class-agnostic entry gate (ADR-0080):
/// a record that carries a SHOWN ending renders one retirement entry, whatever
/// class wrote it, so every ending of it whose entry that gate decides
/// ([`gated_by_any_shown`]) can never be rendered — its OWED state becomes
/// SURRENDERED (the fact is kept; its entry was never renderable, so nothing a
/// card could have shown is given up). This is the ONE transition both writers
/// run — [`insert_ending`] after a new ending lands, [`mark_shown`] after a
/// confirmed write sets a bit — so the two can never drift. Monotonic: only
/// OWED endings move, so a SHOWN bit is never cleared and a Wake's own ending
/// is never given up. Returns whether anything changed.
fn surrender_owed_beside_shown(record: &mut TaskRunRecord) -> bool {
    if !record
        .endings
        .iter()
        .any(|ending| ending.state == TaskEndingState::Shown)
    {
        return false;
    }
    let mut changed = false;
    for ending in &mut record.endings {
        if ending.state == TaskEndingState::Owed && gated_by_any_shown(ending.class) {
            ending.state = TaskEndingState::Surrendered;
            changed = true;
        }
    }
    changed
}

/// Fold `held`'s ids into `record`'s run and report whether any id was LEARNED
/// (ADR-0080) — the `RunKey::absorb` fold every writer runs, shared by
/// [`insert_ending`] (a writer resolving or minting) and
/// [`ChainRecords::observe_run`] (the read-side observation) so the two can
/// never drift. A record already knowing every id learns nothing.
fn absorb_run(record: &mut TaskRunRecord, held: &RunKey) -> bool {
    let before: Vec<String> = record.run.ids().map(str::to_string).collect();
    record.run.absorb(held);
    record.run.ids().any(|id| !before.iter().any(|known| known == id))
}

/// Record `ending` on the run `held` names (ADR-0080), inside the session's
/// oldest-first `records`: resolve the run by the alias order, or mint one keyed
/// by the writer's own id; fold in every id the writer holds; and keep AT MOST
/// ONE ending per class — a class the run already carries is the derivation
/// that already happened, so re-deriving it can never clear its shown bit.
/// Returns whether the section changed — a newly folded-in ALIAS counts even
/// when the ending's class was already present, because the alias itself must
/// reach the durable record.
fn insert_ending(records: &mut Vec<TaskRunRecord>, held: &RunKey, ending: TaskEnding) -> bool {
    let (index, learned) = match resolve_run(records, held) {
        Some(index) => {
            let learned = absorb_run(&mut records[index], held);
            (index, learned)
        }
        None => {
            records.push(TaskRunRecord {
                run: held.clone(),
                endings: Vec::new(),
            });
            (records.len() - 1, true)
        }
    };
    let record = &mut records[index];
    if record.endings.iter().any(|known| known.class == ending.class) {
        // The class is already recorded, but a newly learned ALIAS is still a
        // change: the write must land, or a restart resolves the run by that
        // alias no longer and mints a second record for one run.
        return learned;
    }
    record.endings.push(ending);
    // Re-settle the record's owed state AT THE INSERT (ADR-0080, CI gate): a
    // newly landed ending can make it disagree with the class-agnostic entry
    // gate in either arrival order — a new ending recorded after a shown one,
    // or a newly recorded SHOWN ending giving up an OWED one already on the
    // run. The push itself already changed the section, so the helper's own
    // report is not needed here.
    surrender_owed_beside_shown(record);
    true
}

/// Flip the entries `shown` names to [`TaskEndingState::Shown`] (ADR-0080) —
/// the confirmed card write's own half, riding the SAME record write as the
/// Rendered Cursor it was confirmed with. Additive and monotonic: it only ever
/// SETS a bit, so an older confirmation (a subset of a newer one's, or an empty
/// one) can never clear a newer shown bit. The SAME write also surrenders the
/// run's other OWED endings whose entry the class-agnostic gate has just given
/// up ([`gated_by_any_shown`]) — never a shown bit, never a Wake. Returns
/// whether anything changed.
fn mark_shown(records: &mut [TaskRunRecord], shown: &[(RunKey, TaskEndingClass)]) -> bool {
    let mut changed = false;
    for (run, class) in shown {
        let Some(index) = resolve_run(records, run) else {
            continue;
        };
        let record = &mut records[index];
        for ending in &mut record.endings {
            if ending.class == *class && ending.state != TaskEndingState::Shown {
                ending.state = TaskEndingState::Shown;
                changed = true;
            }
        }
        // The confirmed write has just SHOWN this run's entry, so re-settle the
        // record's owed state against the gate in this SAME write (ADR-0080).
        if surrender_owed_beside_shown(record) {
            changed = true;
        }
    }
    changed
}

/// Bound one Session's run records (ADR-0080). The saturation cap first: past
/// [`MAX_OWED_RUN_RECORDS`] the OLDEST owed ending becomes
/// [`TaskEndingState::Surrendered`] with a `WARN` — the fact is kept (the run
/// stays ended, no card resurrects it) and only its entry is given up, so an
/// unbounded backlog can never grow the sidecar — which is also what makes its
/// record ordinary eviction material below. Then the shared bound: the OLDEST
/// record with no owed ending goes first, and an owed record is NEVER the
/// eviction candidate.
fn bound_run_records(session_id: &str, records: &mut Vec<TaskRunRecord>) -> bool {
    let mut changed = false;
    // Recompute the count of OWING RECORDS each time: one record may carry
    // several owed classes, so a single surrender does not necessarily make it
    // stop owing. Decrementing once per ending surrendered (rather than once
    // per record that stops owing) would end the loop early and leave more than
    // `MAX_OWED_RUN_RECORDS` records owing.
    while records.iter().filter(|record| record.owes()).count() > MAX_OWED_RUN_RECORDS {
        let Some(record) = records.iter_mut().find(|record| record.owes()) else {
            break;
        };
        let Some(ending) = record
            .endings
            .iter_mut()
            .find(|ending| ending.state == TaskEndingState::Owed)
        else {
            break;
        };
        ending.state = TaskEndingState::Surrendered;
        tracing::warn!(
            session = session_id,
            run = record.run.key,
            class = ?ending.class,
            "Background Task Ending backlog past {MAX_OWED_RUN_RECORDS}: the oldest owed entry is surrendered, its ending kept"
        );
        changed = true;
    }
    let mut excess = records.len().saturating_sub(MAX_RUN_RECORDS);
    while excess > 0 {
        let Some(index) = records.iter().position(|record| !record.owes()) else {
            break;
        };
        records.remove(index);
        excess -= 1;
        changed = true;
    }
    changed
}

/// Translate the `rendered` section's legacy keys into the `endings` section
/// ONCE, at load (ADR-0080): `ended:<call_id>` is an evidence ending,
/// `cleanup:<call_id>` the user's own **Cleanup**, and the pre-#659
/// `runtime:<call_id>` a [`TaskEndingClass::Legacy`] ending the retirement's own
/// dedup reads — never the Wake gate (#590). Every key was written by a
/// DELIVERED card write, so its translated ending is `shown`: a restart must not
/// re-post the entry. A key this build does not know is dropped, and a key that
/// resolves a run the file's own `endings` section already carries merges into
/// it instead of minting a second record.
fn translate_legacy_rendered(rendered: &HashMap<String, Vec<String>>) -> HashMap<String, Vec<TaskRunRecord>> {
    let mut endings: HashMap<String, Vec<TaskRunRecord>> = HashMap::new();
    for (session_id, keys) in rendered {
        let records = endings.entry(session_id.clone()).or_default();
        for key in keys {
            let Some((class, call_id)) = legacy_ending_key(key) else {
                continue;
            };
            let run = RunKey {
                key: call_id.clone(),
                call_id: Some(call_id),
                shell_id: None,
                child_id: None,
                job_id: None,
                wake_id: None,
            };
            // Every legacy key was written by a DELIVERED card write.
            let ending = TaskEnding {
                state: TaskEndingState::Shown,
                ..TaskEnding::owed(class, TaskRunIdentity::default())
            };
            insert_ending(records, &run, ending);
        }
        bound_run_records(session_id, records);
    }
    endings
}

/// The class and call id a legacy `rendered` key names (ADR-0080) — the three
/// spellings `src/bridge/turn/state.rs` used to mint, read once here as the
/// section it wrote is translated. `None` for a key this build does not know.
fn legacy_ending_key(key: &str) -> Option<(TaskEndingClass, String)> {
    if let Some(call_id) = key.strip_prefix("ended:") {
        return Some((TaskEndingClass::Evidence, call_id.to_string()));
    }
    if let Some(call_id) = key.strip_prefix("cleanup:") {
        return Some((TaskEndingClass::Cleanup, call_id.to_string()));
    }
    key.strip_prefix("runtime:")
        .map(|call_id| (TaskEndingClass::Legacy, call_id.to_string()))
}

/// The pre-ADR-0069 shape, read once when `chain_records.json` is absent and
/// never written again. The explicit `bound` keeps serde's `#[serde(default)]`
/// inference from demanding `T: Default` (only the map is defaulted).
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct LegacySessions<T> {
    #[serde(default)]
    sessions: HashMap<String, T>,
}

impl<T> Default for LegacySessions<T> {
    fn default() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }
}

/// The in-memory mirror of the Chain Record, under one lock: every mutation
/// happens and persists under it, so the two sections can never be observed
/// half-written against each other.
pub(super) struct State {
    /// The Agent Client this process is attached to (ADR-0091): every lookup
    /// and write is scoped to it, while the other clients' sections stay in the
    /// maps untouched so a switch cannot overwrite them.
    pub(super) client_id: String,
    pub(super) records: ClientScoped<ChainRecord>,
    pub(super) announcements: ClientScoped<WakeMark>,
    /// session_id → the **delivered position** — the newest content a CONFIRMED
    /// card write has surfaced for this Session (ADR-0082 §3). Session-scoped,
    /// exactly like the announcements and the run records: [`Self::release`]
    /// drops the chain's record (a terminal card is owed no reap), and the
    /// Session's delivered past must outlive it, or a Session-scoped fact that
    /// must not replay across Turns — a **Compaction** row — loses its bound at
    /// every Turn boundary. Written only from a record's own confirmed cursor as
    /// that record is released, never by a refused or merely owed write.
    pub(super) delivered: ClientScoped<MessageId>,
    /// card_message_id → the endings a recoverably-failed body still owes the
    /// durable Record, waiting on the Pending Card Update payload at
    /// [`OwedRendered::seq`] (ADR-0080). In-memory only, and held here rather
    /// than on an accumulator on purpose: a card's accumulator can be replaced,
    /// removed or re-keyed between the failure and the delivery, and the pairs
    /// are this fact's only copy. Keyed by the card, whose id is stable across
    /// all of that; the Session id it names is corrected by
    /// [`ChainRecords::rename`].
    pub(super) owed: HashMap<String, OwedRendered>,
    /// session_id → the Compaction revisions a confirmed card write delivered
    /// (issue #1049). Session-scoped like `delivered`: a fact about the Session,
    /// not the card that showed it, so it outlives the chain's record. Bounded
    /// to the delivered set's cap.
    pub(super) delivered_compactions: ClientScoped<Vec<DeliveredCompaction>>,
    /// A recreated Session's OLD id → its new one (issue #671, ticket #672):
    /// in-memory forwarding so a concurrent writer that captured the id before
    /// [`ChainRecords::rename`] still lands under the recreated Session, never
    /// the dead one. Client-scoped like every other Session fact (ADR-0091), so
    /// a rename under one client cannot redirect another's writes. Not
    /// persisted — the rename moved the durable facts, and no writer outlives
    /// the process.
    pub(super) renamed: ClientScoped<String>,
    /// session_id → the Session's run records, oldest first (ADR-0080): one
    /// record per [`RunKey`], each carrying at most one ending per class.
    /// Insertion order is what the bound evicts from — the OLDEST record with no
    /// owed ending first. Session-scoped like the announcements: `release`
    /// drops only the chain's record.
    pub(super) endings: ClientScoped<Vec<TaskRunRecord>>,
    /// session_id → the Session's current **Turn Record** (ADR-0127): the
    /// Turn's anchor and the Supplements it absorbed. Session-scoped like the
    /// announcements and the run records — a fact about the Turn, not the card
    /// that showed it — so [`ChainRecords::release`] keeps it. A different
    /// anchor replaces the entry; the same anchor keeps the absorbed set.
    pub(super) turn: ClientScoped<super::turn::TurnRecord>,
    /// In-memory only: ids a Supplement steer accepted **before** the Turn's
    /// first read captured its anchor. The Turn Record needs an anchor, so
    /// there is nothing durable to write yet; [`ChainRecords::record_turn_anchor`]
    /// drains this queue into the entry it creates. A restart before that read
    /// loses the queue — the same safe direction as a crash between the Backend's
    /// acceptance and the durable write (the Supplement is then unrecorded, and
    /// Continue refuses).
    pub(super) pending_absorbed: ClientScoped<Vec<MessageId>>,
}

/// The most run records one Session retains (ADR-0080) — the shared bound the
/// pre-ADR `rendered` marks' own bound (64) becomes, exactly as many as the
/// marks it replaces: one run record is what a retirement key used to name. The
/// eviction candidate is the OLDEST record with no owed ending, so an ending a
/// card still owes is never lost; past it a very old SHOWN ending may render
/// once more after a restart, the same duplicate-over-loss side the family
/// trades toward.
const MAX_RUN_RECORDS: usize = 64;

/// The most run records one Session may hold an OWED ending for (ADR-0080):
/// past this the OLDEST owed ending becomes [`TaskEndingState::Surrendered`]
/// with a `WARN` — the family's one ratified loss, taken so a carrier the
/// platform permanently refuses while run after run keeps ending cannot grow
/// the sidecar without bound. The ending itself is kept (the run stays ended;
/// no card resurrects it); only its entry is given up. Strictly below
/// [`MAX_RUN_RECORDS`], so the total bound always has a non-owed record left to
/// evict.
const MAX_OWED_RUN_RECORDS: usize = 48;

/// The write-through mirror of the Chain Record. Locked independently of the
/// cards and the session store: every reader (the card paths that track a
/// live card, the reap, the Fresh gate) reaches it through `CardsHandle`, and
/// no lock ordering against `cards.cards` matters because every write is a
/// plain synchronous file write.
pub(crate) struct ChainRecords {
    path: PathBuf,
    state: Mutex<State>,
    /// Test-only: how often the sidecar was actually persisted (spec #561's
    /// write-cost measurement). The counter exists only in test builds, so
    /// production pays nothing for the measurement.
    #[cfg(test)]
    writes: std::sync::atomic::AtomicUsize,
}

impl ChainRecords {
    /// The test/default construction: the implicit `default` client.
    #[cfg(test)]
    pub(crate) fn load(path: PathBuf) -> Self {
        Self::load_for(path, crate::config::DEFAULT_CLIENT_ID).unwrap_or_else(|error| panic!("{error}"))
    }

    /// Load the Chain Record — from `chain_records.json` when it exists, else
    /// by folding the legacy `live_cards.json` / `wake_watermarks.json` beside
    /// it (ADR-0069's one-time migration). A missing or corrupt file is an
    /// empty record, never an error: a lost record only means a restart reaps
    /// nothing and a Fresh path may re-announce once.
    ///
    /// ADR-0091: the file's own format version scopes every section by Agent
    /// Client first. A version-0 file is read as the **default** client's and
    /// rewritten once in the current form (exactly like the fold's marker
    /// write); a version-1 or version-2 file reads with the later sections
    /// defaulted and is rewritten once as version 3 (ADR-0127); any other
    /// version is refused rather than read as 0.
    pub(crate) fn load_for(path: PathBuf, client_id: &str) -> anyhow::Result<Self> {
        let mut rewrite = false;
        let state = match sidecar::read_versioned_since(
            &path,
            "Chain Record",
            CHAIN_RECORD_MIGRATABLE_FROM,
            CHAIN_RECORD_FORMAT_VERSION,
        ) {
            sidecar::VersionedRead::Missing => {
                // ADR-0069: presence of the file is the fold's marker, so only
                // an absent file folds, and the fold materializes the file.
                rewrite = true;
                let (legacy_live_cards, legacy_wake_watermarks) =
                    crate::state::StateLayout::legacy_chain_sidecars(&path);
                let records =
                    sidecar::load::<LegacySessions<ChainRecord>>(&legacy_live_cards, "live-card record")
                        .sessions;
                let announcements =
                    sidecar::load::<LegacySessions<WakeMark>>(&legacy_wake_watermarks, "Wake watermark")
                        .sessions;
                State {
                    client_id: client_id.to_string(),
                    records: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, records),
                    announcements: ClientScoped::from_flat(crate::config::DEFAULT_CLIENT_ID, announcements),
                    delivered: ClientScoped::default(),
                    delivered_compactions: ClientScoped::default(),
                    owed: HashMap::new(),
                    renamed: ClientScoped::default(),
                    endings: ClientScoped::default(),
                    turn: ClientScoped::default(),
                    pending_absorbed: ClientScoped::default(),
                }
            }
            sidecar::VersionedRead::Unreadable | sidecar::VersionedRead::Corrupt => {
                Self::empty_state(client_id)
            }
            sidecar::VersionedRead::Unsupported(version) => {
                anyhow::bail!(
                    "{} declares unsupported format version {version} (this build writes {}); \
                     refusing to read it as version 0",
                    path.display(),
                    CHAIN_RECORD_FORMAT_VERSION
                );
            }
            sidecar::VersionedRead::Legacy(raw) => match migrate_legacy(&raw, client_id) {
                Some(state) => {
                    rewrite = true;
                    state
                }
                None => {
                    // A file with a version header but a body this build
                    // cannot read is corrupt, and a corrupt file fails open as
                    // it always has — untouched, so nothing is lost.
                    tracing::warn!(
                        "could not parse {}; starting with an empty Chain Record",
                        path.display()
                    );
                    Self::empty_state(client_id)
                }
            },
            sidecar::VersionedRead::Previous(raw) => match super::turn::migrate_earlier(&raw, client_id) {
                Some(state) => {
                    // A version-1 or version-2 file predates the later sections:
                    // they default empty and it is rewritten once, as version 3.
                    rewrite = true;
                    state
                }
                None => {
                    tracing::warn!(
                        "could not parse {}; starting with an empty Chain Record",
                        path.display()
                    );
                    Self::empty_state(client_id)
                }
            },
            sidecar::VersionedRead::Current(raw) => match serde_json::from_str::<ChainRecordFile>(&raw) {
                Ok(file) => State {
                    client_id: client_id.to_string(),
                    records: file.records,
                    announcements: file.announcements,
                    delivered: file.delivered,
                    delivered_compactions: file.delivered_compactions,
                    endings: file.endings,
                    turn: file.turn,
                    pending_absorbed: ClientScoped::default(),
                    owed: HashMap::new(),
                    renamed: ClientScoped::default(),
                },
                Err(error) => {
                    tracing::warn!(
                        "could not parse {} ({error}); starting with an empty Chain Record",
                        path.display()
                    );
                    Self::empty_state(client_id)
                }
            },
        };
        let store = Self {
            path,
            state: Mutex::new(state),
            #[cfg(test)]
            writes: std::sync::atomic::AtomicUsize::new(0),
        };
        if rewrite {
            // Materialize the new form now: the folded state is what the legacy
            // files held, or what the version-0 file meant under the default
            // client. A later process reads version 1 and does not write again.
            let state = store.lock();
            store.write(&state);
        }
        Ok(store)
    }

    /// The fail-open state: no facts, but the right client.
    fn empty_state(client_id: &str) -> State {
        State {
            client_id: client_id.to_string(),
            records: ClientScoped::default(),
            announcements: ClientScoped::default(),
            delivered: ClientScoped::default(),
            delivered_compactions: ClientScoped::default(),
            owed: HashMap::new(),
            renamed: ClientScoped::default(),
            endings: ClientScoped::default(),
            turn: ClientScoped::default(),
            pending_absorbed: ClientScoped::default(),
        }
    }

    /// The session's record, when its card is (believed to be) live. The test
    /// seam: production reads the whole record through [`Self::entries`] (the
    /// reap's pass) or the previous value [`Self::track`] returns.
    #[cfg(test)]
    pub(crate) fn get(&self, session_id: &str) -> Option<ChainRecord> {
        let state = self.lock();
        let client = state.client_id.clone();
        state.records.get(&client, session_id).cloned()
    }

    /// Whether `session_id` has a durable record — the prompt router's
    /// card-only pre-reap existence check (#1056). A cheap presence read; the
    /// reap itself still reads the whole record.
    pub(crate) fn has_record(&self, session_id: &str) -> bool {
        let state = self.lock();
        let client = state.client_id.clone();
        state.records.get(&client, session_id).is_some()
    }

    /// Every record, as one snapshot — Session Sync's reap iterates this so a
    /// record whose session is no longer mapped is still reconciled.
    pub(crate) fn entries(&self) -> Vec<(String, ChainRecord)> {
        let state = self.lock();
        let client = state.client_id.clone();
        state
            .records
            .iter_client(&client)
            .map(|(session_id, card)| (session_id.clone(), card.clone()))
            .collect()
    }

    /// The chain's **current** Chain Generation (spec #571, ticket #574) — the
    /// version a card write submitted now must carry, read at submission so a
    /// takeover that landed since the caller's own snapshot (a new collect)
    /// outranks that snapshot's older generation instead of being refused by
    /// it. A released chain has no version left, and no writer of it remains;
    /// zero is what a fresh chain starts at.
    pub(crate) fn generation(&self, session_id: &str) -> u64 {
        let state = self.lock();
        let client = state.client_id.clone();
        state
            .records
            .get(&client, session_id)
            .map_or(0, |record| record.generation)
    }

    /// The one creation/re-point entry: make the record naming
    /// `card_message_id` the session's record from the current Turn facts and
    /// the Session's directory, whether that card opens a chain, continues it
    /// or takes it over from a predecessor — so the same facts can never build
    /// two different records. Returns the previous record, the predecessor a
    /// takeover acts on. Best-effort: a failed write leaves the in-memory
    /// record correct (the next write retries the file), which at worst means
    /// this card is not reaped by the next restart.
    ///
    /// `reply_to` is the chain's new durable reply target (issue #580), when
    /// the caller knows one; `None` carries the previous record's — a re-point
    /// that learns no new target never loses the one it had. A create that
    /// landed must use [`Self::track_landing`] instead: it must be able to
    /// clear the target explicitly (#582).
    pub(crate) fn track(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
    ) -> Option<ChainRecord> {
        self.track_with(
            session_id,
            card_message_id,
            message_id,
            created_ms,
            directory,
            known_or_carry(reply_to),
            &[],
            &[],
        )
    }

    /// [`Self::track`] for a create that LANDED on its rung (#582): the chain's
    /// durable reply target becomes exactly what the create reached —
    /// `Some(id)` for a reply target, `None` for the top level (an explicit
    /// clear) — in the SAME record write as the re-point. The projection's
    /// landing paths use this so a crash can never leave the record naming a
    /// target the landing just refused; the ladder's bounded fall-through
    /// stays as defense in depth for records older builds wrote. `shown` is
    /// the delivered body's endings (ADR-0080): they ride this same write, so a
    /// takeover whose staged cursor was evicted can never leave the shown bit
    /// apart from the re-point.
    #[allow(clippy::too_many_arguments)] // the re-point's whole fixture
    pub(crate) fn track_landing(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        self.track_with(
            session_id,
            card_message_id,
            message_id,
            created_ms,
            directory,
            ReplyToUpdate::Set(reply_to),
            shown,
            delivered,
        )
    }

    /// [`Self::track_landing`] for a continuation whose reply target follows
    /// [`Self::track`]'s known-or-carry rule, carrying the delivered body's
    /// endings in the SAME write (ADR-0080): a continuation create whose staged
    /// cursor was evicted still shows what its create delivered, atomically
    /// with the re-point.
    #[allow(clippy::too_many_arguments)] // the re-point's whole fixture
    pub(crate) fn track_carrying_rendered(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        self.track_with(
            session_id,
            card_message_id,
            message_id,
            created_ms,
            directory,
            known_or_carry(reply_to),
            shown,
            delivered,
        )
    }

    #[allow(clippy::too_many_arguments)] // the record write's whole fixture
    fn track_with(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: ReplyToUpdate<'_>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        let mut state = self.lock();
        let client = state.client_id.clone();
        // A re-point within the chain carries the Rendered Cursor (spec #561):
        // a split continuation or a new Turn on the same chain must not clear
        // the chain's frontier — only a genuinely new chain (no previous
        // record) starts cursorless.
        let previous = state.records.get(&client, session_id).cloned();
        let mut record = ChainRecord::new(card_message_id, message_id, created_ms)
            .with_directory(directory.map(str::to_string));
        record.generation = chain_generation(previous.as_ref(), &record.card_message_id);
        record.reply_to = resolved_reply_to(previous.as_ref(), reply_to);
        if let Some(previous) = &previous {
            record.cursor = previous.cursor.clone();
            // The stamp travels with the value it wrote (issue #1186): the
            // re-point carries the SAME cursor, so a stage older than it stays
            // superseded across the write.
            record.cursor_stage = previous.cursor_stage;
            // The owed orphan gap is chain-level too (spec #561, review #569):
            // a split continuation, a Wake continuation or a fresh Turn's
            // takeover must not drop the tail a later read still owes. The
            // projection's own re-point confirms its coverage separately —
            // consuming the fact when the body reached the gap's end.
            record.pending_gap = previous.pending_gap.clone();
            // So is the projection's write-ahead intent (spec #561, review
            // #569): a create it marked may have landed with its takeover lost
            // to this re-point, and a chain that drops the mark would let a
            // later restart post that tail a second time. The projection's own
            // take-over consumes it (a fresh record without the mark, or an
            // explicit clear on the loser's late-card collect).
            record.projection_intent = previous.projection_intent;
        }
        state.records.insert(&client, session_id, record);
        // The delivered body's endings ride this SAME write (ADR-0080): a crash
        // must never leave a shown bit apart from the re-point that confirmed
        // it. Its Compaction revisions ride it too (issue #1049).
        push_shown(&mut state, session_id, shown);
        push_delivered_compactions(&mut state, session_id, delivered, false);
        self.write(&state);
        previous
    }

    /// A fresh Turn's TAKEOVER (spec #561, review #569): re-point the record
    /// onto the new card AND record the owed orphan gap in ONE write — the
    /// facts are known here, before any transcript read: the previous record's
    /// cursor and anchor are the orphaned Turn's frontier and window, and the
    /// new Turn's message is the window's bound. Nothing may depend on the
    /// later read to become owed: a crash while that read is pending would
    /// otherwise leave a record that settles Unreceived and releases the
    /// orphan's undelivered tail. The previous cursor carries, the previous
    /// gap wins when there is one (its cursor may have advanced past the
    /// derived frontier), and an unresolved write-ahead intent carries too.
    /// `reply_to` follows [`Self::track`]'s rule: the new Turn's own target
    /// when it has one, else the previous record's.
    pub(crate) fn track_takeover(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
    ) -> Option<ChainRecord> {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let previous = state.records.get(&client, session_id).cloned();
        let mut record = ChainRecord::new(card_message_id, message_id.clone(), created_ms)
            .with_directory(directory.map(str::to_string));
        record.generation = chain_generation(previous.as_ref(), &record.card_message_id);
        record.reply_to = resolved_reply_to(previous.as_ref(), known_or_carry(reply_to));
        if let Some(previous) = &previous {
            record.cursor = previous.cursor.clone();
            // The stamp travels with the value it wrote (issue #1186): the
            // takeover carries the SAME cursor, so a stage older than it stays
            // superseded across the write.
            record.cursor_stage = previous.cursor_stage;
            record.pending_gap = previous.pending_gap.clone().or_else(|| {
                Some(PendingGap {
                    cursor: previous.cursor.clone()?,
                    anchor: previous.anchor()?,
                    bound: Some(message_id.clone()),
                })
            });
            record.projection_intent = previous.projection_intent;
        }
        state.records.insert(&client, session_id, record);
        self.write(&state);
        previous
    }

    /// Consume the write-ahead intent whatever card the session's record now
    /// names (spec #561, review #569): a projection that LOST its create
    /// window to a fresh Turn collects its late card here, and the winning
    /// chain — which carried the unresolved intent through its own takeover —
    /// must not keep it, or a later restart could project the late card's tail
    /// again.
    pub(crate) fn clear_projection_intent_any(&self, session_id: &str) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let Some(card) = state.records.get_mut(&client, session_id) else {
            return false;
        };
        if !card.projection_intent {
            return false;
        }
        card.projection_intent = false;
        self.write(&state);
        true
    }

    /// Re-point the session's record AND set its Rendered Cursor in ONE chains
    /// critical section (spec #561, review #569): a projection's atomic
    /// takeover. A separate [`Self::track`] + [`Self::advance_cursor`] would
    /// leave the record naming the successor card with the PREDECESSOR's
    /// frontier in between, and a fresh Turn that snapshots the record in that
    /// window would seed from the stale cursor and re-render the successor's
    /// already-delivered tail onto its own card — while the collected successor
    /// keeps its body: the same text twice. Returns the previous record,
    /// exactly like [`Self::track`]. `reply_to` follows [`Self::track`]'s rule;
    /// a create that landed uses [`Self::track_carrying_cursor_landing`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn track_carrying_cursor(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        self.track_carrying_cursor_with(
            session_id,
            card_message_id,
            message_id,
            created_ms,
            directory,
            known_or_carry(reply_to),
            cursor,
            gap,
            shown,
            delivered,
        )
    }

    /// [`Self::track_carrying_cursor`] for a create that LANDED on its rung
    /// (#582): the confirmed cursor AND the landing's reply target — an
    /// explicit `None` clears — ride the re-point in the same record write.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn track_carrying_cursor_landing(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: Option<&str>,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        self.track_carrying_cursor_with(
            session_id,
            card_message_id,
            message_id,
            created_ms,
            directory,
            ReplyToUpdate::Set(reply_to),
            cursor,
            gap,
            shown,
            delivered,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn track_carrying_cursor_with(
        &self,
        session_id: &str,
        card_message_id: impl Into<String>,
        message_id: MessageId,
        created_ms: Option<i64>,
        directory: Option<&str>,
        reply_to: ReplyToUpdate<'_>,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) -> Option<ChainRecord> {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let previous = state.records.get(&client, session_id).cloned();
        let mut record = ChainRecord::new(card_message_id, message_id, created_ms)
            .with_directory(directory.map(str::to_string));
        record.generation = chain_generation(previous.as_ref(), &record.card_message_id);
        record.reply_to = resolved_reply_to(previous.as_ref(), reply_to);
        record.cursor = Some(cursor.clone());
        // This write sets a NEW cursor value from a create that landed, so it
        // mints the record's stamp rather than naming a staged body (issue
        // #1186): everything staged before this moment is older content, and a
        // stage that confirms after the re-point may still flip its endings but
        // must not move the cursor back.
        record.cursor_stage = Some(next_cursor_stage());
        // The gap rides the re-point exactly as it does through [`Self::track`]
        // (spec #561, review #569), and the confirmed body's coverage settles
        // it in this SAME record write: the cursor and the gap can never be
        // observable apart — a crash between two updates would leave the
        // cursor ahead of the gap, and the recovery would re-render gap
        // content a card already showed.
        record.pending_gap = previous
            .as_ref()
            .and_then(|previous| previous.pending_gap.clone());
        match (record.pending_gap.as_mut(), gap) {
            // A body that reached the gap's end consumes it with the re-point.
            (Some(_), Some((_, true))) => record.pending_gap = None,
            // A partial body advances the gap past what the successor shows.
            (Some(recorded), Some((frontier, false))) => {
                recorded.cursor.frontier = Some(frontier.clone());
            }
            _ => {}
        }
        state.records.insert(&client, session_id, record);
        // The entries this landed body carried leave their shown bits in the
        // SAME write as the re-point (ADR-0080): a crash between two writes
        // could drop the bit and let the entry replay on a later card.
        push_shown(&mut state, session_id, shown);
        push_delivered_compactions(&mut state, session_id, delivered, false);
        self.write(&state);
        previous
    }

    /// The one removal: drop the session's record — the card reached a
    /// terminal or was collected, so nothing is owed a reap. Its announcement,
    /// if any, stays: the watermark outlives the record it was announced on.
    /// Its **delivered position** stays too (ADR-0082 §3): the Session's
    /// delivered past is not the chain's, and a Session-scoped fact that must
    /// not replay across Turns — a Compaction row — needs it after the record
    /// is gone. Only the CONFIRMED cursor moves down; a refused or merely owed
    /// write never advanced it, so it still re-renders.
    pub(crate) fn release(&self, session_id: &str) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let record = state.records.remove(&client, session_id);
        // A Supplement still waiting for an anchor capture belongs to this
        // Turn; once it is released unrecorded, it can never be proved.
        state.pending_absorbed.remove(&client, session_id);
        let Some(record) = record else {
            return;
        };
        note_delivered(&mut state, session_id, record.cursor.as_ref());
        self.write(&state);
    }

    /// Drop `session_id`'s record only while it still names
    /// `card_message_id` (spec #561, review #569): the ending that just landed
    /// belongs to that card, and a chain that moved on meanwhile — a fresh Turn
    /// taking the session over — keeps its own record. Returns whether a
    /// record was released. The released record's delivered position is kept,
    /// exactly as [`Self::release`] keeps it.
    pub(crate) fn release_if_card(&self, session_id: &str, card_message_id: &str) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        if state
            .records
            .get(&client, session_id)
            .is_none_or(|record| record.card_message_id != card_message_id)
        {
            return false;
        }
        let record = state.records.remove(&client, session_id);
        state.pending_absorbed.remove(&client, session_id);
        note_delivered(
            &mut state,
            session_id,
            record.as_ref().and_then(|record| record.cursor.as_ref()),
        );
        self.write(&state);
        true
    }

    /// Re-key a record when the session it names is recreated under a fresh id
    /// (the 404 recreate): the card is still live, only its session id moved.
    /// The Session's announcement moves with it — the recreated id names the
    /// same logical Session, so a Wake the old id announced must not be
    /// re-announced under the new one — and so do the run records its endings
    /// live on (ADR-0080): the recreated id is the same logical Session, so a
    /// retirement it already showed must not replay under the new one.
    pub(crate) fn rename(&self, from: &str, to: &str) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        // Forward the old id so a concurrent writer that captured it before this
        // rename still lands under the recreated Session (issue #671, ticket
        // #672). Also re-point the owed mirrors' Session.
        state.renamed.insert(&client, from, to.to_string());
        for owed in state.owed.values_mut() {
            if owed.session_id == from {
                owed.session_id = to.to_string();
            }
        }
        let record = state.records.remove(&client, from);
        let announcement = state.announcements.remove(&client, from);
        // The run records move with the logical Session too (ADR-0080): the
        // recreated id names the same Session, so an ending (and its shown bit)
        // must not replay under it.
        let endings = state.endings.remove(&client, from);
        // The delivered position moves with the logical Session too (ADR-0082
        // §3): the recreated id names the same Session, so content a card
        // already surfaced must not be surfaced again under it.
        let delivered = state.delivered.remove(&client, from);
        // The delivered Compaction revisions move with the logical Session too
        // (issue #1049): the recreated id names the same Session, so a revision
        // a card already showed must not be treated as undelivered under it.
        let delivered_compactions = state.delivered_compactions.remove(&client, from);
        // The Turn Record moves with the logical Session too (ADR-0127): the
        // recreated id names the same Turn, so its absorbed set and anchor must
        // not be lost (a click after the recreate still decides from it).
        let turn = state.turn.remove(&client, from);
        // A Supplement waiting for the anchor capture moves too.
        let pending_absorbed = state.pending_absorbed.remove(&client, from);
        if record.is_none()
            && announcement.is_none()
            && endings.is_none()
            && delivered.is_none()
            && delivered_compactions.is_none()
            && turn.is_none()
            && pending_absorbed.is_none()
        {
            return;
        }
        if let Some(record) = record {
            state.records.insert(&client, to, record);
        }
        if let Some(announcement) = announcement {
            state.announcements.insert(&client, to, announcement);
        }
        if let Some(endings) = endings {
            state.endings.insert(&client, to, endings);
        }
        if let Some(delivered) = delivered {
            state.delivered.insert(&client, to, delivered);
        }
        if let Some(delivered_compactions) = delivered_compactions {
            state
                .delivered_compactions
                .insert(&client, to, delivered_compactions);
        }
        if let Some(turn) = turn {
            state.turn.insert(&client, to, turn);
        }
        if let Some(pending_absorbed) = pending_absorbed {
            state.pending_absorbed.insert(&client, to, pending_absorbed);
        }
        self.write(&state);
    }

    /// Refresh the anchor of the record naming `card_message_id` — the render
    /// path's write once a read carries the submitted message's server time.
    /// A no-op when the record names another card (the chain moved on, a
    /// successor owns the session) or the anchor is already current, so the
    /// frequent render polls do not rewrite the file.
    pub(crate) fn set_anchor(&self, session_id: &str, card_message_id: &str, anchor: &TurnAnchor) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let Some(card) = state.records.get_mut(&client, session_id) else {
            return;
        };
        if card.card_message_id != card_message_id
            || (card.message_id == anchor.message_id && card.created_ms == Some(anchor.created_ms))
        {
            return;
        }
        card.message_id = anchor.message_id.clone();
        card.created_ms = Some(anchor.created_ms);
        self.write(&state);
    }

    /// The session's Rendered Cursor, when its record carries one (spec #561).
    /// `None` for a missing record or a cursorless one — a legacy record or a
    /// chain whose first confirmed write has not landed. The projection reads
    /// it at apply time (ticket #563): the record snapshot the reap took
    /// before its server reads can be older than a concurrent confirmed write.
    pub(crate) fn cursor(&self, session_id: &str) -> Option<RenderedCursor> {
        let state = self.lock();
        let client = state.client_id.clone();
        state
            .records
            .get(&client, session_id)
            .and_then(|record| record.cursor.clone())
    }

    /// The message of the newest content a **confirmed card write** has
    /// surfaced for `session_id` (ADR-0082 §3) — the Session's delivered
    /// position, which outlives the chain's record.
    ///
    /// A released record hands its confirmed Rendered Cursor over here
    /// ([`note_delivered`]), because the record itself is dropped the moment its
    /// card reaches a terminal ending: a Session-scoped fact that must not
    /// replay across Turns — a **Compaction** row — would otherwise lose its
    /// bound at every Turn boundary and re-render on each new card. Only a
    /// confirmed write moves it: a body whose write was refused or is still owed
    /// advanced nothing.
    pub(crate) fn delivered(&self, session_id: &str) -> Option<MessageId> {
        let state = self.lock();
        let client = state.client_id.clone();
        state.delivered.get(&client, session_id).cloned()
    }

    /// Whether the session has a durable Chain Record at all — the Fresh
    /// gate's one read (spec #561, ticket #566). A recorded chain's Wake
    /// belongs to the projection (or, cursorless, to the reap's fallback),
    /// so only a recordless post uses the Wake Watermark's announcement rule.
    pub(crate) fn recorded(&self, session_id: &str) -> bool {
        let state = self.lock();
        let client = state.client_id.clone();
        state.records.contains(&client, session_id)
    }

    /// Advance the Rendered Cursor of the record naming `card_message_id`
    /// (spec #561) with no gap riding along — the test seam and the seeding
    /// helpers' form of [`Self::advance_cursor_and_gap`].
    #[cfg(test)]
    pub(crate) fn advance_cursor(&self, session_id: &str, card_message_id: &str, cursor: &RenderedCursor) {
        self.advance_cursor_and_gap(session_id, card_message_id, cursor, None, &[], &[]);
    }

    /// Advance the Rendered Cursor AND settle the orphan gap in ONE record
    /// write (spec #561, review #569): two separate updates would leave a
    /// crash window between them — the cursor ahead of the gap — and the
    /// recovery would re-render gap content a card already showed. `gap` is
    /// `Some((frontier, complete))` when the confirmed body carried gap
    /// content: a partial coverage advances the gap's cursor (so a restart
    /// resumes after what a card showed and repeats nothing), and a body that
    /// reached the gap's end consumes the durable fact. Best-effort and
    /// atomic, like every record write.
    ///
    /// This is the **newest-now** form (issue #1186): the write is stamped as
    /// the newest cursor write the process has handed out, which is right for a
    /// body whose write was ACCEPTED here and now — the live PATCH's direct
    /// advance and a create that landed. A value carried from a STAGED body,
    /// whose confirmation may run after a newer body already wrote, uses
    /// [`Self::advance_staged_cursor_and_gap`] instead.
    pub(crate) fn advance_cursor_and_gap(
        &self,
        session_id: &str,
        card_message_id: &str,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) {
        self.write_cursor_and_gap(
            next_cursor_stage(),
            session_id,
            card_message_id,
            cursor,
            gap,
            shown,
            delivered,
        );
    }

    /// [`Self::advance_cursor_and_gap`] for a body this chain STAGED (spec #561,
    /// issue #1186): the stamp is the body's own, so the record refuses the
    /// write when a newer body — the accepted live PATCH's direct advance
    /// included — has already overtaken it. The body did deliver its endings
    /// either way, and those still land.
    #[allow(clippy::too_many_arguments)] // issue #1049: the confirmed write's whole fixture
    pub(crate) fn advance_staged_cursor_and_gap(
        &self,
        session_id: &str,
        card_message_id: &str,
        stage: u64,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) {
        self.write_cursor_and_gap(stage, session_id, card_message_id, cursor, gap, shown, delivered);
    }

    /// The one write both forms share: the record keeps the newest stamp it was
    /// written with — even a write that changes no value re-affirms it, or a
    /// stage minted before it could resurrect its own — and a stamped write it
    /// has already overtaken moves neither the cursor nor the gap — skipped
    /// together on purpose, because the gap is that body's coverage of the same
    /// write, and an overtaken body reached no further than the one that won. The
    /// comparison lives here, inside the one lock that also writes, because the
    /// direct advance and a staged confirmation are two writers and only this
    /// section orders them.
    #[allow(clippy::too_many_arguments)] // issue #1049: the confirmed write's whole fixture
    fn write_cursor_and_gap(
        &self,
        stage: u64,
        session_id: &str,
        card_message_id: &str,
        cursor: &RenderedCursor,
        gap: Option<(&CursorFrontier, bool)>,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
    ) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let mut cursor_change = false;
        let mut superseded = false;
        match state.records.get_mut(&client, session_id) {
            Some(card) if card.card_message_id == card_message_id => {
                // The durable guard (issue #1186): a stamp older than the
                // record's own is a body the record has already overtaken.
                superseded = card.cursor_stage.is_some_and(|written| stage < written);
                if !superseded {
                    let cursor_current = card.cursor.as_ref() == Some(cursor);
                    let gap_change = match (card.pending_gap.as_mut(), gap) {
                        (Some(recorded), Some((frontier, complete))) => {
                            if complete {
                                card.pending_gap = None;
                                true
                            } else if recorded.cursor.frontier.as_ref() == Some(frontier) {
                                false
                            } else {
                                recorded.cursor.frontier = Some(frontier.clone());
                                true
                            }
                        }
                        _ => false,
                    };
                    if !cursor_current || gap_change {
                        card.cursor = Some(cursor.clone());
                        cursor_change = true;
                    }
                    // An accepted write re-affirms the record's position at its
                    // own stamp even when it changed NOTHING (the cursor equal,
                    // the gap settled): every stage minted before it is
                    // superseded by it, so a late confirmation cannot resurrect
                    // its own. In-memory only, so this needs no record write.
                    card.cursor_stage = Some(stage);
                }
            }
            // No record naming this card: the cursor and the gap are
            // record-scoped, so their advance is dropped exactly as before (a
            // confirmation for a record that moved on). The body's rendered
            // marks are SESSION-scoped and still land below — they outlive the
            // record, like the Wake Watermark.
            _ => {}
        }
        // The body's completion entries ride the SAME write as the cursor and
        // the gap it confirmed (ADR-0080): a crash between two writes would
        // leave the card having shown the entry with its bit still owed, and a
        // restart would re-post it. Its Compaction revisions ride the same write
        // (issue #1049) — session-scoped, so they land even when the record
        // moved on, because the body DID deliver.
        let shown_change = push_shown(&mut state, session_id, shown);
        let delivered_change = push_delivered_compactions(&mut state, session_id, delivered, superseded);
        if !cursor_change && !shown_change && !delivered_change {
            return;
        }
        self.write(&state);
    }

    /// Mark that `card_message_id`'s waiting ending was already PATCHed, so
    /// the reap does not repeat it every tick. In-memory only: a restart
    /// re-PATCHes once, which is idempotent. Returns whether the record still
    /// names that card (a stale mark for a replaced card is dropped).
    pub(crate) fn mark_waiting_reaped(&self, session_id: &str, card_message_id: &str) -> bool {
        self.set_reap_flag(session_id, card_message_id, |card| card.waiting_reaped = true)
    }

    /// Mark that `card_message_id`'s projection already attempted its successor
    /// create in this process life (spec #561, review #569): Feishu has no
    /// idempotency key (ADR-0067), so the create is single-shot — a later pass
    /// must state-repair the old card instead of re-posting a successor that
    /// may already have landed. In-memory only; a record rewritten for a new
    /// card starts unmarked. Returns whether the record still names that card.
    pub(crate) fn mark_projection_attempted(&self, session_id: &str, card_message_id: &str) -> bool {
        self.set_reap_flag(session_id, card_message_id, |card| {
            card.projection_attempted = true
        })
    }

    /// Persist the projection's write-ahead intent BEFORE its successor create
    /// (spec #561, review #569): a process that dies between the create and the
    /// takeover's re-point leaves this durable single-shot fact behind, so the
    /// next life treats the create as ambiguous and never re-posts. Scoped to
    /// the record naming `card_message_id`: a later re-point rewrites the
    /// record, which starts unmarked.
    pub(crate) fn note_projection_intent(&self, session_id: &str, card_message_id: &str) -> bool {
        self.set_projection_intent(session_id, card_message_id, true)
    }

    /// Clear the write-ahead intent once a DEFINITE non-delivery proves the
    /// platform created no message, so a later pass or restart may retry
    /// (spec #561, review #569). Scoped to the record naming `card_message_id`,
    /// exactly like [`Self::note_projection_intent`].
    pub(crate) fn clear_projection_intent(&self, session_id: &str, card_message_id: &str) -> bool {
        self.set_projection_intent(session_id, card_message_id, false)
    }

    /// The shared body of the write-ahead intent's set/clear: apply it while
    /// the record still names `card_message_id` and persist the change. A value
    /// already current is left alone, so repeated notes never rewrite the file.
    /// Returns whether the record was the named one.
    fn set_projection_intent(&self, session_id: &str, card_message_id: &str, intent: bool) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        match state.records.get_mut(&client, session_id) {
            Some(card) if card.card_message_id == card_message_id => {
                if card.projection_intent != intent {
                    card.projection_intent = intent;
                    self.write(&state);
                }
                true
            }
            _ => false,
        }
    }

    /// Persist the orphan gap a takeover owes (spec #561, review #569), scoped
    /// to the record naming `card_message_id`: the fresh Turn's failed seed and
    /// a carried predecessor's gap both record it here, so a restart renders
    /// exactly the gap and nothing the old cards already showed.
    pub(crate) fn note_pending_gap(&self, session_id: &str, card_message_id: &str, gap: &PendingGap) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        match state.records.get_mut(&client, session_id) {
            Some(card) if card.card_message_id == card_message_id => {
                if card.pending_gap.as_ref() != Some(gap) {
                    card.pending_gap = Some(gap.clone());
                    self.write(&state);
                }
                true
            }
            _ => false,
        }
    }

    /// Set `flag` on the record naming `card_message_id` — the shared body of
    /// the record-scoped flag mutations (the reap's one-per-life marks). Returns
    /// whether the record still names that card (a stale mutation for a
    /// replaced card is dropped).
    fn set_reap_flag(
        &self,
        session_id: &str,
        card_message_id: &str,
        flag: impl FnOnce(&mut ChainRecord),
    ) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        match state.records.get_mut(&client, session_id) {
            Some(card) if card.card_message_id == card_message_id => {
                flag(card);
                true
            }
            _ => false,
        }
    }

    /// The session's mark, when one exists — the Fresh path's gate: a Wake at
    /// or below it was already announced.
    pub(crate) fn announced(&self, session_id: &str) -> Option<WakeMark> {
        let state = self.lock();
        let client = state.client_id.clone();
        state.announcements.get(&client, session_id).cloned()
    }

    /// Advance the session's mark to `(wake_id, created_ms)` and persist, when
    /// strictly newer than the current one. Best-effort: a failed write leaves
    /// the in-memory mark advanced (the next advance retries the file), which
    /// suppresses at most the announcement whose write raced the crash — the
    /// same duplicate-over-loss trade the drain itself makes.
    pub(crate) fn advance(&self, session_id: &str, wake_id: &str, created_ms: i64) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        if state
            .announcements
            .get(&client, session_id)
            .is_some_and(|mark| mark.created_ms >= created_ms)
        {
            return;
        }
        state.announcements.insert(
            &client,
            session_id,
            WakeMark {
                wake_id: wake_id.to_string(),
                created_ms,
            },
        );
        self.write(&state);
    }

    /// Record the endings a DELIVERED card write carried, for the one landed
    /// body with no record write to ride (ADR-0080) — a projection takeover
    /// whose armed session a fresh Turn replaced meanwhile. The delivered
    /// body's endings normally ride [`Self::advance_cursor_and_gap`] /
    /// [`Self::track_carrying_cursor`], so they land in the SAME write as the
    /// cursor they were confirmed with; this plain form is that path's
    /// fallback, session-scoped like the endings themselves. Returns whether
    /// anything changed.
    pub(crate) fn record_shown(
        &self,
        session_id: &str,
        shown: &[EndingKey],
        delivered: &[DeliveredCompaction],
        stage_id: Option<u64>,
    ) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let session = resolved_session(&state, session_id);
        // A lost-stage confirmation may describe an older body: the record's
        // cursor stage is the newest body it accepted, so an older terminal must
        // not overwrite a newer one.
        let superseded = stage_id
            .zip(
                state
                    .records
                    .get(&client, &session)
                    .and_then(|record| record.cursor_stage),
            )
            .is_some_and(|(stage, written)| stage < written);
        if push_shown(&mut state, session_id, shown)
            | push_delivered_compactions(&mut state, session_id, delivered, superseded)
        {
            self.write(&state);
            return true;
        }
        false
    }

    /// Record one **Task Ending** (ADR-0080), resolving its run first — an exact
    /// run id; else an exact Wake id already on a record; else the NEWEST record
    /// naming any other id the writer holds; else a fresh record keyed by the
    /// writer's own id — so two writers naming one run differently can never
    /// make two records for it. The first derivation of a class is the fact: a
    /// class the run already carries is not recorded again, and re-deriving it
    /// can never clear its shown bit. The run's ids all ride the resolved
    /// record. One synchronous Chain Record write where the ending is recorded —
    /// at derivation, or at a **Wake** completion entry's commit — the fact
    /// about the run rather than about the card that will show it. Returns
    /// whether the section changed.
    pub(crate) fn record_ending(&self, session_id: &str, run: &RunKey, ending: TaskEnding) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let session_id = resolved_session(&state, session_id);
        let records = state.endings.entry_mut(&client, &session_id);
        let changed = insert_ending(records, run, ending) | bound_run_records(&session_id, records);
        if changed {
            self.write(&state);
        }
        changed
    }

    /// Observe the run `held` names for a READ (ADR-0080): resolve it by the
    /// writers' own alias order and fold every id `held` carries into its record,
    /// in ONE critical section — the read-side half of "resolve before you mint".
    /// Because the resolve and the fold share this one lock, no writer can slip a
    /// mint between them: by the time any writer takes the section, the record
    /// already carries every id the read observed, so a writer holding only one
    /// of them resolves this record instead of minting a second one for one run.
    /// `false` when the section names no such run (an observation never mints) or
    /// when the durable tier is empty. One synchronous Chain Record write, only
    /// when an id was actually learned.
    pub(crate) fn observe_run(&self, session_id: &str, held: &RunKey) -> bool {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let session_id = resolved_session(&state, session_id);
        let (resolved, learned) = {
            let Some(records) = state.endings.get_mut(&client, &session_id) else {
                return false;
            };
            match resolve_run(records, held) {
                Some(index) => (true, absorb_run(&mut records[index], held)),
                None => (false, false),
            }
        };
        if learned {
            self.write(&state);
        }
        resolved
    }

    /// The newest ending clock the record for `held` carries, when a record
    /// exists: `Some(None)` is a record whose ending has no clock. A resumed
    /// run is contrasted against it (a newer start is a new generation, so an
    /// old ending must not suppress it), which is why this reads the clock
    /// rather than only "has an ending".
    pub(crate) fn run_ended_at(&self, session_id: &str, held: &RunKey) -> Option<(Option<i64>, Option<i64>)> {
        let state = self.lock();
        let client = state.client_id.clone();
        let session_id = resolved_session(&state, session_id);
        let records = state.endings.get(&client, &session_id)?;
        let index = resolve_run(records, held)?;
        let record = &records[index];
        let finished = record
            .endings
            .iter()
            .filter_map(|ending| ending.finished_at)
            .max();
        // An undated ending (a Lost child) still names the generation it
        // ended: the run's start, when the derivation captured it, lets a
        // resumed launch survive while the ended generation stays retired.
        let started = record
            .endings
            .iter()
            .filter_map(|ending| ending.identity.started_at)
            .max();
        Some((finished, started))
    }

    /// `session_id`'s run records, oldest first (ADR-0080) — the one read every
    /// ending consumer goes through. A session that recorded no ending answers
    /// empty.
    pub(crate) fn endings(&self, session_id: &str) -> Vec<TaskRunRecord> {
        let state = self.lock();
        let client = state.client_id.clone();
        let session_id = resolved_session(&state, session_id);
        state
            .endings
            .get(&client, &session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Persist the durable sections through the shared sidecar writer. The file
    /// is kept even when every section is empty: its presence is the one-time
    /// migration marker that stops [`Self::load`] folding the legacy files
    /// again (ADR-0069). The migration-only `rendered` field is
    /// `skip_serializing`, so the first write after a load drops the old
    /// section for good.
    pub(super) fn write(&self, state: &State) {
        #[cfg(test)]
        self.writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        sidecar::store(
            &self.path,
            "Chain Record",
            &ChainRecordFile {
                version: CHAIN_RECORD_FORMAT_VERSION,
                records: state.records.clone(),
                announcements: state.announcements.clone(),
                endings: state.endings.clone(),
                delivered: state.delivered.clone(),
                delivered_compactions: state.delivered_compactions.clone(),
                turn: state.turn.clone(),
            },
            false,
        );
    }

    /// Test-only: how often this store persisted its sidecar (spec #561's
    /// write-cost measurement). Reads the counter the test builds carry.
    #[cfg(test)]
    pub(crate) fn writes(&self) -> usize {
        self.writes.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The run lifecycle's durable seam (ADR-0111 §2): the Chain Record owns the
/// sidecar and the per-class dedup, and answers the owner through these three
/// questions.
impl RunEndingStore for ChainRecords {
    fn ended_at(&self, session_id: &str, run: &RunKey) -> Option<(Option<i64>, Option<i64>)> {
        self.run_ended_at(session_id, run)
    }

    fn record(&self, session_id: &str, run: &RunKey, ending: TaskEnding) -> bool {
        self.record_ending(session_id, run, ending)
    }

    fn owed(&self, session_id: &str) -> Vec<TaskRunRecord> {
        self.endings(session_id)
            .into_iter()
            .filter(TaskRunRecord::owes)
            .collect()
    }

    fn observe_run(&self, session_id: &str, held: &RunKey) -> bool {
        ChainRecords::observe_run(self, session_id, held)
    }

    /// The one mapping from a derived retirement to its durable ending: its
    /// class, its evidence, its clock and the identity a later read
    /// re-synthesizes the entry from. The label is the ledger's rule, which is
    /// why it lives here (the owner is neutral).
    fn record_retirement(
        &self,
        session_id: &str,
        retirement: &crate::backend::TaskRetirement,
        input: Option<&serde_json::Value>,
    ) -> bool {
        use crate::backend::TaskRetirementEnding;
        let evidence = match &retirement.ending {
            TaskRetirementEnding::Ended(end) => TaskEndingEvidence::Ended(end.as_str().to_string()),
            TaskRetirementEnding::Lost => TaskEndingEvidence::Lost,
            TaskRetirementEnding::ChildEnded => TaskEndingEvidence::ChildEnded,
            // The client's own word is a process-local statement: the durable
            // record keeps the evidence class (ADR-0080), never a new variant an
            // older build could not deserialize.
            TaskRetirementEnding::ClientFailed | TaskRetirementEnding::ClientCancelled => {
                TaskEndingEvidence::ChildEnded
            }
            TaskRetirementEnding::Cleaned => {
                return self.record(
                    session_id,
                    &RunKey::of_launch(&retirement.task),
                    TaskEnding {
                        class: TaskEndingClass::Cleanup,
                        state: TaskEndingState::Owed,
                        finished_at: retirement.finished_at,
                        evidence: None,
                        identity: crate::bridge::tasks::identity_of_task(
                            &retirement.task,
                            input,
                            retirement.label.as_deref(),
                        ),
                    },
                );
            }
        };
        self.record(
            session_id,
            &RunKey::of_launch(&retirement.task),
            TaskEnding {
                class: TaskEndingClass::Evidence,
                state: TaskEndingState::Owed,
                finished_at: retirement.finished_at,
                evidence: Some(evidence),
                identity: crate::bridge::tasks::identity_of_task(
                    &retirement.task,
                    input,
                    retirement.label.as_deref(),
                ),
            },
        )
    }
}

/// Drop `session_id`'s durable record once its terminal card's ending write
/// is **confirmed** (ADR-0063 amendment; the pre-0067 rule dropped it before
/// the PATCH). A terminal card whose newest write failed recoverably is
/// still owed a Pending Card Update (ADR-0067), so its record stays: this
/// life's drain, or the next restart's reap, repairs the card and the reap
/// cleans the record once the write confirmed. A yielded `Waiting` card
/// keeps it (the reap settles its true end later) and a live card keeps it
/// (still owed). A card whose accumulator still holds an UNRENDERED orphan gap
/// keeps it too (spec #561, review #569): the durable fact on the record is the
/// only record of the tail that will land in it, so releasing it would strand
/// that tail.
/// Called after every ending PATCH in the flush path and by the
/// reap's same-card probe; the rule lives here, beside the record it releases.
pub(crate) async fn release_spent(cards: &CardsHandle, session_id: &str) {
    let card_message_id = {
        let Some(card) = cards.card(session_id).await else {
            return;
        };
        if !card.is_terminal() || card.owes_pending_gap() {
            return;
        }
        card.card_message_id().map(str::to_string)
    };
    if let Some(card_message_id) = card_message_id
        && cards.feishu.delivery().has_pending_card_update(&card_message_id)
    {
        return;
    }
    cards.chains.release(session_id);
}

#[cfg(test)]
mod tests {
    use super::super::turn::{TurnRecord, turn_admits_continue};
    use super::*;
    use crate::backend::runs::TaskEndingEvidence;
    use crate::backend::{CompactionStatus, Wake, WakeSource};
    use crate::backend::{MessageRole, MessageTime, SessionTranscript, TranscriptMessage};
    use crate::bridge::test_support::launch_task;

    const FILE: &str = "chain_records.json";

    /// The shown-bit read the test modules assert through — the production
    /// [`EndingFacts`] read over the store's own records, so the seam adds no
    /// second answer to "did a confirmed write show this ending?".
    impl ChainRecords {
        pub(crate) fn ending_shown(&self, session_id: &str, run: &RunKey, class: TaskEndingClass) -> bool {
            EndingFacts::new(self.endings(session_id)).shown(run, class)
        }
    }

    /// [`ChainRecords::record_shown`]'s plain form, for the tests that stage a
    /// confirmed write directly rather than through a real card. `mark_shown`
    /// is the store's private helper, hence a distinct name.
    fn confirm_shown(chains: &ChainRecords, session_id: &str, shown: &[(RunKey, TaskEndingClass)]) -> bool {
        chains.record_shown(session_id, shown, &[], None)
    }

    /// The durable reply target (issue #580): a track sets it, a re-point
    /// without a new one carries it, and a new one wins — the fact the
    /// projection replies to after a restart.
    #[test]
    fn a_repoint_carries_or_overrides_the_reply_target() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.track(
            "ses_a",
            "om_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            Some("om_user_1"),
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").reply_to.as_deref(),
            Some("om_user_1")
        );

        chains.track("ses_a", "om_2", MessageId::new("msg_cola_1"), None, None, None);
        assert_eq!(
            chains.get("ses_a").expect("the record").reply_to.as_deref(),
            Some("om_user_1"),
            "a re-point that learns no new target keeps the one it had"
        );

        chains.track(
            "ses_a",
            "om_3",
            MessageId::new("msg_cola_2"),
            None,
            None,
            Some("om_user_2"),
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").reply_to.as_deref(),
            Some("om_user_2"),
            "a new target wins"
        );
    }

    /// The landing re-point (#582): `track_landing` writes the rung the create
    /// actually landed on IN THE SAME record write — `Some(id)` sets it, and a
    /// top-level landing clears it, which the carry-only `track` cannot
    /// express. The two-write window the old `clear_reply_to` left is gone.
    #[test]
    fn a_landing_track_sets_or_clears_the_reply_target_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.track(
            "ses_a",
            "om_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            Some("om_user_1"),
        );

        // A top-level landing clears the refused target in the same write.
        let writes = chains.writes();
        chains.track_landing(
            "ses_a",
            "om_2",
            MessageId::new("msg_cola_1"),
            None,
            None,
            None,
            &[],
            &[],
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").reply_to,
            None,
            "the top-level landing clears the target"
        );
        assert_eq!(
            chains.writes() - writes,
            1,
            "the clear rides the re-point's OWN write — never a second one a crash could lose"
        );

        // A reply-rung landing sets its own target.
        let writes = chains.writes();
        chains.track_landing(
            "ses_a",
            "om_3",
            MessageId::new("msg_cola_1"),
            None,
            None,
            Some("om_user_2"),
            &[],
            &[],
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").reply_to.as_deref(),
            Some("om_user_2"),
            "the reply landing records its rung"
        );
        assert_eq!(chains.writes() - writes, 1, "the set is one write too");
    }

    /// [`a_landing_track_sets_or_clears_the_reply_target_atomically`] for the
    /// cursor-carrying landing: the confirmed cursor and the cleared target
    /// ride ONE write.
    #[test]
    fn a_landing_cursor_track_clears_the_reply_target_in_the_same_write() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.track(
            "ses_a",
            "om_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            Some("om_user_1"),
        );
        let writes = chains.writes();
        chains.track_carrying_cursor_landing(
            "ses_a",
            "om_2",
            MessageId::new("msg_cola_1"),
            None,
            None,
            None,
            &RenderedCursor::default(),
            None,
            &[],
            &[],
        );
        let record = chains.get("ses_a").expect("the record");
        assert_eq!(record.reply_to, None, "the landing cleared the target");
        assert!(
            record.cursor.is_some(),
            "the confirmed cursor rode the same write"
        );
        assert_eq!(
            chains.writes() - writes,
            1,
            "cursor confirm + rung clear are ONE write"
        );
    }

    /// The orphan gap is chain-level (spec #561, review #569): a re-point —
    /// a split continuation, a Wake continuation, a fresh Turn's takeover —
    /// carries the owed tail, a confirmed partial body advances it, and only a
    /// body that reached the gap's end consumes it.
    #[test]
    fn the_pending_gap_persists_advances_and_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_old",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        let gap = PendingGap {
            cursor: RenderedCursor::default(),
            anchor: TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: 1_000,
            },
            bound: Some(MessageId::new("msg_cola_2")),
        };
        assert!(chains.note_pending_gap("ses_a", "om_old", &gap));
        assert_eq!(
            ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the reloaded record")
                .pending_gap,
            Some(gap.clone()),
            "the gap survives a restart"
        );

        chains.track_carrying_cursor(
            "ses_a",
            "om_new",
            MessageId::new("msg_cola_2"),
            Some(2_000),
            None,
            None,
            &RenderedCursor::default(),
            None,
            &[],
            &[],
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").pending_gap,
            Some(gap.clone()),
            "a projection's re-point carries the gap"
        );

        let frontier = CursorFrontier {
            message_id: MessageId::new("msg_a_1000"),
            part_index: 0,
            kind: CursorPartKind::Text,
            started_at: Some(1_500),
            delivered_chars: 5,
            prefix_digest: Some(cursor_prefix_digest("尾巴")),
        };
        // A confirmed body that stopped mid-gap: the production one-write
        // confirmation advances the cursor and the gap's cursor together
        // (spec #561, review #569).
        let body = RenderedCursor {
            frontier: Some(frontier.clone()),
            ..RenderedCursor::default()
        };
        chains.advance_cursor_and_gap("ses_a", "om_new", &body, Some((&frontier, false)), &[], &[]);
        assert_eq!(
            chains
                .get("ses_a")
                .expect("the record")
                .pending_gap
                .expect("the gap stays owed")
                .cursor
                .frontier,
            Some(frontier.clone()),
            "a partial body advances the gap's cursor"
        );

        chains.track(
            "ses_a",
            "om_third",
            MessageId::new("msg_cola_3"),
            Some(3_000),
            None,
            None,
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").pending_gap,
            Some(PendingGap {
                cursor: RenderedCursor {
                    frontier: Some(frontier.clone()),
                    ..RenderedCursor::default()
                },
                ..gap.clone()
            }),
            "an ordinary re-point carries the advanced gap"
        );

        chains.advance_cursor_and_gap("ses_a", "om_third", &body, Some((&frontier, true)), &[], &[]);
        assert!(
            ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the reloaded record")
                .pending_gap
                .is_none(),
            "the body that reached the gap's end consumes it"
        );
        chains.track(
            "ses_a",
            "om_fourth",
            MessageId::new("msg_cola_4"),
            Some(4_000),
            None,
            None,
        );
        assert!(
            chains.get("ses_a").expect("the record").pending_gap.is_none(),
            "a consumed gap does not come back on a re-point"
        );
    }

    /// The projection's write-ahead intent (spec #561, review #569) persists
    /// across a restart, clears on demand, and is scoped to the record's card:
    /// a re-point (or a clear naming another card) never touches a newer
    /// generation.
    #[test]
    fn the_projection_intent_persists_clears_and_stays_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_old",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );

        assert!(chains.note_projection_intent("ses_a", "om_old"));
        assert!(
            chains.get("ses_a").expect("the record").projection_intent,
            "the intent is set in memory"
        );
        assert!(
            ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the reloaded record")
                .projection_intent,
            "the intent survives a restart"
        );
        assert!(
            !chains.clear_projection_intent("ses_a", "om_other"),
            "a clear for another card never touches this record"
        );
        assert!(chains.get("ses_a").expect("the record").projection_intent);
        assert!(chains.clear_projection_intent("ses_a", "om_old"));
        assert!(
            !ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the reloaded record")
                .projection_intent,
            "the clear persists"
        );

        // A re-point CARRIES the unresolved intent (spec #561, review #569):
        // the create it marked may have landed, and a takeover that erased the
        // mark would let a later restart post that tail again.
        assert!(chains.note_projection_intent("ses_a", "om_old"));
        chains.track(
            "ses_a",
            "om_new",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert!(
            ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the re-pointed record")
                .projection_intent,
            "a re-point carries the unresolved intent"
        );
        // The landed create's late-card collect consumes it on the winning
        // chain, whatever card that chain now names.
        assert!(chains.clear_projection_intent_any("ses_a"));
        assert!(
            !ChainRecords::load(path)
                .get("ses_a")
                .expect("the record")
                .projection_intent,
            "the consumed intent stays consumed"
        );
        assert!(
            !chains.clear_projection_intent_any("ses_a"),
            "consuming an absent intent writes nothing"
        );
    }

    #[test]
    fn track_persists_and_reloads_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());

        assert_eq!(
            chains.track(
                "ses_a",
                "om_card_1",
                MessageId::new("msg_cola_1"),
                Some(1_000),
                None,
                None
            ),
            None
        );
        chains.track(
            "ses_b",
            "om_card_2",
            MessageId::new("msg_cola_2"),
            None,
            None,
            None,
        );

        let reloaded = ChainRecords::load(path.clone());
        assert_eq!(
            reloaded.get("ses_a"),
            Some(ChainRecord::new(
                "om_card_1",
                MessageId::new("msg_cola_1"),
                Some(1_000)
            ))
        );
        assert_eq!(
            reloaded.get("ses_b"),
            Some(ChainRecord::new("om_card_2", MessageId::new("msg_cola_2"), None))
        );
        assert_eq!(reloaded.get("ses_c"), None);

        // Re-tracking returns the previous record and keeps one per session.
        let previous = chains.track(
            "ses_a",
            "om_card_3",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert_eq!(
            previous,
            Some(ChainRecord::new(
                "om_card_1",
                MessageId::new("msg_cola_1"),
                Some(1_000)
            ))
        );
        assert_eq!(
            ChainRecords::load(path.clone()).get("ses_a"),
            Some(ChainRecord::new(
                "om_card_3",
                MessageId::new("msg_cola_1"),
                Some(1_000)
            ))
        );

        // Releasing the last record keeps the file (the migration marker) but
        // drops the records themselves.
        chains.release("ses_a");
        chains.release("ses_b");
        assert!(path.exists(), "the Chain Record file is kept when empty");
        assert_eq!(chains.entries().len(), 0);
        assert_eq!(ChainRecords::load(path).entries().len(), 0);
    }

    /// The release entry is the one removal: the record is gone from memory and
    /// stays gone across a reload (a later load cannot resurrect it from the
    /// file).
    #[test]
    fn release_removes_the_record_and_persists_across_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );

        chains.release("ses_a");
        chains.release("ses_missing");
        assert_eq!(chains.get("ses_a"), None);
        assert_eq!(
            ChainRecords::load(path).get("ses_a"),
            None,
            "the removal persists across a reload"
        );
    }

    /// The Session's delivered position outlives the chain's record (ADR-0082
    /// §3): a terminal card's release hands the record's CONFIRMED Rendered Cursor
    /// to the session-scoped fact, so the next Turn — a card on a NEW chain, its
    /// record cursorless — still knows what a card already surfaced. A record
    /// that never confirmed anything hands nothing over: the Session's next card
    /// must stay free to surface its first Compaction. Session-scoped like the
    /// announcement and the run records, the fact persists across a reload and
    /// follows a recreated Session id.
    #[test]
    fn release_hands_the_delivered_position_to_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let frontier = CursorFrontier {
            message_id: MessageId::new("msg_a_3000"),
            part_index: 0,
            kind: CursorPartKind::Text,
            started_at: Some(3_000),
            delivered_chars: 5,
            prefix_digest: Some(cursor_prefix_digest("回答。")),
        };
        let cursor = RenderedCursor {
            frontier: Some(frontier),
            live_calls: Default::default(),
        };
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.advance_cursor("ses_a", "om_card_1", &cursor);
        assert_eq!(
            chains.delivered("ses_a"),
            None,
            "the fact is the release's handover, never a second copy of the record"
        );

        chains.release("ses_a");
        assert_eq!(
            chains.delivered("ses_a"),
            Some(MessageId::new("msg_a_3000")),
            "the confirmed frontier survives the chain's release"
        );
        assert_eq!(
            ChainRecords::load(path.clone()).delivered("ses_a"),
            Some(MessageId::new("msg_a_3000")),
            "and persists across a reload"
        );

        // A later chain that confirmed nothing of its own, released too, keeps
        // the fact: a cursorless record hands over nothing rather than clearing
        // it.
        chains.track(
            "ses_a",
            "om_card_2",
            MessageId::new("msg_cola_2"),
            Some(4_000),
            None,
            None,
        );
        chains.release("ses_a");
        assert_eq!(
            chains.delivered("ses_a"),
            Some(MessageId::new("msg_a_3000")),
            "a cursorless record hands over nothing"
        );

        chains.rename("ses_a", "ses_fresh");
        assert_eq!(chains.delivered("ses_a"), None);
        assert_eq!(
            chains.delivered("ses_fresh"),
            Some(MessageId::new("msg_a_3000")),
            "the recreated id names the same Session"
        );
        assert_eq!(
            chains.delivered("ses_never_tracked"),
            None,
            "a Session nothing was released for has surfaced nothing"
        );
    }

    /// [`ChainRecords::release_if_card`] releases only the record that still
    /// names the card: a chain that moved on — a fresh Turn taking the session
    /// over, review #569 — keeps its record.
    #[test]
    fn release_if_card_drops_only_the_record_naming_that_card() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );

        assert!(
            !chains.release_if_card("ses_a", "om_stale"),
            "another card's record is never released"
        );
        assert_eq!(
            chains.get("ses_a").expect("the record survives").card_message_id,
            "om_card_1"
        );

        assert!(
            chains.release_if_card("ses_a", "om_card_1"),
            "the record naming the settled card is released"
        );
        assert_eq!(chains.get("ses_a"), None);
        assert_eq!(
            ChainRecords::load(path).get("ses_a"),
            None,
            "the guarded removal persists across a reload"
        );
    }

    #[test]
    fn rename_rekeys_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_old",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );

        chains.rename("ses_old", "ses_fresh");
        assert_eq!(chains.get("ses_old"), None);
        assert_eq!(
            ChainRecords::load(path).get("ses_fresh"),
            Some(ChainRecord::new(
                "om_card_1",
                MessageId::new("msg_cola_1"),
                Some(1_000)
            ))
        );
    }

    /// A 404 recreate names the same logical Session: its announcement moves
    /// with the record, so the fresh id cannot re-announce a Wake the old id
    /// already showed.
    #[test]
    fn rename_rekeys_the_announcement_with_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_old",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.advance("ses_old", "msg_wake_1", 1_000);

        chains.rename("ses_old", "ses_fresh");
        let reloaded = ChainRecords::load(path);
        assert_eq!(
            reloaded.announced("ses_fresh"),
            Some(WakeMark {
                wake_id: "msg_wake_1".into(),
                created_ms: 1_000,
            })
        );
        assert_eq!(reloaded.announced("ses_old"), None);
    }

    #[test]
    fn a_corrupt_or_missing_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(ChainRecords::load(path.clone()).get("ses_a"), None);

        std::fs::write(&path, "not json").unwrap();
        let chains = ChainRecords::load(path.clone());
        assert_eq!(chains.get("ses_a"), None, "a corrupt file reads as empty");
        // The next write replaces the corrupt file with a valid one.
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert_eq!(
            ChainRecords::load(path).get("ses_a"),
            Some(ChainRecord::new(
                "om_card_1",
                MessageId::new("msg_cola_1"),
                Some(1_000)
            ))
        );
    }

    /// The waiting mark is in-memory only: it survives the record's own life
    /// but never persists, and it only ever marks the card the record names.
    #[test]
    fn the_waiting_mark_is_in_memory_and_card_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );

        assert!(!chains.mark_waiting_reaped("ses_a", "om_other"));
        assert!(!chains.get("ses_a").unwrap().waiting_reaped);
        assert!(chains.mark_waiting_reaped("ses_a", "om_card_1"));
        assert!(chains.get("ses_a").unwrap().waiting_reaped);

        // A reload (a restart) forgets it; a rewrite (a new live card) resets it.
        assert!(
            !ChainRecords::load(path.clone())
                .get("ses_a")
                .unwrap()
                .waiting_reaped
        );
        chains.track(
            "ses_a",
            "om_card_2",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert!(!chains.get("ses_a").unwrap().waiting_reaped);
    }

    /// The stored directory round-trips (the reap's V1 route); an empty string
    /// is unknown, exactly like `None`.
    #[test]
    fn the_directory_round_trips_and_an_empty_one_reads_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            Some("/work"),
            None,
        );
        chains.track(
            "ses_b",
            "om_card_2",
            MessageId::new("msg_cola_2"),
            None,
            Some(""),
            None,
        );

        let reloaded = ChainRecords::load(path);
        assert_eq!(reloaded.get("ses_a").unwrap().directory.as_deref(), Some("/work"));
        assert_eq!(reloaded.get("ses_b").unwrap().directory, None);
    }

    #[test]
    fn the_anchor_travels_only_once_its_server_time_is_known() {
        let anchorless = ChainRecord::new("om_card_1", MessageId::new("msg_cola_1"), None);
        assert_eq!(anchorless.anchor(), None);
        let anchored = ChainRecord::new("om_card_1", MessageId::new("msg_cola_1"), Some(1_000));
        assert_eq!(
            anchored.anchor(),
            Some(TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: 1_000,
            })
        );
    }

    #[test]
    fn advance_persists_and_reloads_the_newest_mark() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());

        chains.advance("ses_a", "msg_wake_1", 1_000);
        // Older or equal sends do not move the mark.
        chains.advance("ses_a", "msg_wake_0", 900);
        chains.advance("ses_a", "msg_wake_1b", 1_000);
        chains.advance("ses_b", "msg_wake_2", 2_000);

        let reloaded = ChainRecords::load(path);
        assert_eq!(
            reloaded.announced("ses_a"),
            Some(WakeMark {
                wake_id: "msg_wake_1".into(),
                created_ms: 1_000,
            })
        );
        assert_eq!(
            reloaded.announced("ses_b"),
            Some(WakeMark {
                wake_id: "msg_wake_2".into(),
                created_ms: 2_000,
            })
        );
        assert_eq!(reloaded.announced("ses_c"), None);
    }

    /// The two sections have independent lifetimes: removing a Session's
    /// record leaves its announcement in place.
    #[test]
    fn the_announcements_outlive_the_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.advance("ses_a", "msg_wake_1", 1_000);

        chains.release("ses_a");
        let reloaded = ChainRecords::load(path);
        assert_eq!(reloaded.get("ses_a"), None);
        assert_eq!(
            reloaded.announced("ses_a"),
            Some(WakeMark {
                wake_id: "msg_wake_1".into(),
                created_ms: 1_000,
            }),
            "the announcement is not removed with the record"
        );
    }

    /// ADR-0080: the durable Task Endings are recorded once per class, persist
    /// across a reload, are session-scoped, and — like the announcement —
    /// outlive the record they were written beside, because the whole point is
    /// the NEXT life's read. (The shared bound's eviction is pinned by
    /// [`the_bound_evicts_an_unowed_record_and_never_an_owed_one`].)
    #[test]
    fn endings_persist_are_idempotent_and_outlive_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        for session in ["ses_a", "ses_b"] {
            chains.track(
                session,
                format!("om_card_{session}"),
                MessageId::new("msg_cola_1"),
                Some(1_000),
                None,
                None,
            );
        }
        let run_a = RunKey::of_launch(&launch_task("call_1", None, None));
        let run_b = RunKey::of_launch(&launch_task("call_2", None, None));
        // A class recorded twice is stored once.
        for _ in 0..2 {
            chains.record_ending(
                "ses_a",
                &run_a,
                TaskEnding::owed(TaskEndingClass::Evidence, identity("a")),
            );
        }
        chains.record_ending(
            "ses_a",
            &run_b,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("b")),
        );

        let reloaded = ChainRecords::load(path.clone());
        assert_eq!(
            reloaded.endings("ses_a").len(),
            2,
            "one record per run, in arrival order"
        );
        assert_eq!(
            classes(&reloaded.endings("ses_a")[0]),
            vec![TaskEndingClass::Evidence],
            "a class recorded twice is stored once"
        );
        assert!(
            reloaded.endings("ses_b").is_empty(),
            "another session is untouched"
        );

        chains.release("ses_a");
        assert_eq!(
            classes(&ChainRecords::load(path).endings("ses_a")[0]),
            vec![TaskEndingClass::Evidence],
            "the ending is not removed with the record"
        );
    }

    /// ADR-0080 (CI gate): the owed mirror is keyed by the CARD — whose id is
    /// stable across a Session's replace, remove and re-key — so nothing about a
    /// card accumulator can drop it; a newer failure for the same card supersedes
    /// the older entry, a rename re-keys the Session it names, and an exact clear
    /// (not a stale one) drops it. A delivery the drain confirms flips the
    /// ending's shown bit under the RECREATED id, never the dead one.
    #[test]
    fn owed_endings_are_card_keyed_and_follow_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let delivered = staged("call_1", TaskEndingClass::Evidence);
        let superseded = staged("call_3", TaskEndingClass::Evidence);
        let confirmed = staged("call_4", TaskEndingClass::Evidence);
        for (run, class) in [&delivered, &superseded, &confirmed] {
            chains.record_ending("ses_1", run, TaskEnding::owed(*class, identity("a command")));
        }

        chains.note_owed_rendered("om_a", "ses_1", 3, 1, std::slice::from_ref(&delivered), &[]);
        chains.note_owed_rendered(
            "om_b",
            "ses_1",
            4,
            2,
            &[staged("call_2", TaskEndingClass::Evidence)],
            &[],
        );
        // A newer failure for the same card supersedes the older entry.
        chains.note_owed_rendered("om_a", "ses_1", 9, 3, std::slice::from_ref(&superseded), &[]);
        let mut owed = chains.owed_rendered();
        owed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(owed.len(), 2);
        assert_eq!(
            owed[0],
            (
                "om_a".to_string(),
                OwedRendered {
                    session_id: "ses_1".to_string(),
                    seq: 9,
                    stage_id: 3,
                    shown: vec![superseded.clone()],
                    rendered_compactions: Vec::new(),
                }
            ),
            "a newer failure for the same card replaces the older entry"
        );

        // A rename re-keys the Session the mirror names.
        chains.rename("ses_1", "ses_2");
        assert!(
            chains
                .owed_rendered()
                .iter()
                .all(|(_, owed)| owed.session_id == "ses_2"),
            "a recreated Session id moves the owed mirror with it"
        );
        // A writer that captured the OLD id — a PATCH accepted after the rename —
        // flips the bit under the recreated Session, never the dead one.
        chains.record_shown("ses_1", std::slice::from_ref(&delivered), &[], None);
        assert!(
            chains.ending_shown("ses_2", &delivered.0, TaskEndingClass::Evidence),
            "a stale id resolves through the rename"
        );

        // A stale clear is a no-op; the exact sequence drops the entry.
        chains.clear_owed_rendered("om_a", 3);
        assert!(chains.owed_rendered().iter().any(|(card, _)| card == "om_a"));
        chains.clear_owed_rendered("om_a", 9);
        assert!(!chains.owed_rendered().iter().any(|(card, _)| card == "om_a"));

        // A delivery confirmed AFTER a rename flips the bit under the NEW id and
        // drops the mirror, in one operation (a rename can never split the two).
        chains.note_owed_rendered("om_c", "ses_2", 5, 4, std::slice::from_ref(&confirmed), &[]);
        chains.rename("ses_2", "ses_3");
        let (session, shown) = chains
            .confirm_owed_rendered("om_c", 5)
            .expect("the owed entry confirms");
        assert_eq!(session, "ses_3", "the delivery honors the rename");
        assert_eq!(shown, vec![confirmed.clone()]);
        assert!(
            chains.ending_shown("ses_3", &confirmed.0, TaskEndingClass::Evidence),
            "the delivered ending's bit lands under the recreated id"
        );
        assert!(!chains.owed_rendered().iter().any(|(card, _)| card == "om_c"));

        // In-memory only: a reload never carries an owed mirror.
        assert!(ChainRecords::load(path).owed_rendered().is_empty());
    }

    /// Issue #671 (CI gate): the re-key forwarding follows a LONG chain of
    /// recreates — no fixed depth cap — so a stale writer still lands under the
    /// current id; the visited set only stops a corrupt cycle.
    #[test]
    fn the_endings_follow_a_long_rename_chain() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        for i in 0..40 {
            chains.rename(&format!("ses_{i}"), &format!("ses_{}", i + 1));
        }
        let run = RunKey::of_launch(&launch_task("call_1", None, None));
        chains.record_ending(
            "ses_0",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("a")),
        );
        assert_eq!(
            classes(&chains.endings("ses_40")[0]),
            vec![TaskEndingClass::Evidence],
            "a stale id resolves through the whole chain"
        );
    }

    /// Issue #671: a recreated session id names the same logical session, so
    /// the run records its earlier cards wrote move with the announcement — a
    /// retirement already shown must not replay under the new id.
    #[test]
    fn the_endings_follow_the_recreated_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_1", None, None));
        chains.record_ending(
            "ses_old",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("a")),
        );
        chains.rename("ses_old", "ses_new");

        let reloaded = ChainRecords::load(path);
        assert_eq!(
            classes(&reloaded.endings("ses_new")[0]),
            vec![TaskEndingClass::Evidence]
        );
        assert!(reloaded.endings("ses_old").is_empty());
    }

    /// ADR-0080: a confirmed body flips its endings' shown bits in the SAME
    /// write as its cursor — and they still land when the record no longer names
    /// that card, because the bit is session-scoped while the cursor is
    /// record-scoped. A run the section does not know is a no-op: a confirmation
    /// never mints a record.
    #[test]
    fn a_confirmed_body_flips_its_endings_shown_bits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        let one = staged("call_1", TaskEndingClass::Evidence);
        let two = staged("call_2", TaskEndingClass::Evidence);
        chains.record_ending("ses_a", &one.0, TaskEnding::owed(one.1, identity("one")));
        chains.record_ending("ses_a", &two.0, TaskEnding::owed(two.1, identity("two")));

        chains.advance_cursor_and_gap(
            "ses_a",
            "om_card_1",
            &RenderedCursor::default(),
            None,
            std::slice::from_ref(&one),
            &[],
        );
        assert!(
            ChainRecords::load(path.clone()).ending_shown("ses_a", &one.0, TaskEndingClass::Evidence),
            "the confirmed body's ending persists shown with its cursor"
        );

        // A confirmation for a record that moved on drops the cursor advance
        // (it is record-scoped) but still flips the bit.
        chains.release("ses_a");
        chains.advance_cursor_and_gap(
            "ses_a",
            "om_card_1",
            &RenderedCursor::default(),
            None,
            std::slice::from_ref(&two),
            &[],
        );
        assert!(
            ChainRecords::load(path).ending_shown("ses_a", &two.0, TaskEndingClass::Evidence),
            "the session-scoped shown bit survives the record's release"
        );

        // A confirmation naming a run the section does not know flips nothing.
        assert!(!confirm_shown(
            &chains,
            "ses_a",
            &[staged("call_unknown", TaskEndingClass::Evidence)]
        ));
    }

    /// ADR-0069's migration: without `chain_records.json`, the legacy sidecars
    /// are folded in once; afterwards they are never read again, so a record
    /// removed in the new store cannot be resurrected from the stale files.
    #[test]
    fn folds_the_legacy_sidecars_once_and_never_refolds_a_cleared_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            dir.path().join("live_cards.json"),
            r#"{"sessions":{"ses_a":{"card_message_id":"om_card_1","message_id":"msg_cola_1","created_ms":1000,"directory":"/work"}}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("wake_watermarks.json"),
            r#"{"sessions":{"ses_a":{"wake_id":"msg_wake_1","created_ms":1000}}}"#,
        )
        .unwrap();

        let chains = ChainRecords::load(path.clone());
        assert!(
            path.exists(),
            "the fold materializes the Chain Record file immediately"
        );
        assert_eq!(
            chains.get("ses_a"),
            Some(
                ChainRecord::new("om_card_1", MessageId::new("msg_cola_1"), Some(1_000))
                    .with_directory(Some("/work".into()))
            ),
            "the legacy record is folded in"
        );
        assert_eq!(
            chains.announced("ses_a"),
            Some(WakeMark {
                wake_id: "msg_wake_1".into(),
                created_ms: 1_000,
            }),
            "the legacy watermark is folded in"
        );

        // Clearing the folded record persists the new file; the stale legacy
        // record must not come back on the next load.
        chains.release("ses_a");
        assert!(path.exists());
        let reloaded = ChainRecords::load(path);
        assert_eq!(reloaded.get("ses_a"), None);
    }

    /// The fold settles the migration at the first load: the marker file is
    /// materialized then, so the legacy files can vanish before any later
    /// mutation without losing the folded facts.
    #[test]
    fn the_fold_materializes_the_marker_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let legacy = dir.path().join("live_cards.json");
        std::fs::write(
            &legacy,
            r#"{"sessions":{"ses_a":{"card_message_id":"om_card_1","message_id":"msg_cola_1"}}}"#,
        )
        .unwrap();

        let chains = ChainRecords::load(path.clone());
        assert!(path.exists(), "the first load writes the merged file");
        assert_eq!(chains.get("ses_a").unwrap().card_message_id, "om_card_1");

        // The legacy file is no longer needed; a restart reads only the new
        // file.
        std::fs::remove_file(&legacy).unwrap();
        let reloaded = ChainRecords::load(path);
        assert_eq!(reloaded.get("ses_a").unwrap().card_message_id, "om_card_1");
    }

    /// The Rendered Cursor (spec #561) round-trips on its record, advances
    /// only for the card the record names, and leaves with the record.
    #[test]
    fn the_rendered_cursor_round_trips_and_advances_only_the_named_card() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert_eq!(chains.cursor("ses_a"), None, "a fresh record is cursorless");

        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 2,
                kind: CursorPartKind::Text,
                started_at: Some(2_000),
                delivered_chars: 42,
                prefix_digest: Some(7),
            }),
            live_calls: ["call_1".to_string()].into_iter().collect(),
        };
        chains.advance_cursor("ses_a", "om_other", &cursor);
        assert_eq!(chains.cursor("ses_a"), None, "a stale write advances nothing");

        chains.advance_cursor("ses_a", "om_card_1", &cursor);
        assert_eq!(
            ChainRecords::load(path.clone()).cursor("ses_a"),
            Some(cursor.clone()),
            "the cursor persists across a reload"
        );

        chains.release("ses_a");
        assert_eq!(
            ChainRecords::load(path).cursor("ses_a"),
            None,
            "the cursor is released with the record"
        );
    }

    /// An accepted write supersedes every stage minted before it EVEN WHEN its
    /// cursor is the one the record already holds (issue #1186, the gate's
    /// finding on PR #1188): a transcript rewrite (ADR-0071) can land a body
    /// whose cursor equals the record's, and that accepted PATCH changed
    /// nothing to WRITE — but its stamp must still take, or a stage staged
    /// before it resurrects its own cursor on its late confirmation.
    #[test]
    fn an_accepted_write_that_changes_nothing_still_supersedes_an_older_stage() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        let text = |delivered_chars: usize| RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 0,
                kind: CursorPartKind::Text,
                started_at: Some(2_000),
                delivered_chars,
                prefix_digest: Some(7),
            }),
            ..RenderedCursor::default()
        };
        let (recorded, stage_cursor) = (text(42), text(7));

        chains.advance_cursor("ses_a", "om_card_1", &recorded);
        // Staged AFTER that write, so this stage is the newer of the two.
        let stage = next_cursor_stage();
        // An accepted PATCH re-affirms the very cursor the record holds, with
        // no gap riding it: nothing to write, everything to supersede.
        chains.advance_cursor_and_gap("ses_a", "om_card_1", &recorded, None, &[], &[]);
        // The late confirmation of the older body names its own stage.
        chains.advance_staged_cursor_and_gap("ses_a", "om_card_1", stage, &stage_cursor, None, &[], &[]);

        assert_eq!(
            chains.cursor("ses_a"),
            Some(recorded),
            "the accepted write supersedes the stage, so its cursor is never resurrected"
        );
    }

    /// A re-point within the chain (`track`) carries the cursor; a session
    /// with no previous record starts cursorless, and so does a record an
    /// older release wrote (no cursor field).
    #[test]
    fn track_carries_the_rendered_cursor_and_a_legacy_record_reads_cursorless() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 0,
                kind: CursorPartKind::Reasoning,
                started_at: None,
                delivered_chars: 7,
                prefix_digest: Some(7),
            }),
            live_calls: ["call_1".to_string()].into_iter().collect(),
        };
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.advance_cursor("ses_a", "om_card_1", &cursor);

        let previous = chains
            .track(
                "ses_a",
                "om_card_2",
                MessageId::new("msg_cola_1"),
                Some(1_000),
                None,
                None,
            )
            .expect("the re-point returns the previous record");
        assert_eq!(previous.cursor, Some(cursor.clone()));
        assert_eq!(
            chains.cursor("ses_a"),
            Some(cursor.clone()),
            "the split continuation's record inherits the chain's cursor"
        );

        chains.track(
            "ses_b",
            "om_card_3",
            MessageId::new("msg_cola_2"),
            None,
            None,
            None,
        );
        assert_eq!(
            chains.cursor("ses_b"),
            None,
            "a genuinely new chain starts cursorless"
        );

        // A record written without the cursor field (an older release) folds
        // in cursorless and can still be advanced by this life.
        std::fs::write(
            dir.path().join("legacy.json"),
            r#"{"records":{"ses_legacy":{"card_message_id":"om_card","message_id":"msg_cola_1"}},"announcements":{}}"#,
        )
        .unwrap();
        let legacy = ChainRecords::load(dir.path().join("legacy.json"));
        assert_eq!(legacy.cursor("ses_legacy"), None);
        assert_eq!(
            legacy.get("ses_legacy").unwrap().card_message_id,
            "om_card",
            "the legacy record still reads"
        );
    }

    /// The Compaction frontier kind (ADR-0082, ticket #722) round-trips
    /// through the sidecar like every other kind, and a sidecar written before
    /// the kind existed loads unchanged — no migration step, no error — with no
    /// compaction frontier to be had: for it, that record is cursorless.
    #[test]
    fn a_compaction_frontier_round_trips_and_a_pre_change_sidecar_reads_cursorless_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_card_1",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_comp"),
                part_index: 0,
                kind: CursorPartKind::Compaction,
                started_at: Some(3_000),
                delivered_chars: 0,
                prefix_digest: Some(cursor_prefix_digest("")),
            }),
            live_calls: Default::default(),
        };
        chains.advance_cursor("ses_a", "om_card_1", &cursor);
        assert_eq!(
            ChainRecords::load(path.clone()).cursor("ses_a"),
            Some(cursor),
            "the compaction frontier round-trips through the sidecar"
        );

        // A sidecar written before the kind existed: its newest delivered fact
        // is a text part, and no record could ever have named a compaction.
        std::fs::write(
            dir.path().join("legacy.json"),
            r#"{"records":{"ses_legacy":{"card_message_id":"om_card","message_id":"msg_cola_1","cursor":{"frontier":{"message_id":"msg_a_1","part_index":0,"kind":"text","started_at":2000,"delivered_chars":3,"prefix_digest":7},"live_calls":[]}}},"announcements":{}}"#,
        )
        .unwrap();
        let legacy = ChainRecords::load(dir.path().join("legacy.json"));
        let cursor = legacy
            .cursor("ses_legacy")
            .expect("a pre-change cursor still reads");
        assert_eq!(
            cursor.frontier.map(|frontier| frontier.kind),
            Some(CursorPartKind::Text),
            "a pre-change sidecar carries no compaction frontier: the kind reads cursorless"
        );
    }

    /// Once `chain_records.json` exists, it wins: the legacy files beside it
    /// are never folded again.
    #[test]
    fn the_chain_file_wins_over_the_legacy_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_new",
            "om_new",
            MessageId::new("msg_cola_new"),
            None,
            None,
            None,
        );
        std::fs::write(
            dir.path().join("live_cards.json"),
            r#"{"sessions":{"ses_old":{"card_message_id":"om_old","message_id":"msg_cola_old"}}}"#,
        )
        .unwrap();

        let reloaded = ChainRecords::load(path);
        assert_eq!(reloaded.get("ses_new").unwrap().card_message_id, "om_new");
        assert_eq!(reloaded.get("ses_old"), None);
    }

    /// The Chain Generation (spec #571, ticket #572): one in-memory monotonic
    /// version per chain, minted when the tracked card identity changes. A
    /// fresh chain starts at zero; a plain re-point onto a new card bumps by
    /// one.
    #[test]
    fn a_track_re_point_bumps_the_chain_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());

        chains.track(
            "ses_a",
            "om_first",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        assert_eq!(
            chains.get("ses_a").expect("the record").generation,
            0,
            "a fresh chain starts at zero"
        );

        chains.track(
            "ses_a",
            "om_second",
            MessageId::new("msg_cola_2"),
            Some(2_000),
            None,
            None,
        );
        assert_eq!(
            chains.get("ses_a").expect("the re-pointed record").generation,
            1,
            "a re-point onto a new card bumps the generation"
        );

        // A re-track of the SAME card is not an identity change: the record
        // keeps its generation (and a monotonic version can never drop back).
        chains.track(
            "ses_a",
            "om_second",
            MessageId::new("msg_cola_2"),
            Some(2_000),
            None,
            None,
        );
        assert_eq!(
            chains.get("ses_a").expect("the re-tracked record").generation,
            1,
            "re-tracking the same card carries the generation"
        );
    }

    /// The two takeover entries mint the same way: a fresh Turn's takeover and
    /// the projection's atomic re-point bump the generation when they rewrite
    /// the record onto a different card.
    #[test]
    fn a_takeover_and_a_projection_re_point_bump_the_chain_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());

        chains.track(
            "ses_a",
            "om_old",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.track_takeover(
            "ses_a",
            "om_new",
            MessageId::new("msg_cola_2"),
            Some(2_000),
            None,
            None,
        );
        assert_eq!(
            chains.get("ses_a").expect("the successor").generation,
            1,
            "a fresh Turn's takeover bumps the generation"
        );

        chains.track_carrying_cursor(
            "ses_a",
            "om_projected",
            MessageId::new("msg_cola_3"),
            Some(3_000),
            None,
            None,
            &RenderedCursor::default(),
            None,
            &[],
            &[],
        );
        assert_eq!(
            chains
                .get("ses_a")
                .expect("the projection's successor")
                .generation,
            2,
            "the projection's carrying re-point bumps again"
        );
    }

    /// The unrelated record writes — the anchor fill-in and the cursor
    /// advance — mutate the record in place, so the version the last identity
    /// change minted survives them untouched.
    #[test]
    fn anchor_and_cursor_writes_never_bump_the_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_first",
            MessageId::new("msg_cola_1"),
            None,
            None,
            None,
        );
        chains.track(
            "ses_a",
            "om_second",
            MessageId::new("msg_cola_2"),
            None,
            None,
            None,
        );
        let minted = chains.get("ses_a").expect("the record").generation;
        assert_eq!(minted, 1, "the re-point minted a version");

        chains.set_anchor(
            "ses_a",
            "om_second",
            &TurnAnchor {
                message_id: MessageId::new("msg_cola_2"),
                created_ms: 2_000,
            },
        );
        assert_eq!(
            chains.get("ses_a").expect("the anchored record").generation,
            minted,
            "the anchor fill-in never bumps the generation"
        );

        chains.advance_cursor("ses_a", "om_second", &RenderedCursor::default());
        assert_eq!(
            chains.get("ses_a").expect("the advanced record").generation,
            minted,
            "the cursor advance never bumps the generation"
        );
    }

    /// The record snapshot decisions read carries the version it was read at:
    /// every entry [`ChainRecords::entries`] hands out, and the predecessor a
    /// re-point returns, name their own generation — not the newest one.
    #[test]
    fn the_record_snapshot_carries_the_generation_it_was_read_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_first",
            MessageId::new("msg_cola_1"),
            None,
            None,
            None,
        );
        let previous = chains
            .track(
                "ses_a",
                "om_second",
                MessageId::new("msg_cola_2"),
                None,
                None,
                None,
            )
            .expect("the re-point returns the predecessor");
        assert_eq!(
            previous.generation, 0,
            "the predecessor carries the version its decision read"
        );

        let entries: HashMap<String, ChainRecord> = chains.entries().into_iter().collect();
        assert_eq!(
            entries["ses_a"].generation, 1,
            "the snapshot carries the record's current version"
        );
        assert_eq!(
            chains.generation("ses_a"),
            1,
            "the live read names the chain's current version"
        );
        assert_eq!(
            chains.generation("ses_missing"),
            0,
            "a chain with no record has no version to submit under"
        );
    }

    /// The generation is process-local: releasing the record drops it (a chain
    /// re-tracked after a release starts at zero again), and so does a fresh
    /// load — no durable field carries the version across lives.
    #[test]
    fn the_generation_dies_with_the_record_and_a_fresh_load_starts_at_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        chains.track(
            "ses_a",
            "om_first",
            MessageId::new("msg_cola_1"),
            None,
            None,
            None,
        );
        chains.track(
            "ses_a",
            "om_second",
            MessageId::new("msg_cola_2"),
            None,
            None,
            None,
        );
        assert_eq!(chains.get("ses_a").expect("the record").generation, 1);

        let persisted = std::fs::read_to_string(&path).unwrap();
        assert!(
            !persisted.contains("\"generation\""),
            "the generation never reaches the durable file: {persisted}"
        );
        assert_eq!(
            ChainRecords::load(path.clone())
                .get("ses_a")
                .expect("the reloaded record")
                .generation,
            0,
            "a fresh load starts at zero"
        );

        chains.release("ses_a");
        chains.track(
            "ses_a",
            "om_third",
            MessageId::new("msg_cola_3"),
            None,
            None,
            None,
        );
        assert_eq!(
            chains
                .get("ses_a")
                .expect("the chain after the release")
                .generation,
            0,
            "the released version never leaks into the next chain"
        );
    }

    // ===== The durable endings section (ADR-0080, spec #699) =====

    /// The identity a Background Task is re-synthesized from, as these tests
    /// record it.
    fn identity(label: &str) -> TaskRunIdentity {
        TaskRunIdentity {
            tool: Some("shell".into()),
            call_id: Some("call_1".into()),
            shell_id: Some("shell_1".into()),
            child_id: None,
            started_at: Some(1_000),
            label: Some(label.into()),
        }
    }

    /// A Wake naming the ids its payload carried.
    fn wake(id: &str, shell_id: Option<&str>, child_id: Option<&str>) -> Wake {
        Wake {
            id: MessageId::new(id),
            created_ms: Some(2_000),
            source: WakeSource::Shell,
            shell_id: shell_id.map(str::to_string),
            job_id: None,
            child_id: child_id.map(str::to_string),
            state: Some("completed".into()),
            label: None,
        }
    }

    /// One delivered body's staged ending (ADR-0080): the launch's run plus the
    /// class whose entry that body rendered.
    fn staged(call_id: &str, class: TaskEndingClass) -> EndingKey {
        (RunKey::of_launch(&launch_task(call_id, None, None)), class)
    }

    fn classes(record: &TaskRunRecord) -> Vec<TaskEndingClass> {
        record.endings.iter().map(|ending| ending.class).collect()
    }

    /// The section's own shape: one record per run, at most one ending per
    /// class, every field round-tripping through the sidecar, and the shown read
    /// answering per class.
    #[test]
    fn a_run_record_round_trips_with_one_ending_per_class() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));

        assert!(chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("cargo test")),
        ));
        let mut ended = TaskEnding::owed(TaskEndingClass::Cleanup, identity("cargo test"));
        ended.finished_at = Some(2_000);
        ended.evidence = Some(TaskEndingEvidence::Ended("exited".into()));
        chains.record_ending("ses_a", &run, ended);
        // A cleaned run's late Wake is its OWN ending (#590): a Cleanup claims
        // nothing about how the run ended.
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Wake, identity("cargo test")),
        );

        let reloaded = ChainRecords::load(path.clone());
        let records = reloaded.endings("ses_a");
        assert_eq!(records.len(), 1, "one record per run: {records:?}");
        assert_eq!(records[0].run, run, "the record keeps the run's ids");
        assert_eq!(
            classes(&records[0]),
            vec![
                TaskEndingClass::Evidence,
                TaskEndingClass::Cleanup,
                TaskEndingClass::Wake
            ],
            "at most one ending per class, in derivation order"
        );
        let evidence = &records[0].endings[0];
        assert_eq!(
            evidence.state,
            TaskEndingState::Owed,
            "a derived ending starts owed"
        );
        assert_eq!(evidence.identity.label.as_deref(), Some("cargo test"));
        assert_eq!(evidence.identity.started_at, Some(1_000));
        assert!(
            evidence
                .identity
                .tool
                .as_deref()
                .is_some_and(|tool| tool == "shell")
        );
        assert_eq!(
            records[0].endings[1].finished_at,
            Some(2_000),
            "the clock round-trips"
        );
        assert_eq!(
            records[0].endings[1].evidence,
            Some(TaskEndingEvidence::Ended("exited".into())),
            "the class's own evidence round-trips"
        );
        assert!(!reloaded.ending_shown("ses_a", &run, TaskEndingClass::Evidence));

        // The first derivation is the fact: recording the same class again
        // neither duplicates it nor moves its state.
        assert!(!chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("again")),
        ));
        assert_eq!(
            ChainRecords::load(path.clone()).endings("ses_a")[0].endings.len(),
            3,
            "a re-recorded class is not appended twice"
        );
        assert!(
            ChainRecords::load(path).endings("ses_b").is_empty(),
            "another session is untouched"
        );
    }

    /// The alias order (ADR-0080): an exact run id; else an exact Wake id
    /// already on a record; else the NEWEST record naming any other id the
    /// writer holds (#552). The two arrival orders must agree — one run, one
    /// record, however the run is named.
    #[test]
    fn the_alias_order_resolves_a_run_named_from_either_side() {
        // A launchless Wake first, the launch-carrying read second.
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let from_wake =
            RunKey::of_wake(&wake("msg_wake_1", Some("shell_1"), None)).expect("the shell id names the run");
        let from_launch = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &from_wake,
            TaskEnding::owed(TaskEndingClass::Wake, identity("wake")),
        );
        chains.record_ending(
            "ses_a",
            &from_launch,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );

        let records = chains.endings("ses_a");
        assert_eq!(
            records.len(),
            1,
            "the read resolves the Wake's record: {records:?}"
        );
        assert_eq!(
            records[0].run.key, "shell_1",
            "the run keeps the key it was first minted under"
        );
        assert!(
            records[0].run.names("call_1")
                && records[0].run.names("shell_1")
                && records[0].run.names("msg_wake_1"),
            "the record carries every id the run is known by: {:?}",
            records[0].run
        );
        assert_eq!(
            classes(&records[0]),
            vec![TaskEndingClass::Wake, TaskEndingClass::Evidence]
        );

        // The reverse arrival order agrees: the launch first, the Wake second.
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.record_ending(
            "ses_b",
            &from_launch,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );
        chains.record_ending(
            "ses_b",
            &from_wake,
            TaskEnding::owed(TaskEndingClass::Wake, identity("wake")),
        );

        let records = chains.endings("ses_b");
        assert_eq!(
            records.len(),
            1,
            "the Wake resolves the read's record: {records:?}"
        );
        assert_eq!(records[0].run.key, "call_1");
        assert_eq!(
            classes(&records[0]),
            vec![TaskEndingClass::Evidence, TaskEndingClass::Wake]
        );
    }

    /// ADR-0080: "the record carries every id the run is known by". A Wake
    /// reporting BOTH a shell id and a DISTINCT job id stores its record under
    /// the shell id (the precedence is unchanged) but must carry the job id as
    /// an alias, so a later writer naming the run by that job id resolves the
    /// one record instead of minting a second one for a single run.
    #[test]
    fn a_wake_with_a_distinct_job_id_records_one_resolvable_run() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let mut shell_and_job = wake("msg_wake_1", Some("shell_1"), None);
        shell_and_job.job_id = Some("job_1".into());
        let from_wake = RunKey::of_wake(&shell_and_job).expect("the shell id names the run");
        assert_eq!(from_wake.key, "shell_1", "the shell id keeps precedence");

        chains.record_ending(
            "ses_a",
            &from_wake,
            TaskEnding::owed(TaskEndingClass::Wake, identity("wake")),
        );
        // A later writer names the same run by the JOB id alone.
        let by_job = RunKey {
            key: "job_1".into(),
            call_id: None,
            shell_id: None,
            child_id: None,
            wake_id: None,
            job_id: Some("job_1".into()),
        };
        chains.record_ending(
            "ses_a",
            &by_job,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );

        let records = chains.endings("ses_a");
        assert_eq!(
            records.len(),
            1,
            "the job id resolves the Wake's one record: {records:?}"
        );
        assert!(
            records[0].run.names("job_1"),
            "the record carries the job id the Wake reported: {:?}",
            records[0].run
        );
        assert_eq!(
            classes(&records[0]),
            vec![TaskEndingClass::Wake, TaskEndingClass::Evidence]
        );
    }

    /// ADR-0080: "the record carries every id the run is known by" — and that
    /// alias must become DURABLE. When a second writer resolves a run and folds
    /// in a new id but the ending's class is already on the record, the ending
    /// is not appended again, yet the newly learned id must still be written: a
    /// restart that lost it would mint a second record for the run.
    #[test]
    fn an_absorbed_alias_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let from_wake =
            RunKey::of_wake(&wake("msg_wake_1", Some("shell_1"), None)).expect("the shell id names the run");
        let from_launch = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));

        chains.record_ending(
            "ses_a",
            &from_wake,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );
        // The same class again, from a writer naming the run by its call id:
        // the class is not appended twice, but the call id is newly learned.
        chains.record_ending(
            "ses_a",
            &from_launch,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );

        let reloaded = ChainRecords::load(path);
        let records = reloaded.endings("ses_a");
        assert_eq!(records.len(), 1, "still one record for the run: {records:?}");
        assert!(
            records[0].run.names("call_1"),
            "the absorbed alias is durable across a reload: {:?}",
            records[0].run
        );

        // A later writer holding only the call id resolves the one record.
        let by_call = RunKey {
            key: "call_1".into(),
            call_id: Some("call_1".into()),
            shell_id: None,
            child_id: None,
            job_id: None,
            wake_id: None,
        };
        assert_eq!(resolve_run(&records, &by_call), Some(0));
    }

    /// The section's own resolution rule, on the one shape no writer's own ids
    /// can produce: a writer holding an id a record names always resolves that
    /// record, so two records can never share a live alias — the tie-break below
    /// is the section's defensive rule (#552's newest-match), pinned here
    /// directly.
    #[test]
    fn the_alias_order_prefers_the_exact_ids_and_takes_the_newest_alias() {
        let mut records = vec![
            TaskRunRecord {
                run: RunKey {
                    key: "shell_1".into(),
                    call_id: None,
                    shell_id: Some("shell_1".into()),
                    child_id: None,
                    job_id: None,
                    wake_id: Some("msg_wake_1".into()),
                },
                endings: Vec::new(),
            },
            TaskRunRecord {
                run: RunKey {
                    key: "ses_child".into(),
                    call_id: None,
                    shell_id: None,
                    child_id: Some("ses_child".into()),
                    job_id: None,
                    wake_id: None,
                },
                endings: Vec::new(),
            },
        ];

        // 1. An exact run id names its own record, whatever else it holds.
        let exact = RunKey {
            key: "shell_1".into(),
            call_id: Some("call_1".into()),
            shell_id: Some("shell_1".into()),
            child_id: Some("ses_child".into()),
            job_id: None,
            wake_id: None,
        };
        assert_eq!(resolve_run(&records, &exact), Some(0));

        // 2. An exact Wake id already on a record beats a shared alias.
        let re_encounter = RunKey {
            key: "job_1".into(),
            call_id: None,
            shell_id: Some("shell_1".into()),
            child_id: Some("ses_child".into()),
            job_id: None,
            wake_id: Some("msg_wake_1".into()),
        };
        assert_eq!(resolve_run(&records, &re_encounter), Some(0));

        // 3. Otherwise the NEWEST record naming any id the writer holds (#552:
        // a resumed child's later launch supersedes the earlier one).
        let by_alias = RunKey {
            key: "job_2".into(),
            call_id: None,
            shell_id: None,
            child_id: Some("ses_child".into()),
            job_id: None,
            wake_id: None,
        };
        assert_eq!(resolve_run(&records, &by_alias), Some(1));

        // A writer holding an id no record names mints its own.
        let unknown = RunKey {
            key: "job_3".into(),
            call_id: None,
            shell_id: None,
            child_id: None,
            job_id: None,
            wake_id: None,
        };
        assert_eq!(resolve_run(&records, &unknown), None);
        assert!(insert_ending(
            &mut records,
            &unknown,
            TaskEnding::owed(TaskEndingClass::Wake, identity("run"))
        ));
        assert_eq!(records.len(), 3);
    }

    /// The section is SESSION-scoped (ADR-0080): it outlives the Chain Record it
    /// was written beside — a restart after a terminal release still knows the
    /// fact — and an unrelated Session's release never touches it.
    #[test]
    fn the_endings_outlive_the_record_they_were_written_beside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        for session in ["ses_a", "ses_b"] {
            chains.track(
                session,
                format!("om_card_{session}"),
                MessageId::new("msg_cola_1"),
                Some(1_000),
                None,
                None,
            );
        }
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("a")),
        );
        chains.record_ending(
            "ses_b",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("b")),
        );

        chains.release("ses_a");
        let reloaded = ChainRecords::load(path.clone());
        assert_eq!(reloaded.get("ses_a"), None, "the record is gone");
        assert_eq!(
            classes(&reloaded.endings("ses_a")[0]),
            vec![TaskEndingClass::Evidence],
            "the ending is not removed with the record"
        );
        assert_eq!(
            classes(&reloaded.endings("ses_b")[0]),
            vec![TaskEndingClass::Evidence],
            "an unrelated Session's endings are untouched"
        );

        // A recreated Session id names the same logical Session, so its run
        // records and their shown bits move with it.
        chains.rename("ses_a", "ses_a2");
        assert!(ChainRecords::load(path.clone()).endings("ses_a").is_empty());
        assert_eq!(
            classes(&ChainRecords::load(path).endings("ses_a2")[0]),
            vec![TaskEndingClass::Evidence]
        );
    }

    /// The shared bound (ADR-0080) evicts the OLDEST record with no owed ending
    /// and NEVER an owed one.
    #[test]
    fn the_bound_evicts_an_unowed_record_and_never_an_owed_one() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        // The oldest record has been SHOWN, so it is the eviction candidate.
        chains.record_ending(
            "ses_a",
            &call(0),
            TaskEnding::owed(TaskEndingClass::Evidence, identity("shown")),
        );
        confirm_shown(&chains, "ses_a", &[(call(0), TaskEndingClass::Evidence)]);
        for i in 1..MAX_RUN_RECORDS {
            chains.record_ending(
                "ses_a",
                &call(i),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
            );
        }
        assert_eq!(chains.endings("ses_a").len(), MAX_RUN_RECORDS);

        // The one over the bound evicts the shown record — the oldest record
        // with no owed ending — and nothing else.
        chains.record_ending(
            "ses_a",
            &call(MAX_RUN_RECORDS),
            TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
        );
        let records = chains.endings("ses_a");
        assert_eq!(records.len(), MAX_RUN_RECORDS, "the section stays bounded");
        assert!(
            !records.iter().any(|record| record.run.key == "call_0"),
            "the oldest unowed record went"
        );
        assert!(
            records
                .iter()
                .any(|record| record.run.key == format!("call_{MAX_RUN_RECORDS}")),
            "the newest record stays"
        );

        // An owed record is never the eviction candidate: a session whose
        // records are ALL owed keeps every owed entry — past the saturation cap
        // the OLDEST entry is surrendered instead, which is what makes its
        // record evictable, and the fact is kept either way.
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        for i in 0..MAX_OWED_RUN_RECORDS + 2 {
            chains.record_ending(
                "ses_b",
                &call(i),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
            );
        }
        let records = chains.endings("ses_b");
        assert_eq!(
            records.len(),
            MAX_OWED_RUN_RECORDS + 2,
            "no owed record is evicted under the shared bound"
        );
        assert!(
            records.iter().all(|record| !record.endings.is_empty()),
            "every run keeps its ending's fact, surrendered or owed"
        );
        assert_eq!(
            records.iter().filter(|record| record.owes()).count(),
            MAX_OWED_RUN_RECORDS,
            "the owed backlog is capped"
        );
        assert_eq!(
            records
                .iter()
                .take(2)
                .map(|record| record.endings[0].state)
                .collect::<Vec<_>>(),
            vec![TaskEndingState::Surrendered; 2],
            "the OLDEST owed entries are the ones surrendered"
        );

        // A surrendered entry makes its record ordinary eviction material: once
        // the section passes the shared bound, those records go — never an owed
        // one.
        for i in MAX_OWED_RUN_RECORDS + 2..MAX_RUN_RECORDS + 3 {
            chains.record_ending(
                "ses_b",
                &call(i),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
            );
        }
        let records = chains.endings("ses_b");
        assert_eq!(records.len(), MAX_RUN_RECORDS, "the shared bound holds");
        assert!(
            !records
                .iter()
                .any(|record| record.run.key == "call_0" || record.run.key == "call_1"),
            "the surrendered records are evictable: {:?}",
            records.iter().map(|record| &record.run.key).collect::<Vec<_>>()
        );
        assert_eq!(
            records.iter().filter(|record| record.owes()).count(),
            MAX_OWED_RUN_RECORDS,
            "no owed entry was evicted for the bound"
        );
    }

    /// The owed cap counts RECORDS that owe, not endings surrendered: `owed`
    /// must fall only when a record stops owing. A record carrying two owed
    /// classes would otherwise free a slot after one surrender and leave the
    /// backlog over the cap, so the count is recomputed each time.
    #[test]
    fn the_owed_cap_counts_records_not_endings() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        // The OLDEST record carries TWO owed classes, so one surrender does not
        // stop it owing.
        chains.record_ending(
            "ses_a",
            &call(0),
            TaskEnding::owed(TaskEndingClass::Evidence, identity("a")),
        );
        chains.record_ending(
            "ses_a",
            &call(0),
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("a")),
        );
        for i in 1..=MAX_OWED_RUN_RECORDS {
            chains.record_ending(
                "ses_a",
                &call(i),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
            );
        }

        let records = chains.endings("ses_a");
        assert_eq!(
            records.len(),
            MAX_OWED_RUN_RECORDS + 1,
            "no owed record is evicted under the shared bound"
        );
        assert!(
            records.iter().filter(|record| record.owes()).count() <= MAX_OWED_RUN_RECORDS,
            "the number of owing records ends at or below the cap: {}",
            records.iter().filter(|record| record.owes()).count()
        );
    }

    /// Past the owed cap the OLDEST owed ending becomes SURRENDERED with a
    /// `WARN` — its fact retained — which is what makes its record ordinary
    /// eviction material, and a surrendered entry is never owed to a render.
    #[tokio::test]
    async fn the_owed_cap_surrenders_the_oldest_entry_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            for i in 0..=MAX_OWED_RUN_RECORDS {
                chains.record_ending(
                    "ses_a",
                    &call(i),
                    TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
                );
            }
        })
        .await;
        let warn = crate::bridge::test_support::assert_line_level(
            &logs,
            "the oldest owed entry is surrendered",
            "WARN",
        );
        assert!(
            warn.contains("call_0"),
            "the WARN names the surrendered run: {warn}"
        );

        let records = chains.endings("ses_a");
        assert_eq!(records.len(), MAX_OWED_RUN_RECORDS + 1);
        let surrendered = records
            .iter()
            .find(|record| record.run.key == "call_0")
            .expect("the oldest run");
        assert_eq!(
            surrendered.endings[0].state,
            TaskEndingState::Surrendered,
            "the oldest owed ending is surrendered"
        );
        assert!(
            !surrendered.owes(),
            "a surrendered entry is never re-offered, so its record owes nothing"
        );
        assert!(
            records.iter().filter(|record| record.owes()).count() == MAX_OWED_RUN_RECORDS,
            "the owed backlog is capped"
        );
    }

    /// The legacy `rendered` keys are translated ONCE at load (ADR-0080):
    /// `ended:<call_id>` is evidence, `cleanup:<call_id>` the user's Cleanup,
    /// and the pre-#659 `runtime:<call_id>` a legacy class read only by the
    /// retirement's own dedup. Every one was written by a DELIVERED card write,
    /// so it translates SHOWN.
    #[test]
    fn the_legacy_rendered_keys_translate_to_their_classes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            &path,
            r#"{"rendered":{"ses_a":["ended:call_1","cleanup:call_2","runtime:call_3"]}}"#,
        )
        .unwrap();
        let chains = ChainRecords::load(path.clone());

        let records = chains.endings("ses_a");
        assert_eq!(records.len(), 3, "one record per legacy run: {records:?}");
        let class_of = |key: &str| {
            let record = records
                .iter()
                .find(|record| record.run.key == key)
                .expect("the run");
            record.endings[0].class
        };
        assert_eq!(class_of("call_1"), TaskEndingClass::Evidence);
        assert_eq!(class_of("call_2"), TaskEndingClass::Cleanup);
        assert_eq!(class_of("call_3"), TaskEndingClass::Legacy);
        for record in &records {
            assert_eq!(
                record.endings[0].state,
                TaskEndingState::Shown,
                "a translated mark was already delivered"
            );
            assert!(!record.owes(), "a legacy mark is never re-offered to a render");
        }
        assert!(chains.ending_shown(
            "ses_a",
            &RunKey::of_launch(&launch_task("call_1", None, None)),
            TaskEndingClass::Evidence
        ));

        // Both shapes can meet in ONE file (an older build's `rendered` beside a
        // newer build's `endings`): the translated marks are the OLDER shape, so
        // the file's own records merge into them without double-counting — a run
        // both name keeps the class the marks already recorded, shown bit and
        // all.
        let both = dir.path().join("chain_records_both.json");
        std::fs::write(
            &both,
            r#"{"rendered":{"ses_a":["ended:call_1","ended:call_4"]},
                "endings":{"ses_a":[{"run":{"key":"call_1"},
                "endings":[{"class":"evidence","state":"owed"}]}]}}"#,
        )
        .unwrap();
        let merged = ChainRecords::load(both).endings("ses_a");
        let call_1 = merged
            .iter()
            .find(|record| record.run.key == "call_1")
            .expect("call_1");
        assert_eq!(
            call_1.endings.len(),
            1,
            "a class both shapes carry is not appended twice: {merged:?}"
        );
        assert_eq!(
            call_1.endings[0].state,
            TaskEndingState::Shown,
            "the marks' own SHOWN bit wins for a class both shapes carry"
        );
        assert!(
            merged.iter().any(|record| record.run.key == "call_4"),
            "a mark only the legacy section carries still lands: {merged:?}"
        );
    }

    /// The shown bit is MONOTONIC (ADR-0080): a confirmation only ever sets it,
    /// so an older confirmation — a subset of a newer one's, or an empty one
    /// landing after it — can never clear a newer shown bit.
    #[test]
    fn the_shown_bit_is_only_ever_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        chains.record_ending(
            "ses_a",
            &call(1),
            TaskEnding::owed(TaskEndingClass::Evidence, identity("one")),
        );
        chains.record_ending(
            "ses_a",
            &call(2),
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("two")),
        );

        assert!(confirm_shown(
            &chains,
            "ses_a",
            &[
                (call(1), TaskEndingClass::Evidence),
                (call(2), TaskEndingClass::Cleanup)
            ]
        ));
        assert!(chains.ending_shown("ses_a", &call(1), TaskEndingClass::Evidence));
        assert!(chains.ending_shown("ses_a", &call(2), TaskEndingClass::Cleanup));
        assert!(
            !chains.ending_shown("ses_a", &call(1), TaskEndingClass::Cleanup),
            "another class is not shown"
        );

        // An OLDER body's confirmation names a subset (here, one run): the newer
        // bit it does not name must survive, and a bit already set is a no-op.
        assert!(!confirm_shown(
            &chains,
            "ses_a",
            &[(call(1), TaskEndingClass::Evidence)]
        ));
        assert!(!confirm_shown(&chains, "ses_a", &[]));
        assert!(
            chains.ending_shown("ses_a", &call(2), TaskEndingClass::Cleanup),
            "an older confirmation never clears the newer shown bit"
        );

        // A shown ending is not owed, so it is never the record's owed entry;
        // and a class recorded AGAIN after being shown keeps its shown bit.
        assert!(!chains.endings("ses_a").iter().any(|record| record.owes()));
        chains.record_ending(
            "ses_a",
            &call(1),
            TaskEnding::owed(TaskEndingClass::Evidence, identity("again")),
        );
        let reloaded = ChainRecords::load(path);
        assert!(
            reloaded.ending_shown("ses_a", &call(1), TaskEndingClass::Evidence),
            "re-deriving a class never clears its shown bit"
        );
    }

    /// The class-agnostic gate and the owed state must AGREE (ADR-0080, CI
    /// gate): a stale reconciliation can finish AFTER a Cleanup entry was shown
    /// and record a new Evidence ending. The gate suppresses that ending's entry
    /// forever — one entry per run, whatever class — so the ending must NOT stay
    /// owed: it would be unevictable, and repeated races could consume the owed
    /// cap with no prolonged carrier failure. It is SURRENDERED (the fact kept),
    /// no second entry renders, and its record is ordinary eviction material.
    #[test]
    fn a_shown_ending_surrenders_a_later_ending_of_another_class() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_gate", Some("shell_1"), None));

        // A Cleanup entry shown first (the click's own ending, delivered) ...
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("clean")),
        );
        confirm_shown(&chains, "ses_a", &[(run.clone(), TaskEndingClass::Cleanup)]);
        // ... then a STALE reconciliation derives an Evidence ending for the run.
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("stale")),
        );

        let records = chains.endings("ses_a");
        let record = &records[0];
        let evidence = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Evidence)
            .expect("the stale evidence ending");
        assert_eq!(
            evidence.state,
            TaskEndingState::Surrendered,
            "the gate never renders its entry, so it is not owed: {record:?}"
        );
        assert!(!record.owes(), "the record owes nothing: {record:?}");
        // The very predicate the render's gate reads (`plan_runtime_entries` →
        // `facts.shown_any`): the shown Cleanup covers the run whatever class
        // wrote it, so no second entry renders.
        assert!(EndingFacts::new(records.clone()).shown_any(&run));

        // The record is ordinary eviction material: it is the OLDEST unowed
        // record, so it goes first once the section passes the shared bound.
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        for i in 0..MAX_RUN_RECORDS {
            let run_i = call(i);
            chains.record_ending(
                "ses_a",
                &run_i,
                TaskEnding::owed(TaskEndingClass::Evidence, identity("shown")),
            );
            confirm_shown(&chains, "ses_a", &[(run_i, TaskEndingClass::Evidence)]);
        }
        let records = ChainRecords::load(path).endings("ses_a");
        assert_eq!(records.len(), MAX_RUN_RECORDS, "the section stays bounded");
        assert!(
            !records.iter().any(|record| record.run.key == "call_gate"),
            "the gate-surrendered record is evictable, and it was the oldest unowed: {:?}",
            records.iter().map(|record| &record.run.key).collect::<Vec<_>>()
        );
    }

    /// The reverse arrival order (ADR-0080, CI gate): an Evidence ending is
    /// recorded OWED, then the Cleanup's own entry is shown by a confirmed
    /// write. That SAME write gives the Evidence entry up — the class-agnostic
    /// gate now covers the run — so its state flips to SURRENDERED with the
    /// shown bit, persisted in one Chain Record write.
    #[test]
    fn a_shown_ending_surrenders_an_owed_ending_in_the_same_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("evidence")),
        );
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("clean")),
        );

        assert!(confirm_shown(
            &chains,
            "ses_a",
            &[(run.clone(), TaskEndingClass::Cleanup)]
        ));

        // The flip rode the SAME write as the shown bit: the persisted file
        // carries it.
        let record = &ChainRecords::load(path).endings("ses_a")[0];
        let evidence = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Evidence)
            .expect("the evidence ending");
        let cleanup = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Cleanup)
            .expect("the cleanup ending");
        assert_eq!(cleanup.state, TaskEndingState::Shown);
        assert_eq!(
            evidence.state,
            TaskEndingState::Surrendered,
            "the shown entry gave the owed one up: {record:?}"
        );
        assert!(!record.owes(), "the record owes nothing: {record:?}");
    }

    /// A gate-surrendered ending does not consume `MAX_OWED_RUN_RECORDS`
    /// (ADR-0080, CI gate): the cap bounds entries a card can still place, and a
    /// record the class-agnostic gate has given up owes none. So it never counts
    /// — the cap's own `WARN` case still fires only for a genuine backlog, and
    /// it names an OWED run, never the gate-surrendered one.
    #[tokio::test]
    async fn a_gate_surrendered_ending_does_not_consume_the_owed_cap() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            // One record whose entry the gate gave up: a shown Cleanup, then a
            // stale Evidence ending.
            chains.record_ending(
                "ses_a",
                &call(0),
                TaskEnding::owed(TaskEndingClass::Cleanup, identity("clean")),
            );
            confirm_shown(&chains, "ses_a", &[(call(0), TaskEndingClass::Cleanup)]);
            chains.record_ending(
                "ses_a",
                &call(0),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("stale")),
            );
            // Exactly the cap's worth of GENUINELY owed records: with the gate's
            // record not counting, the cap is not exceeded.
            for i in 1..=MAX_OWED_RUN_RECORDS {
                chains.record_ending(
                    "ses_a",
                    &call(i),
                    TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
                );
            }
        })
        .await;
        assert!(
            !logs.contains("the oldest owed entry is surrendered"),
            "the gate-surrendered record does not consume a cap slot: {logs}"
        );
        assert_eq!(
            chains
                .endings("ses_a")
                .iter()
                .filter(|record| record.owes())
                .count(),
            MAX_OWED_RUN_RECORDS,
            "the owed backlog sits exactly at the cap"
        );

        // One more genuinely owed record DOES trip the cap, and the WARN names
        // that oldest OWED run — never the gate-surrendered one.
        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            chains.record_ending(
                "ses_a",
                &call(MAX_OWED_RUN_RECORDS + 1),
                TaskEnding::owed(TaskEndingClass::Evidence, identity("owed")),
            );
        })
        .await;
        let warn = crate::bridge::test_support::assert_line_level(
            &logs,
            "the oldest owed entry is surrendered",
            "WARN",
        );
        assert!(
            warn.contains("call_1"),
            "the cap surrenders the oldest OWED run: {warn}"
        );
        assert!(!warn.contains("call_0"), "never the gate-surrendered run: {warn}");
    }

    /// The Wake exemption (ADR-0080, #590) in the arrival order [`mark_shown`]
    /// settles: an OWED Wake ending is already on the run when a non-Wake
    /// entry (the user's 🧹 Cleanup) is shown. The shown Cleanup must NOT give
    /// the Wake's own completion up — its entry is per its own class — so the
    /// Wake ending stays OWED, the record still owes, and it is never the
    /// bound's eviction candidate.
    #[test]
    fn a_shown_cleanup_does_not_surrender_an_owed_wake_ending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_gate", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Wake, identity("wake")),
        );
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("clean")),
        );

        assert!(confirm_shown(
            &chains,
            "ses_a",
            &[(run.clone(), TaskEndingClass::Cleanup)]
        ));

        let record = &ChainRecords::load(path.clone()).endings("ses_a")[0];
        let wake = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Wake)
            .expect("the Wake ending");
        let cleanup = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Cleanup)
            .expect("the Cleanup ending");
        assert_eq!(cleanup.state, TaskEndingState::Shown);
        assert_eq!(
            wake.state,
            TaskEndingState::Owed,
            "a shown Cleanup never gives up the Wake's own completion (#590): {record:?}"
        );
        assert!(record.owes(), "the record still owes the Wake's entry");

        // The owed record is never the bound's eviction candidate: filling the
        // section past the shared bound with unowed records leaves it in place.
        let call = |i: usize| RunKey::of_launch(&launch_task(&format!("call_{i}"), None, None));
        for i in 0..MAX_RUN_RECORDS {
            let run_i = call(i);
            chains.record_ending(
                "ses_a",
                &run_i,
                TaskEnding::owed(TaskEndingClass::Evidence, identity("shown")),
            );
            confirm_shown(&chains, "ses_a", &[(run_i, TaskEndingClass::Evidence)]);
        }
        let records = ChainRecords::load(path).endings("ses_a");
        assert_eq!(records.len(), MAX_RUN_RECORDS, "the section stays bounded");
        assert!(
            records.iter().any(|record| record.run.key == "call_gate"),
            "an owed Wake record is not evicted first: {:?}",
            records.iter().map(|record| &record.run.key).collect::<Vec<_>>()
        );
    }

    /// The same exemption in the arrival order [`insert_ending`] settles: the
    /// Cleanup is shown FIRST, then a launchless Wake records its own ending.
    /// The new Wake ending must stay OWED — the insert's re-settle must not give
    /// it up — so the record still owes and the Wake's completion can still
    /// render (#590).
    #[test]
    fn a_wake_ending_recorded_after_a_shown_cleanup_stays_owed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let chains = ChainRecords::load(path.clone());
        let run = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Cleanup, identity("clean")),
        );
        confirm_shown(&chains, "ses_a", &[(run.clone(), TaskEndingClass::Cleanup)]);
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Wake, identity("wake")),
        );

        let record = &ChainRecords::load(path).endings("ses_a")[0];
        let wake = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Wake)
            .expect("the Wake ending");
        assert_eq!(
            wake.state,
            TaskEndingState::Owed,
            "a Wake ending recorded beside a shown Cleanup stays owed (#590): {record:?}"
        );
        assert!(record.owes(), "the record still owes the Wake's entry");
    }

    /// ADR-0080 (CI gate): an observation is a READ — it never mints. An id no
    /// record names leaves the section exactly as it was (no record, no write)
    /// and reports that the run is not named, so the caller keeps the row
    /// instead of pruning it on a phantom.
    #[test]
    fn an_observation_never_mints_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let known = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &known,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("one")),
        );

        let writes = chains.writes();
        let stranger = RunKey::of_launch(&launch_task("call_2", Some("shell_2"), None));
        assert!(
            !chains.observe_run("ses_a", &stranger),
            "a run no record names is not named back"
        );
        assert_eq!(
            chains.endings("ses_a").len(),
            1,
            "a miss mints no record: {:?}",
            chains.endings("ses_a")
        );
        assert_eq!(
            chains.writes() - writes,
            0,
            "a miss leaves the section unchanged — no write"
        );
    }

    /// ADR-0080 (CI gate): observing a run whose record already knows every id
    /// the observer holds learns nothing, so it costs no Chain Record write.
    #[test]
    fn an_observation_that_learns_nothing_costs_no_write() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let run = RunKey::of_launch(&launch_task("call_1", Some("shell_1"), None));
        chains.record_ending(
            "ses_a",
            &run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("one")),
        );

        let writes = chains.writes();
        assert!(
            chains.observe_run("ses_a", &run),
            "the record names the run it was observed by"
        );
        assert_eq!(
            chains.writes() - writes,
            0,
            "every id is already on the record, so the observation writes nothing"
        );
    }

    /// ADR-0069's "file presence is the migration marker" survives ADR-0091:
    /// a version-0 file is the marker (the legacy sidecars are not folded in),
    /// the migration rewrites it as version 1, and the next load still does not
    /// fold.
    #[test]
    fn a_version_0_file_is_the_fold_marker_and_version_1_never_refolds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let (live_cards, wake_watermarks) = crate::state::StateLayout::legacy_chain_sidecars(&path);
        std::fs::write(
            &live_cards,
            r#"{"sessions":{"ses_legacy":{"card_message_id":"om_legacy","message_id":"msg_legacy"}}}"#,
        )
        .unwrap();
        std::fs::write(
            &wake_watermarks,
            r#"{"sessions":{"ses_legacy":{"wake_id":"wake_legacy","created_ms":1}}}"#,
        )
        .unwrap();
        std::fs::write(
            &path,
            r#"{"records":{"ses_file":{"card_message_id":"om_file","message_id":"msg_file"}}}"#,
        )
        .unwrap();

        let chains = ChainRecords::load_for(path.clone(), crate::config::DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(
            chains.entries().into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            vec!["ses_file".to_string()],
            "the version-0 file is the marker: the legacy sidecars are not folded"
        );
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["version"], CHAIN_RECORD_FORMAT_VERSION,
            "the marker file was rewritten in the new form"
        );

        // A second load reads version 1 and never looks at the legacy files,
        // even if something writes them again.
        std::fs::write(
            &live_cards,
            r#"{"sessions":{"ses_other":{"card_message_id":"om_other","message_id":"msg_other"}}}"#,
        )
        .unwrap();
        let chains = ChainRecords::load_for(path, crate::config::DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(
            chains.entries().into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            vec!["ses_file".to_string()],
            "version 1 is still the marker"
        );
    }

    /// ADR-0091: one bare Session id can hold two clients' Chain Records,
    /// endings and delivered positions without either replacing the other. The
    /// file is written by two sequential stores and then read back per client.
    #[test]
    fn two_clients_hold_the_same_session_id_without_overwriting_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);

        let default = ChainRecords::load_for(path.clone(), crate::config::DEFAULT_CLIENT_ID).unwrap();
        default.track(
            "ses_shared",
            "om_default",
            MessageId::new("msg_default"),
            Some(1_000),
            Some("/work/default"),
            None,
        );
        default.advance("ses_shared", "wake_default", 10);
        let default_run = RunKey {
            key: "call_default".into(),
            call_id: Some("call_default".into()),
            shell_id: None,
            child_id: None,
            job_id: None,
            wake_id: None,
        };
        default.record_ending(
            "ses_shared",
            &default_run,
            TaskEnding::owed(TaskEndingClass::Evidence, identity("default")),
        );
        {
            let mut state = default.lock();
            note_delivered(
                &mut state,
                "ses_shared",
                Some(&RenderedCursor {
                    frontier: Some(CursorFrontier {
                        message_id: MessageId::new("msg_default"),
                        part_index: 0,
                        kind: CursorPartKind::Text,
                        started_at: None,
                        delivered_chars: 1,
                        prefix_digest: None,
                    }),
                    live_calls: Default::default(),
                }),
            );
            default.write(&state);
        }

        let codex = ChainRecords::load_for(path.clone(), "codex").unwrap();
        assert!(
            codex.entries().is_empty(),
            "the codex client does not read the default client's live records"
        );
        assert_eq!(codex.delivered("ses_shared"), None);
        codex.track(
            "ses_shared",
            "om_codex",
            MessageId::new("msg_codex"),
            Some(2_000),
            Some("/work/codex"),
            None,
        );
        codex.advance("ses_shared", "wake_codex", 20);
        let codex_run = RunKey {
            key: "call_codex".into(),
            call_id: Some("call_codex".into()),
            shell_id: None,
            child_id: None,
            job_id: None,
            wake_id: None,
        };
        codex.record_ending(
            "ses_shared",
            &codex_run,
            TaskEnding::owed(TaskEndingClass::Wake, identity("codex")),
        );
        {
            let mut state = codex.lock();
            note_delivered(
                &mut state,
                "ses_shared",
                Some(&RenderedCursor {
                    frontier: Some(CursorFrontier {
                        message_id: MessageId::new("msg_codex"),
                        part_index: 0,
                        kind: CursorPartKind::Text,
                        started_at: None,
                        delivered_chars: 1,
                        prefix_digest: None,
                    }),
                    live_calls: Default::default(),
                }),
            );
            codex.write(&state);
        }

        // Every section survives per client in one file.
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["version"], CHAIN_RECORD_FORMAT_VERSION);
        assert_eq!(
            raw["records"]["default"]["ses_shared"]["card_message_id"],
            "om_default"
        );
        assert_eq!(
            raw["records"]["codex"]["ses_shared"]["card_message_id"],
            "om_codex"
        );
        assert_eq!(
            raw["announcements"]["default"]["ses_shared"]["wake_id"],
            "wake_default"
        );
        assert_eq!(
            raw["announcements"]["codex"]["ses_shared"]["wake_id"],
            "wake_codex"
        );
        assert_eq!(
            raw["endings"]["default"]["ses_shared"][0]["run"]["key"],
            "call_default"
        );
        assert_eq!(
            raw["endings"]["codex"]["ses_shared"][0]["run"]["key"],
            "call_codex"
        );
        assert_eq!(raw["delivered"]["default"]["ses_shared"], "msg_default");
        assert_eq!(raw["delivered"]["codex"]["ses_shared"], "msg_codex");

        let default_again = ChainRecords::load_for(path.clone(), crate::config::DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(
            default_again.get("ses_shared").unwrap().card_message_id,
            "om_default"
        );
        assert_eq!(
            default_again.delivered("ses_shared"),
            Some(MessageId::new("msg_default"))
        );
        assert_eq!(default_again.endings("ses_shared")[0].run.key, "call_default");
        let codex_again = ChainRecords::load_for(path, "codex").unwrap();
        assert_eq!(codex_again.get("ses_shared").unwrap().card_message_id, "om_codex");
        assert_eq!(codex_again.endings("ses_shared")[0].run.key, "call_codex");
        assert_eq!(
            codex_again.delivered("ses_shared"),
            Some(MessageId::new("msg_codex"))
        );
    }

    /// ADR-0127 amendment: 0.17.0 is the first release with a Chain Record
    /// format version of its own, so no version-2 build shipped to migrate a
    /// version-1 file first. A version-1 file therefore reads directly with
    /// `delivered_compactions` and `turn` defaulted and is rewritten once as
    /// version 3.
    #[test]
    fn a_version_1_chain_record_migrates_directly_to_version_3() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(
            &path,
            r#"{"version":1,"records":{"default":{"ses_a":{"card_message_id":"om_1","message_id":"msg_1"}}},
                "announcements":{"default":{"ses_a":{"wake_id":"wake_1","created_ms":1}}},
                "endings":{},"delivered":{"default":{"ses_a":"msg_1"}}}"#,
        )
        .unwrap();
        let chains = ChainRecords::load(path.clone());
        assert_eq!(
            chains.get("ses_a").map(|record| record.card_message_id),
            Some("om_1".to_string()),
            "the version-1 record survives the migration"
        );
        assert_eq!(chains.announced("ses_a").unwrap().wake_id, "wake_1");
        assert_eq!(
            chains.delivered("ses_a"),
            Some(MessageId::new("msg_1")),
            "the version-1 delivered position survives the migration"
        );
        assert!(chains.delivered_compactions("ses_a").is_empty());
        assert!(chains.turn_record("ses_a").is_none());
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["version"], 3,
            "the version-1 file is rewritten once as version 3"
        );
        assert_eq!(
            raw["delivered_compactions"],
            serde_json::json!({}),
            "the added section is materialized empty"
        );
        assert_eq!(
            raw["turn"],
            serde_json::json!({}),
            "the added turn section is materialized empty"
        );
        let again = ChainRecords::load(path);
        assert_eq!(again.writes(), 0, "the migrated file is not rewritten again");
    }

    /// Issue #1049: the Chain Record's `delivered_compactions` section is
    /// client-scoped like every Session fact, replaces a position's older
    /// revision with the newer one, and is bounded. A version-2 file reads the
    /// Turn Record as empty and is rewritten once as version 3.
    #[test]
    fn delivered_compactions_are_versioned_client_scoped_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        // A version-2 record: before ADR-0127's `turn` section.
        std::fs::write(
            &path,
            r#"{"version":2,"records":{"default":{"ses_a":{"card_message_id":"om_1","message_id":"msg_1"}}},
                "announcements":{},"endings":{},"delivered":{},"delivered_compactions":{}}"#,
        )
        .unwrap();
        let chains = ChainRecords::load(path.clone());
        assert_eq!(
            chains.get("ses_a").map(|record| record.card_message_id),
            Some("om_1".to_string()),
            "the version-2 record survives the migration"
        );
        assert!(
            chains.delivered_compactions("ses_a").is_empty(),
            "a version-2 file carries no delivered revisions here"
        );
        assert!(
            chains.turn_record("ses_a").is_none(),
            "a version-2 file carries no Turn Record — the section defaults empty"
        );
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["version"], 3,
            "the version-2 file is rewritten once as version 3"
        );
        assert_eq!(
            raw["turn"],
            serde_json::json!({}),
            "the added section is materialized empty"
        );

        let revision = |status, digest| DeliveredCompaction {
            message_id: MessageId::new("msg_comp"),
            part_index: 0,
            status,
            digest,
        };
        let running = revision(CompactionStatus::Running, 11);
        let terminal = revision(CompactionStatus::Completed, 22);
        assert!(chains.record_shown("ses_a", &[], std::slice::from_ref(&running), None));
        assert!(
            !chains.record_shown("ses_a", &[], std::slice::from_ref(&running), None),
            "re-recording the same revision changes nothing"
        );
        assert!(
            chains.record_shown("ses_a", &[], std::slice::from_ref(&terminal), None),
            "the terminal revision replaces the running one at the same position"
        );
        assert_eq!(
            ChainRecords::load(path.clone()).delivered_compactions("ses_a"),
            vec![terminal.clone()],
            "one entry per position, the newest confirmed revision"
        );
        // A LATE confirmation of an older body carries the running revision: it
        // must not regress the terminal revision already recorded (issue #1049,
        // adversarial review). The domain's compaction lifecycle only moves
        // running -> terminal, so a running delivery is always the older fact.
        assert!(
            !chains.record_shown("ses_a", &[], std::slice::from_ref(&running), None),
            "a late running delivery changes nothing"
        );
        assert_eq!(
            ChainRecords::load(path.clone()).delivered_compactions("ses_a"),
            vec![terminal.clone()],
            "a terminal revision is never overwritten by an older running one"
        );

        // A different client's section never sees or replaces this one.
        let codex = ChainRecords::load_for(path.clone(), "codex").unwrap();
        assert!(codex.delivered_compactions("ses_a").is_empty());
        codex.record_shown("ses_a", &[], &[revision(CompactionStatus::Failed, 33)], None);
        assert_eq!(
            ChainRecords::load(path.clone()).delivered_compactions("ses_a"),
            vec![terminal.clone()],
            "the default client's revisions are untouched"
        );
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["version"], 3);
        assert_eq!(raw["delivered_compactions"]["default"]["ses_a"][0]["digest"], 22);
        assert_eq!(raw["delivered_compactions"]["codex"]["ses_a"][0]["digest"], 33);

        // The bound evicts the oldest-confirmed position.
        let mut positions = Vec::new();
        for index in 0..40u64 {
            positions.push(DeliveredCompaction {
                message_id: MessageId::new(format!("msg_{index}")),
                part_index: 0,
                status: CompactionStatus::Completed,
                digest: index,
            });
        }
        chains.record_shown("ses_a", &[], &positions, None);
        let kept = ChainRecords::load(path.clone()).delivered_compactions("ses_a");
        assert_eq!(kept.len(), 32, "the section is bounded");
        assert_eq!(
            kept.last().expect("the newest revision").message_id,
            MessageId::new("msg_39"),
            "the oldest-confirmed positions are evicted first"
        );

        // A recreated Session id carries the revisions to the new id.
        chains.rename("ses_a", "ses_b");
        assert_eq!(
            ChainRecords::load(path).delivered_compactions("ses_b"),
            kept,
            "a rename moves the Session's delivered revisions"
        );
    }

    /// Issue #1049, adversarial review: a LATE (superseded) confirmation of an
    /// older terminal revision must not overwrite the newer terminal revision a
    /// card already showed — that would re-owe the newer one and render it
    /// again. A non-superseded different terminal revision is still recorded.
    #[test]
    fn a_superseded_body_never_overwrites_a_newer_terminal_revision() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let revision = |digest| DeliveredCompaction {
            message_id: MessageId::new("msg_comp"),
            part_index: 0,
            status: CompactionStatus::Completed,
            digest,
        };
        let newer = revision(22);
        let older = revision(11);
        chains.record_shown("ses_a", &[], std::slice::from_ref(&newer), None);
        {
            let mut state = chains.lock();
            assert!(!super::super::delivered::push_delivered_compactions(
                &mut state,
                "ses_a",
                std::slice::from_ref(&older),
                true,
            ));
        }
        assert_eq!(
            chains.delivered_compactions("ses_a"),
            vec![newer.clone()],
            "a superseded older terminal never wins over the newer one"
        );

        // A current (non-superseded) body's different terminal revision is the
        // update the issue says must not be suppressed.
        assert!(chains.record_shown("ses_a", &[], std::slice::from_ref(&older), None));
        assert_eq!(chains.delivered_compactions("ses_a"), vec![older.clone()]);

        // The lost-stage fallback (`record_shown` with a body stage) applies the
        // same order: a stage older than the record's current one is superseded.
        chains.track(
            "ses_a",
            "om_live",
            MessageId::new("msg_cola_1"),
            Some(1_000),
            None,
            None,
        );
        chains.advance_cursor_and_gap("ses_a", "om_live", &RenderedCursor::default(), None, &[], &[]);
        assert!(chains.record_shown("ses_a", &[], std::slice::from_ref(&newer), Some(u64::MAX)));
        assert!(
            !chains.record_shown("ses_a", &[], std::slice::from_ref(&older), Some(0)),
            "an older lost-stage body is superseded"
        );
        assert_eq!(
            chains.delivered_compactions("ses_a"),
            vec![newer.clone()],
            "a lost-stage fallback never overwrites a newer terminal"
        );
    }

    fn anchor(message_id: &str, created_ms: i64) -> TurnAnchor {
        TurnAnchor {
            message_id: MessageId::new(message_id),
            created_ms,
        }
    }

    fn user(message_id: &str, created_ms: i64) -> TranscriptMessage {
        TranscriptMessage {
            id: MessageId::new(message_id),
            role: MessageRole::User,
            time: Some(MessageTime {
                created: created_ms,
                completed: Some(created_ms),
            }),
            model: None,
            tokens: None,
            error: None,
            parts: Vec::new(),
        }
    }

    fn record(anchor: TurnAnchor, absorbed: &[&str]) -> TurnRecord {
        TurnRecord {
            anchor,
            absorbed: absorbed.iter().map(|id| MessageId::new(*id)).collect(),
        }
    }

    /// The reported #1282 shape: the Turn absorbed a Supplement after its
    /// anchor, so the card is still current even though a newer user message
    /// exists.
    #[test]
    fn an_absorbed_supplement_after_the_anchor_keeps_the_click_current() {
        let transcript =
            SessionTranscript::new(vec![user("msg_cola_anchor", 1_000), user("msg_cola_sup", 1_500)]);
        assert!(
            record(anchor("msg_cola_anchor", 1_000), &["msg_cola_sup"])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "the absorbed Supplement is inside the Turn"
        );
    }

    /// A post-anchor user message the record does not cover is a new Turn — the
    /// click refuses rather than injecting a stale continuation.
    #[test]
    fn a_user_message_not_recorded_as_absorbed_refuses() {
        let transcript = SessionTranscript::new(vec![
            user("msg_cola_anchor", 1_000),
            user("msg_cola_new_turn", 2_000),
        ]);
        assert!(
            !record(anchor("msg_cola_anchor", 1_000), &[])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "an unrecorded message after the anchor is a new Turn"
        );
    }

    /// The predicate compares message identity, never time: a post-anchor
    /// message sharing the anchor's millisecond (or carrying a skewed one) is
    /// still a new Turn unless it is absorbed.
    #[test]
    fn a_post_anchor_message_with_the_same_millisecond_still_refuses() {
        let transcript = SessionTranscript::new(vec![
            user("msg_cola_anchor", 1_000),
            user("msg_cola_new_turn", 1_000),
        ]);
        assert!(
            !record(anchor("msg_cola_anchor", 1_000), &[])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "same millisecond, different message: not the Turn"
        );
    }

    /// A Supplement whose id write was lost stays unrecorded: even with other
    /// Supplements recorded, the unaccounted message is a new Turn, and the
    /// documented safe direction is stale.
    #[test]
    fn an_unrecorded_supplement_refuses() {
        let transcript = SessionTranscript::new(vec![
            user("msg_cola_anchor", 1_000),
            user("msg_cola_sup_one", 1_500),
            user("msg_cola_sup_lost", 1_700),
        ]);
        assert!(
            !record(anchor("msg_cola_anchor", 1_000), &["msg_cola_sup_one"])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "a merged Supplement that never reached the record refuses"
        );
    }

    /// A paged prefix cannot prove that no newer Turn lies beyond it.
    #[test]
    fn a_truncated_read_refuses() {
        let mut transcript = SessionTranscript::new(vec![user("msg_cola_anchor", 1_000)]);
        transcript.truncated = true;
        assert!(
            !record(anchor("msg_cola_anchor", 1_000), &[])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "a truncated read is unprovable and refuses"
        );
    }

    /// A card from an earlier Turn refuses once the record names a newer
    /// anchor — the split/continuation of the SAME anchor is the only case that
    /// keeps the record.
    #[test]
    fn a_different_record_anchor_refuses() {
        let transcript = SessionTranscript::new(vec![user("msg_cola_newer", 2_000)]);
        assert!(
            !record(anchor("msg_cola_newer", 2_000), &[])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "the clicked card's anchor is not the record's Turn"
        );
    }

    /// A read that no longer carries the anchor cannot prove the Turn is
    /// current, even when it has no later user message.
    #[test]
    fn an_anchor_missing_from_the_read_refuses() {
        let transcript = SessionTranscript::new(vec![user("msg_other", 1_000)]);
        assert!(
            !record(anchor("msg_cola_anchor", 1_000), &[])
                .admits_continue(&anchor("msg_cola_anchor", 1_000), &transcript),
            "an unreadable anchor refuses"
        );
    }

    /// Codex assigns its own item ids: the recorded id is the SUBMITTED id, and
    /// only the read's `submissions` pairing proves membership. A raw-id
    /// comparison would fail here.
    #[test]
    fn the_codex_submission_pairing_resolves_the_absorbed_id() {
        let transcript =
            SessionTranscript::new(vec![user("item_anchor", 1_000), user("item_supplement", 1_500)])
                .with_submissions(std::collections::HashMap::from([
                    ("msg_cola_anchor".to_string(), MessageId::new("item_anchor")),
                    (
                        "msg_cola_supplement".to_string(),
                        MessageId::new("item_supplement"),
                    ),
                ]));
        let turn = TurnRecord {
            // The anchor is captured from the read, so it is already the landed
            // item id; only the absorbed ids are submitted ids.
            anchor: anchor("item_anchor", 1_000),
            absorbed: vec![MessageId::new("msg_cola_supplement")],
        };
        assert!(
            turn.admits_continue(&anchor("item_anchor", 1_000), &transcript),
            "the submitted Supplement id resolves through submissions"
        );
        assert_ne!(
            turn.absorbed[0].as_str(),
            "item_supplement",
            "the raw ids differ, so the pairing is what proves membership"
        );
    }

    /// The record is durable: a fresh `ChainRecords` reads the anchor and the
    /// absorbed ids back, so a restart between the settle and the click keeps
    /// the same decision.
    #[test]
    fn a_turn_record_and_its_absorbed_ids_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        {
            let chains = ChainRecords::load(path.clone());
            chains.record_turn_anchor("ses_a", &anchor("msg_cola_anchor", 1_000));
            chains.record_absorbed_supplement(
                "ses_a",
                &MessageId::new("msg_cola_sup"),
                Some(&anchor("msg_cola_anchor", 1_000)),
            );
        }
        let reloaded = ChainRecords::load(path);
        assert_eq!(
            reloaded.turn_record("ses_a"),
            Some(record(anchor("msg_cola_anchor", 1_000), &["msg_cola_sup"])),
            "the Turn Record outlives the process"
        );
    }

    /// A different anchor replaces the entry with an empty absorbed set; the
    /// same anchor keeps it (a split, a continuation or a Wake).
    #[test]
    fn a_different_anchor_replaces_the_absorbed_set_and_the_same_anchor_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let first = anchor("msg_cola_first", 1_000);
        chains.record_turn_anchor("ses_a", &first);
        chains.record_absorbed_supplement("ses_a", &MessageId::new("msg_cola_sup"), Some(&first));

        chains.record_turn_anchor("ses_a", &first);
        assert_eq!(
            chains.turn_record("ses_a").map(|turn| turn.absorbed),
            Some(vec![MessageId::new("msg_cola_sup")]),
            "the same anchor keeps the absorbed set"
        );

        let second = anchor("msg_cola_second", 2_000);
        chains.record_turn_anchor("ses_a", &second);
        assert_eq!(
            chains.turn_record("ses_a"),
            Some(record(second, &[])),
            "a new Turn replaces the entry"
        );
    }

    /// A Supplement with no Turn Record waits without inventing one: the entry
    /// needs the landed anchor, so there is nothing durable to write yet.
    #[test]
    fn a_supplement_with_no_turn_record_waits_without_inventing_one() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.record_absorbed_supplement("ses_a", &MessageId::new("msg_cola_sup"), None);
        assert_eq!(chains.turn_record("ses_a"), None, "nothing is invented");
    }

    /// A Supplement that reaches the steer answer before any read captured the
    /// anchor waits in memory, then joins the record the first capture creates.
    #[test]
    fn a_supplement_before_the_anchor_capture_joins_the_created_record() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let supplement = MessageId::new("msg_cola_sup");
        chains.record_absorbed_supplement("ses_a", &supplement, None);
        assert_eq!(
            chains.turn_record("ses_a"),
            None,
            "the record needs the landed anchor"
        );

        let anchor = anchor("msg_cola_anchor", 1_000);
        chains.record_turn_anchor("ses_a", &anchor);
        assert_eq!(
            chains.turn_record("ses_a"),
            Some(record(anchor, &["msg_cola_sup"])),
            "the pending Supplement joins the record its capture creates"
        );
    }

    /// A Supplement that never gets an anchor is dropped when the Turn is
    /// released, so it cannot attach to a later Turn.
    #[test]
    fn a_pending_supplement_is_dropped_when_the_turn_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.record_absorbed_supplement("ses_a", &MessageId::new("msg_cola_sup"), None);
        chains.release("ses_a");
        let anchor = anchor("msg_cola_later", 2_000);
        chains.record_turn_anchor("ses_a", &anchor);
        assert_eq!(
            chains.turn_record("ses_a"),
            Some(record(anchor, &[])),
            "a later Turn does not inherit the dropped queue"
        );
    }

    /// A pending Supplement moves with a renamed Session.
    #[test]
    fn a_rename_moves_a_pending_supplement() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.record_absorbed_supplement("ses_old", &MessageId::new("msg_cola_sup"), None);
        chains.rename("ses_old", "ses_new");
        let anchor = anchor("msg_cola_anchor", 1_000);
        chains.record_turn_anchor("ses_new", &anchor);
        assert_eq!(
            chains.turn_record("ses_new"),
            Some(record(anchor, &["msg_cola_sup"])),
            "the pending id follows the recreated Session"
        );
    }

    /// A Supplement accepted for a NEW Turn before its anchor is captured must
    /// not join the previous Turn's record; it waits and joins the replacement.
    #[test]
    fn a_supplement_for_a_new_turn_does_not_join_the_previous_record() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let previous = anchor("msg_cola_previous", 1_000);
        chains.record_turn_anchor("ses_a", &previous);
        let supplement = MessageId::new("msg_cola_sup");
        chains.record_absorbed_supplement("ses_a", &supplement, None);
        assert_eq!(
            chains.turn_record("ses_a"),
            Some(record(previous, &[])),
            "the previous Turn does not gain the new Turn's Supplement"
        );

        let fresh = anchor("msg_cola_fresh", 2_000);
        chains.record_turn_anchor("ses_a", &fresh);
        assert_eq!(
            chains.turn_record("ses_a"),
            Some(record(fresh, &["msg_cola_sup"])),
            "the new record drains the pending Supplement"
        );
    }

    /// A Session with no Turn Record — a card from before ADR-0127, or a Turn
    /// whose anchor no read captured — is stale, even when its anchor is the
    /// read's only user message.
    #[test]
    fn a_session_with_no_turn_record_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        let transcript = SessionTranscript::new(vec![user("msg_cola_anchor", 1_000)]);
        assert!(
            !turn_admits_continue(&chains, "ses_a", &anchor("msg_cola_anchor", 1_000), &transcript),
            "no record means no proven Turn"
        );
    }

    /// The session rename carries the Turn Record (ADR-0127): the recreated id
    /// names the same Turn, so its anchor and absorbed set survive.
    #[test]
    fn a_rename_moves_the_turn_record() {
        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join(FILE));
        chains.record_turn_anchor("ses_old", &anchor("msg_cola_anchor", 1_000));
        chains.record_absorbed_supplement(
            "ses_old",
            &MessageId::new("msg_cola_sup"),
            Some(&anchor("msg_cola_anchor", 1_000)),
        );
        chains.rename("ses_old", "ses_new");
        assert_eq!(
            chains.turn_record("ses_old"),
            Some(record(anchor("msg_cola_anchor", 1_000), &["msg_cola_sup"])),
            "the old id forwards to the moved record"
        );
        assert_eq!(
            chains.turn_record("ses_new"),
            Some(record(anchor("msg_cola_anchor", 1_000), &["msg_cola_sup"]))
        );
    }
}
