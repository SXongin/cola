//! The Turn's streaming state (spec #298, A3).
//!
//! The accumulator, its card session and their value types live behind the
//! Turn's interface (the `impl Turn` blocks in the parent module). Nothing
//! here is reachable from outside the Turn module: the coordinator's card map
//! only ever names [`CardSession`], whose fields are visible only inside the
//! Turn module, and every read or write goes through a `Turn::` method. The
//! accumulator's own tests are the module's internal seam.

use super::disposition::Disposition;
#[cfg(test)]
use super::timeline::PartForm;
use super::timeline::{
    DeferredSettle, DeferredTool, MessageScope, PartFacts, PartSource, PlacementError, ReservationKeys,
    SyntheticEntry, TailFact, TailPlacement, Timeline, TimelineItem, TimelineKind, TranscriptKind,
};
#[cfg(test)]
use crate::backend::TranscriptMessage;
use crate::backend::runs::{RunKey, TaskEndingClass};
use crate::backend::{
    AgentCapabilities, BackgroundTask, Compaction, FileContent, MessageId, Part, PromptSkill,
    SessionTranscript, ToolCall, TurnAnchor, TurnDiffStats,
};
use crate::bridge::chain::{CursorFrontier, CursorPartKind, DeliveredCompaction, EndingKey, RenderedCursor};
use crate::bridge::handles::CardsHandle;
use crate::bridge::tasks::TaskCell;
use crate::feishu::card::first_n_chars_bytes;
use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind, TaskLedgerRow};
use crate::feishu::card::shell::{CardBuilder, RunningToolView};
use crate::feishu::card::tool_render::{
    FileDelivery, TodoPanel, ToolPanel, is_plan_call, todo_panel_estimate, tool_display_name,
};
use crate::feishu::card::tool_view::TaskLiveness;
use crate::feishu::card::vocab;
use crate::feishu::card::{AwaitingAction, CardState, format_tokens};
use indexmap::IndexMap;
use std::collections::HashMap;
use std::sync::Arc;

/// One part already rendered into this card, addressed by content: a part
/// payload carries no stable id (AGENTS.md pitfall `wire-shapes`), so text and reasoning dedupe
/// on the content itself — equal content never renders twice, whatever message
/// carried it.
///
/// A Compaction row is deliberately NOT keyed here: its dedup is per transcript
/// POSITION (two distinct compactions may render the same fields), so it is read
/// off the row the card already carries at that position
/// ([`StreamAccumulator::compaction_row`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum RenderedPart {
    Text(String),
    Reasoning(String),
}

/// A click's reservation of its Interaction Receipt's timeline position
/// (issue #1023): the ready-made [`ReservationKeys`] the Timeline minted, plus
/// an identity token, so a failed click's late cleanup cannot delete a retry's
/// fresh reservation for the same request. The map keyed by request id stays
/// here — the accumulator owns the reservation's lifecycle, not the Timeline.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReservedReceipt {
    pub(super) keys: ReservationKeys,
    /// Identity of this reservation, so a failed click's late cleanup cannot
    /// delete a retry's fresh reservation for the same request.
    pub(super) token: u64,
}

/// The Rendered Cursor resolved against one transcript read (spec #561): the
/// frontier's absolute position in THIS read, so a seeded render can treat
/// everything at or before it as delivered. `None` from
/// [`CursorSeed::resolve`] when the cursor names a part this read cannot
/// place — the projection must then fall back rather than guess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorSeed {
    pub(super) frontier: Option<SeedFrontier>,
    /// The tool call ids whose newest delivered state was `running` (spec
    /// #561's live set): resolved by identity against the whole read — still
    /// running renders display-only, settled joins the timeline once.
    pub(super) live_calls: std::collections::BTreeSet<String>,
    /// The live-set ids the resolving read actually carried (spec #561, review
    /// #569): a V2 read can be truncated at its page cap, so a call outside it
    /// cannot render on the successor — only a call the read carries may drop
    /// the old card's running panel.
    pub(super) resolved_live_calls: std::collections::BTreeSet<String>,
    /// The Turn window the seed renders beyond the accumulator's own (spec
    /// #561, ticket #565): the orphaned Turn's anchor carried onto a card
    /// whose own Turn is a different one (the message-first race). `None` when
    /// the seed's Turn IS the accumulator's (the projection), so one seed
    /// shape serves both and `render_turn_parts` walks the scope itself.
    pub(super) scope: Option<TurnAnchor>,
}

/// The frontier's resolved place in one read: the message's index in the
/// read's `messages` vec plus the part's ordinal in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SeedFrontier {
    pub(super) message_id: MessageId,
    pub(super) message_pos: usize,
    pub(super) part_index: usize,
    pub(super) kind: CursorPartKind,
    pub(super) delivered_chars: usize,
    /// The newest text/reasoning part at or before the frontier, when the
    /// frontier itself is a settled tool (spec #561, review #569): the part
    /// [`Self::delivered_chars`] belongs to, which still renders its growth.
    /// `None` when the frontier IS the text/reasoning part, or a tool frontier
    /// has no text before it.
    pub(super) extent_pos: Option<(usize, usize)>,
    /// Whether the part at the frontier is a REPLACEMENT this read carries in
    /// the recorded slot — a tool whose start time no longer matches (spec
    /// #561, review #569). The tool itself must render: nothing may be skipped
    /// past a part this read replaced, so [`CursorSeed::cut`] leaves it
    /// undelivered. Text/reasoning parts express the same rule with
    /// `delivered_chars = 0`.
    pub(super) replacement: bool,
}

/// A text/reasoning part's content, `""` for anything else.
fn text_part_text(part: &crate::backend::Part) -> &str {
    match part {
        crate::backend::Part::Text(text) => text.text.as_str(),
        crate::backend::Part::Reasoning(reasoning) => reasoning.text.as_str(),
        _ => "",
    }
}

/// A text/reasoning part's cursor kind, `None` for anything else.
fn text_part_kind(part: &crate::backend::Part) -> Option<CursorPartKind> {
    match part {
        crate::backend::Part::Text(_) => Some(CursorPartKind::Text),
        crate::backend::Part::Reasoning(_) => Some(CursorPartKind::Reasoning),
        _ => None,
    }
}

impl CursorSeed {
    /// Resolve `cursor` against `transcript` (spec #561): `None` when the
    /// frontier names a message/part this read does not carry at all, or its
    /// kind no longer matches — nothing may be skipped then. A text/reasoning
    /// part that only changed identity (a start time or delivered prefix that
    /// no longer matches) resolves as a CUT-AT-0 frontier instead: that part
    /// renders in full while everything before it stays delivered, so a
    /// rewrite cannot lose the tail (review #569).
    pub(crate) fn resolve(transcript: &SessionTranscript, cursor: &RenderedCursor) -> Option<Self> {
        let frontier = match &cursor.frontier {
            None => None,
            Some(frontier) => {
                let message_pos = transcript
                    .messages
                    .iter()
                    .position(|message| message.id == frontier.message_id)?;
                let part = transcript.messages[message_pos].parts.get(frontier.part_index)?;
                let (matches_kind, part_started_at) = match part {
                    crate::backend::Part::Text(text) => {
                        (frontier.kind == CursorPartKind::Text, text.started_at)
                    }
                    crate::backend::Part::Reasoning(reasoning) => {
                        (frontier.kind == CursorPartKind::Reasoning, reasoning.started_at)
                    }
                    crate::backend::Part::Tool(call) => {
                        (frontier.kind == CursorPartKind::Tool, call.started_at)
                    }
                    // A Compaction (ADR-0082, ticket #722) is a frontier
                    // POSITION, not a text extent: the kind matches and the
                    // part carries no server clock of its own. The extent lands
                    // on the empty prefix, so the frontier verifies and the
                    // chain is consumed rather than falling back for ever.
                    crate::backend::Part::Compaction(_) => {
                        (frontier.kind == CursorPartKind::Compaction, None)
                    }
                    _ => (false, None),
                };
                // The frontier's identity is the message, the ordinal and the
                // kind: a part that is not even the same kind in that slot
                // cannot be placed at all, and the seed falls back. A
                // text/reasoning part whose server start time or delivered
                // prefix no longer matches, by contrast, is a rewrite or a
                // replacement — not a reason to drop the seed: the frontier is
                // CUT AT 0, so that part renders in full while everything
                // before it stays delivered (review #569). A grown part keeps
                // the matching prefix and still renders only its tail.
                if !matches_kind {
                    return None;
                }
                let start_matches = frontier.started_at == part_started_at;
                // A tool-kind frontier carries the newest text/reasoning part's
                // delivered extent: resolve that part in THIS read — the part
                // the cut and the digest belong to.
                let extent_target = if frontier.kind == CursorPartKind::Tool {
                    match transcript.newest_text_before(message_pos, frontier.part_index) {
                        Some((extent_pos, _chars)) => Some(extent_pos),
                        // No text before the tool: no extent may ride along.
                        None if frontier.delivered_chars == 0 => None,
                        None => return None,
                    }
                } else {
                    None
                };
                let extent_part = match extent_target {
                    Some((pos, index)) => transcript.messages[pos].parts.get(index)?,
                    None => part,
                };
                let extent_chars = text_part_text(extent_part).chars().count();
                // A cursor delivered past the read's content is not the read
                // the cursor came from (a rewrite, compaction, a recreated
                // part): the prefix cannot be verified, so the frontier cuts at
                // 0 and that part renders in full rather than skipping it.
                let verified = frontier.delivered_chars <= extent_chars;
                // A cursor carrying no digest — an older release — falls back
                // rather than guess (the one-release migration seam).
                let expected_digest = frontier.prefix_digest?;
                let delivered_prefix: String = text_part_text(extent_part)
                    .chars()
                    .take(frontier.delivered_chars)
                    .collect();
                let digest_matches = verified
                    && crate::bridge::chain::cursor_prefix_digest(&delivered_prefix) == expected_digest;
                let keep_extent = start_matches && digest_matches;
                let frontier = match frontier.kind {
                    CursorPartKind::Tool => match extent_target {
                        // The tool itself changed (or its text target was
                        // rewritten): degrade to the target as the frontier,
                        // so the tool and everything after it render normally
                        // and the target renders from its verified cut.
                        Some((target_pos, target_index)) if !keep_extent => {
                            let kind = text_part_kind(extent_part)?;
                            SeedFrontier {
                                message_id: frontier.message_id.clone(),
                                message_pos: target_pos,
                                part_index: target_index,
                                kind,
                                delivered_chars: if digest_matches {
                                    frontier.delivered_chars
                                } else {
                                    0
                                },
                                extent_pos: None,
                                replacement: false,
                            }
                        }
                        Some((target_pos, target_index)) => SeedFrontier {
                            message_id: frontier.message_id.clone(),
                            message_pos,
                            part_index: frontier.part_index,
                            kind: CursorPartKind::Tool,
                            delivered_chars: frontier.delivered_chars,
                            extent_pos: Some((target_pos, target_index)),
                            replacement: false,
                        },
                        // No text target: nothing is skipped past the tool. A
                        // tool whose start time no longer matches is a
                        // REPLACEMENT — like a rewritten text part, it is the
                        // frontier itself and renders (cut 0), so everything
                        // before it stays delivered and its result is never
                        // omitted (spec #561, review #569).
                        None => SeedFrontier {
                            message_id: frontier.message_id.clone(),
                            message_pos,
                            part_index: frontier.part_index,
                            kind: CursorPartKind::Tool,
                            delivered_chars: 0,
                            extent_pos: None,
                            replacement: !start_matches,
                        },
                    },
                    _ => SeedFrontier {
                        message_id: frontier.message_id.clone(),
                        message_pos,
                        part_index: frontier.part_index,
                        kind: frontier.kind,
                        delivered_chars: if keep_extent { frontier.delivered_chars } else { 0 },
                        extent_pos: None,
                        replacement: false,
                    },
                };
                Some(frontier)
            }
        };
        let resolved_live_calls = cursor
            .live_calls
            .iter()
            .filter(|call_id| transcript.tool_call(call_id).is_some())
            .cloned()
            .collect();
        Some(Self {
            frontier,
            live_calls: cursor.live_calls.clone(),
            resolved_live_calls,
            scope: None,
        })
    }

    /// The seed a fresh Turn's takeover resolves from the orphan record's
    /// Rendered Cursor (spec #561, ticket #565): the cursor against this read
    /// plus the orphaned Turn's own window as the seed's scope, so the
    /// successor's render continues the orphan's content past its own Turn.
    /// `None` when the read cannot place the cursor, so the caller keeps the
    /// gap pending and retries on a later read instead of consuming it (spec
    /// #561, review #569).
    pub(crate) fn for_orphan_resolving(
        transcript: &SessionTranscript,
        cursor: &RenderedCursor,
        scope: &TurnAnchor,
    ) -> Option<Self> {
        Self::resolve(transcript, cursor).map(|seed| Self {
            scope: Some(scope.clone()),
            ..seed
        })
    }

    /// The cursorless record's fallback seed (spec #561, ticket #565): no
    /// frontier — nothing replays — but the orphaned Turn's still-live calls
    /// enter the live set exactly as ADR-0068's carry did. A plan carrier is
    /// excluded: the successor's own reads rebuild the plan from its neutral
    /// fact.
    pub(crate) fn live_calls_only(transcript: &SessionTranscript, scope: &TurnAnchor) -> Self {
        let live_calls: std::collections::BTreeSet<String> = transcript
            .turn_running_tools(scope)
            .iter()
            .filter(|call| !is_plan_call(call))
            .map(|call| call.identity.call_id.clone())
            .collect();
        Self {
            frontier: None,
            resolved_live_calls: live_calls.clone(),
            live_calls,
            scope: None,
        }
    }

    /// Where the part at `(message_pos, part_index)` sits relative to the
    /// cut: delivered (skip), the frontier itself (render the suffix), or
    /// undelivered (render normally). A tool-kind frontier covers everything
    /// up to and including itself, while the delivered extent still belongs to
    /// the newest text/reasoning part at or before it — that part renders its
    /// growth (spec #561, review #569).
    pub(super) fn cut(&self, message_pos: usize, part_index: usize) -> SeedCut {
        let Some(frontier) = &self.frontier else {
            return SeedCut::Undelivered;
        };
        let pos = (message_pos, part_index);
        let frontier_pos = (frontier.message_pos, frontier.part_index);
        if let Some(extent_pos) = frontier.extent_pos {
            if pos < extent_pos {
                return SeedCut::Delivered;
            }
            if pos == extent_pos {
                return SeedCut::Frontier(frontier.delivered_chars);
            }
            return if pos <= frontier_pos {
                SeedCut::Delivered
            } else {
                SeedCut::Undelivered
            };
        }
        if frontier.kind == CursorPartKind::Tool {
            // A REPLACEMENT tool at the frontier renders (cut 0): nothing may
            // be skipped past a part this read replaced, or its result would be
            // omitted (spec #561, review #569).
            return if pos < frontier_pos || (pos == frontier_pos && !frontier.replacement) {
                SeedCut::Delivered
            } else {
                SeedCut::Undelivered
            };
        }
        match pos.cmp(&frontier_pos) {
            std::cmp::Ordering::Less => SeedCut::Delivered,
            std::cmp::Ordering::Equal => SeedCut::Frontier(frontier.delivered_chars),
            std::cmp::Ordering::Greater => SeedCut::Undelivered,
        }
    }

    /// Whether the cursor's live set named calls the resolving read ACTUALLY
    /// carried (spec #561, ticket #564, review #569): the successor resolves
    /// each one by identity — a still-running call renders display-only there,
    /// a settled one joins its timeline exactly once — so the collected old
    /// card must drop the running markers it left behind. A call outside the
    /// read (a truncated V2 transcript) cannot render on the successor: its
    /// panel stays on the old card as a frozen marker rather than vanishing
    /// from both. The per-call set the collect strips by (review #569); empty
    /// when no named call resolved.
    pub(crate) fn resolved_calls(&self) -> Vec<String> {
        self.resolved_live_calls.iter().cloned().collect()
    }
}

/// What a seeded render owes one transcript part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SeedCut {
    /// At or before the frontier: already delivered, never rendered again.
    Delivered,
    /// The frontier part itself: only its undelivered suffix renders.
    Frontier(usize),
    /// After the frontier: an ordinary render.
    Undelivered,
}

// The live (unsettled) tool tail is the Timeline's `TailPlacement` (spec
// #1040): the key, display clock, merge identity, floor, owning message and
// part, call id and pinned `seq` allocated when its call first appeared, so the
// settle move into the timeline lands in the call's original order and keeps
// the reader's fold state (ADR-0045).

/// A card as built for one message: the JSON, whether the timeline had to
/// split (the caller then sends a continuation), and the element ranges of the
/// live interaction blocks this card renders — empty on finalized slices, whose
/// tail belongs to the newest card.
pub(super) struct BuiltCard {
    pub(super) card: serde_json::Value,
    pub(super) full: bool,
    /// The timeline index this body rendered up to (exclusive). A content
    /// rejection skips exactly this slice before the chain continues on a new
    /// card (issue #886), so the flush never re-renders content Feishu already
    /// refused.
    pub(super) end: usize,
    /// The CONTENT identity of `render_from..end` at build time. A streaming
    /// part merges into an existing entry without adding one, so `timeline_len`
    /// alone cannot tell whether the refused payload is still what the timeline
    /// holds; the flush skips only a slice whose fingerprint is unchanged.
    pub(super) slice: SliceFingerprint,
    pub(super) spans: Vec<crate::bridge::card_handles::BlockSpan>,
    /// The Rendered Cursor this body delivers (spec #561): the frontier of the
    /// newest text/reasoning part it renders and the tool ids whose delivered
    /// state it shows. The flush stages it before the write and drains it into
    /// the Chain Record once that write is confirmed.
    pub(super) cursor: RenderedCursor,
    /// How far this body carries the chain's pending orphan gap (spec #561,
    /// review #569), when one is owed and the body rendered any of it.
    pub(super) gap: Option<GapCoverage>,
    /// The Task Endings of the ledger entries THIS body rendered (ADR-0080):
    /// exactly the entries whose shown bits this delivered body may flip — a
    /// split's prefix carries only its own, and the continuation carries the
    /// rest.
    pub(super) rendered_endings: Vec<EndingKey>,
    /// The Compaction revisions THIS body's timeline range showed (issue
    /// #1049): the revisions whose confirmed delivery the Chain Record
    /// remembers, so a split or a restart can tell a delivered `running` row
    /// from one whose terminal revision never reached a card. A split's prefix
    /// carries only its own rows, the continuation the rest.
    pub(super) rendered_compactions: Vec<DeliveredCompaction>,
}

/// A cheap content identity of the timeline slice one card body rendered
/// (issue #886). The entry COUNT alone is not enough: a streaming text or
/// reasoning part merges into its existing entry, so the slice can grow while
/// `timeline_len` stays the same. The flush compares this against the refused
/// payload's before skipping a slice, so content that arrived while the write
/// was in flight is never dropped unseen.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct SliceFingerprint {
    entries: usize,
    content: u64,
}

impl SliceFingerprint {
    fn of(items: &[TimelineItem], tools: &IndexMap<String, ToolPanel>) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for item in items {
            item.seq().hash(&mut hasher);
            hash_slice_content(item.kind(), tools, &mut hasher);
            item.lead().hash(&mut hasher);
        }
        Self {
            entries: items.len(),
            content: hasher.finish(),
        }
    }
}

/// Hash the content a timeline entry can change IN PLACE while a card write is
/// in flight: streamed text/reasoning, an updated compaction row, a receipt's
/// line. Values are hashed, not lengths, so a same-length rewrite (a compaction
/// summary swapping one sentence for another) is still detected. A settled tool
/// panel is immutable and lives in `tools`, so its entry only carries the call
/// id.
fn hash_slice_content(
    kind: &TimelineKind,
    tools: &IndexMap<String, ToolPanel>,
    hasher: &mut impl std::hash::Hasher,
) {
    use std::hash::Hash;
    match kind {
        TimelineKind::Text(text)
        | TimelineKind::Reasoning(text)
        | TimelineKind::Receipt(text)
        | TimelineKind::UserMessage(text) => text.hash(hasher),
        TimelineKind::Tool(call_id) => {
            call_id.hash(hasher);
            // A settled panel is otherwise immutable, but its File Delivery is
            // resolved ASYNCHRONOUSLY after it settles (ADR-0076): an
            // Unresolved -> Embedded change while the refused write is in
            // flight must be visible to the fingerprint, or the continuation
            // would skip the new image.
            if let Some(panel) = tools.get(call_id) {
                hash_tool_panel(panel, hasher);
            }
        }
        TimelineKind::LedgerEntry(entry, ending) => {
            entry.label.hash(hasher);
            entry.id.hash(hasher);
            entry.started_at.hash(hasher);
            entry.finished_at.hash(hasher);
            match &entry.ending {
                TaskEnding::Wake { state } => {
                    0u8.hash(hasher);
                    state.hash(hasher);
                }
                TaskEnding::RuntimeEnded => 1u8.hash(hasher),
                TaskEnding::Lost => 2u8.hash(hasher),
                TaskEnding::Cleaned => 3u8.hash(hasher),
                TaskEnding::ClientFailed => 4u8.hash(hasher),
                TaskEnding::ClientCancelled => 5u8.hash(hasher),
            }
            ending.is_some().hash(hasher);
        }
        TimelineKind::Compaction(compaction) => {
            compaction.status.hash(hasher);
            compaction.reason.hash(hasher);
            compaction.summary.hash(hasher);
            compaction.error.hash(hasher);
            // The row's title renders the compaction's own usage (ADR-0044).
            match compaction.usage {
                Some(usage) => {
                    usage.input.hash(hasher);
                    usage.output.hash(hasher);
                    usage.total.hash(hasher);
                    usage.cache_read.hash(hasher);
                    usage.cache_write.hash(hasher);
                }
                None => 0u8.hash(hasher),
            }
        }
    }
}

/// Hash the parts of a settled tool panel a card renders and that can change
/// after it settles (ADR-0076's asynchronous file delivery). The panel's
/// input/output/metadata are final by the time the call joins the timeline; a
/// running panel rides the tail, which every continuation re-renders.
fn hash_tool_panel(panel: &ToolPanel, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    panel.name().hash(hasher);
    match panel.status() {
        crate::backend::ToolStatus::Pending => 0u8.hash(hasher),
        crate::backend::ToolStatus::Running => 1u8.hash(hasher),
        crate::backend::ToolStatus::Completed => 2u8.hash(hasher),
        crate::backend::ToolStatus::Error => 3u8.hash(hasher),
        crate::backend::ToolStatus::Other(other) => {
            4u8.hash(hasher);
            other.hash(hasher);
        }
        crate::backend::ToolStatus::Unknown => 5u8.hash(hasher),
    }
    for file in panel.files() {
        file.content.uri.hash(hasher);
        file.content.mime.hash(hasher);
        file.content.name.hash(hasher);
        file.content.size.hash(hasher);
        match &file.delivery {
            FileDelivery::Unresolved => 0u8.hash(hasher),
            FileDelivery::Embedded { image_key } => {
                1u8.hash(hasher);
                image_key.hash(hasher);
            }
            FileDelivery::SentAsFile => 2u8.hash(hasher),
            FileDelivery::FileSendOutcomeUnknown => 3u8.hash(hasher),
            FileDelivery::SentAsRichText => 4u8.hash(hasher),
            FileDelivery::Undelivered => 5u8.hash(hasher),
        }
    }
}

/// How far ONE built card body carries the chain's pending orphan gap (spec
/// #561, review #569): captured per body, so a gap split across cards is not
/// mistaken for a delivered one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GapCoverage {
    /// The gap's cursor advanced to the newest gap content the body covers.
    /// A confirmed write persists it, so a restart — or the next slice's
    /// build — resumes after the delivered part instead of re-rendering it.
    pub(super) frontier: CursorFrontier,
    /// Whether the body reached the gap's END (its last rendered entry). Only
    /// then may a confirmation clear the durable gap; a body that stops
    /// mid-gap leaves the remaining tail owed.
    pub(super) complete: bool,
}

/// Estimated serialized size (bytes) of one collapsible tool panel, mirroring
/// [`StreamAccumulator::estimate_split_index`]'s accounting (element overhead
/// plus the capped input and output the renderer keeps — the output a `write`
/// call's own `content` body, #788 — plus the File Content tracking block the
/// panel body appends, one `img` element per embedded image, the compact file
/// marker the folded header carries — ADR-0076 — the folded header's file
/// detail, the 「📂 打开」 button a `write`/`edit`/file-`read` panel carries
/// inside the fold, the trailing note a `write` call reports after its content,
/// and the note a clipped `read` body appends beside it, ADR-0083 §8
/// amendment, #766/#770/#788). Shared by the timeline's tool items and the todo
/// tail reserve, so every place a panel's bytes are summed charges its images,
/// its header marker, its file detail, its button and its notes too.
/// `session_id` is the same routing the card build renders the button with —
/// exactly what renders is charged, never more.
fn panel_estimate(p: &ToolPanel, session_id: Option<&str>) -> usize {
    let input = p
        .input()
        .map(|x| x.to_string())
        .map(|s| first_n_chars_bytes(&s, 400))
        .unwrap_or(0);
    let output = crate::feishu::card::tool_render::panel_output_estimate(p);
    400 + input
        + output
        + crate::feishu::card::tool_render::file_tracking_estimate(p)
        + crate::feishu::card::tool_render::file_image_estimate(p)
        + crate::feishu::card::tool_render::file_header_marker_estimate(p)
        + crate::feishu::card::tool_render::panel_file_detail_estimate(p)
        + crate::feishu::card::tool_render::panel_target_detail_estimate(p)
        + crate::feishu::card::tool_render::tool_open_button_estimate(p, session_id)
        + crate::feishu::card::tool_render::preview_truncation_note_estimate(p, session_id)
}

/// The content hash of one panel's File Content at `index` (ADR-0076), or
/// `None` when the panel no longer holds that position. The render path
/// re-validates a resolved upload against it before attaching the key, so an
/// upload that outlived the panel's revision cannot mark a different file.
fn panel_file_hash(panel: &ToolPanel, index: usize) -> Option<u64> {
    panel.files().get(index).and_then(|file| {
        file.content
            .bytes()
            .map(|bytes| file_content_hash(&file.content, &bytes))
    })
}

/// A permission request surfaced inline on the streaming card (instead of a
/// separate card), so the whole turn lives on ONE card.
#[derive(Debug, Clone)]
pub(super) struct PendingPermission {
    pub(super) session_id: String,
    pub(super) request_id: String,
    /// The full markdown body the block renders (action, patterns/diff).
    pub(super) body: String,
    /// Compact one-line form of the same request (action + first pattern /
    /// edited file) for the Interaction Receipt — receipts name their target
    /// even where the position cannot (ADR-0038).
    pub(super) target: String,
    pub(super) directory: String,
    /// Whether the backend advertised a session-scoped Always reply for this
    /// request; the block then offers the button and its scope copy.
    pub(super) always_supported: bool,
    /// The request's decision surface (issue #1094): a privileged approval
    /// renders without the auto-accept control, and a host-only one without
    /// any approval control.
    pub(super) decision: crate::backend::types::PermissionDecision,
    /// The patterns digest of a summary surface (a confirmed companion
    /// delivered the full content). `None` for an ordinary in-budget block,
    /// which does not need the surface proof.
    pub(super) summary_digest: Option<u64>,
    /// The asking tool call's server time at surfacing, when the sweep drained
    /// the session first (issue #1023). The Interaction Receipt records it as
    /// its server-time cut, so content the server wrote after the click can
    /// never sort above the receipt under clock skew. `None` for a block that
    /// reached the card without a surfacing read (a busy-follow seed, a restart
    /// re-adoption) — the receipt then keeps the old behaviour. A re-hosted
    /// block keeps the anchor its first surfacing captured.
    pub(super) asked_at: Option<i64>,
}

/// A `question` tool request surfaced inline on the streaming card. `answers[i]`
/// tracks which questions are already answered (None = open), kept in sync with
/// the flow's [`crate::bridge::question::QuestionState`].
#[derive(Debug, Clone)]
pub(super) struct PendingQuestion {
    pub(super) request_id: String,
    pub(super) session_id: String,
    /// The request's title (an elicitation's message); inline blocks render it
    /// themselves because the streaming card's header is the turn's.
    pub(super) title: String,
    pub(super) questions: Vec<crate::backend::types::QuestionInfo>,
    /// Set when the request has no answerable fields; the block shows the
    /// reason and only a decline.
    pub(super) uncollectable: Option<crate::backend::types::UncollectableReason>,
    pub(super) directory: String,
    /// Display selection per question (locked answer, or live multi-select
    /// toggles). Mirrors `question_elements`' `answered` slice.
    pub(super) answers: Vec<Option<Vec<String>>>,
    /// Whether each question is finalized (single-select answered, multi-select
    /// confirmed) — its controls collapse to a static 已选 line.
    pub(super) done: Vec<bool>,
    /// The question the reader last switched to (issue #917 part 3): rendered
    /// open while it is still unanswered, otherwise the first unanswered one
    /// resolves it (`question::open_index`). Mirrors the flow's
    /// [`crate::bridge::question::QuestionState::open`].
    pub(super) open: usize,
    /// The unsubmitted text per question, seeded into the open question's box
    /// as `default_value` so a switch does not lose what was typed.
    pub(super) drafts: Vec<String>,
    /// The asking tool call's server time at surfacing, when the sweep drained
    /// the session first (issue #1023) — the Interaction Receipt's server-time
    /// cut. See [`PendingPermission::asked_at`].
    pub(super) asked_at: Option<i64>,
}

impl PendingQuestion {
    /// Whether this block renders a free-text input the Host may be typing
    /// into (issue #917): the OPEN question, while it is unanswered and has a
    /// custom-answer box or a numeric form. A finalized field renders no
    /// controls at all, so it never counts, and the card only ever renders ONE
    /// open question at a time (the rest fold), so only that one can hold
    /// unsubmitted text. The same predicate resolves the open question
    /// (`question::open_index`) and renders the input (`renders_typed_input`),
    /// so the card and the freeze cannot disagree.
    pub(super) fn awaits_typed_answer(&self) -> bool {
        crate::feishu::card::question::open_index(self.questions.len(), &self.done, self.open)
            .and_then(|i| self.questions.get(i))
            .is_some_and(crate::feishu::card::question::renders_typed_input)
    }
}

/// One entry in a card's interaction section: a live permission or question
/// block, or the tombstone of the receipt left once resolved. The section has/// ONE representation (this list), ONE mutation API (the `*_interaction`
/// methods on [`StreamAccumulator`]) and one render point for live blocks
/// (`build_card_inner`'s tail): every update — add, state change, resolve —
/// goes through that seam, so what the card renders cannot drift from the
/// accumulator's in-flight state (ADR-0038).
#[derive(Debug, Clone)]
pub(super) enum InteractionBlock {
    Permission(PendingPermission),
    Question(PendingQuestion),
    /// Tombstone for a resolved request (its id): the section keeps it so a
    /// racing poll cannot re-surface the block, while the rendered line lives
    /// in the timeline ([`TimelineKind::Receipt`]) — the one render source
    /// (ADR-0038, rule 4).
    Receipt(String),
}

impl InteractionBlock {
    /// The request this block belongs to (unique across kinds).
    pub(super) fn request_id(&self) -> &str {
        match self {
            InteractionBlock::Permission(p) => &p.request_id,
            InteractionBlock::Question(q) => &q.request_id,
            InteractionBlock::Receipt(request_id) => request_id,
        }
    }

    /// Whether the block still awaits the Host (a receipt is settled).
    pub(super) fn is_live(&self) -> bool {
        !matches!(self, InteractionBlock::Receipt(_))
    }

    /// The directory that owns the block's request — the scope a sweep judges
    /// a vanished request in. Empty for a receipt tombstone, whose request is
    /// already settled.
    pub(super) fn directory(&self) -> &str {
        match self {
            InteractionBlock::Permission(p) => &p.directory,
            InteractionBlock::Question(q) => &q.directory,
            InteractionBlock::Receipt(_) => "",
        }
    }

    /// The session that owns the block's request (a sub-task child carries its
    /// own id). Empty for a receipt tombstone.
    pub(super) fn session_id(&self) -> &str {
        match self {
            InteractionBlock::Permission(p) => &p.session_id,
            InteractionBlock::Question(q) => &q.session_id,
            InteractionBlock::Receipt(_) => "",
        }
    }

    /// The asking tool call's server time, when the block was surfaced by a
    /// read that saw it (issue #1023). Empty for a receipt tombstone.
    pub(super) fn asked_at(&self) -> Option<i64> {
        match self {
            InteractionBlock::Permission(p) => p.asked_at,
            InteractionBlock::Question(q) => q.asked_at,
            InteractionBlock::Receipt(_) => None,
        }
    }

    /// The compact one-line target an Interaction Receipt names for this block
    /// (ADR-0038, rule 4): permissions carry their action + first pattern /
    /// edited file (computed at inline time), questions their own text (or a
    /// clipped header when a field has none). Derived from the block itself,
    /// never from a click payload, so a malformed callback cannot write
    /// arbitrary markdown onto a card.
    pub(super) fn receipt_target(&self) -> String {
        match self {
            InteractionBlock::Permission(p) => p.target.clone(),
            InteractionBlock::Question(q) => crate::feishu::card::question::question_target(&q.questions),
            InteractionBlock::Receipt(_) => String::new(),
        }
    }
}

/// The turn-start work context (ADR-0019): the session directory plus the git
/// halves the Turn Footer shows. Captured before the prompt runs, applied to
/// the live card separately (see [`StreamAccumulator::capture_work_context`]).
#[derive(Debug, Clone, Default)]
pub(super) struct WorkContext {
    pub(super) directory: String,
    pub(super) project_name: Option<String>,
    pub(super) git: crate::git::GitState,
}

/// One queued Card Chain split (ADR-0043): the message its continuation must
/// reply to, why it was requested, and whether its receipt line has already
/// been written into the accumulator. The flag keeps the receipt
/// exactly-once when a continuation send fails and the split is retried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingSplit {
    /// The message the continuation replies to (the newest queued split).
    pub(super) reply_to: String,
    pub(super) kind: super::SplitKind,
    pub(super) receipt_pushed: bool,
    /// The timeline key the receipt takes, when it must sort at a SERVER time
    /// instead of cola's "now": a Wake continuation's 承接 line precedes work
    /// whose server times are already in the past at poll time (ADR-0059).
    /// `None` — every Supplement and `/card` pull — keeps the
    /// resolution-moment key, unchanged. The line also names the Wake it
    /// covers, marked so the merged-path entry cannot double it.
    pub(super) line: Option<super::ContinuationLine>,
    /// Whether the outgoing card already received this split's ledger handover
    /// (ADR-0060): the read's remaining list left it and/or a retiring Wake's
    /// completion entry arrived. A terminal card that received one still owes
    /// the handover PATCH — its ending kept intact — while an untouched
    /// terminal card is left alone.
    pub(super) handover: bool,
}

/// One live card per session: the streaming accumulator plus the card identity
/// chain — the current live card's message id, updated in place by
/// `flush_card` (including continuation cards). Replaces the two per-session
/// maps kept in lockstep; owned by the cards handle's per-session map.
#[derive(Clone)]
pub struct CardSession {
    pub(super) acc: StreamAccumulator,
    pub(super) card_message_id: Option<String>,
    /// The header signature of the last flush, compared on each poll so the
    /// card is re-flushed when the progress timer / state changes even with no
    /// new content (ADR-0014).
    pub(super) last_header_sig: String,
    /// The context segment's render inputs as of the last flush (ADR-0044),
    /// compared each poll so a step's usage change flushes even when no part
    /// and no header second changed.
    pub(super) last_context_sig: (i64, Option<i64>),
    /// The Supplement split queue (ADR-0043), in arrival order — never
    /// coalesced. The serving rule: the flush that finalizes the live card
    /// writes one receipt per queued supplement (arrival order) and sends
    /// exactly ONE continuation, replied to the NEWEST queued supplement,
    /// carrying only the delta after the finalized slice; a successful send
    /// clears the queue. While the chain still owes that continuation (a failed
    /// send, or a finalized slice carrying the remainder), the newest entry
    /// stays the anchor and only supplements whose receipt was not written yet
    /// get one — so a retry duplicates nothing and a later arrival is still
    /// served.
    pub(super) pending_split: Vec<PendingSplit>,
    /// Whether the tracked card is still the live (growing) card that flushes
    /// update in place. True until a split finalizes it; a continuation that
    /// fits becomes the new live card, while one that is itself over the size
    /// budget stays FINALIZED (and is never overwritten). Persisted so a flush
    /// that exhausted the chain bound — or died between a finalize and its
    /// continuation — resumes the chain instead of losing the slice it sent.
    pub(super) card_is_live: bool,
    /// The card messages whose proved-unsent prefix retries are **parked**
    /// until this card no longer renders a typed answer (ADR-0116, #1208): the
    /// flush claims each (so it converges) but the drain must not repaint the
    /// box. The next flush that finds no open typed answer releases them.
    pub(super) held_prefixes: Vec<String>,
    /// The chain's identity, handed out fresh by [`CardSession::new`]. A
    /// replacing session (a new Turn, an external arm, a Wake continuation
    /// armed from scratch) gets a new one, so a render loop can tell "my
    /// chain still exists" from "something else took the session over" even
    /// when the two share a Turn anchor — a Wake continuation continues the
    /// SAME Turn, so the anchor alone cannot tell them apart (ADR-0059).
    chain_id: u64,
    /// The Chat a continuation card goes to at the TOP LEVEL when the chain
    /// has no reply target: a Wake continuation armed after a restart sends
    /// its first card top-level (there is no user message to reply to), so a
    /// later size split must follow it there instead of stopping the chain
    /// mid-way. `None` — every reply-anchored chain — keeps the continuation
    /// reply-only, exactly as before.
    pub(super) fallback_chat: Option<String>,
}

/// Hands out a fresh [`CardSession::chain_id`] per created session.
fn next_chain_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Hands out the next **cursor stage stamp** (spec #561, review #569; issue
/// #1186): the token minted when a card body is staged, in ONE process-global
/// monotone space. The stamp — not a per-accumulator counter — is what orders
/// the durable record's cursor writes, because every replacing accumulator (a
/// new Turn, an external arm, a Wake continuation) restarts its own numbering,
/// so a straggler stage from the replaced one would compare as NEWER than
/// anything its replacement staged. A process life is the whole scope: the
/// records keep the stamp in memory only, and a restart starts both afresh.
pub(crate) fn next_cursor_stage() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl CardSession {
    /// New session card: the header signature starts empty so the first poll
    /// always flushes (stamping the progress timer). `card_message_id` is the
    /// live card to update in place.
    pub(super) fn new(acc: StreamAccumulator, card_message_id: Option<String>) -> Self {
        let last_context_sig = acc.context_sig();
        Self {
            acc,
            card_message_id,
            last_header_sig: String::new(),
            last_context_sig,
            pending_split: Vec::new(),
            card_is_live: true,
            held_prefixes: Vec::new(),
            chain_id: next_chain_id(),
            fallback_chat: None,
        }
    }

    /// The live Background Task rows this chain's card shows (ADR-0128): what a
    /// runtime restart would kill. A terminal card's ledger is empty, so a
    /// finished chain never inflates the count.
    pub(crate) fn live_run_count(&self) -> usize {
        self.acc.ledger.len()
    }

    /// The unanswered Question/Permission request ids rendered INLINE on this
    /// card (ADR-0128): those have no standalone card, so the restart's
    /// confirmation must count them from here.
    pub(crate) fn live_request_ids(&self) -> Vec<&str> {
        self.acc.live_request_ids()
    }

    /// This session's chain identity (see the field's docs).
    pub(super) fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// The card's Turn anchor, for a caller outside this module that needs the
    /// run scope (the cleanup click's reconcile).
    pub(crate) fn card_turn_anchor(&self) -> Option<&crate::backend::TurnAnchor> {
        self.acc.turn_anchor()
    }

    /// Whether the accumulator still owes an unrendered orphan gap (spec #561,
    /// review #569): the durable fact on the Chain Record is the only record of
    /// that tail until a read places it and a confirmed write carries it, so
    /// the record must not be released while it waits.
    pub(crate) fn owes_pending_gap(&self) -> bool {
        self.acc.pending_gap.is_some() && !self.acc.gap_rendered
    }

    /// True while this card belongs to a Turn that has not finished: the pull
    /// condition for `/card` (ADR-0043, 2026-09-22 amendment). A terminal card
    /// (Done/Error/FollowedUp/Stopped and the collected waiting states
    /// `Superseded`/`SwitchedAway`) stays in the cards handle's map until the
    /// next Turn replaces it, so the map's key alone does not mean a live card.
    /// A `Waiting` card reads as running here (it is not terminal) — it is
    /// still the chain's newest card; Session Sync's Wake step asks the
    /// ownership verdict's routing rule ([`super::CardOwnership::routing_label`])
    /// instead, which excludes the waiting yield because the next Wake
    /// continues that chain (ADR-0059).
    pub(super) fn is_running(&self) -> bool {
        !self.is_terminal()
    }

    /// Whether the chain still owes a queued continuation (ADR-0043): a split
    /// was queued and its continuation card has not been sent (a failed create,
    /// or a finalized slice whose remainder is still owed). The card is then
    /// the chain's live anchor even when it is terminal — replacing it would
    /// discard the queue, its reply target and the content it still owes — so
    /// no `/card` read or follow may supersede it (ADR-0100).
    pub(super) fn owes_continuation(&self) -> bool {
        !self.pending_split.is_empty()
    }

    /// Whether this card joins the Session's **Card Chain** rather than being an
    /// idle Session Card (ADR-0100): any state except `Idle`. This is the
    /// Wake-side question, not a liveness predicate: a Wake continues a chain,
    /// so a terminal chain card still names the message its chain answers; an
    /// idle Session Card joins no chain and is never a Wake target. Live-card
    /// readers ask [`Self::is_running`] instead.
    pub(super) fn is_chain_card(&self) -> bool {
        self.acc.card_state != crate::feishu::card::CardState::Idle
    }

    /// Whether this card has reached a terminal ending — the card-state rule
    /// the Chain Record's release check reads off the locked card
    /// ([`crate::bridge::chain::release_spent`]).
    pub(crate) fn is_terminal(&self) -> bool {
        self.acc.card_state.is_terminal()
    }

    /// This session's tracked card message id, once a card was sent — the card
    /// the Chain Record names and the release check consults the delivery
    /// outbox for.
    pub(crate) fn card_message_id(&self) -> Option<&str> {
        self.card_message_id.as_deref()
    }

    /// Re-point the live card identity at a new message. The accumulator
    /// content is untouched. Test-only since the Session Snapshot readopt path
    /// was retired (#1006); the render test still proves the in-flight upload
    /// uses the card's CURRENT id.
    #[cfg(test)]
    pub(super) fn repoint(&mut self, message_id: &str) {
        self.card_message_id = Some(message_id.to_string());
        self.acc.reply_to_message_id = Some(message_id.to_string());
        // The fresh snapshot is this chain's newest, growing card.
        self.card_is_live = true;
    }

    /// Give an unused recovery claim back (spec #391, #437): a click that
    /// neither submitted nor re-attached leaves the terminal card's action
    /// working for a later click.
    pub(super) fn release_recovery_claim(&mut self) {
        self.acc.release_recovery_claim();
    }

    /// The shared tail of a recovery re-arm (spec #391, #437): the ending's
    /// recorded failure is cleared, a live header state is restored, the
    /// recovery claim goes back (a real failure must keep a working retry; a
    /// resumed card must be re-claimable if it ends unreceived again), and the
    /// follow's directory resolves — the caller's session-mapped one, else the
    /// accumulator's work context.
    fn rearm_common(&mut self, directory: Option<String>) -> String {
        self.acc.error = None;
        self.release_recovery_claim();
        self.acc.restore_live_state();
        directory
            .filter(|directory| !directory.is_empty())
            .or_else(|| self.acc.directory.clone())
            .unwrap_or_default()
    }

    /// Re-attach this card to a run that is still alive (spec #391, ticket
    /// #393): the coordinated ending → live transition, for every ending that
    /// offers Continue — Error, Interrupted, and Lost contact (#1242: cola lost
    /// sight of a run that may still be alive, so its click's read decides).
    /// `None` — nothing changed — when the card is not one of those (a new Turn
    /// may have replaced it since the Continue claim) or the accumulator
    /// carries no anchor to follow (nothing the ending stored can be ordered
    /// against a run). On success the ending is cleared with the content
    /// untouched, the claim goes back, a live header state is restored, and the
    /// follow's fixture is returned: the anchor it watches (always `Some` here —
    /// the ended run had one) and the directory its status reads route under.
    pub(super) fn reattach(&mut self, directory: Option<String>) -> Option<(Option<TurnAnchor>, String)> {
        if !self.acc.card_state.offers_continue() {
            return None;
        }
        let anchor = self.acc.turn_anchor().cloned()?;
        let directory = self.rearm_common(directory);
        Some((Some(anchor), directory))
    }

    /// Re-arm an Unreceived card for the resumed run (#437): the 重新发起
    /// click interrupted and resumed the Session, so the queued message is
    /// promoted at the new run's start and this SAME card renders it — through
    /// the unreceived watch, respawned under the card's identity, which
    /// captures the Turn anchor the moment the message lands (ADR-0062).
    /// `None` — nothing changed — when the card is no longer `Unreceived` (a
    /// new Turn may have replaced it since the claim). On success the ending is
    /// cleared, a live header state is restored, the claim goes back, and the
    /// follow's fixture is returned: the accumulator's anchor (`None` for a
    /// never-landed message — the watch's own scope) and the directory its
    /// status reads route under.
    pub(super) fn rearm_unreceived(
        &mut self,
        directory: Option<String>,
    ) -> Option<(Option<TurnAnchor>, String)> {
        if self.acc.card_state != CardState::Unreceived {
            return None;
        }
        let anchor = self.acc.turn_anchor().cloned();
        let directory = self.rearm_common(directory);
        Some((anchor, directory))
    }
}

/// The header phase driving the live progress timer. Distinct from
/// [`CardState`]: it tracks whether the card is actively working (thinking /
/// reasoning / a running tool / streaming text) so the timer resets exactly
/// when the visible phase changes (ADR-0014).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HeaderPhase {
    Loading,
    Reasoning,
    Tool,
    Streaming,
}

/// How a turn's card handles a Feishu content rejection (`230099`).
///
/// A rejected PAYLOAD fails on every retry — the platform refuses the same JSON
/// forever — so the flush escalates through these states instead of
/// re-PATCHing the rejected content. The state covers ONE payload, not the
/// whole Turn (issue #886): a delivered write resets it to [`Self::None`], so
/// a later slice with different content starts from the plain renderer again.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CardFallback {
    /// Normal rendering: model markdown is sanitized for the card parser.
    #[default]
    None,
    /// Feishu rejected the card once: every model-markdown element renders as
    /// a fenced code block — the one form the parser accepts unconditionally.
    Fenced,
    /// The fenced card was rejected too. The payload is abandoned rather than
    /// the card: a live flush skips the refused slice (with a visible marker)
    /// and continues on a new card, and the next flush starts from
    /// [`Self::None`]. A yielded card's ledger-only refresh (`Forbid`, ADR-0060)
    /// must never post a new card, so it keeps the latch and the projection
    /// path keeps it to stop its own retry loop.
    Suspended,
}

impl CardFallback {
    /// Whether model markdown renders fenced.
    pub(super) fn fenced(self) -> bool {
        matches!(self, Self::Fenced | Self::Suspended)
    }
}

/// How many consecutive payloads one Turn may abandon after Feishu refused
/// them twice (issue #886). A card whose SHELL is refused would otherwise post
/// a fresh warning card on every flush; two gives a transient tail a second
/// chance without turning a broken card into a card-spam loop. A delivered
/// write clears the budget.
const MAX_CARD_ABANDONMENTS: u8 = 2;

/// How long a live block's **arrival** may be retried (issue #1103). A wall-clock
/// window rather than a tick count: the refusals it must outlast are Feishu's
/// per-message update window, which the incident showed running for ~30 s, and a
/// tick count makes the guarantee depend on the render cadence. Retries inside
/// the window ride the existing ticks (no timer of their own); once it expires
/// the card keeps its previous body and the WARN names the block.
pub(super) const BLOCK_ARRIVAL_WINDOW: std::time::Duration = std::time::Duration::from_secs(45);

/// The one line a live permission/question block collapses to on a card whose
/// step is over (ADR-0120 §4, #1241): the request behind it died with the
/// step, so every control is gone and the card says why. Rendered once per
/// block.
const RETIRED_CONTROLS_LINE: &str = "已随运行结束失效";

/// Whether the arrival window's deadline has passed (issue #1103).
pub(super) fn arrival_window_expired(deadline: &std::sync::atomic::AtomicU64) -> bool {
    now_ms() >= deadline.load(std::sync::atomic::Ordering::Relaxed)
}

/// Epoch milliseconds now, for the arrival window's deadline.
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

/// The line logged when that budget runs out: it names the block still missing
/// from the card, because with several Sessions refused in one window this is
/// the only pointer to it (ADR-0114).
pub(super) fn block_arrival_expired_line(request: &str) -> String {
    format!(
        "a live block's arrival is still undelivered after {}s of refusals (request {request}); \
         the card keeps its previous body",
        BLOCK_ARRIVAL_WINDOW.as_secs()
    )
}

/// A retry's render baseline (#387, restated by spec #391 and the
/// generation-aware correction). It keeps the failed attempt's messages out of
/// the fresh card's turn window, and is load-bearing wherever those messages
/// can still read as belonging to it: the reused-id branch (V1 only — V2's
/// admission key takes a fresh id there) and the fresh-id branch's V2
/// killed-run case, where an admitted, unfinished message with no completion
/// stamp can still fall inside the fresh anchor's in-flight window. On the
/// settled fresh-id case it rides along inert. It travels as one fact:
/// `suppressed` is the carried frontier (written once at retry time),
/// `observed` is what this attempt has examined (the next retry unions it in).
#[derive(Default, Clone)]
pub(super) struct AttemptBaseline {
    /// Assistant message ids from EARLIER attempts: never rendered, their
    /// footer model/token capture included.
    pub(super) suppressed: std::collections::HashSet<String>,
    /// Assistant message ids THIS attempt has examined: rendered normally,
    /// and unioned into a later retry's `suppressed`.
    pub(super) observed: std::collections::HashSet<String>,
}

// The ledger read-model types live in the Background Task State module
// (ADR-0079); re-exported here so `state::LedgerCadence` & co. keep resolving
// for the Turn's own callers.
pub(super) use crate::bridge::tasks::model::{LedgerCadence, LedgerChange};

/// The most staged Rendered Cursors one accumulator retains (spec #561,
/// review #569): the newest stage plus the delivered-but-unconfirmed ones a
/// delayed confirmation still needs. Real interleavings hold two; the cap only
/// bounds a pathological pile-up (every stage resolves on its own write's
/// outcome or the next drain). An evicted stage loses only its cursor and gap:
/// an accepted write flips its endings' shown bits the moment it is accepted
/// (ADR-0080) and a recoverably-failed body's are mirrored on the Chain Records,
/// so the cap can never drop the fact.
const MAX_STAGED_CURSORS: usize = 4;

/// The most staged Wake Watermarks one accumulator retains (spec #561, review
/// #569): the same retention as the cursors, for the same reason — a delivered
/// mark keeps its drain. Wakes are rare; the cap is headroom, not a budget.
const MAX_STAGED_MARKS: usize = 4;

/// The Rendered Cursor staged for one built card body (spec #561): the flush
/// stages it before the write, and a confirmed write drains its exact stage.
/// In-memory only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StagedCursor {
    /// The stage stamp, minted by [`next_cursor_stage`] in one process-global
    /// monotone space: a confirmation names the stage it confirms, so a body
    /// staged later is never advanced by an earlier write's confirmation, and
    /// the Chain Record compares the same stamp durably (issue #1186).
    pub(super) id: u64,
    /// The card the body is written to; `None` for a create (the id is only
    /// known once the send lands, and creates are never outbox-retried).
    pub(super) card_message_id: Option<String>,
    pub(super) cursor: RenderedCursor,
    /// The Pending Card Update sequence a recoverably failed write left owed:
    /// the drain reconcile confirms the cursor only once THAT payload
    /// delivers. `None` while no failure is owed.
    pub(super) awaiting_seq: Option<u64>,
    /// How far the body carried the chain's pending orphan gap (spec #561,
    /// review #569), captured per built body: the confirmation persists the
    /// advance, and clears the durable gap only when the body reached its end.
    pub(super) gap: Option<GapCoverage>,
    /// The Task Endings THIS body rendered (ADR-0080): the completion entries
    /// of its own timeline range.
    /// The confirmation flips their shown bits — so a retirement a delivered
    /// card really showed never re-renders on a later card — and a stage that
    /// is discarded or never delivers records nothing, leaving the entry to the
    /// next card that can carry it. They ride the cursor stage on purpose: that
    /// stage is the machinery that already distinguishes a DELIVERED write from
    /// an owed or refused one (spec #561, review #569), including the later
    /// delivery of a queued payload. They are not the fact's only copy, though:
    /// an accepted write flips the bits the moment it is accepted and a
    /// recoverably-failed body's are mirrored on the Chain Records, so eviction
    /// or a cancelled confirmation can only lose the cursor, never the bit.
    pub(super) rendered_endings: Vec<EndingKey>,
    /// The Compaction revisions THIS body showed (issue #1049), riding the same
    /// stage for the same reason: only a delivered write may record them, so a
    /// refused or still-owed body leaves its terminal revision owed.
    pub(super) rendered_compactions: Vec<DeliveredCompaction>,
}

impl StagedCursor {
    /// The exact write a confirmation may advance (spec #561, review #569):
    /// its stage generation and, for a drain, the Pending Card Update sequence
    /// whose delivery was verified. Whatever the accumulator staged since is
    /// left untouched for its own confirmation.
    fn identity(&self) -> StagedCursorId {
        StagedCursorId {
            id: self.id,
            awaiting_seq: self.awaiting_seq,
        }
    }
}

/// The exact staged write a confirmation may advance (spec #561, review #569):
/// its stage generation and, for a drain, the Pending Card Update sequence
/// whose delivery was verified. Whatever the accumulator staged since is left
/// untouched for its own confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagedCursorId {
    pub(crate) id: u64,
    pub(crate) awaiting_seq: Option<u64>,
}

/// What a confirmed stage hands back for the durable record (spec #561; issue
/// #671): the body's cursor, how far it carried the chain's orphan gap, and the
/// Task Endings its timeline showed — the three facts that must land in ONE
/// Chain Record write, so no crash can leave the card having shown content the
/// durable record does not know about. A SUPERSEDED stage (a newer confirmation
/// already won) hands back the base's own cursor — which the record refuses as
/// stale when its own stamp is newer (issue #1186) — and no gap, so its
/// delivered endings still flip their bits in that same single write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConfirmedBody {
    pub(super) cursor: RenderedCursor,
    pub(super) gap: Option<GapCoverage>,
    pub(super) rendered_endings: Vec<EndingKey>,
    pub(super) rendered_compactions: Vec<DeliveredCompaction>,
}

/// The Wake Watermark staged for the card body about to be written (ADR-0061):
/// the announce value the body carries, plus the stage generation a
/// confirmation must match (spec #561, review #569) so a watermark staged
/// after the write is never drained by it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StagedWatermark {
    pub(super) wake_id: String,
    pub(super) created_ms: i64,
    pub(super) id: u64,
}

/// The fate of the write carrying a flush's **terminal slice** (spec #602,
/// ticket #607): whether delivery accepted it now, still owes it as a pending
/// retry, or can never carry it. `Default` is [`Self::Delivered`] so a
/// [`StreamAccumulator`] with no flush behind it does not suppress — before any
/// terminal write there is nothing to doubt. A later flush overwrites it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum EndingWrite {
    /// The terminal slice is on Feishu: a direct PATCH delivered, or a
    /// size-split continuation create landed it on the new card.
    #[default]
    Delivered,
    /// The terminal slice is still owed by the delivery layer's pending retry
    /// as the keyless write at this exact sequence. The Completion Notice arms
    /// against THIS sequence, never the card's current newest (spec #607).
    Owed(u64),
    /// The terminal slice is not on Feishu and nothing will carry it as this
    /// flush's terminal write: a permanently refused or suspended ending PATCH,
    /// a size-split continuation create that failed, a size split with no
    /// reachable continuation target, or a continuation create that is itself
    /// over the budget with further slices still owed (the next slice's send
    /// overwrites this transient state; if the flush stops first, the notice is
    /// suppressed). Never announced over (spec #607).
    Failed,
}

/// One compaction fact a read owes a card (spec #1043): the transcript position
/// that identifies its row, the message's server time (both the row's
/// pre-floor seed and the receipt cut its message earns) and the fact itself.
pub(super) struct CompactionRow {
    pub(super) source: PartSource,
    pub(super) at: Option<i64>,
    pub(super) fact: Compaction,
}

/// Which user message a Turn Diff read is scoped at (#1210, ADR-0087's
/// amendment). OpenCode's `session.diff` accepts only a user message as `from`,
/// and a Wake continuation card is anchored at the Wake — the Backend's
/// synthetic notice, never a user message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum DiffScope {
    /// The Turn's own anchor, a submitted user message on an ordinary Turn
    /// (and on an external render's card). The anchor IS the read's `from`.
    #[default]
    TurnAnchor,
    /// A card armed from a known read (a Wake continuation, a projection
    /// successor): the user message that read places at or before the card's
    /// anchor. `None` when that read carried none — no user message before a
    /// synthetic Wake anchor means no valid `from` at all, so the card shows no
    /// index rather than spending a read it knows the server will reject.
    User(Option<MessageId>),
}

/// Accumulates streaming state for one session.
#[derive(Default, Clone)]
pub(super) struct StreamAccumulator {
    /// The card's display state. Private to this module: it moves only through
    /// intent methods — [`Self::apply_ending`] (an ending), the live-render
    /// marks ([`Self::mark_streaming`] / [`Self::mark_reasoning`] / the adoption
    /// promotion [`Self::mark_adopted_live`]), the recovery mark
    /// ([`Self::mark_followed_up`]), the resume/collect/reset transitions
    /// ([`Self::restore_live_state`], [`Self::set_resuming`],
    /// [`Self::continue_on_new_card`], [`Self::collect_waiting`]) and the
    /// residual restore ([`Self::restore_ending`]); [`Self::set_card_state`] is
    /// the `#[cfg(test)]` seam. Read through [`Self::card_state`].
    card_state: CardState,
    /// This turn's card-content fallback (see [`CardFallback`]): starts at
    /// `None` and is advanced when Feishu rejects a card it built. A fresh turn
    /// starts clean and re-tries the normal rendering. Private to this module:
    /// advanced by [`Self::advance_card_fallback`] and reset to `None` by
    /// [`Self::continue_on_new_card`]; read through [`Self::card_fallback`].
    card_fallback: CardFallback,
    /// How many payloads this Turn has abandoned after Feishu refused them
    /// twice (issue #886). Bounds the continuation cards one Turn can post when
    /// the refusal is the card's own shell rather than its content: cleared by
    /// any delivered write, never by an abandonment.
    card_abandonments: u8,
    /// The block whose arrival the retry budget was armed for (issue #1103):
    /// the request that never reached the card, so the exhausted-budget WARN
    /// names that block rather than whichever question happens to sort first.
    block_arrival_request: Option<String>,
    /// Whether the arrival retry window is open (issue #1103), and when it
    /// closes. Armed by [`Self::owe_block_arrival`] when a block is inserted;
    /// the flush **closes it before every write that can carry the block** and
    /// re-opens it only for a refusal that proves nothing was written — so a
    /// write that lands, or whose outcome a cancellation swallows, leaves the
    /// freeze engaged over a box the card may show. Both are shared across
    /// clones: they name facts about the CARD, not about the accumulator.
    block_arrival_open: std::sync::Arc<std::sync::atomic::AtomicBool>,
    block_arrival_deadline_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Set once the expiry has been reported, so the predicate warns exactly
    /// once per window instead of on every tick that reads it.
    block_arrival_expiry_reported: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The fate of the write carrying this card's flush's **terminal slice**
    /// (spec #602, ticket #607). The Completion Notice reads it: [`EndingWrite::Delivered`]
    /// announces at once, [`EndingWrite::Owed`] arms against that exact
    /// sequence, and [`EndingWrite::Failed`] suppresses a notice over a tail
    /// that never reached Feishu. Private to this module: set by
    /// [`Self::set_ending_write`]; read through [`Self::ending_write`].
    ending_write: EndingWrite,
    /// The card's streamed assistant text, in arrival order — the reply body.
    /// Private to this module: written by [`Self::push_text_scoped`],
    /// [`Self::replace_text_scoped`] and the bot-authored [`Self::push_lead`];
    /// read through [`Self::text`].
    text: String,
    /// The card's streamed reasoning text, in arrival order. Private to this
    /// module: written by [`Self::push_reasoning_scoped`] and
    /// [`Self::replace_reasoning_scoped`]; read through [`Self::reasoning`].
    reasoning: String,
    /// Tool panels keyed by call ID (current state; `timeline` keeps order).
    /// Private to this module: written by [`Self::push_tool_scoped`], the seeded
    /// delivery [`Self::mark_delivered_part`] and the liveness attach
    /// [`Self::set_tool_liveness`]; read through [`Self::tool_panel_current`],
    /// [`Self::tool_settled`], [`Self::tool_count`],
    /// [`Self::has_rendered_content`], [`Self::has_live_tool`],
    /// [`Self::running_tool`], [`Self::live_task_children`] and the card build.
    tools: IndexMap<String, ToolPanel>,
    /// Live (unfinished) Tool Panels keyed by call ID: the timeline key,
    /// server start time and element identity allocated when the call first
    /// appeared. A live panel renders in the card TAIL, so a split can never
    /// strand it on a closed card; it joins `timeline` — with the identity it
    /// was born with — only when the tool settles (ADR-0045).
    live_tools: IndexMap<String, TailPlacement>,
    /// The seed's live set (spec #561): the tool call ids a takeover's
    /// projection seed handed this successor — the calls whose newest
    /// DELIVERED state was `running`, or, for a cursorless record's fallback,
    /// the orphaned Turn's still-live calls. The set is the reconciliation
    /// scope — every render read resolves each id against the WHOLE transcript,
    /// past the Turn window whose membership would drop a long-running call's
    /// message — so the panel keeps the transcript's current status and output
    /// and joins the timeline at its server start key once it settles (or once
    /// the Turn's own window renders it, which retires the id). A seeded call
    /// is display-only: it renders only while a live renderer owns the card (a
    /// settled/end-of-turn card omits a still-running one, so no `⏳` outlives
    /// the Turn) and never counts as the Turn's own unfinished tools for the
    /// settle guard. In-memory only, never durable; empty for every card that
    /// did not take over an orphan. Private to this module: seeded whole by
    /// [`Self::seed_projection`] (a takeover's projection seed) and each id
    /// retired by [`Self::retire_seeded_call`] (the renderer's own-window, gap
    /// and scope walks and the reconciliation); read through
    /// [`Self::seeded_call_ids`] and, inside this module, [`Self::has_live_tool`]
    /// and [`Self::omitted_live_seeded`], with the `#[cfg(test)]`
    /// [`Self::seeded_calls`] as the test read.
    seeded_calls: std::collections::HashSet<String>,
    /// The latest `todowrite` panel of this turn, rendered as a card-TAIL
    /// status section instead of a timeline row. A timeline row would freeze on
    /// whichever card the call landed on: once that card finalizes (a long
    /// turn splits into several), later updates land on an already-sent card
    /// and stay invisible. The tail rides the live card, so every flush shows
    /// the current list. Each later call replaces it in place. Private to this
    /// module: set (with its clock) only by [`Self::set_todo_panel`] — the
    /// renderer's and the seed's one write; read through
    /// [`Self::tool_panel_current`], [`Self::has_live_tool`],
    /// [`Self::has_rendered_content`] and the card tail render.
    todo_panel: Option<TodoPanel>,
    /// The server start time of the todowrite call that last refreshed
    /// [`Self::todo_panel`] — its panel header shows when the list was last
    /// written. Moves with the panel: private to this module, set only by
    /// [`Self::set_todo_panel`]; read through [`Self::tool_panel_current`] and
    /// the card tail render.
    todo_shown_at: Option<i64>,
    /// The attachment's capability declaration (ADR-0106, spec #1057 P5),
    /// installed by the render pass from the backend. `None` means no render
    /// path has installed one yet — a bare `Default` fixture only; `new` seeds
    /// the neutral full surface and every production path overrides it with the
    /// backend's declaration. A `None` read logs the miss once rather than
    /// silently rendering every surface (the opposite of "absent means
    /// omitted"). Every gated surface consults it: plan, compaction, footer
    /// usage, panel liveness, ledger and the change index.
    capabilities: Option<AgentCapabilities>,
    /// The Background Task Ledger (ADR-0060): the Session's live Background
    /// Tasks, rebuilt from each transcript read ([`Self::set_ledger_from_read`])
    /// and rendered as a card-TAIL section, so the list rides the newest (live)
    /// card. Empty renders nothing — V1 has no Background Task facts, so its
    /// ledger is always empty. Private to this module: replaced by the one
    /// read-writing site [`Self::set_ledger_change`] and cleared when the card
    /// is collected ([`Self::collect_waiting`]); read through
    /// [`Self::ledger_has_unconfirmed`] and the card tail render.
    ledger: Vec<TaskLedgerRow>,
    /// Each live Background Task's last successfully gathered child liveness,
    /// keyed by the task's call id (spec #501): a read whose child gather
    /// failed (or never names the child) keeps rendering this fragment — the
    /// timestamps inside are never refreshed, so its age grows truthfully
    /// (ADR-0054) — and a fresh gather replaces its call's entry. Pruned to the
    /// live subagents on every read, so a retired task's fragment leaves with
    /// its row and the map cannot grow past the session's current tasks.
    ledger_activity: HashMap<String, TaskLiveness>,
    /// Each live shell's last established output window, keyed by shell id
    /// (spec #588, #592): a read that spent no output read on a shell (the
    /// shared cycle's throttle) keeps rendering this window, while a read that
    /// spent one and found nothing clears it — a stale window never poses as
    /// current, and a failure never renders a placeholder. Pruned to the live
    /// shells on every read, like [`Self::ledger_activity`].
    ledger_outputs: HashMap<String, crate::backend::ShellOutputWindow>,
    /// Whether the one diagnostic for a `background_runs` claim that this read
    /// cannot substantiate has been logged (ADR-0106). The gate is `true`, but
    /// the read names no task and no run, so the ledger has nothing to show;
    /// the line is emitted once per card, never per render.
    ledger_claim_logged: bool,
    /// The addressing calls already rendered as one-line receipts (ADR-0106 §4,
    /// spec #1057's P4), keyed by call id. A receipt stands in for a Tool Panel,
    /// so it needs a panel's dedupe: the same call seen again on a later poll
    /// must not append a second line. Seeded deliveries insert here so a
    /// takeover's re-render skips them. Private to this module: written by
    /// [`Self::push_delegation_receipt`] and [`Self::mark_delivered_part`];
    /// read through [`Self::receipt_rendered`].
    receipt_calls: std::collections::HashSet<crate::feishu::card::tool_render::ReceiptKey>,
    /// The ledger's render clock ([`Self::set_ledger`]): each row's rendered
    /// numbers — a shell row's elapsed, and any row's activity fragment age, in
    /// whole seconds as of the read that last moved the section (ADR-0060, spec
    /// #501) — the very values the rows last rendered. A subagent row's total
    /// runtime is never one of them. The rows alone cannot tell that a yielded
    /// card's elapsed or activity age went stale, and the rendered seconds move
    /// on every read — so each path compares this key at its own cadence
    /// ([`LedgerCadence`]): the live render at whole minutes (no per-render
    /// clock churn), the yielded refresh at whole seconds (its reads are the
    /// card's only clock).
    ledger_clock: Vec<crate::feishu::card::ledger::LedgerRowClock>,
    /// The card body's ordered entries and the rule that places content into
    /// them (spec #1040): the timeline, its floors, the Interaction Receipt
    /// cuts, the live-slice boundary, the sealed set and key/identity minting
    /// all live behind [`Timeline`]. Private to this module: the accumulator
    /// delegates every timeline accessor to it.
    timeline: Timeline,
    /// The test seam's scripted message time (spec #1040's test seam, #1043):
    /// a source-less push made on its behalf takes the receipt cut a message
    /// created at this time earns — the very floor a real walk's message scope
    /// applies. `None` clears the script. Compiled away outside tests.
    #[cfg(test)]
    scripted_message: Option<i64>,
    /// Next [`ReservedReceipt::token`] to hand out.
    reservation_seq: u64,
    /// request id → the timeline key reserved for its receipt at CLICK time
    /// (issue #1023). The backend reply returns before the receipt is written,
    /// so a render poll can deliver post-click content in that gap; reserving
    /// the receipt's key first floors that content ABOVE the position the
    /// receipt will take. Consumed by [`Self::resolve_interaction`].
    reserved_receipts: HashMap<String, ReservedReceipt>,
    /// The card's interaction section: the live permission/question blocks
    /// (rendered in the tail) and the tombstones of resolved ones (their
    /// receipt is a timeline entry). Private to this module (no external
    /// reader or writer): it moves only through [`Self::add_interaction`],
    /// [`Self::resolve_interaction`], [`Self::dismiss_interaction`] and
    /// [`Self::update_question_state`]; `resolve_vanished` sweeps through
    /// [`Self::resolve_interaction`].
    interactions: Vec<InteractionBlock>,
    /// Provider ID of the model answering this turn (e.g. "opencode-go").
    /// Private to this module: set by [`Self::apply_footer_model`] (a transcript
    /// read) and the `set_model` test seam; read only inside this module (the
    /// footer render and the context-window memo key).
    provider_id: Option<String>,
    /// Model ID of the model answering this turn (e.g. "deepseek-v4-flash").
    /// Private to this module: set by [`Self::apply_footer_model`] (a transcript
    /// read) and the `set_model` test seam; read inside this module and through
    /// the `#[cfg(test)]` [`Self::model_id`].
    model_id: Option<String>,
    /// The `/think` variant cola sent this turn (e.g. "high"), shown as
    /// `model@variant` on the footer. Sourced from the session store — the
    /// server reports the model but not the variant. Private to this module:
    /// set by [`Self::apply_footer_model`] and [`Self::set_variant`]; read
    /// inside this module and through the `#[cfg(test)]` [`Self::variant`].
    variant: Option<String>,
    /// Context tokens the model consumed this turn (includes cached prefix), for
    /// the context-usage segment in the card footer. Private to this module:
    /// set by [`Self::set_context_tokens`]; read inside this module and through
    /// the `#[cfg(test)]` [`Self::context_tokens`].
    context_tokens: i64,
    /// The answering model's context-window size (tokens), fetched from
    /// `GET /provider` and memoized for the turn — `None` before the lookup or
    /// when the server reports none (ADR-0044). Private to this module (no
    /// external reader or writer): written by `refresh_context_window`, read
    /// through [`Self::current_context_window`] / [`Self::context_sig`].
    context_window: Option<i64>,
    /// The (provider, model) pair [`Self::context_window`] was fetched for; a
    /// mismatch triggers a re-fetch, since the answering model can change.
    /// Private to this module (no external reader or writer): moves with
    /// [`Self::context_window`] in `refresh_context_window`.
    context_window_key: Option<(String, String)>,
    /// Working directory of the session, shown in the card footer. Private to
    /// this module: set by [`Self::apply_work_context`] (and
    /// [`Self::attach_work_context`]); read through [`Self::directory`].
    directory: Option<String>,
    /// Project name (directory basename) for the Turn Footer's 📁 segment.
    /// Private to this module (no external reader or writer): set by
    /// [`Self::apply_work_context`].
    project_name: Option<String>,
    /// Git branch: captured at turn start, refreshed at turn end (ADR-0019)
    /// and on a mid-turn HEAD change (#1219); the short commit hash when
    /// detached. Private to this module (no external reader or writer): set by
    /// [`Self::apply_git_state`].
    branch: Option<String>,
    /// The full commit hash at HEAD, moving with [`Self::branch`]: the cheap
    /// mid-turn probe compares it so a commit refreshes the footer too
    /// (#1219). Private to this module (no external reader or writer): set by
    /// [`Self::apply_git_state`].
    head: Option<String>,
    /// Working tree differs from HEAD, including untracked files: captured at
    /// turn start, refreshed at turn end, and re-read with the branch on a
    /// mid-turn HEAD change (#1219). Only set alongside `branch` (ADR-0019:
    /// the halves are omitted together). Private to this module (no external
    /// reader or writer): set by [`Self::apply_git_state`].
    dirty: bool,
    /// The session's directory is a linked git worktree (#433): the 📁
    /// segment marks it with 🌲. Moves with the branch/dirty halves. Private to
    /// this module (no external reader or writer): set by
    /// [`Self::apply_git_state`].
    worktree: bool,
    /// The session/thread name; shown as the card subtitle so the header can
    /// stay focused on state (the question is already in the reply context).
    /// Private to this module: initialised by [`Self::new`] and re-stamped
    /// mid-turn by [`Self::set_title`]; read through [`Self::title`].
    title: String,
    /// The failure line recorded on the card, if any. Private to this module:
    /// it moves only through [`Self::apply_ending`] (a failure ending records
    /// its line, a stop/unreceived ending clears one),
    /// [`Self::restore_ending`] (an in-place residual re-stamps the ending it
    /// carried) and [`Self::continue_on_new_card`] (a Wake continuation starts
    /// clean); a recovery re-arm clears it through `CardSession::rearm_common`.
    /// Read through [`Self::error`]; [`Self::set_error`] is the `#[cfg(test)]`
    /// seam.
    error: Option<String>,
    /// The message this card replies to — where a recovery click's
    /// re-submission posts and a split continuation's replies land. Private to
    /// this module: set by [`Self::set_reply_target`]; read through
    /// [`Self::reply_to_message_id`].
    reply_to_message_id: Option<String>,
    /// This turn's session id, carried on the error-card retry button so the
    /// card callback can find the accumulator + card to reuse. Private to this
    /// module: set by [`Self::set_session`]; read through [`Self::session_id`].
    session_id: Option<String>,
    /// The full original prompt text of this turn, kept so the error-card
    /// "retry" button can re-submit it without the user retyping. Private to
    /// this module: set by [`Self::set_prompt`], cleared by
    /// [`Self::continue_on_new_card`] (a Wake continuation carries no question
    /// to re-ask); read through [`Self::prompt`].
    prompt: Option<String>,
    /// The skills this turn loaded into the prompt (spec #652, ticket #654),
    /// kept alongside [`Self::prompt`] so the error-card "retry" re-submits the
    /// prompt WITH its skills. Already-resolved small tokens (one id + name per
    /// skill), so unlike the image bytes (#391 excludes those for re-upload
    /// cost) carrying them costs nothing. Private to this module: set by
    /// [`Self::set_skills`] (at `Turn::start`); read through [`Self::skills`].
    skills: Vec<PromptSkill>,
    /// Whether this card's terminal recovery action — spec #391's Error retry,
    /// #437's Unreceived 重新发起 — or its waiting-card cleanup (spec #588,
    /// #590) has been claimed. The click is acked immediately, so a second
    /// click can arrive before the action's own marking lands; the claim is
    /// checked and set under the cards lock, so exactly one click runs the
    /// action — and the cleanup's pipeline releases it once done (a recovery
    /// action keeps it, its card being terminal). Private to this module: taken
    /// by [`Self::take_recovery_claim`] (`Turn::claim_recovery` and
    /// `Turn::claim_cleanup`) and released by [`Self::release_recovery_claim`]
    /// (`CardSession::release_recovery_claim`, the `Turn::release_recovery_claim`
    /// / `Turn::release_cleanup_claim` path, and [`Self::continue_on_new_card`]);
    /// read through [`Self::recovery_claimed`].
    recovery_claimed: bool,
    /// Whether the card's Continue action was refused as STALE (ADR-0120): a
    /// click whose anchor is older than the Session's newest user message
    /// suppresses the button and records the refusal line, so the card cannot
    /// inject a stray continue after the conversation has moved on. Private to
    /// this module: set by [`Self::mark_continue_stale`]; read by the render.
    continue_suppressed: bool,
    /// The id this turn's user message carries (`msg_cola_…`, ADR-0026), so a
    /// later error-card retry reuses it and the server deduplicates by id.
    /// Private to this module: set by [`Self::set_cola_message_id`]; read
    /// through [`Self::cola_message_id`].
    cola_message_id: Option<String>,
    /// Who sent the prompt (Feishu open_id), so the group completion notice can
    /// be replied to them / @-mention them. Private to this module: set by
    /// [`Self::set_requester`]; read through [`Self::requester_open_id`].
    requester_open_id: Option<String>,
    /// Whether the prompt came from a group chat (completion notice is
    /// group-only). Private to this module: set by [`Self::set_is_group`]; read
    /// through [`Self::is_group`].
    is_group: bool,
    /// When the Turn that owns this card chain started (the same instant the
    /// Turn's own `started_at` records), for the Completion Notice's p2p
    /// long-task threshold. The quiet true end (ADR-0060) is settled by Session
    /// Sync, which has no Turn object: the card carries the notice's clock.
    /// `None` for a card no Turn started (an external render's, or a Wake
    /// continuation armed after a restart) — a Wake continuation never owes the
    /// notice anyway, its own send was the notification (ADR-0059). Private to
    /// this module: set by [`Self::set_turn_started_at`]; read through
    /// [`Self::turn_started_at`].
    turn_started_at: Option<std::time::Instant>,
    /// The Chat/Topic's turn generation at this turn's start (ADR-0043),
    /// assigned by [`crate::bridge::reminder::ReminderState::begin_turn`]. The Instant
    /// Reminder pin lifecycle reads it so every pin carries the turn it
    /// belongs to and a stale clear cannot unpin a newer turn's pin. Private to
    /// this module: set by [`Self::set_turn_generation`]; read through
    /// [`Self::turn_generation`].
    turn_generation: Option<u64>,
    /// Text/reasoning parts already rendered into this card, keyed by their
    /// typed content — dedupes incremental polling. Reasoning/text parts are
    /// written empty first and updated with full text, so they are only tracked
    /// once they have content. Tool panels are deduped separately: the current
    /// panel in `tools` / `todo_panel` IS the tool's rendered revision, so a
    /// re-render happens exactly when the typed call's visible content changed
    /// (including a `todowrite` list rewritten with same-length items). Private
    /// to this module: written only by [`Self::mark_rendered`] (the renderer's
    /// `render_part`); read through [`Self::has_rendered_part`],
    /// [`Self::rendered_part_count`] and [`Self::has_rendered_content`].
    rendered_parts: std::collections::HashSet<RenderedPart>,
    /// Text/reasoning content a SEEDED earlier card already delivered, keyed by
    /// the message it appeared in (spec #561, review #569): the seed's
    /// at/before-frontier parts and the frontier part itself, marked by
    /// [`Self::mark_delivered_part`]. Message-scoped on purpose — the content
    /// in `rendered_parts` would swallow a NEW Turn's own part that happens to
    /// have identical text, and the race must render the new answer. Private to
    /// this module: written only by [`Self::mark_delivered_part`]; read through
    /// [`Self::part_seeded_delivered`] and [`Self::has_rendered_content`].
    seeded_delivered: std::collections::HashSet<(crate::backend::MessageId, RenderedPart)>,
    /// Monotonic count of observable progress this accumulator has produced
    /// (#457): bumped by every render stage that changes content, a tool
    /// panel revision, a live fragment, ledger rows, or context tokens —
    /// never by the header tick or a rendered clock number. The external
    /// renderer renews its idle bound when this advances, so progress a pass
    /// had already rendered before it was abandoned by its timeout still
    /// counts (a cancelled pass cannot return its stats). Private to this
    /// module: advanced only by [`Self::bump_progress_mark`]; read through
    /// [`Self::progress_mark`].
    progress_mark: u64,
    /// Assistant message ids this accumulator must NOT render and the ones it
    /// has observed — the retry render baseline (#387). Kept as one fact: the
    /// two sets are seeded and consumed together, and only this type's docs
    /// carry the invariant. Private to this module: `suppressed` is set by
    /// [`Self::carry_attempt_baseline`] (a retry carries the prior attempt's
    /// frontier) and `observed` is grown by [`Self::observe_message`] (each
    /// render read records the message it examined); read through
    /// [`Self::baseline_suppresses`].
    baseline: AttemptBaseline,
    /// Whether this card continues its Turn after a Wake (ADR-0059): the
    /// chain moved on a new card after the previous one yielded or ended, so
    /// this card carries no question to re-ask — an Error ending never offers
    /// Retry, whatever the previous attempt's facts were. Private to this
    /// module: set by [`Self::mark_wake_continuation`] — from
    /// [`Self::continue_on_new_card`] and the fresh arms `arm_projected_card`
    /// and `arm_wake_continuation`; read through [`Self::wake_continuation`].
    wake_continuation: bool,
    /// The per-chain Background Task delivery sets (ADR-0079, ticket #681):
    /// `announced_wakes`, `handed_over_wakes`, `wake_floor` and
    /// `announced_endings`,
    /// moved out of this struct into the Background Task State module and
    /// reached through this shared cell ([`TaskCell`]). The cell's `Clone`
    /// deep-copies, so the four sets' lifetime (born with this accumulator's
    /// `CardSession`, kept across [`Self::continue_on_new_card`], reset by
    /// `Turn::install_fresh_session`'s insert) and their deep-copy on this
    /// struct's `Clone` (probes must not mutate the live card) are unchanged.
    /// Private to this module; every read or write goes through the forwarding
    /// methods below.
    tasks: TaskCell,
    /// Whether this chain's ONE neutral residual continuation has already
    /// fired (spec #602, ticket #606): a Wake-less part the Backend wrote after
    /// the run reported idle renders on exactly one neutral card per request.
    /// Set when the residual split's receipt is written (the same exactly-once
    /// point the Wake handoff's marks are set), or — when the residual has no
    /// reachable reply target to split onto — when the tail lands in place on
    /// the existing card ([`Turn::render_residual_in_place`]), so the floor
    /// still routes every later late tail to that same in-place path. Kept
    /// across [`Self::continue_on_new_card`], so a later pass over further late
    /// content can never post a second neutral card. Distinct from the
    /// handed-over Wake set — the residual answers no Wake — and never
    /// persisted: a restart has no in-process chain to re-decide on, and the
    /// Fresh (recordless) path is Wake-scoped, so a Wake-less read there owes
    /// nothing. Private to this module: set by
    /// [`Self::mark_residual_card_posted`] (`flush_card_locked` and
    /// `Turn::render_residual_in_place`); read through
    /// [`Self::residual_card_posted`].
    residual_card_posted: bool,
    /// The Wake Watermarks this chain has staged but not yet drained:
    /// `(wake id, created_ms)` stages, advanced by [`Self::announce_wake`] and
    /// persisted into the durable Wake Watermark once a card write actually
    /// carries them (ADR-0061). In-memory [`TaskCell`]'s announce set is the
    /// exactly-once gate. Newest last; a delivered body's mark stays drainable
    /// even after a newer mark is staged (spec #561, review #569), so a
    /// restart can never re-announce a Wake the card already showed. Bounded
    /// by [`MAX_STAGED_MARKS`]. Private to this module (no external reader or
    /// writer): staged by [`Self::announce_wake`], read by
    /// [`Self::pending_watermark_id`], drained by
    /// [`Self::take_staged_watermark`].
    pending_watermarks: Vec<StagedWatermark>,
    /// The chain's last confirmed Rendered Cursor (spec #561): the in-memory
    /// mirror of the record's fact. Every staged candidate derives from it,
    /// and a fresh accumulator taking over a chain is seeded from the record
    /// (`Turn::track_live_card`), so a successor's first write can never clear
    /// the chain's frontier. Private to this module: its production writers are
    /// the confirmed take ([`Self::take_staged_cursor`]), the re-point restore
    /// ([`Self::seed_cursor_if_empty`]) and the projection's resolved seed
    /// ([`Self::seed_projection`], spec #561); the `#[cfg(test)]` `set_cursor`
    /// seam serves fixtures only.
    cursor: RenderedCursor,
    /// The projection's render seed (spec #561, ticket #563): resolved against
    /// the read being rendered, it makes everything at or before the cursor's
    /// frontier count as delivered — the frontier part renders only its
    /// undelivered suffix — while the live set resolves by identity against
    /// the whole read. `None` on every ordinary accumulator. Private to this
    /// module: seeded by [`Self::seed_projection`]; read through [`Self::seed`],
    /// its frontier advanced through [`Self::record_seed_frontier_delivered`].
    seed: Option<CursorSeed>,
    /// The orphan gap this accumulator owes (spec #561, review #569): the
    /// durable gap, rendered once by the first render read that can place it.
    /// The chain's Rendered Cursor keeps advancing past the delivered content
    /// that follows the gap — one frontier cannot express both — so the gap's
    /// recovery lives on the record instead. Private: read and seeded through
    /// [`Self::pending_gap`] / [`Self::set_pending_gap`].
    pending_gap: Option<crate::bridge::chain::PendingGap>,
    /// The messages whose parts the pending gap's own walk rendered (spec #561,
    /// review #569). Their content sits EARLIER in the read than the chain's
    /// confirmed frontier, so the chain cursor must never be built from their
    /// entries — while they are exactly what the gap's progress reads. Private
    /// to this module: grown by [`Self::mark_gap_message`]; read only inside
    /// this module.
    gap_messages: std::collections::HashSet<MessageId>,
    /// Whether this accumulator's timeline holds the pending gap's content
    /// (spec #561, review #569): the first confirmed write of a body that
    /// includes it clears the durable fact, so a crash before that write keeps
    /// the gap recoverable. Private to this module: set by
    /// [`Self::mark_gap_rendered`]; read through [`Self::gap_rendered`].
    gap_rendered: bool,
    /// Whether the gap's last render came from a TRUNCATED read (spec #561,
    /// review #569): the read is a prefix, so the gap's end may be beyond the
    /// page cap — its coverage can never be complete, and the gap stays owed
    /// until a complete read shows its end. Private to this module: set by
    /// [`Self::set_gap_truncated`]; read only inside this module.
    gap_truncated: bool,
    /// The Rendered Cursors of the card bodies built and not yet confirmed,
    /// newest last (spec #561, review #569): the flush stages one before each
    /// write and a confirmed write drains its exact stage — while a stage whose
    /// payload a drain delivered but has not confirmed yet is RETAINED, so a
    /// newer body replacing the pending slot can never lose its confirmation.
    /// Bounded by [`MAX_STAGED_CURSORS`]. Private: staged and drained only by
    /// [`Self::stage_cursor`] / [`Self::take_staged_cursor`].
    staged_cursors: Vec<StagedCursor>,
    /// The stamp of the newest stage whose cursor the base reflects (spec
    /// #561, review #569): a confirmation stamped before it is superseded and
    /// may never move the cursor backwards. The Chain Record keeps the durable
    /// half of the same guard — a stamp minted by [`next_cursor_stage`] is
    /// comparable across accumulators, so an accepted direct write that never
    /// confirmed here is not overtaken from below (issue #1186).
    confirmed_cursor_stage: u64,
    /// The stage generation handed to the next [`StagedWatermark`] — the same
    /// identity rule for the Wake Watermark's drain.
    watermark_stage_seq: u64,
    /// The Turn's anchor, captured as one fact: the identity of the user
    /// message this turn answers together with that message's server time. It
    /// is the turn's single anchor: the header date, the turn filter and the
    /// renderer replacement guard all read it, so cola's own clock is never
    /// compared against the server's (#183, #190). Starts unset at
    /// [`Self::new`]; private to this module. Its production writers are the
    /// capture-from-a-read [`Self::capture_turn_anchor`] (a cola-sent turn's
    /// first poll that sees its stored user message, matched by
    /// `cola_message_id`, ADR-0026) and the adopt-external
    /// [`Self::adopt_turn_anchor`] (`Turn::arm_projected_card`,
    /// `Turn::arm_external_render` and `Turn::arm_wake_continuation`, which
    /// already hold the external message's anchor); the `#[cfg(test)]`
    /// [`Self::repoint_turn_anchor`] seam serves `Turn::set_turn_anchor` and
    /// the rendering fixtures. Read through [`Self::turn_anchor`] /
    /// [`Self::has_turn_anchor`].
    turn_anchor: Option<TurnAnchor>,
    /// What this card's Turn Diff read passes as `from` (#1210, ADR-0087's
    /// amendment) — the one fact the settle read and the card's button share.
    /// Resolved once by [`Self::arm_diff_scope`] and kept across
    /// [`Self::continue_on_new_card`], so a split or an in-place resume names
    /// the same message. Private to this module: read through
    /// [`Self::diff_anchor`].
    diff_scope: DiffScope,
    /// The Turn's change-index counts (spec #797, ticket #477; ADR-0087): the
    /// [`TurnDiffStats`] resolved ONCE at the Turn's settle by
    /// [`crate::bridge::turn_diff::settle_turn_diff_stats`] from V2's
    /// `session.diff` scoped to this Turn. Default (zero files) means no index
    /// was captured, so the card renders neither the line nor the button.
    /// Nothing writes this while the Turn runs: the card shows no estimate
    /// (issue #830). Private to this module: written by
    /// [`Self::set_turn_diff_stats`]; read by the card build and its split
    /// estimate through [`Self::turn_diff_index`].
    turn_diff_stats: TurnDiffStats,
    /// Whether this card has already shown the neutral waiting line
    /// 「⏳ 等待当前运行接收…」 (ADR-0062): the unreceived watch pushes it
    /// exactly once while the Session reads live but the submitted message
    /// has not landed — a genuine long tool call and a dead run look
    /// identical, so the line waits out the follow grace and never doubles.
    /// Private to this module: set by [`Self::mark_receive_hint_shown`] (the
    /// unreceived watch); read through [`Self::receive_hint_shown`].
    receive_hint_shown: bool,
    /// ADR-0014: progress/liveness signals for the header.
    /// The active header phase; None when the turn is not actively working
    /// (Done/Error/Continued show no timer). Private to this module: starts at
    /// [`Self::new`] (Loading), moved only by [`Self::refresh_phase`] (it sets
    /// the phase on a change, clearing it to `None` when the active phase ends)
    /// and cleared by [`Self::reset_phase`] (the Error-cleared restore and the
    /// Wake continuation clear before refreshing, so the clock always restarts);
    /// read inside this module by [`Self::refresh_phase`] and, as a
    /// `#[cfg(test)]` read, through [`Self::current_phase`].
    current_phase: Option<HeaderPhase>,
    /// When the current phase started (wall clock); the header timer counts up
    /// from here. Private to this module: starts at [`Self::new`], set by
    /// [`Self::refresh_phase`], cleared by [`Self::reset_phase`]; read only by
    /// [`Self::header_progress`] (no external reader).
    phase_started_at: Option<std::time::Instant>,
}

/// One File Content whose card delivery the render path has not resolved yet
/// (ADR-0076): the panel it belongs to (`call_id`), its position there
/// (`index`), the content itself, and the content `hash` that keys the
/// process-local upload cache. Named so the roles travel together instead of
/// through a bare tuple, and so the resolver can re-validate the panel's file
/// against the same identity it resolved ([`StreamAccumulator::set_file_image_key`]).
/// `embeddable` is the content's intrinsic embeddability
/// ([`crate::feishu::image::embeddable_image`]): a function of the content
/// alone — its mime, size and dimensions — so it is identical for every
/// occurrence of a `hash` and every panel the content appears in, and stable as
/// later polls reveal more panels.
#[derive(Debug, Clone)]
pub(super) struct PendingFileDelivery {
    pub(super) call_id: String,
    pub(super) index: usize,
    pub(super) content: FileContent,
    pub(super) hash: u64,
    pub(super) embeddable: bool,
}

/// The identity of one File Content for the process-local caches and the
/// panel revalidation (ADR-0076): stable within the process, never persisted.
/// It covers the bytes AND the mime and name (ADR-0076 review, N1): image
/// embeddability depends on the mime and the file upload carries the name, so
/// identical bytes first seen as `application/octet-stream` must not cache a
/// verdict that blocks a later `image/png` embed, and a reused file key must
/// not carry the first upload's name. It is also the identity a resolved upload
/// attaches by, so a panel rebuilt while an upload was in flight cannot be
/// marked with another file's key. `bytes` is the already-decoded payload (the
/// callers hold it), so the identity never re-decodes a large file.
pub(super) fn file_content_hash(content: &FileContent, bytes: &[u8]) -> u64 {
    // The identity lives beside the caches it keys ([`crate::bridge::handles`]),
    // so the File Viewer's whole-bytes lane (ADR-0083 §5) hashes a content the
    // same way and cannot collide with the transcript path's key space.
    crate::bridge::handles::content_identity_hash(&content.mime, &content.name, bytes)
}

impl StreamAccumulator {
    pub(super) fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            reply_to_message_id: None,
            session_id: None,
            prompt: None,
            requester_open_id: None,
            is_group: false,
            rendered_parts: std::collections::HashSet::new(),
            // The card starts loading the moment it is created; the header
            // timer counts from here (ADR-0014).
            current_phase: Some(HeaderPhase::Loading),
            phase_started_at: Some(std::time::Instant::now()),
            // A fixture/the pre-attachment card renders the neutral full
            // surface; every production path replaces this with the backend's
            // declaration before it renders.
            capabilities: Some(AgentCapabilities::full()),
            ..Default::default()
        }
    }

    /// Carry a previous attempt's render baseline into this accumulator
    /// (#387): every message the failed attempt SUPPRESSED or OBSERVED is
    /// suppressed here. `Turn::start` calls this on an explicit recovery signal
    /// (ADR-0120's Continue; the Unreceived resubmit shares the shape): the
    /// reused-id branch renders the same `msg_cola_` user message (ADR-0026),
    /// so without the baseline the fresh card would replay the whole failed
    /// turn window — the new attempt's messages alone render, and the union
    /// chains across repeated recoveries. The new-id branch carries it inertly:
    /// a fresh anchor's window holds none of the old ids.
    pub(super) fn carry_attempt_baseline(&mut self, previous: &Self) {
        self.baseline.suppressed = previous
            .baseline
            .suppressed
            .union(&previous.baseline.observed)
            .cloned()
            .collect();
    }

    /// Capture the turn's work context without touching the accumulator — the
    /// async half of [`Self::attach_work_context`]. Split out so a caller can
    /// insert the live card first (a Supplement must always find one, ADR-0043)
    /// and attach the context after the card's own send, without holding the
    /// cards lock across the git read.
    pub(super) async fn capture_work_context(dir: &str) -> WorkContext {
        if dir.is_empty() {
            return WorkContext::default();
        }
        WorkContext {
            directory: dir.to_string(),
            project_name: crate::git::project_name(dir),
            git: crate::git::read_state(dir).await,
        }
    }

    /// Apply a context captured by [`Self::capture_work_context`].
    pub(super) fn apply_work_context(&mut self, ctx: WorkContext) {
        if ctx.directory.is_empty() {
            self.directory = None;
            return;
        }
        self.directory = Some(ctx.directory);
        self.project_name = ctx.project_name;
        self.apply_git_state(ctx.git);
    }

    /// Re-point the card to a NEW directory after a followed move (#450):
    /// unlike [`Self::apply_work_context`], the git halves are REPLACED, not
    /// merged. The directory itself changed, so the previous checkout's branch,
    /// dirty flag and 🌲 belong to a path the card no longer shows; a new
    /// checkout with no branch (a plain directory, or an unreadable git state)
    /// must clear them rather than keep a branch from somewhere else.
    pub(super) fn replace_work_context(&mut self, ctx: WorkContext) {
        if ctx.directory.is_empty() {
            return;
        }
        self.directory = Some(ctx.directory);
        self.project_name = ctx.project_name;
        self.branch = ctx.git.branch;
        self.head = ctx.git.head;
        self.dirty = ctx.git.dirty;
        self.worktree = ctx.git.worktree;
    }

    /// Capture the turn's work context (ADR-0019): project name, git branch and
    /// dirty state — measured BEFORE the prompt runs, so the dirty flag reflects
    /// the state the AI operates on, not the changes it leaves behind. Best
    /// effort: an empty or non-git directory leaves the fields unset.
    /// `refresh_work_context` re-reads the git halves when the turn ends.
    pub(super) async fn attach_work_context(&mut self, dir: &str) {
        let ctx = Self::capture_work_context(dir).await;
        self.apply_work_context(ctx);
    }

    /// Apply freshly read git state to the work-context halves. The halves move
    /// together and never regress: only a resolved branch overwrites them, so a
    /// failed or empty read (transient git failure, repo gone) keeps the last
    /// known state rather than dropping `branch ⚠` from the footer. `head`
    /// moves in the same swap — the mid-turn probe's baseline (#1219).
    pub(super) fn apply_git_state(&mut self, state: crate::git::GitState) {
        if let Some(branch) = state.branch {
            self.branch = Some(branch);
            self.head = state.head;
            self.dirty = state.dirty;
            self.worktree = state.worktree;
        }
    }

    /// Whether any tool panel of this turn is still running — the header
    /// phase and the live-state resume both read it. Delegates to
    /// [`Self::running_tool`], so the selection rule (a timeline tool first,
    /// then the `todowrite` tail) lives in exactly one place.
    fn has_running_tool(&self) -> bool {
        self.running_tool().is_some()
    }

    /// Whether the current panel IS this tool call's rendered revision — the
    /// render dedup rule: the plan carrier's card-tail panel and its write
    /// clock, any other call's entry in the `tools` map. An unchanged poll then
    /// skips the part; a revision (running → settled, late output, a rewritten
    /// list) differs and re-renders.
    pub(super) fn tool_panel_current(&self, call: &ToolCall) -> bool {
        if is_plan_call(call) {
            let panel = TodoPanel::from_tool(call.clone());
            let current = match &panel {
                // An empty list clears the rendered panel but still records
                // its source clock, so the same clearing call is not consumed
                // as new content on every poll.
                TodoPanel::List { todo, .. } if todo.is_empty() => self.todo_panel.is_none(),
                _ => self.todo_panel.as_ref() == Some(&panel),
            };
            current && self.todo_shown_at == call.started_at
        } else {
            self.tools
                .get(&call.identity.call_id)
                .is_some_and(|panel| panel.call() == call)
        }
    }

    /// Whether the call's current panel has SETTLED (exists and is no longer
    /// live) — the seeded-call reconciliation's retire test (spec #561): a
    /// seeded identity that settled joins the timeline once and leaves the
    /// seeded set.
    pub(super) fn tool_settled(&self, call_id: &str) -> bool {
        self.tools.get(call_id).is_some_and(|panel| !panel.is_live())
    }

    /// How many tool panels the current `tools` map holds — the final-render
    /// log's tool count.
    pub(super) fn tool_count(&self) -> usize {
        self.tools.len()
    }

    /// Whether this accumulator has rendered any part — the external
    /// renderer's "partial reply" probe before it finalizes on timeout: any
    /// text/reasoning mark, a seeded delivery, a tool panel, the `todowrite`
    /// tail, or a Compaction row (ADR-0082).
    pub(super) fn has_rendered_content(&self) -> bool {
        !self.rendered_parts.is_empty()
            || !self.seeded_delivered.is_empty()
            || !self.tools.is_empty()
            || self.todo_panel.is_some()
            || self.timeline.iter().any(|item| {
                matches!(item.kind(), TimelineKind::Compaction(_)) && self.capabilities().compaction
            })
    }

    /// Whether this part's content was already rendered into the card — the
    /// content-keyed dedup read (`renders_part` in the renderer), so equal
    /// content never renders twice (parts carry no id, AGENTS.md pitfall `wire-shapes`).
    pub(super) fn has_rendered_part(&self, part: &RenderedPart) -> bool {
        self.rendered_parts.contains(part)
    }

    /// Mark one text/reasoning part's content as rendered into the card — the
    /// renderer's write, guarded by its `renders_part` dedup check (spec #298),
    /// so a later poll carrying the same content dedupes instead of doubling
    /// it. Production writer: `render_part` (text and reasoning parts).
    pub(super) fn mark_rendered(&mut self, part: RenderedPart) {
        self.rendered_parts.insert(part);
    }

    /// How many text/reasoning parts the card has rendered — the render pass's
    /// new-part count and the final-render log's tally.
    pub(super) fn rendered_part_count(&self) -> usize {
        self.rendered_parts.len()
    }

    /// The seeded live-set ids, snapshotted for the reconciliation walk
    /// (spec #561): the renderer resolves each id against the whole transcript
    /// while it retires the settled ones, so it iterates a copy rather than the
    /// set it mutates.
    pub(super) fn seeded_call_ids(&self) -> Vec<String> {
        self.seeded_calls.iter().cloned().collect()
    }

    /// Retire one id from the seeded live set (spec #561): the call settled, or
    /// the Turn's own window rendered it, so it is an ordinary panel again and
    /// the display-only omission no longer applies to it. Production writers:
    /// the renderer's own-window, gap and scope walks (`render_turn_parts`,
    /// `render_pending_gap`, `render_seed_scope`) and the reconciliation
    /// (`resolve_seeded_calls`).
    pub(super) fn retire_seeded_call(&mut self, call_id: &str) {
        self.seeded_calls.remove(call_id);
    }

    /// The seeded live-set ids — a test read of the identity carry the
    /// projection seed resolved.
    #[cfg(test)]
    pub(super) fn seeded_calls(&self) -> &std::collections::HashSet<String> {
        &self.seeded_calls
    }

    /// Whether `message_id` belongs to an EARLIER attempt and must not render
    /// (#387) — the retry baseline's suppression read, shared by the render
    /// window (`render_turn_parts`) and the content-diff probe
    /// (`renders_new_content`).
    pub(super) fn baseline_suppresses(&self, message_id: &str) -> bool {
        self.baseline.suppressed.contains(message_id)
    }

    /// Record that THIS attempt has examined `message_id` (#387): a later retry
    /// unions the observed set into its suppressed frontier, so the rebuilt
    /// card streams only the new attempt. The render window's one observation
    /// write (`render_turn_parts`).
    pub(super) fn observe_message(&mut self, message_id: &str) {
        self.baseline.observed.insert(message_id.to_string());
    }

    /// Whether any live Tool Panel the Turn owns is unfinished — a call whose
    /// status is `running` or `pending` (both render `⏳`). The drain follow's
    /// Done decision waits for these to settle (#284): the card must never read
    /// `✅ 完成` over a `⏳` panel. A still-running **seeded** call (spec #561's
    /// live set, ADR-0068's successor) is deliberately not one of the Turn's
    /// own: it is display-only, so it must not extend the settle decision.
    pub(super) fn has_live_tool(&self) -> bool {
        self.tools
            .iter()
            .any(|(call_id, panel)| !self.seeded_calls.contains(call_id) && panel.is_live())
            || self.todo_panel.as_ref().is_some_and(|panel| panel.is_live())
    }

    /// A live panel that is NOT a child run's launch. Such a panel is the
    /// Turn's own orphaned work when the transcript has settled, and keeps the
    /// panel grace; a launch panel's live child is a run with an exit owed, and
    /// the Waiting yield owns it (spec #1057's P4).
    pub(super) fn has_live_orphan_tool(&self) -> bool {
        self.tools.iter().any(|(call_id, panel)| {
            !self.seeded_calls.contains(call_id) && panel.is_live() && !panel.runs_a_child()
        }) || self.todo_panel.as_ref().is_some_and(|panel| panel.is_live())
    }

    /// The current tool panels keyed by call ID — a test read of the tool
    /// facts the render derivations maintain.
    #[cfg(test)]
    pub(super) fn tools(&self) -> &IndexMap<String, ToolPanel> {
        &self.tools
    }

    /// The header phase for the current state: None when the turn finished,
    /// was stopped or errored (no timer shown). A resumed card (`Resuming`,
    /// ADR-0066) works on like streaming — same phase, same timer — so entering
    /// the resume resets the clock and the resumed run's tools count as the
    /// Tool phase, exactly as they do on a live card.
    pub(super) fn active_phase(&self) -> Option<HeaderPhase> {
        match self.card_state {
            CardState::Loading => Some(HeaderPhase::Loading),
            // A running tool outranks reasoning (issue #1025): a reasoning part
            // can render while a `task`/`subagent` call is still running, and
            // the card is then waiting on that tool, not thinking. The header
            // label reads the same rule ([`crate::feishu::card::shell`]).
            CardState::Reasoning => {
                if self.has_running_tool() {
                    Some(HeaderPhase::Tool)
                } else {
                    Some(HeaderPhase::Reasoning)
                }
            }
            CardState::Streaming | CardState::Resuming => {
                // A running todowrite is a tail panel, not a timeline tool, but
                // it is still a running tool: ADR-0014 gives it the Tool phase
                // (and the timer reset that comes with it), like any other.
                if self.has_running_tool() {
                    Some(HeaderPhase::Tool)
                } else {
                    Some(HeaderPhase::Streaming)
                }
            }
            _ => None,
        }
    }

    /// Reset the phase timer whenever the active header phase changes.
    /// Idempotent — safe to call after every mutation. This and
    /// [`Self::reset_phase`] are the only production movers of the phase timer.
    pub(super) fn refresh_phase(&mut self) {
        let new = self.active_phase();
        if new != self.current_phase {
            self.current_phase = new;
            self.phase_started_at = Some(std::time::Instant::now());
        }
    }

    /// Reset the phase timer to nothing — the reset half of the phase intent: a
    /// caller about to start a fresh phase clears first so [`Self::refresh_phase`]
    /// always restarts the clock (it resets only on a change). Private to this
    /// module: production writers are [`Self::restore_live_state`] (an Error was
    /// cleared while the run continued) and [`Self::continue_on_new_card`] (a
    /// Wake continuation begins on a new card), both followed by
    /// [`Self::refresh_phase`]; the `#[cfg(test)]` `Turn::clear_phase` fixture
    /// (a frozen header) calls it alone.
    pub(super) fn reset_phase(&mut self) {
        self.current_phase = None;
        self.phase_started_at = None;
    }

    /// The active header phase — a test read of the phase timer's phase.
    #[cfg(test)]
    pub(super) fn current_phase(&self) -> Option<&HeaderPhase> {
        self.current_phase.as_ref()
    }

    /// Restore a live card after its Error was cleared (spec #391, ticket
    /// #393): the state the card's existing content implies — Streaming when
    /// text or a running tool is on it, Reasoning when only reasoning has
    /// streamed, Loading otherwise — and a fresh phase timer, because the card
    /// was frozen in Error while the run continued (the elapsed time it held
    /// measured nothing of this activity).
    pub(super) fn restore_live_state(&mut self) {
        // A re-armed card works on again: the previous attempt's settled index
        // is stale until this run's own settle read (ADR-0087).
        self.turn_diff_stats = TurnDiffStats::default();
        self.card_state = if !self.text.is_empty() || self.has_running_tool() {
            CardState::Streaming
        } else if !self.reasoning.is_empty() {
            CardState::Reasoning
        } else {
            CardState::Loading
        };
        // The Error state held the active phase at None, but the phase could
        // still be Some from before the failure: clear first so the timer is
        // always restarted (`refresh_phase` only resets on a change).
        self.reset_phase();
        self.refresh_phase();
    }

    /// The in-place resumption (ADR-0066): a shell/subagent completion Wake
    /// resumed THIS yielded card, so it works on again — header
    /// 「🔄 后台任务完成，继续处理中…」 with a fresh phase timer, because the
    /// waiting yield stopped the old one. Render-owned (`Resuming` is not
    /// `Waiting`), so the resumed run's own settle loop streams into the card
    /// and Session Sync never double-renders; not terminal, so it can end
    /// ✅/❌/⏹ or yield back to `Waiting` while Background Tasks remain live.
    /// The content the Turn already produced, its prompt and its reply target
    /// all stay: this is still the request's own card.
    pub(super) fn set_resuming(&mut self) {
        // The yield's index is stale the moment the card works again; the
        // resumed run's settle read writes the next one (ADR-0087).
        self.turn_diff_stats = TurnDiffStats::default();
        self.card_state = CardState::Resuming;
        self.refresh_phase();
    }

    /// Apply an ending disposition to this card — the one application every
    /// ending path shares (spec #538, #539, #541): the card's state, its
    /// failure field and its phase timer, all read from the table alone. A
    /// deliberate stop discards a recorded error, an Unreceived ending never was
    /// one, and a lost contact asserts nothing about the Turn so it drops any
    /// line an earlier reading left (#1242); a failure ending records its
    /// line; an Interrupted ending is not a failure and records none; `Done`
    /// and `Waiting` leave the recorded line exactly as it was.
    /// [`Disposition::Observe`] is no ending: nothing is stamped.
    pub(super) fn apply_ending(&mut self, disposition: &Disposition) {
        let Some(state) = disposition.card_state() else {
            return;
        };
        if let Some(failure) = disposition.failure() {
            self.error = Some(failure.to_string());
        } else if disposition.clears_error() {
            self.error = None;
        }
        self.card_state = state;
        self.refresh_phase();
    }

    /// The card's current display state — the header phase, the flush's
    /// continuation decision, the ownership verdict and the recovery claim all
    /// read it. The field is private; this is the only read.
    pub(super) fn card_state(&self) -> &CardState {
        &self.card_state
    }

    /// The failure line this card records, if any — the footer render and the
    /// residual restore read it. The field is private; this is the only read.
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Mark a live card Streaming: what a text part or a running tool renders
    /// (ADR-0014). A pure state write — the render pass refreshes the header
    /// phase itself once the part is in.
    pub(super) fn mark_streaming(&mut self) {
        self.card_state = CardState::Streaming;
    }

    /// Mark a live card Reasoning: what a reasoning part renders (ADR-0014).
    /// A pure state write — the render pass refreshes the header phase itself.
    pub(super) fn mark_reasoning(&mut self) {
        self.card_state = CardState::Reasoning;
    }

    /// A live adoption is a working card from its first send (spec #561): a
    /// successor that rendered nothing would otherwise show the initial
    /// Loading 「waiting」 over a run already in flight, so promote it to
    /// Streaming. A card past Loading is left exactly as it is.
    pub(super) fn mark_adopted_live(&mut self) {
        if self.card_state == CardState::Loading {
            self.card_state = CardState::Streaming;
        }
    }

    /// Mark the failed card FollowedUp (ADR-0120): header 「↩️ 已继续」, the
    /// Continue button suppressed, the marker line appended, the failed content
    /// kept. `FollowedUp` is not an ending a [`Disposition`] can name, so it is
    /// its own mark rather than an [`Self::apply_ending`] call.
    pub(super) fn mark_followed_up(&mut self) {
        self.card_state = CardState::FollowedUp;
    }

    /// Suppress this card's Continue action after a STALE click (ADR-0120):
    /// the Session has already moved past this card's anchor, so submitting now
    /// would inject a stray prompt. The card keeps its ending and content; the
    /// render drops the button and adds the refusal line.
    pub(super) fn mark_continue_stale(&mut self) {
        self.continue_suppressed = true;
    }

    /// Restore the ending a card carried before rendering an in-place late tail
    /// (ADR-0074): the render set a live state, but a card past its wait keeps
    /// the ending it recorded. Stamps the saved state and failure together, in
    /// one write; the caller refreshes the header phase.
    pub(super) fn restore_ending(&mut self, state: CardState, error: Option<String>) {
        self.card_state = state;
        self.error = error;
    }

    /// Set the card's display state directly: a test seam standing in for the
    /// production transition the fixture would otherwise drive. The field is
    /// private; every production writer goes through an intent method.
    #[cfg(test)]
    pub(super) fn set_card_state(&mut self, state: CardState) {
        self.card_state = state;
    }

    /// Adopt the read-only Session Card state (ADR-0100): the accumulator backs
    /// a one-shot read posted by `/card`, sent once and never flushed. Terminal,
    /// so no renderer owns it, and neutral: no phase timer and no Turn Footer.
    pub(super) fn mark_idle_read(&mut self) {
        self.card_state = CardState::Idle;
    }

    /// Stamp the Turn's settled change-index counts: the one production writer,
    /// called by a terminal ending's settle read (ADR-0087). Also the render
    /// fixtures' seam. The counts are a terminal-card fact; the card renders
    /// them from [`Self::turn_diff_index`].
    pub(super) fn set_turn_diff_stats(&mut self, stats: TurnDiffStats) {
        self.turn_diff_stats = stats;
    }

    /// Record a failure line directly: a test seam standing in for a failure
    /// ending, so a clearing ending is visible as a change.
    #[cfg(test)]
    pub(super) fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    /// The Session this card's Turn runs on, if recorded — the reply fixture
    /// the recovery re-attach and the completion notice read. Private to this
    /// module: set by [`Self::set_session`].
    pub(super) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Set the Session this card's Turn runs on (ADR-0062): at `Turn::start`
    /// and `Turn::recreate` (a 404), and on every armed successor's fresh
    /// accumulator (`arm_projected_card`, `arm_external_render`,
    /// `arm_wake_continuation`).
    pub(super) fn set_session(&mut self, session_id: &str) {
        self.session_id = Some(session_id.to_string());
    }

    /// The message this card replies to, if recorded — where a recovery click's
    /// re-submission posts. Private to this module: set by
    /// [`Self::set_reply_target`].
    pub(super) fn reply_to_message_id(&self) -> Option<&str> {
        self.reply_to_message_id.as_deref()
    }

    /// Set (or clear) the message this card replies to (ADR-0028, ADR-0062):
    /// at `Turn::start`, on every armed successor (`arm_external_render`,
    /// `arm_wake_continuation`, `attach_and_repoint`), by `flush_card_locked`
    /// when a served pending-split continuation becomes the chain's newest
    /// anchor, and by the `Turn::set_reply_target` test seam. `None` clears the
    /// target — a refused rung falls back to the Chat's top level.
    pub(super) fn set_reply_target(&mut self, reply_to_message_id: Option<String>) {
        self.reply_to_message_id = reply_to_message_id;
    }

    /// Who sent this turn's prompt (a Feishu open_id), if recorded — the group
    /// completion notice replies to them / @-mentions them. Private to this
    /// module: set by [`Self::set_requester`].
    pub(super) fn requester_open_id(&self) -> Option<&str> {
        self.requester_open_id.as_deref()
    }

    /// Record who sent this turn's prompt (`None` when unknown).
    pub(super) fn set_requester(&mut self, requester_open_id: Option<String>) {
        self.requester_open_id = requester_open_id;
    }

    /// Whether this turn's prompt came from a group chat (the completion notice
    /// is group-only). Private to this module: set by [`Self::set_is_group`].
    pub(super) fn is_group(&self) -> bool {
        self.is_group
    }

    /// Record whether this turn's prompt came from a group chat.
    pub(super) fn set_is_group(&mut self, is_group: bool) {
        self.is_group = is_group;
    }

    /// The full original prompt this turn submitted, if recorded — the
    /// error-card "retry" re-submits it (spec #391). Private to this module:
    /// set by [`Self::set_prompt`].
    pub(super) fn prompt(&self) -> Option<&str> {
        self.prompt.as_deref()
    }

    /// Record this turn's full original prompt (set once, at `Turn::start`).
    pub(super) fn set_prompt(&mut self, prompt: &str) {
        self.prompt = Some(prompt.to_string());
    }

    /// The skills this turn loaded into the prompt, if recorded — the
    /// error-card "retry" re-submits the prompt WITH these (spec #652, ticket
    /// #654). Private to this module: set by [`Self::set_skills`].
    pub(super) fn skills(&self) -> &[PromptSkill] {
        &self.skills
    }

    /// Record this turn's skills (set once, at `Turn::start`, beside
    /// [`Self::set_prompt`]).
    pub(super) fn set_skills(&mut self, skills: &[PromptSkill]) {
        self.skills = skills.to_vec();
    }

    /// The `msg_cola_…` id this turn's user message carries (ADR-0026), if
    /// recorded — the Chain Record's message id and the retry's dedup key.
    /// Private to this module: set by [`Self::set_cola_message_id`].
    pub(super) fn cola_message_id(&self) -> Option<&str> {
        self.cola_message_id.as_deref()
    }

    /// Record the `msg_cola_…` id this turn's user message carries (set at
    /// `Turn::start`; the rendering fixtures set it through this method too).
    pub(super) fn set_cola_message_id(&mut self, cola_message_id: &str) {
        self.cola_message_id = Some(cola_message_id.to_string());
    }

    /// This turn's anchor, if captured — the user message's identity together
    /// with its server time, one fact (#183, #190). Private to this module:
    /// filled by [`Self::capture_turn_anchor`] or [`Self::adopt_turn_anchor`].
    pub(super) fn turn_anchor(&self) -> Option<&TurnAnchor> {
        self.turn_anchor.as_ref()
    }

    /// Whether this turn's anchor has been captured — the render and ledger
    /// gates that must not run before the server's own user message is
    /// observed (an anchorless card renders nothing, and its reads place no
    /// completion entry).
    pub(super) fn has_turn_anchor(&self) -> bool {
        self.turn_anchor.is_some()
    }

    /// Capture the Turn's anchor from a read: the identity of the user message
    /// the server stored together with its server time, one fact — matched by
    /// the `msg_cola_` id cola chose (ADR-0026). External renders adopt the
    /// anchor directly ([`Self::adopt_turn_anchor`]); this fills it in for
    /// cola's own turns on the first poll that sees the message. Idempotent: an
    /// already-captured anchor is kept. It must run before any filtering — the
    /// anchor alone decides which messages are this turn's, and cola's clock
    /// cannot. Shared with the post-prompt drain (ADR-0043), whose Backend
    /// snapshot must capture the anchor before it can judge an unanswered
    /// supplement.
    pub(super) fn capture_turn_anchor(&mut self, transcript: &SessionTranscript) {
        if self.turn_anchor.is_some() {
            return;
        }
        let Some(cola_message_id) = self.cola_message_id() else {
            return;
        };
        // `anchor_of_user` keeps identity and server time together; a message
        // with no server time cannot anchor (and is retried on the next poll).
        self.turn_anchor = transcript.anchor_of_user(cola_message_id);
    }

    /// Adopt an anchor the caller already holds — an external message's
    /// identity together with its server time — as this turn's anchor. The
    /// arming paths (`Turn::arm_projected_card`, `Turn::arm_external_render`
    /// and `Turn::arm_wake_continuation`) know the external message's anchor
    /// before any read, so they adopt it rather than capture it.
    pub(super) fn adopt_turn_anchor(&mut self, anchor: &TurnAnchor) {
        self.turn_anchor = Some(anchor.clone());
    }

    /// Repoint this turn's anchor to one the caller holds — the `#[cfg(test)]`
    /// seam: `Turn::set_turn_anchor` repoints a re-adopt and the rendering
    /// fixtures seed one directly; production only ever captures or adopts an
    /// anchor.
    #[cfg(test)]
    pub(super) fn repoint_turn_anchor(&mut self, anchor: &TurnAnchor) {
        self.turn_anchor = Some(anchor.clone());
    }

    /// Resolve what this card's Turn Diff read passes as `from` (#1210,
    /// ADR-0087's amendment) from the read that armed it: the user message at or
    /// before `anchor`, which is the anchor itself on an ordinary Turn and the
    /// message a synthetic Wake anchor continues. Only the id matters to the
    /// read, so an untimed message scopes it too. Stored once, so the settle read
    /// and the card's button agree through a split or an in-place resume.
    pub(super) fn arm_diff_scope(&mut self, transcript: &SessionTranscript, anchor: &TurnAnchor) {
        self.diff_scope = DiffScope::User(
            transcript
                .user_message_at_or_before(anchor)
                .map(|message| message.id.clone()),
        );
    }

    /// The user message id this card's Turn Diff read is scoped at (#1210) — the
    /// card's own anchor on an ordinary Turn, else the resolved continuation
    /// scope. `None` means no valid `from` exists, so no read is spent.
    pub(super) fn diff_anchor(&self) -> Option<&MessageId> {
        match &self.diff_scope {
            DiffScope::TurnAnchor => self.turn_anchor.as_ref().map(|anchor| &anchor.message_id),
            DiffScope::User(scope) => scope.as_ref(),
        }
    }

    /// The change-index facts the card tail renders (#477), or `None` when it
    /// must render nothing: no count was captured at the Turn's settle (zero
    /// files), the card is not terminal yet, it has no user message to name the
    /// Turn by (`from`), or no session id to route the click — an entry it
    /// could not make work is exactly the dead button the ticket forbids. The
    /// whole index is a terminal-card fact: the counts only exist once the
    /// settle read has run, and the artifact is one-shot (ADR-0087).
    fn turn_diff_index(&self) -> Option<(TurnDiffStats, &MessageId)> {
        if !self.card_state.is_terminal() {
            return None;
        }
        let anchor = self.diff_anchor()?;
        if self.session_id.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        (self.turn_diff_stats.files > 0).then_some((self.turn_diff_stats, anchor))
    }

    /// When the Turn that owns this chain started, if recorded — the Completion
    /// Notice's long-task clock. `None` for a card no Turn started. Private to
    /// this module: set by [`Self::set_turn_started_at`].
    pub(super) fn turn_started_at(&self) -> Option<std::time::Instant> {
        self.turn_started_at
    }

    /// Record when this chain's Turn started (set once, at `Turn::start`).
    pub(super) fn set_turn_started_at(&mut self, started_at: std::time::Instant) {
        self.turn_started_at = Some(started_at);
    }

    /// The Chat/Topic's turn generation this turn registered (ADR-0043), if
    /// recorded — the Instant Reminder pin lifecycle reads it. Private to this
    /// module: set by [`Self::set_turn_generation`].
    pub(super) fn turn_generation(&self) -> Option<u64> {
        self.turn_generation
    }

    /// Record this turn's Chat/Topic generation (set at `Turn::start` from
    /// [`crate::bridge::reminder::ReminderState::begin_turn`], and by the
    /// `set_turn_identity` test seam).
    pub(super) fn set_turn_generation(&mut self, generation: u64) {
        self.turn_generation = Some(generation);
    }

    /// The session's working directory, if recorded — the Turn Footer's 📁
    /// segment and every directory-routed read. Private to this module: set by
    /// [`Self::apply_work_context`]; read through this.
    pub(super) fn directory(&self) -> Option<&str> {
        self.directory.as_deref()
    }

    /// The session/thread name shown as the card subtitle. Private to this
    /// module: initialised by [`Self::new`], re-stamped by [`Self::set_title`].
    pub(super) fn title(&self) -> &str {
        &self.title
    }

    /// Re-stamp the card's subtitle when the server renamed the session
    /// (ADR-0023): set by `refresh_session_title` and the `Turn::set_title`
    /// test seam.
    pub(super) fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
    }

    /// The model answering this turn, if recorded — a test read of the footer
    /// fact [`Self::apply_footer_model`] sets.
    #[cfg(test)]
    pub(super) fn model_id(&self) -> Option<&str> {
        self.model_id.as_deref()
    }

    /// The `/think` variant shown on the footer, if recorded — a test read of
    /// the footer fact [`Self::apply_footer_model`] / [`Self::set_variant`]
    /// set.
    #[cfg(test)]
    pub(super) fn variant(&self) -> Option<&str> {
        self.variant.as_deref()
    }

    /// Capture one transcript message's footer model facts (ADR-0019,
    /// ADR-0044): the answering model, and — when the decoder reports them — the
    /// provider and the variant. An EMPTY provider is V1's "none", so it leaves
    /// the last known provider in place; an absent variant likewise leaves the
    /// last known one. Both the render poll and the final reconcile call this
    /// through `capture_footer_model`, so the two cannot drift.
    pub(super) fn apply_footer_model(&mut self, model_id: &str, provider_id: &str, variant: Option<&str>) {
        self.model_id = Some(model_id.to_string());
        if !provider_id.is_empty() {
            self.provider_id = Some(provider_id.to_string());
        }
        if let Some(variant) = variant {
            self.variant = Some(variant.to_string());
        }
    }

    /// Set (or clear) the `/think` variant shown on the footer: a Wake
    /// successor's copied fixture and a Turn's own `/think` selection.
    pub(super) fn set_variant(&mut self, variant: Option<String>) {
        self.variant = variant;
    }

    /// The context tokens consumed this turn — a test read of the footer fact
    /// [`Self::set_context_tokens`] sets.
    #[cfg(test)]
    pub(super) fn context_tokens(&self) -> i64 {
        self.context_tokens
    }

    /// The attachment's capability declaration (ADR-0106). Invariant: every
    /// production card is seeded before any render — `Turn::start`, the Wake's
    /// projected **and Fresh** arms, and every external renderer's prepared
    /// accumulator install the backend's value before their first card is
    /// built; the render loops re-read it each pass. [`Self::new`] seeds the
    /// neutral full surface for fixtures. A `None` here is a programming miss
    /// (a `Default` accumulator), so it is logged once rather than silently
    /// rendering every surface.
    pub(super) fn capabilities(&self) -> AgentCapabilities {
        match self.capabilities {
            Some(capabilities) => capabilities,
            None => {
                static MISS_LOGGED: std::sync::Once = std::sync::Once::new();
                MISS_LOGGED.call_once(|| {
                    tracing::warn!(
                        "card accumulator has no capability declaration; rendering the neutral full surface"
                    );
                });
                AgentCapabilities::full()
            }
        }
    }

    /// Install the attachment's declaration for this render. Cheap and
    /// idempotent: the render loop re-reads it each pass, so a reattach that
    /// changes the surface is reflected by the next pass. A declaration change
    /// also drops the stored state whose axis disappeared (ADR-0106): a plan
    /// panel, the settled change index and the usage figure cannot keep
    /// rendering for a client that no longer declares them. A stored question
    /// block is skipped at its render site; the ledger is cleared by the
    /// ledger's own capability gate (which owes its removal PATCH).
    pub(super) fn set_capabilities(&mut self, capabilities: AgentCapabilities) -> bool {
        let changed = self.capabilities != Some(capabilities);
        self.capabilities = Some(capabilities);
        if !changed {
            return false;
        }
        if capabilities.plan.is_absent() {
            self.todo_panel = None;
            self.todo_shown_at = None;
        }
        if !capabilities.diffs {
            self.turn_diff_stats = TurnDiffStats::default();
        }
        if capabilities.usage == crate::backend::UsageMode::None {
            self.context_tokens = 0;
        }
        // A lost question surface must drop the stored blocks too: leaving an
        // unanswered typed answer in place makes `awaits_typed_answer` freeze
        // every render, so no PATCH could ever remove an unanswerable form. A
        // `Session` declaration keeps session-backed questions but drops the
        // directory-owned Location Form (empty session id).
        let questions = capabilities.questions;
        if questions.is_absent() || questions == crate::backend::QuestionMode::Session {
            self.interactions.retain(|block| match block {
                InteractionBlock::Question(q) => !questions.is_absent() && !q.session_id.is_empty(),
                InteractionBlock::Permission(_) | InteractionBlock::Receipt(_) => true,
            });
        }
        true
    }

    /// Record the context tokens a completed assistant message consumed
    /// (ADR-0044). The caller guards against an all-zero in-flight usage before
    /// calling. A client with no usage surface records nothing, so the footer
    /// renders no figure.
    pub(super) fn set_context_tokens(&mut self, tokens: i64) {
        if self.capabilities().usage != crate::backend::UsageMode::None {
            self.context_tokens = tokens;
        }
    }

    /// The monotonic progress mark (#457). Private to this module: advanced by
    /// [`Self::bump_progress_mark`].
    pub(super) fn progress_mark(&self) -> u64 {
        self.progress_mark
    }

    /// Record observable progress: the external renderer renews its idle bound
    /// when the mark advances (#457).
    pub(super) fn bump_progress_mark(&mut self) {
        self.progress_mark += 1;
    }

    /// Whether this card continues its Turn after a Wake (ADR-0059) — an Error
    /// ending on it never offers Retry. Private to this module: set by
    /// [`Self::mark_wake_continuation`].
    pub(super) fn wake_continuation(&self) -> bool {
        self.wake_continuation
    }

    /// Mark this card as a Wake continuation: a 承接 line's fresh card
    /// (`arm_projected_card` / `arm_wake_continuation`), or a card resuming
    /// after its predecessor yielded ([`Self::continue_on_new_card`]).
    pub(super) fn mark_wake_continuation(&mut self) {
        self.wake_continuation = true;
    }

    /// Whether this chain has already HANDED a Wake's resumed work over to a
    /// card (ADR-0066). Private to this module: written by
    /// [`Self::hand_over_wake`].
    pub(super) fn has_handed_over_wake(&self, wake_id: &str) -> bool {
        self.tasks.has_handed_over_wake(wake_id)
    }

    /// Whether this chain's one neutral residual continuation has already fired
    /// (spec #602, ticket #606). Private to this module: set by
    /// [`Self::mark_residual_card_posted`].
    pub(super) fn residual_card_posted(&self) -> bool {
        self.residual_card_posted
    }

    /// Mark the chain's one neutral residual continuation as posted.
    pub(super) fn mark_residual_card_posted(&mut self) {
        self.residual_card_posted = true;
    }

    /// The chain's durable Wake Watermark floor, if any (spec #561): every Wake
    /// at or below this `created_ms` was announced by an earlier card. Private
    /// to this module: seeded by [`Self::set_wake_floor`].
    pub(super) fn wake_floor(&self) -> Option<i64> {
        self.tasks.wake_floor()
    }

    /// Seed the Wake floor from the chain's durable Watermark (`None` when the
    /// session announced no Wake).
    pub(super) fn set_wake_floor(&mut self, floor: Option<i64>) {
        self.tasks.set_wake_floor(floor);
    }

    /// Whether `run`'s ending of `class` already had its entry placed on this
    /// chain (ADR-0080): the in-life exactly-once gate the plan reads beside the
    /// durable shown bit.
    pub(super) fn ending_announced(&self, run: &RunKey, class: TaskEndingClass) -> bool {
        self.tasks.ending_announced(run, class)
    }

    /// Whether ANY class of `run`'s ending already had its entry placed on this
    /// chain (ADR-0080): one entry per run, whatever class wrote it.
    pub(super) fn ending_announced_any(&self, run: &RunKey) -> bool {
        self.tasks.ending_announced_any(run)
    }

    /// The Background Task State cell, for the module's store to bind and seed
    /// (`Turn::seed_durable_announcements` → [`crate::bridge::tasks::TasksHandle::restore`]).
    /// Everything else reaches the cell through the forwarding methods above.
    pub(super) fn tasks(&self) -> &TaskCell {
        &self.tasks
    }

    /// Whether the neutral waiting line 「⏳ 等待当前运行接收…」 was already shown
    /// (ADR-0062). Private to this module: set by
    /// [`Self::mark_receive_hint_shown`].
    pub(super) fn receive_hint_shown(&self) -> bool {
        self.receive_hint_shown
    }

    /// Mark the neutral waiting line as shown (pushed exactly once).
    pub(super) fn mark_receive_hint_shown(&mut self) {
        self.receive_hint_shown = true;
    }

    /// Whether this card's terminal recovery action — spec #391's Error retry,
    /// #437's Unreceived 重新发起 — or its waiting-card cleanup (spec #588,
    /// #590) has been claimed. Private to this module: taken by
    /// [`Self::take_recovery_claim`], released by [`Self::release_recovery_claim`].
    pub(super) fn recovery_claimed(&self) -> bool {
        self.recovery_claimed
    }

    /// Take the recovery claim: exactly one click runs the action (spec #391,
    /// #437, #588). Production writers: `Turn::claim_recovery` and
    /// `Turn::claim_cleanup`, each after checking [`Self::recovery_claimed`]
    /// under the cards lock so a double-click cannot claim twice.
    pub(super) fn take_recovery_claim(&mut self) {
        self.recovery_claimed = true;
    }

    /// Give an unused recovery claim back: a click that neither submitted nor
    /// re-attached leaves the terminal card's action working for a later click
    /// (spec #391, #437). Production writers:
    /// `CardSession::release_recovery_claim` (the `Turn::release_recovery_claim`
    /// / `Turn::release_cleanup_claim` path) and [`Self::continue_on_new_card`]
    /// (a fresh card starts unclaimed).
    pub(super) fn release_recovery_claim(&mut self) {
        self.recovery_claimed = false;
    }

    /// The projection's render seed, if this accumulator carries one (spec #561,
    /// ticket #563). Private to this module: seeded by [`Self::seed_projection`].
    pub(super) fn seed(&self) -> Option<&CursorSeed> {
        self.seed.as_ref()
    }

    /// Record how much of the seed's frontier part this render delivered
    /// (spec #561, review #569): the seed's frontier part then renders only its
    /// undelivered suffix on later reads. A no-op when the accumulator carries
    /// no seed, or the seed no frontier.
    pub(super) fn record_seed_frontier_delivered(&mut self, delivered_chars: usize) {
        if let Some(seed) = self.seed.as_mut()
            && let Some(frontier) = seed.frontier.as_mut()
        {
            frontier.delivered_chars = delivered_chars;
        }
    }

    /// Record a message whose parts the pending gap's own walk rendered
    /// (spec #561, review #569) — the chain cursor is never built from them.
    pub(super) fn mark_gap_message(&mut self, message_id: MessageId) {
        self.gap_messages.insert(message_id);
    }

    /// Whether this accumulator's timeline holds the pending gap's content
    /// (spec #561, review #569). Private to this module: set by
    /// [`Self::mark_gap_rendered`].
    pub(super) fn gap_rendered(&self) -> bool {
        self.gap_rendered
    }

    /// Mark the pending gap's content as rendered into this timeline.
    pub(super) fn mark_gap_rendered(&mut self) {
        self.gap_rendered = true;
    }

    /// Record whether the gap's last render came from a truncated read
    /// (spec #561, review #569).
    pub(super) fn set_gap_truncated(&mut self, truncated: bool) {
        self.gap_truncated = truncated;
    }

    /// The card's streamed assistant text. Private to this module: written by
    /// [`Self::push_text_scoped`], [`Self::replace_text_scoped`] and
    /// [`Self::push_lead`].
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    /// The card's streamed reasoning text. Private to this module: written by
    /// [`Self::push_reasoning_scoped`] and [`Self::replace_reasoning_scoped`].
    pub(super) fn reasoning(&self) -> &str {
        &self.reasoning
    }

    /// The card-content fallback state (spec #379). Private to this module:
    /// advanced only by [`Self::advance_card_fallback`].
    pub(super) fn card_fallback(&self) -> CardFallback {
        self.card_fallback
    }

    /// Advance the fallback after Feishu refused a body, returning whether the
    /// retry should be attempted: a card not yet fenced goes `None → Fenced`
    /// (`true`, retry the same body fenced); an already-fenced or suspended card
    /// goes to `Suspended` (`false`, stop retrying THIS body).
    ///
    /// `false` is not a verdict on the card: a live flush abandons the refused
    /// slice and continues on a new card, and the next delivered write (or the
    /// next live flush) resets the state to [`CardFallback::None`] (issue #886).
    /// The `Forbid` refresh and the projection path keep it as their stop.
    pub(super) fn advance_card_fallback(&mut self) -> bool {
        match self.card_fallback {
            CardFallback::None => {
                self.card_fallback = CardFallback::Fenced;
                true
            }
            CardFallback::Fenced | CardFallback::Suspended => {
                self.card_fallback = CardFallback::Suspended;
                false
            }
        }
    }

    /// Return the fallback to the plain renderer: the payload that needed the
    /// fenced form is behind us (a delivered write), or the chain is starting
    /// over on a new card after a refused one (issue #886). Private to this
    /// module: the flush is the only writer.
    pub(super) fn reset_card_fallback(&mut self) {
        self.card_fallback = CardFallback::None;
    }

    /// Whether this Turn may abandon another refused payload (issue #886): at
    /// most [`MAX_CARD_ABANDONMENTS`] consecutive continuations without a
    /// delivered write. A card whose SHELL is refused would otherwise post a
    /// fresh warning card on every flush.
    pub(super) fn note_card_abandonment(&mut self) -> bool {
        if self.card_abandonments >= MAX_CARD_ABANDONMENTS {
            return false;
        }
        self.card_abandonments = self.card_abandonments.saturating_add(1);
        true
    }

    /// A delivered write clears the abandonment budget (issue #886): the card
    /// the chain is on now accepts content, so a later refusal is a new fact.
    pub(super) fn clear_card_abandonments(&mut self) {
        self.card_abandonments = 0;
    }

    /// Skip the timeline slice `end` past the refused content (issue #886): the
    /// next build starts after it, so the same refused payload is never
    /// re-rendered on this card. Never rewinds a boundary already advanced.
    pub(super) fn skip_rejected_slice(&mut self, start: usize, end: usize) {
        self.timeline.skip_rejected_slice(start, end);
    }

    /// How many timeline entries the accumulator holds — the flush's
    /// "did anything arrive while the refused write was in flight" probe.
    pub(super) fn timeline_len(&self) -> usize {
        self.timeline.len()
    }

    /// The timeline module, for a render pass's per-message scope and the
    /// module's own read-only test assertions. The scope borrows it only for
    /// the duration of a `message`/`place`/`push` call.
    pub(super) fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    /// The timeline module, for applying a message scope's deferred tools.
    pub(super) fn timeline_mut(&mut self) -> &mut Timeline {
        &mut self.timeline
    }

    /// How many message scopes the timeline has minted, for the render seam's
    /// one-scope-per-message test.
    #[cfg(test)]
    pub(super) fn scopes_minted(&self) -> usize {
        self.timeline.scopes_minted()
    }

    /// Restart the scope counter, for that same test.
    #[cfg(test)]
    pub(super) fn reset_scopes_minted(&mut self) {
        self.timeline.reset_scopes_minted();
    }

    /// Seat a pre-allocated identity at `key` for the Timeline's clamp test:
    /// no production path seats an arbitrary identity outside a settle move.
    #[cfg(test)]
    pub(super) fn test_seat_identity(&mut self, key: i64, seq: u64, kind: TimelineKind) -> usize {
        self.timeline.seat_identity(key, seq, kind)
    }

    /// Move the live-slice boundary for the Timeline's merge test: no
    /// production path sets it without first finalizing the slice before it.
    #[cfg(test)]
    pub(super) fn test_set_render_from(&mut self, index: usize) {
        self.timeline.set_render_from(index);
    }

    /// The fate of the write carrying this flush's terminal slice (spec #602).
    /// Private to this module: set by [`Self::set_ending_write`].
    pub(super) fn ending_write(&self) -> EndingWrite {
        self.ending_write
    }

    /// Record the terminal slice's write fate.
    pub(super) fn set_ending_write(&mut self, ending: EndingWrite) {
        self.ending_write = ending;
    }

    /// A waiting card's collect (ADR-0059, spec #405): the card yielded
    /// 「⏳ 等待后台任务」 and then its wait was taken over — a new Turn in the
    /// thread superseded it, or the Session stopped being the thread's Active
    /// Session. Only a card still in `Waiting` is collected: a live card is
    /// somebody else's to finish and an ended card keeps the ending it
    /// recorded. The live list leaves with the collect (ADR-0060): the card
    /// stops updating, so it cannot keep a list that claims to be live — a
    /// superseding Turn's own card carries the remaining tasks, a switched-away
    /// chain's next Wake handover owns the section. Returns whether this call
    /// collected the card, so the caller flushes only a real transition.
    pub(super) fn collect_waiting(&mut self, collected: CardState) -> bool {
        if self.card_state != CardState::Waiting {
            return false;
        }
        self.card_state = collected;
        self.ledger.clear();
        // The refresh clock goes with the list: a card that no longer shows a
        // section must not owe a flush for having one.
        self.ledger_clock.clear();
        true
    }

    /// Start a Wake continuation on a NEW card from this accumulator
    /// (ADR-0059): the previous card's slice was already finalized with the
    /// facts it had, so the chain's newest card begins a fresh live phase —
    /// Loading, marked [`Self::wake_continuation`] (it carries no question to
    /// re-ask, so it never re-shows the ended attempt's failure nor offers
    /// Retry). The rendered content, the timeline boundary the handoff
    /// advanced and the interaction blocks stay: the continuation renders only
    /// what arrives after the split and keeps the live controls (ADR-0038).
    pub(super) fn continue_on_new_card(&mut self) {
        self.error = None;
        self.prompt = None;
        // No question to re-ask, so no attachment to re-attach either.
        self.skills = Vec::new();
        self.release_recovery_claim();
        self.mark_wake_continuation();
        self.card_fallback = CardFallback::None;
        self.card_abandonments = 0;
        self.card_state = CardState::Loading;
        // The previous phase ended with the card; `refresh_phase` only resets
        // on a change, so clear first for a fresh timer.
        self.reset_phase();
        self.refresh_phase();
    }

    /// Add an interaction block to the card unless a block for the same
    /// request is already present (the poll loop and the adopt-time snapshot
    /// both feed blocks in). Live blocks render in the card's tail; resolving
    /// one inserts its receipt into the timeline. Returns whether it was added.
    pub(super) fn add_interaction(&mut self, block: InteractionBlock) -> bool {
        if self.interaction(block.request_id()).is_some() {
            return false;
        }
        self.interactions.push(block);
        true
    }

    /// The block for `request_id`, if the card carries one.
    pub(super) fn interaction(&self, request_id: &str) -> Option<&InteractionBlock> {
        self.interactions.iter().find(|b| b.request_id() == request_id)
    }

    /// The index of the live block `request_id` names, if it is still there.
    fn live_index(&self, request_id: &str) -> Option<usize> {
        self.interactions
            .iter()
            .position(|b| b.request_id() == request_id && b.is_live())
    }

    /// Resolve the live block for `request_id` (ADR-0038, rule 4): the block's
    /// entry becomes a tombstone for dedupe, and its Interaction Receipt is
    /// inserted into the timeline, keyed at the RESOLUTION moment — not at the
    /// moment the block surfaced. The request poll can put a block on the card
    /// before the render poll has rendered the command and reasoning it belongs
    /// to, so a surfacing-time position would sit above its own request;
    /// resolution time is what the Host saw when they clicked, and the
    /// keyed timeline puts anything the server ordered before that click above
    /// the receipt no matter when it rendered. `line` derives the receipt text
    /// from the block being resolved, so the residue always names the target it
    /// actually resolved. Returns false when no live block matched (already
    /// resolved, or never on this card).
    pub(super) fn resolve_interaction(
        &mut self,
        request_id: &str,
        line: impl FnOnce(&InteractionBlock) -> String,
        reuse_reservation: bool,
    ) -> bool {
        let Some(idx) = self.live_index(request_id) else {
            // No live block on THIS card: no receipt will be written here, so
            // the click's reservation must not outlive it (issue #1023).
            self.consume_reservation(request_id);
            return false;
        };
        // A LOCAL click owns the key it reserved. Any other resolution (a
        // remote client's answer, a sweep, a command) discards it: the failed
        // click wrote no receipt, and content rendered after it was visible
        // before this resolution, so the receipt must land below it (a fresh
        // `next_order` is past the abandoned floor).
        let reserved = if reuse_reservation {
            self.take_reserved_receipt(request_id)
                .map(|reserved| reserved.keys.receipt_key)
        } else {
            self.consume_reservation(request_id);
            None
        };
        let text = line(&self.interactions[idx]);
        // The asking tool part's server time, when the surfacing read captured
        // it (issue #1023): the receipt's server-time cut, so a later read's
        // post-click content cannot outrank the receipt on a skewed clock.
        let asked_at = self.interactions[idx].asked_at();
        // `next_order` is the resolution moment with a monotonic guard: never
        // before the wall clock, never behind anything already on the card —
        // so a click's receipt always follows the content the Host was looking
        // at, even within the same millisecond. The key orders only: a receipt
        // resolves in cola's world, where no server time exists, and it shows
        // no clock rather than putting cola's in the panels' costume.
        let key = self
            .timeline
            .synthetic(SyntheticEntry::Receipt {
                text: &text,
                at: reserved,
            })
            .expect("a receipt always owns one entry");
        // A reserved key already floored the content written during the reply
        // (issue #1023). Without one — a remote client's answer, or a click
        // whose reservation was skipped under the lock budget — the ask cuts
        // FUTURE messages only: entries already placed are left where they are
        // (they may have been visible before the remote click, and there is no
        // click time to re-floor against). The cut is message-scoped, so a
        // permission's parallel parts (in the asking message) are never cut
        // while a new message after the answer is.
        if reserved.is_none()
            && let Some(asked_at) = asked_at
        {
            self.record_receipt_cut(asked_at, key);
        }
        self.interactions[idx] = InteractionBlock::Receipt(request_id.to_string());
        true
    }

    /// Record the server-time cut of the receipt just written (issue #1023).
    /// Every anchored receipt keeps its own cut: a later receipt is not
    /// necessarily for a later ask (requests can be asked in one order and
    /// answered in another), and [`Self::receipt_cut_floor`] needs the whole
    /// staircase. A block without an anchor (no surfacing read) records
    /// nothing and leaves the earlier cuts in force.
    pub(super) fn record_receipt_cut(&mut self, asked_at: i64, key: i64) {
        self.timeline.record_cut(asked_at, key);
    }

    /// Reserve at the LATEST ask among the live blocks `request_id`'s receipt
    /// covers — the per-block receipt covers only `request_id`, while a mode
    /// change covers the live blocks of the clicked block's SESSION (not a
    /// sibling session's block that merely shares the host card).
    pub(super) fn reserve_receipt_for_session(&mut self, request_id: &str) -> Option<u64> {
        let session = self.interaction(request_id)?.session_id().to_string();
        let at = self
            .interactions
            .iter()
            .filter(|block| {
                matches!(block, InteractionBlock::Permission(_))
                    && block.is_live()
                    && block.session_id() == session
            })
            .filter_map(|block| block.asked_at())
            .max()?;
        self.reserve_receipt_at(request_id, at)
    }

    /// Reserve the timeline key for `request_id`'s Interaction Receipt at CLICK
    /// time (issue #1023), before the backend reply. The reply returns before
    /// the receipt is written, so a render poll can deliver post-click content
    /// in that gap; flooring future inserts at `key + 1` keeps that content
    /// after the position the receipt will take. Returns the reservation's
    /// token, or `None` when the card does not carry an anchored live block for
    /// the request. A repeated click supersedes the old reservation with a fresh
    /// key (and drops the abandoned floor).
    pub(super) fn reserve_receipt(&mut self, request_id: &str) -> Option<u64> {
        let asked_at = self.interaction(request_id).and_then(|block| block.asked_at())?;
        self.reserve_receipt_at(request_id, asked_at)
    }

    fn reserve_receipt_at(&mut self, request_id: &str, asked_at: i64) -> Option<u64> {
        // A repeat click (a retry after a failed reply, a double click) takes a
        // FRESH key and drops the old reservation's floor: the old click wrote
        // no receipt, and content rendered after it may have been visible before
        // this click, so it must not be cut by the abandoned reservation.
        if let Some(old) = self.reserved_receipts.remove(request_id) {
            self.forget_reserved_cut(old.keys.floor_key);
        }
        // The Timeline mints both keys and installs the floor cut; the floor
        // key is consumed there too, so an unrelated receipt written in this
        // same millisecond cannot share the reservation's cut.
        let keys = self.timeline.reserve_receipt_keys(asked_at);
        self.reservation_seq += 1;
        let token = self.reservation_seq;
        self.reserved_receipts
            .insert(request_id.to_string(), ReservedReceipt { keys, token });
        Some(token)
    }

    /// Take the reservation for `request_id`, if a click made one (issue
    /// #1023). The mode-change path reuses the clicked block's key for its ONE
    /// receipt.
    pub(super) fn take_reserved_receipt(&mut self, request_id: &str) -> Option<ReservedReceipt> {
        self.reserved_receipts.remove(request_id)
    }

    /// Drop a reservation's floor cut without writing its receipt — a mode
    /// change uses ONE key, so the other blocks' floors must go with their
    /// unused reservations.
    pub(super) fn forget_reserved_cut(&mut self, floor_key: i64) {
        self.timeline.forget_cut(floor_key);
    }

    /// Re-point a reservation's floor cut at the LATEST ask it covers. A mode
    /// change resolves several blocks with one receipt; content written between
    /// an earlier ask and the clicked (latest) ask was visible before the
    /// click, so the cut must use the latest ask, not the clicked block's own.
    pub(super) fn retune_receipt_cut(&mut self, floor_key: i64, at: i64) {
        self.timeline.retune_cut(floor_key, at);
    }

    /// Drop a click's reservation for `request_id` without writing a receipt —
    /// a mode change resolves the block with ONE shared receipt, so its own
    /// per-block key is never used (issue #1023).
    pub(super) fn forget_reservation(&mut self, request_id: &str, token: u64) {
        // A failed click's late cleanup names its own reservation: never delete
        // a retry's fresh one for the same request.
        let matches = self
            .reserved_receipts
            .get(request_id)
            .is_some_and(|reserved| reserved.token == token);
        if matches {
            self.consume_reservation(request_id);
        }
    }

    /// Drop `request_id`'s reservation (and its floor) unconditionally: a
    /// resolution that does not own the reservation, or a mode change resolving
    /// another block with its own shared receipt.
    pub(super) fn consume_reservation(&mut self, request_id: &str) {
        if let Some(reserved) = self.reserved_receipts.remove(request_id) {
            self.timeline.forget_cut(reserved.keys.floor_key);
        }
    }

    /// The key floor a transcript MESSAGE created at `created` earns from the
    /// Interaction Receipts (issue #1023), as the Timeline computes it: the
    /// newest receipt asked before the message existed is the floor, `None`
    /// when there is no such receipt or the message predates every ask.
    #[cfg(test)]
    pub(super) fn receipt_cut_floor(&self, created: i64) -> Option<i64> {
        self.timeline.receipt_cut_floor(created)
    }

    /// Script (or clear) the message time the integration suite's source-less
    /// test pushes take (spec #1040's test seam, #1043): each such push runs
    /// through a test-only [`MessageScope`](super::timeline::MessageScope), so
    /// the receipt cut a message created at `created` earns floors it exactly
    /// as it would a real walk's part — no floor field is set by hand.
    #[cfg(test)]
    pub(super) fn script_message(&mut self, created: Option<i64>) {
        self.scripted_message = created;
    }

    /// Resolve a live block WITHOUT a timeline receipt of its own: a mode change
    /// (the Auto-Accept toggle) resolves several blocks at once and leaves ONE
    /// receipt covering them all, so the others only need their tombstone.
    /// Returns false when no live block matched (already resolved, or never on
    /// this card).
    pub(super) fn dismiss_interaction(&mut self, request_id: &str) -> bool {
        let Some(idx) = self.live_index(request_id) else {
            // No live block on THIS card: no receipt will be written here, so
            // the click's reservation must not outlive it (issue #1023).
            self.consume_reservation(request_id);
            return false;
        };
        self.interactions[idx] = InteractionBlock::Receipt(request_id.to_string());
        true
    }

    /// Append one Interaction Receipt keyed at the resolution moment — the
    /// single residue a mode change leaves for every block it resolved.
    pub(super) fn push_receipt(&mut self, text: &str) -> i64 {
        self.push_receipt_at(None, text)
    }

    /// [`Self::push_receipt`] with an explicit timeline key: `at_ms` places the
    /// receipt at a SERVER time instead of cola's "now". The Wake
    /// continuation's 承接 line needs this — the work it announces carries
    /// server times from before cola's poll, so a "now" key would sort the
    /// receipt after that work (ADR-0059; the live order bug). The key only
    /// orders: the receipt itself shows no clock (`shown_at` stays `None`,
    /// like every other receipt).
    pub(super) fn push_receipt_at(&mut self, at_ms: Option<i64>, text: &str) -> i64 {
        self.timeline
            .synthetic(SyntheticEntry::Receipt { text, at: at_ms })
            .expect("a receipt always owns one entry")
    }

    /// Whether a call's receipt already rendered. A receipt replaces a Tool
    /// Panel for an addressing call (ADR-0106 §4), so it needs the panel's
    /// dedupe: one line per call. A report is not a receipt — it updates its
    /// run and renders no line.
    pub(super) fn receipt_rendered(&self, key: &crate::feishu::card::tool_render::ReceiptKey) -> bool {
        self.receipt_calls.contains(key)
    }

    /// Mark one receipt revision as delivered without rendering it — the seed
    /// path's counterpart to [`Self::push_delegation_receipt`], so a takeover
    /// does not replay a receipt that already sits on the previous card.
    pub(super) fn mark_receipt_delivered(&mut self, key: crate::feishu::card::tool_render::ReceiptKey) {
        self.receipt_calls.insert(key);
    }

    /// Render an addressing call as its one-line receipt instead of a timeline
    /// panel (ADR-0106 §4, spec #1057's P4). A report is not a receipt: it
    /// updates its run and leaves no line. The raw call stays in the
    /// transcript; only its display collapses. Returns whether it rendered
    /// (false for a call already shown).
    pub(super) fn push_delegation_receipt(&mut self, call: &crate::backend::ToolCall) -> bool {
        let key = crate::feishu::card::tool_render::receipt_key(call);
        if !self.receipt_calls.insert(key) {
            return false;
        }
        self.push_receipt_at(
            call.started_at,
            &crate::feishu::card::tool_render::receipt_line(call),
        );
        true
    }

    /// Place the External Message's own text (ADR-0028) on the timeline at
    /// `at_ms` — normally just before the Turn's anchor, so it heads the card.
    /// An empty message renders nothing. A distinct kind, so the reply's text
    /// run can never absorb it (see [`TimelineKind::UserMessage`]). `at_ms` is
    /// an order key only: the user block shows no clock.
    pub(super) fn push_user_message(&mut self, at_ms: Option<i64>, text: &str) {
        let _ = self
            .timeline
            .synthetic(SyntheticEntry::UserMessage { text, at: at_ms });
    }

    /// Place a bot-authored notice rendered as text — the fresh-card Wake 承接
    /// opener or a busy-follow static lead (spec #1040's [`SyntheticEntry::Lead`]).
    /// The entry may merge or chunk, so it owns no key; the reply body keeps
    /// the text as before.
    pub(super) fn push_lead(&mut self, at_ms: Option<i64>, text: &str) {
        self.text.push_str(text);
        let _ = self.timeline.synthetic(SyntheticEntry::Lead { text, at: at_ms });
    }

    /// Place one Compaction row (ADR-0082) at `at_ms` — the catalogued fact's own
    /// server time (its MESSAGE's `time.created`; a part carries none) — keyed by
    /// the position it rendered from. A row this position already carries is
    /// UPDATED IN PLACE, keeping its key, its timeline identity and the reader's
    /// fold state: an in-flight compaction becomes its terminal row rather than
    /// leaving a second one behind (the renderer only re-renders it when its
    /// rendered revision changed). The position is what identifies the row, not
    /// the key: a compaction whose message reports no server time is keyed by a
    /// synthetic arrival order, so a fresh key would miss the row a revision
    /// update must replace.
    #[cfg(test)]
    pub(super) fn push_compaction_at(
        &mut self,
        at_ms: Option<i64>,
        source: PartSource,
        compaction: &Compaction,
    ) {
        let read_order = HashMap::new();
        self.place_compactions(
            &read_order,
            std::iter::once(CompactionRow {
                source,
                at: at_ms,
                fact: compaction.clone(),
            }),
        );
    }

    /// Place the compaction rows this read owes through the walk guard (spec
    /// #1043): one walk, one message scope per row. Each row keeps its MESSAGE's
    /// server time as its scope's floor — the same receipt cut the synthetic
    /// admission takes (idempotent, so it is not double-applied) — and the
    /// scope's `Drop` clears it.
    pub(super) fn place_compactions(
        &mut self,
        read_positions: &HashMap<&str, usize>,
        rows: impl IntoIterator<Item = CompactionRow>,
    ) {
        let mut walk = Timeline::walk(read_positions);
        let mut rows = rows.into_iter().peekable();
        // Rows arrive in transcript order: one message scope serves every row
        // of a message (a message may carry several compaction parts).
        while let Some(CompactionRow { source, at, fact }) = rows.next() {
            let message = source.message_id().clone();
            let mut scope = walk.message(&self.timeline, at, &message, &[]);
            self.admit_compaction(&mut scope, source, at, fact);
            while rows.peek().is_some_and(|row| row.source.message_id() == &message) {
                let CompactionRow { source, at, fact } = rows.next().expect("peeked");
                self.admit_compaction(&mut scope, source, at, fact);
            }
        }
    }

    /// Admit one compaction row under the message scope its pass opened.
    fn admit_compaction(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        source: PartSource,
        at: Option<i64>,
        fact: Compaction,
    ) {
        // A row's own server time is both its pre-floor seed and the cut its
        // message earns, so the scope's message floor and the admission's
        // `receipt_cut_floor(message_time)` are the same cut.
        let _ = scope.synthetic(
            &mut self.timeline,
            SyntheticEntry::Compaction {
                fact,
                at,
                message_time: at,
                row: source,
            },
        );
    }

    /// Mark `wake_id`'s resumed work as handed to a card: the handoff a 承接
    /// line's split, the in-place resume, or the live render that absorbed the
    /// completion mid-run performs (ADR-0059, ADR-0066; issue #1087).
    /// Idempotent, and independent of [`Self::announce_wake`] — the in-place
    /// resume marks a Wake whose entry a yielded ledger refresh may already
    /// have placed, and a mid-run absorption marks one whose entry the same
    /// run's evidence retirement suppressed, so the mark must not disturb the
    /// announcement set (the entry stays single, and nothing durable moves).
    pub(super) fn hand_over_wake(&mut self, wake_id: &str) {
        self.tasks.hand_over_wake(wake_id);
    }

    /// Whether `wake_id`'s completion was already announced on this chain (spec
    /// #588, #593): the read-only half of [`Self::announce_wake`], so a render
    /// can plan its completion entries — and skip their output reads for the
    /// ones already placed — without mutating the accumulator.
    pub(super) fn wake_announced(&self, wake_id: &str) -> bool {
        self.tasks.wake_announced(wake_id)
    }

    /// Mark `wake_id`'s completion as announced on this chain — by the opening
    /// 承接 line or by the merged-path completion entry. Returns false when it
    /// already was: the exactly-once gate both paths honour (ADR-0059). A new
    /// WAKE mark also stages the durable Wake Watermark (ADR-0061), which only
    /// a delivering card write drains; the stage's generation is what a drain
    /// must match (spec #561, review #569). The set insert is
    /// [`TaskCell::announce_entry`]'s; the watermark staging stays here (the
    /// Background Task State owns the delivery sets, not the flush's staged
    /// cursor — ADR-0079's staging-mechanics split, ticket #681 trap).
    pub(super) fn announce_wake(&mut self, wake_id: &str, created_ms: i64) -> bool {
        if !self.tasks.announce_entry(wake_id) {
            return false;
        }
        if self
            .pending_watermarks
            .last()
            .is_none_or(|staged| created_ms > staged.created_ms)
        {
            self.watermark_stage_seq = self.watermark_stage_seq.wrapping_add(1);
            self.pending_watermarks.push(StagedWatermark {
                wake_id: wake_id.to_string(),
                created_ms,
                id: self.watermark_stage_seq,
            });
            if self.pending_watermarks.len() > MAX_STAGED_MARKS {
                let excess = self.pending_watermarks.len() - MAX_STAGED_MARKS;
                self.pending_watermarks.drain(..excess);
            }
        }
        true
    }

    /// Mark a synthetic retirement's entry — `run` + the ending's `class` — as
    /// placed on this chain (ADR-0080): the same exactly-once gate
    /// [`Self::announce_wake`] applies, but NOTHING durable is staged. The
    /// durable Wake Watermark is the newest WAKE whose completion a card
    /// announced (ADR-0061); staging a synthetic entry's clock there would make
    /// a restart read a genuinely un-announced late Wake at or below it as
    /// covered and suppress its continuation — #590's "a late Wake for a cleared
    /// task behaves as before; nothing is suppressed".
    pub(super) fn announce_ending(&mut self, run: &RunKey, class: TaskEndingClass) -> bool {
        self.tasks.announce_ending(run, class)
    }

    /// Stage the Rendered Cursor of the body about to be written (spec #561):
    /// `card_message_id` is `None` for a create, whose id is only known once
    /// the send lands. Every stage is retained until its own write's outcome
    /// resolves it — a newer body staged since never loses an older stage's
    /// delivered confirmation (review #569). Returns the stage stamp a
    /// confirmation must name (spec #561, review #569).
    ///
    /// `rendered_endings` is the Task Endings the body actually rendered
    /// (ADR-0080) — exactly the entries its delivered write may flip, taken from
    /// [`Self::rendered_ledger_keys`] at build time — and `rendered_compactions`
    /// the Compaction revisions it showed (issue #1049).
    pub(super) fn stage_cursor(
        &mut self,
        card_message_id: Option<&str>,
        cursor: RenderedCursor,
        gap: Option<GapCoverage>,
        rendered_endings: Vec<EndingKey>,
        rendered_compactions: Vec<DeliveredCompaction>,
    ) -> u64 {
        // The stamp comes from the process-global space (issue #1186): the
        // accumulator's own numbering restarts with every replacement, while
        // the record it writes to outlives them, so only a monotone token can
        // order a straggler stage against a newer accumulator's write.
        let id = next_cursor_stage();
        self.staged_cursors.push(StagedCursor {
            id,
            card_message_id: card_message_id.map(str::to_string),
            cursor,
            awaiting_seq: None,
            gap,
            // The Task Endings THIS body rendered (ADR-0080): a delivered
            // body's own content is what its confirmation may flip, so a split's
            // prefix never claims an entry its continuation shows.
            rendered_endings,
            rendered_compactions,
        });
        if self.staged_cursors.len() > MAX_STAGED_CURSORS {
            let excess = self.staged_cursors.len() - MAX_STAGED_CURSORS;
            self.staged_cursors.drain(..excess);
        }
        id
    }

    /// Every staged cursor whose owed payload a drain may need to confirm
    /// (spec #561, review #569), oldest first: its card, the sequence whose
    /// delivery verifies it, and its exact identity. The reconcile walks these
    /// and advances exactly what delivered — a stage the pending slot
    /// replaced is still here.
    pub(super) fn staged_cursor_due(&self) -> Vec<(String, u64, StagedCursorId)> {
        self.staged_cursors
            .iter()
            .filter_map(|staged| {
                Some((
                    staged.card_message_id.clone()?,
                    staged.awaiting_seq?,
                    staged.identity(),
                ))
            })
            .collect()
    }

    /// Take the staged Rendered Cursor a just-confirmed write carried (spec
    /// #561, review #569): mirror it into the confirmed base and hand it back
    /// for the Chain Record. Only the EXACT stage matches — a body staged
    /// since is left for its own confirmation — and the stage's card scope
    /// must accept `card_message_id` (a create's stage carries none). A stage
    /// OLDER than the one the base already reflects is dropped without
    /// applying: the durable cursor only ever moves forward. The projection's
    /// atomic takeover calls this inside its cards-map critical section, so the
    /// record can carry the successor's frontier from the first moment it
    /// names the successor card.
    ///
    /// The stage's Task Endings (ADR-0080) ride back with it: the caller flips
    /// their shown bits in the same write, so only the entries a DELIVERED body
    /// carried ever stop re-rendering.
    pub(super) fn take_staged_cursor(
        &mut self,
        card_message_id: &str,
        expected: StagedCursorId,
    ) -> Option<ConfirmedBody> {
        let idx = self.staged_cursors.iter().position(|staged| {
            staged.id == expected.id
                && staged.awaiting_seq == expected.awaiting_seq
                && staged
                    .card_message_id
                    .as_deref()
                    .is_none_or(|id| id == card_message_id)
        })?;
        let staged = self.staged_cursors.remove(idx);
        if staged.id < self.confirmed_cursor_stage {
            // A newer confirmation already won: this body's cursor and gap are
            // superseded, so hand back the base's own cursor (writing it is a
            // no-op) and no gap — while its endings still ride the caller's ONE
            // record write, because this body DID deliver (ADR-0080). The shown
            // bit never waits on a second write.
            return Some(ConfirmedBody {
                cursor: self.cursor.clone(),
                gap: None,
                rendered_endings: staged.rendered_endings,
                rendered_compactions: staged.rendered_compactions,
            });
        }
        self.confirmed_cursor_stage = staged.id;
        self.cursor = staged.cursor.clone();
        Some(ConfirmedBody {
            cursor: staged.cursor,
            gap: staged.gap,
            rendered_endings: staged.rendered_endings,
            rendered_compactions: staged.rendered_compactions,
        })
    }

    /// Seed a fresh accumulator's empty base with a Rendered Cursor a re-point
    /// carried (spec #561, review #569): the chain's frontier must survive a new
    /// Turn or a takeover, while a continuation whose base already carries a
    /// value (its stage's take advanced it) keeps its own. Never moves the base
    /// backwards — an empty base only.
    pub(super) fn seed_cursor_if_empty(&mut self, cursor: RenderedCursor) {
        if self.cursor == RenderedCursor::default() {
            self.cursor = cursor;
        }
    }

    /// The orphan gap this accumulator owes, if any (spec #561, review #569):
    /// the durable gap, rendered once by the first render read that can place
    /// it.
    pub(super) fn pending_gap(&self) -> Option<&crate::bridge::chain::PendingGap> {
        self.pending_gap.as_ref()
    }

    /// Seed the durable orphan gap this accumulator owes (spec #561, review
    /// #569): set on a successor's accumulator so the first render read that
    /// can place it lands it there.
    pub(super) fn set_pending_gap(&mut self, gap: crate::bridge::chain::PendingGap) {
        self.pending_gap = Some(gap);
    }

    /// The Compaction row THIS card's **live slice** carries at `source`'s
    /// position, whatever revision it holds (ADR-0082): a later revision of the
    /// same compaction — its `running` row ending — updates the row in place
    /// rather than being read as a replay. A row on a FINALIZED slice is not
    /// carried: this body does not render it, so a split's successor places a
    /// fresh row instead. `None` when the live slice carries no row there: the
    /// position is then decided by the Session's delivered revisions and the
    /// positional bound ([`crate::bridge::turn::render::compaction_owed`]).
    pub(super) fn live_compaction_row(&self, source: &PartSource) -> Option<&Compaction> {
        self.timeline.live_compaction_row(source)
    }

    /// The accumulator's confirmed Rendered Cursor (spec #561): the frontier a
    /// confirmed write mirrored into this card's base. **Not** what the
    /// session-scoped compaction walk bounds itself by (ADR-0082 §3): that bound
    /// is the durable delivered position
    /// ([`crate::bridge::turn::render::rendered_bound`]), because a fresh Turn's
    /// accumulator is cursorless while the Session has delivered content. A
    /// test-only read now: the walk no longer asks the accumulator.
    #[cfg(test)]
    pub(super) fn cursor(&self) -> &RenderedCursor {
        &self.cursor
    }

    /// Set the confirmed Rendered Cursor directly (spec #561): a test seam
    /// standing in for the confirmed write that mirrors a frontier into the
    /// base.
    #[cfg(test)]
    pub(super) fn set_cursor(&mut self, cursor: RenderedCursor) {
        self.cursor = cursor;
    }

    /// The newest staged Rendered Cursor, if any (spec #561, review #569): the
    /// stage a confirmation names — a test read for the confirmation seams.
    #[cfg(test)]
    pub(super) fn last_staged_cursor(&self) -> Option<&StagedCursor> {
        self.staged_cursors.last()
    }

    /// The stage generation of the NEWEST staged Wake Watermark, when one is
    /// staged: what the next write carries, and what its own drain names
    /// (spec #561, review #569).
    pub(super) fn pending_watermark_id(&self) -> Option<u64> {
        self.pending_watermarks.last().map(|staged| staged.id)
    }

    /// Take the exact staged Wake Watermark a delivered write carried (spec
    /// #561, review #569) and hand it back to persist. An older delivered mark
    /// is still drainable after a newer one is staged; a mark staged since is
    /// left for its own drain; the durable mark itself only moves forward
    /// (`ChainRecords::advance`).
    pub(super) fn take_staged_watermark(&mut self, expected: u64) -> Option<StagedWatermark> {
        let idx = self
            .pending_watermarks
            .iter()
            .position(|staged| staged.id == expected)?;
        Some(self.pending_watermarks.remove(idx))
    }

    /// Tie the EXACT staged cursor to the Pending Card Update sequence a
    /// recoverably failed write left owed (spec #561, review #569): the drain
    /// reconcile advances the cursor only once THAT payload delivers. A stage
    /// that names another card is left untouched.
    pub(super) fn await_cursor_write(&mut self, expected: StagedCursorId, card_message_id: &str, seq: u64) {
        if let Some(staged) = self
            .staged_cursors
            .iter_mut()
            .find(|staged| staged.id == expected.id)
            && staged
                .card_message_id
                .as_deref()
                .is_none_or(|id| id == card_message_id)
        {
            staged.awaiting_seq = Some(seq);
        }
    }

    /// Drop the EXACT staged cursor a failed write carried (spec #561, review
    /// #569): the write it described can never land (a permanent refusal), so
    /// nothing may advance it — and a stale discard names a stage already
    /// resolved, which is a no-op. The next build re-stages from the confirmed
    /// base.
    ///
    /// Nothing is owed back for its endings (ADR-0080): they come from the body
    /// that staged it, so the next body derives its own.
    pub(super) fn discard_staged_cursor(&mut self, expected: StagedCursorId) {
        self.staged_cursors.retain(|staged| staged.id != expected.id);
    }

    /// The completed Background Task ledger entry a shell/subagent Wake leaves
    /// on the card that hosted its task (ADR-0060): one folded panel, keyed at
    /// the Wake's own server time so it sorts where the completion happened —
    /// before the resumed work it announces, and never on another card.
    pub(super) fn push_ledger_entry_at(
        &mut self,
        at_ms: Option<i64>,
        entry: TaskCompletionEntry,
        ending: Option<EndingKey>,
    ) {
        // The server time is the entry's ORDER key; the folded row shows its
        // payload's own `finished_at`, never that key as a clock.
        let _ = self.timeline.synthetic(SyntheticEntry::Ledger {
            entry,
            ending,
            at: at_ms,
        });
    }

    /// The Task Endings of the ledger entries in the timeline range a body
    /// renders (ADR-0080): what that body's confirmed write may flip — no more,
    /// so a split's prefix never claims an entry its continuation carries, and
    /// no less.
    fn rendered_ledger_keys(&self, from: usize, to: usize) -> Vec<EndingKey> {
        self.timeline
            .range(from, to)
            .iter()
            .filter_map(|item| match item.kind() {
                TimelineKind::LedgerEntry(_, ending) => ending.as_deref().cloned(),
                _ => None,
            })
            .collect()
    }

    /// The Compaction revisions the timeline slice `from..to` renders (issue
    /// #1049), for the confirmed write to record. A row the slice does not
    /// reach is not the body's own delivery, exactly like
    /// [`Self::rendered_ledger_keys`].
    fn rendered_compactions(&self, from: usize, to: usize) -> Vec<DeliveredCompaction> {
        self.timeline
            .range(from, to)
            .iter()
            .filter_map(|item| {
                let TimelineKind::Compaction(fact) = item.kind() else {
                    return None;
                };
                let source = item.source()?;
                Some(DeliveredCompaction {
                    message_id: source.message_id().clone(),
                    part_index: source.index(),
                    status: fact.status,
                    digest: crate::feishu::card::compaction::revision_digest(fact),
                })
            })
            .collect()
    }

    /// Replace a question block's display state (the live 已选/✅ markers, the
    /// open question and its drafts) in place. Returns false when the card has
    /// no question block for the request.
    pub(super) fn update_question_state(
        &mut self,
        request_id: &str,
        paint: &crate::bridge::question::QuestionPaint,
    ) -> bool {
        match self
            .interactions
            .iter_mut()
            .find(|b| b.request_id() == request_id)
        {
            Some(InteractionBlock::Question(q)) => {
                q.answers = paint.display.clone();
                q.done = paint.done.clone();
                q.open = paint.open;
                q.drafts = paint.drafts.clone();
                true
            }
            _ => false,
        }
    }

    /// Resolve every live block `vanished` accepts into its Interaction Receipt
    /// — a kind's sweep passes only its own kind's vanished blocks (see
    /// `RequestKind::resolve_vanished_inline`), so the receipt is written at
    /// the resolution moment and the tombstone keeps a racing poll from
    /// re-surfacing the block. Returns how many blocks were resolved; the
    /// caller repaints each affected card (ADR-0038, rule 5).
    pub(super) fn resolve_vanished(
        &mut self,
        vanished: impl Fn(&InteractionBlock) -> bool,
        line: impl Fn(&InteractionBlock) -> String,
    ) -> usize {
        let ids: Vec<String> = self
            .interactions
            .iter()
            .filter(|b| b.is_live() && vanished(b))
            .map(|b| b.request_id().to_string())
            .collect();
        for id in &ids {
            self.resolve_interaction(id, &line, false);
        }
        ids.len()
    }

    /// The live permission blocks, in render order. Currently test-only: the
    /// production paths mutate through the seam, and later tickets that need
    /// the view drop the `cfg` (ADR-0038 follow-ups).
    #[cfg(test)]
    pub(super) fn live_permissions(&self) -> Vec<PendingPermission> {
        self.interactions
            .iter()
            .filter_map(|b| match b {
                InteractionBlock::Permission(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The live question blocks, in render order. Test-only like
    /// [`Self::live_permissions`].
    #[cfg(test)]
    pub(super) fn live_questions(&self) -> Vec<PendingQuestion> {
        self.interactions
            .iter()
            .filter_map(|b| match b {
                InteractionBlock::Question(q) => Some(q.clone()),
                _ => None,
            })
            .collect()
    }

    /// Which request kinds are live on the card — the header's awaiting state
    /// (ADR-0014). A permission and a question pending at once report `Both`,
    /// so the title names exactly what the Host must resolve.
    pub(super) fn awaiting_action(&self) -> AwaitingAction {
        let mut permission = false;
        let mut question = false;
        for block in &self.interactions {
            match block {
                InteractionBlock::Permission(_) => permission = true,
                InteractionBlock::Question(_) => question = true,
                InteractionBlock::Receipt(_) => {}
            }
        }
        match (permission, question) {
            (true, true) => AwaitingAction::Both,
            (true, false) => AwaitingAction::Permission,
            (false, true) => AwaitingAction::Question,
            (false, false) => AwaitingAction::None,
        }
    }

    /// Whether this card renders a free-text answer field nobody has submitted
    /// yet — the custom-answer box or a numeric form (issue #917). Such a card
    /// must not be repainted for background progress: Feishu rebuilds the body
    /// on every update and the unsubmitted text lives only in the client, so a
    /// ledger read (ADR-0060) or a clock tick would eat the answer as the
    /// Host types it. A permission block has no input, and a receipt is
    /// already settled, so neither counts.
    ///
    /// A live block whose carrying write Feishu **rate limited** is not on the
    /// card at all (issue #1103), so its box holds nothing and the freeze must
    /// not guard it: the block's arrival write is its only writer, and standing
    /// the later passes down would leave a card that says it waits for an
    /// answer no one can give. [`Self::block_arrival_owed`] keeps that carve-out
    /// bounded to the window armed by [`Self::owe_block_arrival`].
    pub(super) fn awaits_typed_answer(&self) -> bool {
        !self.block_arrival_owed() && self.has_open_typed_answer()
    }

    /// Whether any resident question block still renders a typed answer field —
    /// the raw premise of [`Self::awaits_typed_answer`], WITHOUT the owed
    /// arrival window's carve-out. The finalized-prefix claim reads this
    /// (issue #1208): its keyless retry is freeze-blind, and a card may still be
    /// displaying an older form while a newer block's arrival is owed, so the
    /// conservative answer is "a box may be on screen". A resolved question and
    /// a permission block have no input, so neither counts.
    pub(super) fn has_open_typed_answer(&self) -> bool {
        // A card whose step is over renders its question blocks as prose
        // (ADR-0120 §4, #1241), so no input exists for anyone to type into —
        // and the ending's own repaint must never be frozen by a box the card
        // no longer shows.
        if self.card_state.retires_live_controls() {
            return false;
        }
        self.interactions.iter().any(|block| match block {
            InteractionBlock::Question(q) => q.awaits_typed_answer(),
            InteractionBlock::Permission(_) | InteractionBlock::Receipt(_) => false,
        })
    }

    /// A live block was just inserted and must reach the card: its arrival
    /// write may be refused by Feishu's frequency limit, and nothing else
    /// writes a block once it exists (issue #1103). Arms the bounded retry the
    /// later render passes spend; a delivered write settles it.
    pub(super) fn owe_block_arrival(&mut self, request_id: &str) {
        self.block_arrival_deadline_ms.store(
            now_ms().saturating_add(BLOCK_ARRIVAL_WINDOW.as_millis() as u64),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.block_arrival_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.block_arrival_expiry_reported
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.block_arrival_request = Some(request_id.to_string());
    }

    /// The arrival budget's synchronous handle, for the flush's `Ok` arm: a
    /// delivered body that carries the block settles it before any await, so a
    /// cancellation cannot leave the freeze lifted over a box the card shows.
    pub(super) fn block_arrival_handle(
        &self,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) {
        (
            self.block_arrival_open.clone(),
            self.block_arrival_deadline_ms.clone(),
        )
    }

    /// Whether a block's arrival is still owed a retry. A second block inserted
    /// during the window joins it instead of re-arming it, so a stream of
    /// questions cannot keep the freeze lifted indefinitely. Expiry is reported
    /// here, once: the freeze it engages stands the render pass down, so no write
    /// runs afterwards to report it.
    pub(super) fn block_arrival_owed(&self) -> bool {
        use std::sync::atomic::Ordering;
        if !self.block_arrival_open.load(Ordering::Relaxed) {
            return false;
        }
        if now_ms() < self.block_arrival_deadline_ms.load(Ordering::Relaxed) {
            return true;
        }
        if !self.block_arrival_expiry_reported.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "{}",
                block_arrival_expired_line(self.block_arrival_request.as_deref().unwrap_or("-"))
            );
        }
        false
    }

    /// Progress inputs for the header (ADR-0014): which request kinds await the
    /// Host, phase timer, and reasoning length. Elapsed is whole seconds so
    /// the header signature changes at most once per second — the flush
    /// throttle.
    pub(super) fn header_progress(&self) -> crate::feishu::card::HeaderProgress {
        crate::feishu::card::HeaderProgress {
            awaiting: self.awaiting_action(),
            elapsed: self.phase_started_at.map(|t| t.elapsed().as_secs()),
            reasoning_chars: self.reasoning.chars().count(),
        }
    }

    /// The tool the Turn is currently running: a live `tools` panel, else the
    /// live todo panel. This is TURN state, not slice state — the header uses
    /// it even on a card whose slice does not contain the panel, so a split
    /// continuation keeps saying "⏳ tool" instead of falling back to
    /// "responding". A tool that finished is not `running`, so it drops out.
    /// Selection is deterministic: `IndexMap` preserves insertion order, so
    /// the first running tool (the one the Turn started first) wins.
    fn running_tool(&self) -> Option<RunningToolView> {
        self.tools
            .values()
            .find(|t| t.is_running())
            .map(|tool| RunningToolView::new(tool.status_icon(), tool_display_name(tool)))
            .or_else(|| {
                self.todo_panel
                    .as_ref()
                    .filter(|todo| todo.is_running())
                    .map(|_| RunningToolView::new("⏳", vocab::TOOL_PLAN))
            })
    }

    /// The header (title, template) this accumulator's card should show: the
    /// state label, the awaiting-action override, the phase timer and the
    /// running-tool hint. Exposed so a click's ack can restamp a card's header
    /// in the same response — resolving the last live block must lift the
    /// "等待你的授权/回答" title immediately, not a poll later.
    pub(super) fn header_title_and_template(&self) -> (String, &'static str) {
        let running = self.running_tool();
        crate::feishu::card::shell::header_title_and_template(
            &self.card_state,
            running.as_ref(),
            &self.header_progress(),
        )
    }

    /// The card header's signature (title + template), compared across polls
    /// to decide whether the header changed enough to re-flush (ADR-0014).
    pub(super) fn header_sig(&self) -> String {
        let (title, template) = self.header_title_and_template();
        format!("{}|{}", title, template)
    }

    /// The memoized window, but only when it was fetched for the model that
    /// produced [`Self::context_tokens`]. A stale denominator paired with a
    /// newer model's usage would silently lie; ADR-0044 says an unknown window
    /// renders the used tokens alone.
    fn current_context_window(&self) -> Option<i64> {
        let (Some(provider), Some(model)) = (&self.provider_id, &self.model_id) else {
            return None;
        };
        match &self.context_window_key {
            Some((p, m)) if p == provider && m == model => self.context_window.filter(|w| *w > 0),
            _ => None,
        }
    }

    /// The context segment's render inputs `(used tokens, effective window)` —
    /// the signature the flush compares. [`Self::context_segment`] renders from
    /// exactly this, so the two cannot drift.
    pub(super) fn context_sig(&self) -> (i64, Option<i64>) {
        (self.context_tokens, self.current_context_window())
    }

    /// The Turn Footer's context-usage segment (ADR-0044), derived from the
    /// latest usage and the memoized window: `📊 上下文 84k/200k (42%)`, or the
    /// used tokens alone when the server reports no window. `None` until the
    /// first usage lands — a step that has not finished has no token data.
    pub(super) fn context_segment(&self) -> Option<String> {
        // A client with no usage axis renders no footer figure at all (ADR-0106):
        // absent means omitted, never a guessed or zero value.
        if self.capabilities().usage == crate::backend::UsageMode::None {
            return None;
        }
        let (used, window) = self.context_sig();
        if used <= 0 {
            return None;
        }
        let used = format_tokens(used);
        match window {
            Some(window) => {
                let ratio = (self.context_tokens as f64 / window as f64).clamp(0.0, 1.0);
                Some(format!(
                    "📊 上下文 {}/{} ({:.0}%)",
                    used,
                    format_tokens(window),
                    ratio * 100.0
                ))
            }
            None => Some(format!("📊 上下文 {}", used)),
        }
    }

    /// Key for a push with no server part time (tests, synthetic content), and
    /// for an Interaction Receipt's resolution moment: strictly increasing,
    /// never before the wall clock, and never behind a key already inserted —
    /// so it keeps call order and stays after everything already on the card
    /// even under clock skew between cola and the server.
    #[cfg(test)]
    pub(super) fn next_order(&mut self) -> i64 {
        self.timeline.next_order()
    }

    /// Append a text chunk, keeping it in the chronological timeline (merging
    /// consecutive text chunks so the card doesn't produce one element each).
    /// Text is chunked so no single timeline item exceeds `MAX_CARD_TEXT_CHARS`
    /// — the card splitter can then break a long answer across cards at item
    /// boundaries instead of truncating it. Production renders place through
    /// [`Self::push_text_scoped`]; this is the test-only [`Self::push_text_at`]
    /// convenience with its one parameter — the server time — defaulted.
    #[cfg(test)]
    pub(super) fn push_text(&mut self, chunk: &str) {
        self.push_text_at(None, chunk);
    }

    /// [`Self::push_text_at_key`] with the order key set to the part's server
    /// start (`at_ms`, the server's `time.start`) and no typed part or lead.
    /// `at_ms` lands in `shown_at` too (this form defaults two fields); `None`
    /// keys the item by a monotonic fallback (call order) and shows no clock.
    /// Test-only.
    #[cfg(test)]
    pub(super) fn push_text_at(&mut self, at_ms: Option<i64>, chunk: &str) {
        self.push_text_at_key(at_ms, at_ms, None, chunk, None);
    }

    /// The test-only scripted push body with every placement input spelled out
    /// (spec #1040): the render fixtures and the ordering tests use it, and it
    /// is the one text convenience path into the message scope (tests also
    /// call the scoped pushes directly). The source-less scripted
    /// message ([`Self::scripted_transcript`]) sits outside the read, so a test
    /// push keeps its own ordering and the guards' floors stay the only ones
    /// applied. `key_at` positions the entry; `shown_at` is what it displays
    /// and what the cursor records (issue #1022 keeps the two apart); `lead` is
    /// the markdown lead a test may carry, rendered but never counted.
    /// Production renders place through [`Self::push_text_scoped`].
    #[cfg(test)]
    pub(super) fn push_text_at_key(
        &mut self,
        key_at: Option<i64>,
        shown_at: Option<i64>,
        source: Option<PartSource>,
        chunk: &str,
        lead: Option<String>,
    ) {
        let facts = PartFacts {
            form: PartForm::Text,
            key_at,
            shown_at,
            source,
        };
        let read_order = HashMap::new();
        let message = self.scripted_transcript();
        let mut walk = Timeline::walk(&read_order);
        let mut scope = walk.message(
            &self.timeline,
            message.time.map(|time| time.created),
            &message.id,
            &[],
        );
        self.push_text_scoped(&mut scope, facts, chunk.to_string(), lead)
            .expect("the scripted message scope accepts its own placement");
    }

    /// Append a reasoning chunk, keeping it in the chronological timeline
    /// (chunks of the same part merge into one panel; a part keyed apart is
    /// its own panel). Production renders place through
    /// [`Self::push_reasoning_scoped`]; this is the test-only
    /// [`Self::push_reasoning_at`] convenience with its one parameter — the
    /// server time — defaulted.
    #[cfg(test)]
    pub(super) fn push_reasoning(&mut self, chunk: &str) {
        self.push_reasoning_at(None, chunk);
    }

    /// [`Self::push_reasoning_at_key`] with the order key set to the part's
    /// server start (`at_ms`, the server's `time.start`) and no typed part or
    /// lead; `None` keys it by fallback and shows no clock. Test-only like
    /// [`Self::push_reasoning`]: production renders go through
    /// [`Self::push_reasoning_scoped`].
    #[cfg(test)]
    pub(super) fn push_reasoning_at(&mut self, at_ms: Option<i64>, chunk: &str) {
        self.push_reasoning_at_key(at_ms, at_ms, None, chunk, None);
    }

    /// The test-only scripted reasoning push body with every placement input
    /// spelled out: a part whose timeline ORDER key is not the server time it
    /// may show (V2's reasoning time is optional, so an untimed part sorts by
    /// the transcript's own order while the entry and its cursor frontier keep
    /// the absent server clock — issue #1022), a typed transcript part, or a
    /// markdown lead. Production renders place through
    /// [`Self::push_reasoning_scoped`].
    #[cfg(test)]
    pub(super) fn push_reasoning_at_key(
        &mut self,
        key_at: Option<i64>,
        shown_at: Option<i64>,
        source: Option<PartSource>,
        chunk: &str,
        lead: Option<String>,
    ) {
        let facts = PartFacts {
            form: PartForm::Reasoning,
            key_at,
            shown_at,
            source,
        };
        let read_order = HashMap::new();
        let message = self.scripted_transcript();
        let mut walk = Timeline::walk(&read_order);
        let mut scope = walk.message(
            &self.timeline,
            message.time.map(|time| time.created),
            &message.id,
            &[],
        );
        self.push_reasoning_scoped(&mut scope, facts, chunk.to_string(), lead)
            .expect("the scripted message scope accepts its own placement");
    }

    /// The scripted message the integration suite's source-less test pushes
    /// run in (spec #1040's test seam, #1043): a message created at the
    /// scripted time, outside the read — so it names no read position and no
    /// pinned tail, and a test push keeps its own ordering.
    #[cfg(test)]
    fn scripted_transcript(&self) -> TranscriptMessage {
        TranscriptMessage {
            id: MessageId::new("cola:scripted"),
            role: crate::backend::MessageRole::Assistant,
            time: self.scripted_message.map(|created| crate::backend::MessageTime {
                created,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: Vec::new(),
        }
    }

    /// Insert/update a tool panel; the timeline gets a marker only on the FIRST
    /// appearance (state updates re-render in place). Production renders place
    /// through [`Self::push_tool_scoped`]; this is the test-only
    /// [`Self::push_tool_at`] convenience with its one parameter — the server
    /// start time — defaulted.
    #[cfg(test)]
    pub(super) fn push_tool(&mut self, call_id: &str, panel: ToolPanel) {
        self.push_tool_at(None, call_id, panel);
    }

    /// [`Self::push_tool_at_key`] with the order key set to the call's server
    /// start (`at_ms`, the typed
    /// [`ToolCall::started_at`](crate::backend::ToolCall)) and no typed part.
    /// A tool first seen before the server stamped it (a pending call, no
    /// time) gains its start time on the later update: a live panel adopts it
    /// as its timeline key — nothing is placed yet — while a panel already in
    /// the timeline keeps its key and only gains the clock. A call with no
    /// server time keeps showing no clock.
    #[cfg(test)]
    pub(super) fn push_tool_at(&mut self, at_ms: Option<i64>, call_id: &str, panel: ToolPanel) {
        self.push_tool_at_key(at_ms, at_ms, call_id, panel, None);
    }

    /// The test-only scripted tool push body with every placement input spelled
    /// out: a call whose timeline ORDER key is not the server time it may show
    /// (an untimed part borrows the previous part's key while the panel keeps
    /// showing no clock — issue #1022), or whose entry carries the typed
    /// transcript part it rendered from (spec #561, review #569). Production
    /// renders place through [`Self::push_tool_scoped`].
    #[cfg(test)]
    pub(super) fn push_tool_at_key(
        &mut self,
        key_at: Option<i64>,
        shown_at: Option<i64>,
        call_id: &str,
        panel: ToolPanel,
        source: Option<PartSource>,
    ) {
        let facts = PartFacts {
            form: PartForm::Tool,
            key_at,
            shown_at,
            source,
        };
        let read_order = HashMap::new();
        let message = self.scripted_transcript();
        let mut walk = Timeline::walk(&read_order);
        let mut scope = walk.message(
            &self.timeline,
            message.time.map(|time| time.created),
            &message.id,
            &[],
        );
        self.push_tool_scoped(&mut scope, facts, call_id, panel)
            .expect("the scripted message scope accepts its own tool placement");
        scope.finish(&mut self.timeline, &[]);
    }

    /// Every live tail's fact, as the walk and the settle read them (spec
    /// #1040): a pin earlier in the pass still floors later messages, and a
    /// settle re-applies the earlier messages' and the panel's own preceding
    /// tails. The fact's key is derived against the CURRENT receipt-cut
    /// staircase, so a receipt recorded after the pin floors later messages
    /// too. Every pin on the guard names its message, so every live tail
    /// contributes a fact.
    pub(super) fn pinned_tail_facts(&self) -> Vec<TailFact> {
        self.live_tools
            .values()
            .filter_map(|tail| tail.fact(&self.timeline))
            .collect()
    }

    /// Place and push one transcript part through the caller's message scope
    /// (spec #1040): the only production path for transcript content. The
    /// caller owns the walk and the per-message scope, so a render pass keeps
    /// one of each and the floors ride the scope.
    fn place_push(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        facts: PartFacts,
        kind: TranscriptKind,
    ) -> Result<(), PlacementError> {
        let placement = scope.place(&mut self.timeline, facts);
        scope.push(&mut self.timeline, placement, kind)
    }

    /// Drop a rewritten part's entry run and push its fresh content through
    /// the caller's message scope (spec #561's replace rule; #1044 owns the
    /// public replace path). The floors apply exactly as on the ordinary push.
    fn replace_place_push(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        replaced: &PartSource,
        facts: PartFacts,
        kind: TranscriptKind,
    ) -> Result<(), PlacementError> {
        let placement = scope.place(&mut self.timeline, facts);
        scope.replace(&mut self.timeline, placement, replaced, kind)
    }

    /// Place and push one text part through the caller's message scope (spec
    /// #1040): the production render's text path. The test-only scripted
    /// convenience [`Self::push_text_at_key`] and its siblings delegate here.
    pub(super) fn push_text_scoped(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        facts: PartFacts,
        chunk: String,
        lead: Option<String>,
    ) -> Result<(), PlacementError> {
        let result = self.place_push(
            scope,
            facts,
            TranscriptKind::Text {
                chunk: chunk.clone(),
                lead,
            },
        );
        if result.is_ok() {
            self.text.push_str(&chunk);
        }
        result
    }

    /// Place and push one reasoning part through the caller's message scope
    /// (spec #1040): the production render's reasoning path. The test-only
    /// scripted convenience [`Self::push_reasoning_at_key`] and its siblings
    /// delegate here.
    pub(super) fn push_reasoning_scoped(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        facts: PartFacts,
        chunk: String,
        lead: Option<String>,
    ) -> Result<(), PlacementError> {
        let result = self.place_push(
            scope,
            facts,
            TranscriptKind::Reasoning {
                chunk: chunk.clone(),
                lead,
            },
        );
        if result.is_ok() {
            self.reasoning.push_str(&chunk);
        }
        result
    }

    /// Replace a rewritten text part's run through the caller's message scope
    /// (spec #1040): the production render's rewrite path. The test-only
    /// [`Self::replace_text_run`] delegates here.
    pub(super) fn replace_text_scoped(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        replaced: &PartSource,
        facts: PartFacts,
        chunk: String,
    ) -> Result<(), PlacementError> {
        let result = self.replace_place_push(
            scope,
            replaced,
            facts,
            TranscriptKind::Text {
                chunk: chunk.clone(),
                lead: None,
            },
        );
        if result.is_ok() {
            self.text.push_str(&chunk);
        }
        result
    }

    /// Replace a rewritten reasoning part's run through the caller's message
    /// scope (spec #1040): the production render's rewrite path. The test-only
    /// [`Self::replace_reasoning_run`] delegates here.
    pub(super) fn replace_reasoning_scoped(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        replaced: &PartSource,
        facts: PartFacts,
        chunk: String,
    ) -> Result<(), PlacementError> {
        let result = self.replace_place_push(
            scope,
            replaced,
            facts,
            TranscriptKind::Reasoning {
                chunk: chunk.clone(),
                lead: None,
            },
        );
        if result.is_ok() {
            self.reasoning.push_str(&chunk);
        }
        result
    }

    /// Place and push one tool call through the caller's message scope (spec
    /// #1040): the production render's tool path. A running call pins a
    /// [`TailPlacement`] that never enters `push`; a settled first sighting
    /// pushes its entry; a settled live tail settles. `facts` carries the order
    /// key, the display clock and the merge identity — no two bare clocks cross
    /// this seam. The test-only [`Self::push_tool_at_key`] delegates here.
    pub(super) fn push_tool_scoped(
        &mut self,
        scope: &mut MessageScope<'_, '_>,
        mut facts: PartFacts,
        call_id: &str,
        panel: ToolPanel,
    ) -> Result<(), PlacementError> {
        let live = panel.is_live();
        let is_new = !self.tools.contains_key(call_id);
        if is_new {
            if live {
                let tail = scope.pin(&mut self.timeline, facts, call_id.to_string());
                self.live_tools.insert(call_id.to_string(), tail);
            } else {
                // Defer the entry to the end of the message, but capture an
                // untimed key NOW: the encounter order must be kept across two
                // untimed tools or a following untimed text part.
                if facts.key_at.is_none() {
                    facts.key_at = Some(self.timeline.next_order());
                }
                scope.defer_tool(DeferredTool::Insert {
                    facts,
                    call_id: call_id.to_string(),
                });
            }
            self.tools.insert(call_id.to_string(), panel);
        } else if let Some(tail) = self.live_tools.get_mut(call_id) {
            // A later sighting may carry the server start time the first one
            // lacked: re-key it, never below the floor the pin carried.
            self.timeline.rekey(tail, facts.shown_at);
            tail.adopt_source(facts.source.clone());
            if !live {
                let tail = self.live_tools.shift_remove(call_id).expect("checked");
                let pinned = self.pinned_tail_facts();
                scope.defer_tool(DeferredTool::Settle(Box::new(DeferredSettle {
                    tail,
                    panel: panel.clone(),
                    pinned_tails: pinned,
                })));
            }
            self.tools.insert(call_id.to_string(), panel);
        } else {
            self.timeline.adopt_tool_shown_at(call_id, facts.shown_at);
            self.tools.insert(call_id.to_string(), panel);
        }
        self.refresh_phase();
        Ok(())
    }

    /// Record the latest whole TODO list and its write clock. This is the one
    /// neutral seam shared by OpenCode's `todowrite` and Codex's
    /// `turn/plan/updated`. An empty list removes the panel. Returns whether
    /// the card changed.
    pub(super) fn set_todo_list(
        &mut self,
        todo: &crate::backend::TodoList,
        shown_at: Option<i64>,
        live: bool,
    ) -> bool {
        if todo.is_empty() {
            let changed = self.todo_panel.take().is_some();
            self.todo_shown_at = shown_at;
            return changed;
        }
        let panel = TodoPanel::new(todo.clone(), live);
        let current = self
            .todo_panel
            .as_ref()
            .is_some_and(|current| current == &panel && self.todo_shown_at == shown_at);
        if current {
            return false;
        }
        self.todo_panel = Some(panel);
        self.todo_shown_at = shown_at;
        true
    }

    /// Fold a real `todowrite` call into the tail. Both the live render and the
    /// seed-replay path call this one entry so their parse/fallback behavior
    /// cannot drift.
    pub(super) fn record_todo_call(&mut self, call: &ToolCall) {
        match TodoPanel::from_tool(call.clone()) {
            TodoPanel::List { todo, live } => {
                self.set_todo_list(&todo, call.started_at, live);
            }
            TodoPanel::Tool(panel) => {
                self.set_todo_panel(*panel, call.started_at);
            }
        }
    }

    /// Record a raw `todowrite` panel for a malformed payload that cannot be
    /// represented by the neutral list.
    pub(super) fn set_todo_panel(&mut self, panel: ToolPanel, shown_at: Option<i64>) {
        self.todo_panel = Some(TodoPanel::Tool(Box::new(panel)));
        self.todo_shown_at = shown_at;
    }

    /// The `todowrite` tail panel, if any — a test read of the card-tail list.
    #[cfg(test)]
    pub(super) fn todo_panel(&self) -> Option<&TodoPanel> {
        self.todo_panel.as_ref()
    }

    /// The unresolved File Content deliveries across every tool panel
    /// (ADR-0076): one [`PendingFileDelivery`] per File Content whose delivery
    /// the render path has not resolved yet — its owning call, position,
    /// content, content hash, and the content's embed verdict. The render loop
    /// pre-resolves these before the card JSON is built, so the panel can name
    /// the file and embed the image. A content whose inline bytes cannot be
    /// decoded is skipped, exactly as the render path's own hash step did.
    ///
    /// The embed verdict is the content's INTRINSIC embeddability
    /// ([`crate::feishu::image::embeddable_image`]) — its mime, size and
    /// dimensions alone. It is a function of the content, identical for every
    /// occurrence of a hash and every panel the content appears in, and stable
    /// as later polls reveal more panels: it needs no ranking and can never
    /// flip, so content-hash dedup can neither embed in one occurrence while
    /// sending a File Message for another (the B1 split) nor mark an occurrence
    /// `已内嵌` whose `img` the card omits, and a supported image is embedded in
    /// every panel that shows it.
    pub(super) fn pending_file_deliveries(&self) -> Vec<PendingFileDelivery> {
        let mut pending = Vec::new();
        for (call_id, panel) in &self.tools {
            for (index, file) in panel.files().iter().enumerate() {
                if file.delivery != FileDelivery::Unresolved {
                    continue;
                }
                let Some(bytes) = file.content.bytes() else {
                    continue;
                };
                let hash = file_content_hash(&file.content, &bytes);
                pending.push(PendingFileDelivery {
                    call_id: call_id.clone(),
                    index,
                    content: file.content.clone(),
                    hash,
                    embeddable: crate::feishu::image::embeddable_image(&file.content),
                });
            }
        }
        pending
    }

    /// Attach a resolved delivery to one tool panel's File Content (ADR-0076,
    /// #649), keyed by the content `expected_hash` the resolver resolved. A
    /// no-op when the accumulator no longer holds the call, or when the panel's
    /// file at `index` is no longer that content — a panel the transcript
    /// replaced while the resolution was in flight must not be marked with
    /// another file's delivery.
    pub(super) fn set_file_delivery(
        &mut self,
        call_id: &str,
        index: usize,
        expected_hash: u64,
        delivery: &FileDelivery,
    ) {
        if let Some(panel) = self.tools.get_mut(call_id) {
            if panel_file_hash(panel, index) != Some(expected_hash) {
                return;
            }
            panel.set_file_delivery(index, delivery.clone());
        }
    }

    /// Whether the accumulator still holds `expected_hash` as the File Content
    /// at `(call_id, index)` (ADR-0076, #649) — the content-hash check
    /// [`Self::set_file_delivery`] applies, exposed so the render path can
    /// re-validate a pending file against the LIVE panel BEFORE it sends a File
    /// Message: a panel the transcript replaced while the upload was in flight
    /// must not deliver the stale file.
    pub(super) fn file_delivery_current(&self, call_id: &str, index: usize, expected_hash: u64) -> bool {
        self.tools
            .get(call_id)
            .is_some_and(|panel| panel_file_hash(panel, index) == Some(expected_hash))
    }

    /// Seed a render from the chain's Rendered Cursor (spec #561, tickets
    /// #563/#564/#565): the resolved seed makes everything at or before its
    /// frontier count as delivered, its live set enters the identity
    /// reconciliation — which renders a settled call once into the timeline and
    /// keeps a still-running one display-only — and its scope (when the seed's
    /// Turn is not this accumulator's: the message-first race) marks the window
    /// the render walks past its own. The base cursor is the confirmed fact
    /// every later candidate derives from.
    pub(super) fn seed_projection(&mut self, cursor: &RenderedCursor, seed: CursorSeed) {
        self.cursor = cursor.clone();
        self.seed = Some(seed.clone());
        self.seeded_calls = seed.live_calls.into_iter().collect();
    }

    /// Mark one transcript part as delivered without rendering it (spec #561's
    /// projection seed): the seed's own walk and the Wake step's content-diff
    /// probe then see it exactly as delivered — nothing at or before the
    /// frontier renders again, and no Wake continuation replays it. The
    /// text/reasoning mark is scoped to the part's OWN message (review #569):
    /// the same text in the NEW Turn's window is the new turn's content and
    /// must still render. Tool panels are keyed by their call, which is unique
    /// per call, so their current-panel dedup cannot cross turns.
    pub(super) fn mark_delivered_part(&mut self, message_id: &crate::backend::MessageId, part: &Part) {
        match part {
            Part::Text(text) => {
                self.seeded_delivered
                    .insert((message_id.clone(), RenderedPart::Text(text.text.clone())));
            }
            Part::Reasoning(reasoning) => {
                self.seeded_delivered.insert((
                    message_id.clone(),
                    RenderedPart::Reasoning(reasoning.text.clone()),
                ));
            }
            Part::Tool(call) => {
                if crate::feishu::card::tool_render::is_report_call(call) {
                    // A report updates its run; it renders no timeline row and
                    // so has nothing to mark delivered.
                } else if crate::feishu::card::tool_render::is_receipt_call(call) {
                    self.mark_receipt_delivered(crate::feishu::card::tool_render::receipt_key(call));
                } else if is_plan_call(call) {
                    // A client with no plan surface records no delivered list
                    // (ADR-0106): the part stays in the transcript, but no
                    // successor can reintroduce a plan panel.
                    if !self.capabilities().plan.is_absent() {
                        self.record_todo_call(call);
                    }
                } else {
                    self.tools
                        .insert(call.identity.call_id.clone(), ToolPanel::new(call.clone()));
                }
            }
            Part::StepStart(_)
            | Part::StepFinish(_)
            | Part::Patch(_)
            | Part::File(_)
            | Part::Compaction(_)
            | Part::Other(_) => {}
        }
    }

    /// Whether the seed already delivered `part` in `message_id` (spec #561,
    /// review #569): what the Wake step's content diff reads, message-scoped so
    /// an identical part the seed never saw still counts as renderable.
    pub(super) fn part_seeded_delivered(&self, message_id: &crate::backend::MessageId, part: &Part) -> bool {
        match part {
            Part::Text(text) => self
                .seeded_delivered
                .contains(&(message_id.clone(), RenderedPart::Text(text.text.clone()))),
            Part::Reasoning(reasoning) => self.seeded_delivered.contains(&(
                message_id.clone(),
                RenderedPart::Reasoning(reasoning.text.clone()),
            )),
            // Tool panels dedupe by their rendered revision, never by content.
            _ => false,
        }
    }

    /// The live run panels' (call id, child Session id) pairs (ADR-0054): the
    /// render path reads each child's liveness for them. The launch relation —
    /// the call's `Delegation { effect: Launch }` and the child it names —
    /// replaces the old tool-name check; a panel with no launched child
    /// contributes nothing.
    pub(super) fn live_task_children(&self) -> Vec<(String, String)> {
        self.tools
            .iter()
            .filter(|(_, panel)| panel.is_live())
            .filter_map(|(call_id, panel)| {
                panel
                    .child_session_id()
                    .map(|child| (call_id.clone(), child.to_string()))
            })
            .collect()
    }

    /// Attach or clear one panel's gathered child liveness (ADR-0054). Returns
    /// true when the panel changed, so the caller can flush.
    pub(super) fn set_tool_liveness(&mut self, call_id: &str, liveness: Option<TaskLiveness>) -> bool {
        let Some(panel) = self.tools.get_mut(call_id) else {
            return false;
        };
        if panel.liveness() == liveness.as_ref() {
            return false;
        }
        panel.set_liveness(liveness);
        true
    }

    /// Whether the ledger still carries a row whose status is unconfirmed
    /// (⚠️ 状态待确认) — the render's cleanup-button predicate and the click's
    /// own claim guard read the same fact, so a card cannot offer a clearance
    /// its pipeline would refuse.
    pub(super) fn ledger_has_unconfirmed(&self) -> bool {
        self.ledger.iter().any(|row| row.unconfirmed)
    }

    /// Replace the live Background Task ledger from a transcript read
    /// (ADR-0060) — the ONE site a read's rows and clock enter the accumulator,
    /// shared by the live render and Session Sync's Wake handover / yielded
    /// refresh, so those paths cannot drift. `activities` is this read's
    /// gathered child liveness, keyed by call id (spec #501): the ledger's
    /// `subagent` rows carry it, and a call the gather could not establish
    /// keeps its previous fragment ([`Self::ledger_rows`]). `cadence` is the
    /// path's own comparison granularity ([`LedgerCadence`]). Returns what the
    /// read moved, split so the caller can tell a flush from progress
    /// ([`LedgerChange`]).
    pub(super) fn set_ledger_from_read(
        &mut self,
        transcript: &SessionTranscript,
        activities: &HashMap<String, TaskLiveness>,
        finished: &std::collections::HashSet<String>,
        now_ms: i64,
        cadence: LedgerCadence,
    ) -> LedgerChange {
        self.note_empty_ledger_claim(transcript);
        let rows = self.ledger_rows(transcript, activities, finished);
        self.set_ledger_change(rows, now_ms, cadence)
    }

    /// One diagnostic for a capability claim the read cannot substantiate
    /// (ADR-0106's Consequences): the client declares `background_runs`, but
    /// this read carries no Background Task and no run, so the ledger renders
    /// no rows. That is a clean, diagnosable failure — logged once per card,
    /// never per render and never turned into an invented row.
    fn note_empty_ledger_claim(&mut self, transcript: &SessionTranscript) {
        if self.ledger_claim_logged || !self.capabilities().background_runs {
            return;
        }
        if !transcript.background_tasks.is_empty() || !transcript.runs.is_empty() {
            return;
        }
        self.ledger_claim_logged = true;
        tracing::debug!(
            background_tasks = transcript.background_tasks.len(),
            runs = transcript.runs.len(),
            "ledger: client claims background runs but this read names no launch; rendering no rows"
        );
    }

    /// Replace the live Background Task ledger from an already-derived read
    /// (ADR-0060), stamped with the read's clock. The read is the authority: a
    /// task it no longer lists has retired and leaves the section, a new one
    /// joins in transcript order. Returns whether the card owes a flush: a
    /// RENDERED change — membership, a row's visible facts, or a rendered
    /// number (a shell row's elapsed, or a fragment's age, spec #501) moving at
    /// `cadence`. The comparison reads what the row renders, never the
    /// gathered liveness's hidden timestamps: a child part landing inside the
    /// second the card already shows owes nothing. The clock stores the
    /// rendered seconds — what the card last rendered at the path's cadence —
    /// so the live path compares whole minutes of it (the seconds inside a
    /// rendered minute never owe one and the card gains no per-render clock
    /// churn) while the yielded path compares whole seconds (its 8 s reads keep
    /// the visible numbers true). The read's rows and clock
    /// are stored whatever the decision, so the next age is measured from the
    /// freshest gathered timestamps rather than from a stale accepted read.
    /// Test-only convenience over [`Self::set_ledger_change`]: the flush
    /// decision alone, for the many cases that only pin what owes a PATCH. The
    /// live render reads the split (`rows` vs `clock`) so its idle bound can
    /// ignore clock churn (#457).
    #[cfg(test)]
    fn set_ledger(&mut self, rows: Vec<TaskLedgerRow>, now_ms: i64, cadence: LedgerCadence) -> bool {
        self.set_ledger_change(rows, now_ms, cadence).owes()
    }

    /// [`Self::set_ledger`]'s body, returning the two halves of the decision
    /// (#457): `rows` is a visible-fact change, `clock` a rendered number
    /// crossing `cadence`. See [`LedgerChange`] for why they are split.
    fn set_ledger_change(
        &mut self,
        rows: Vec<TaskLedgerRow>,
        now_ms: i64,
        cadence: LedgerCadence,
    ) -> LedgerChange {
        let clock = crate::feishu::card::ledger::task_ledger_clock(&rows, now_ms);
        let moved = |rendered: Option<u64>, new: Option<u64>| match cadence {
            LedgerCadence::Minute => rendered.map(|secs| secs / 60) != new.map(|secs| secs / 60),
            LedgerCadence::Second => rendered != new,
        };
        // A length mismatch is already a membership change (`rows_alike`
        // false); when the lengths match, the zips cover every row.
        let rows_alike = self.ledger.len() == rows.len()
            && self
                .ledger
                .iter()
                .zip(&rows)
                .all(|(rendered, new)| rendered.renders_like(new));
        let clock_alike = self.ledger_clock.iter().zip(&clock).all(|(rendered, new)| {
            !moved(rendered.elapsed, new.elapsed)
                && !moved(rendered.activity, new.activity)
                // The output window's cutoff (spec #592): a re-read inside the
                // minute the label shows owes nothing, a crossing minute owes
                // its flush — as a clock change, never the row half, so a
                // silent shell's window cannot renew the idle bound (#457).
                && !moved(rendered.output, new.output)
        });
        self.ledger = rows;
        self.ledger_clock = clock;
        LedgerChange {
            rows: !rows_alike,
            clock: !clock_alike,
        }
    }

    /// Drop the stored live ledger when the client's capability disappears on a
    /// reattach (ADR-0106): the next render must omit the section, not keep a
    /// list the attachment can no longer support. Clears the cached fragments
    /// and windows with the rows, and reports the removal as a content change
    /// so the card owes the flush that takes the section off.
    pub(super) fn clear_ledger(&mut self) -> LedgerChange {
        let had_rows = !self.ledger.is_empty();
        let had_clock = !self.ledger_clock.is_empty();
        self.ledger.clear();
        self.ledger_clock.clear();
        self.ledger_activity.clear();
        self.ledger_outputs.clear();
        LedgerChange {
            rows: had_rows || had_clock,
            clock: false,
        }
    }

    /// Whether a live task's row renders the `⚠️ 状态待确认` marker: the read's
    /// unconfirmed marker, unless the runtime cannot see the child's own
    /// background work. A child that owns a running job is provably working,
    /// even when its session reads idle because it waits on that job (issue
    /// #599); a pending notice with **no** running job is not proof — it may
    /// be a report whose terminal follow-up was lost — so the marker (and the
    /// cleanup exit) stays available.
    fn shows_unconfirmed(transcript: &SessionTranscript, task: &BackgroundTask) -> bool {
        transcript.unconfirmed_tasks.contains(task.tool.call_id.as_str())
            && !Self::child_busy(transcript, task.child_id.as_deref())
    }

    /// Whether the child owns a running background job in this read (issue
    /// #599): the one predicate every row uses to hide `⚠️ 状态待确认`.
    fn child_busy(transcript: &SessionTranscript, child_id: Option<&str>) -> bool {
        child_id.is_some_and(|child| transcript.busy_sessions.contains(child))
    }

    /// The live Background Task ledger a transcript read owes the card
    /// (ADR-0060): one row per live task, in the read's own (transcript) order,
    /// each labelled from the input of the tool part that started it — joined
    /// by the task's `call_id` over the WHOLE read, because a task can outlive
    /// the Turn that started it. The read is the authority: a task a Wake
    /// retired is no longer in `background_tasks`, so its row leaves the
    /// section.
    ///
    /// A `subagent` row carries the child liveness this read gathered
    /// (`activities`, keyed by call id, spec #501); a call the gather could not
    /// establish — a failed child read, or a path that gathers nothing — keeps
    /// the last fragment that DID establish one ([`Self::ledger_activity`]),
    /// whose stored timestamps are never refreshed, so its rendered age keeps
    /// growing truthfully (ADR-0054). A shell row never carries one. The cache
    /// is pruned to the live subagents on every read, so a retired task's
    /// fragment leaves with its row. The one derivation
    /// [`Self::set_ledger_from_read`] feeds, so the live render and Session
    /// Sync's ledger paths cannot disagree.
    fn ledger_rows(
        &mut self,
        transcript: &SessionTranscript,
        activities: &HashMap<String, TaskLiveness>,
        finished: &std::collections::HashSet<String>,
    ) -> Vec<TaskLedgerRow> {
        // The common case (V1, or a session with no live task or run) does no
        // scan: an empty read clears an empty ledger — and every cached
        // fragment and window with it, so a retired task's facts cannot outlive
        // its row.
        if transcript.background_tasks.is_empty() && transcript.runs.is_empty() {
            self.ledger_activity.clear();
            self.ledger_outputs.clear();
            return Vec::new();
        }
        // One run per child is the ledger's subagent row (spec #1057's P4): the
        // row reads the run's label, start and `activity`, so the liveness line
        // and the completion entry name the same run. A shell Background Task
        // is not a child agent and keeps its own row; a subagent Background Task
        // that has a run is rendered FROM the run, at the task's own position,
        // so transcript order does not move.
        let mut rows: Vec<TaskLedgerRow> = Vec::new();
        let mut activity_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
        for task in &transcript.background_tasks {
            let kind = task_kind(task);
            let call_id = task.tool.call_id.as_str();
            if kind == TaskKind::Subagent
                && let Some(run) = transcript
                    .runs
                    .iter()
                    .find(|run| transcript.run_is_task(run, task))
            {
                rows.push(self.run_row(
                    transcript,
                    activities,
                    finished,
                    run,
                    &mut activity_keys,
                    task.is_job_sourced(),
                ));
                continue;
            }
            let activity = (kind == TaskKind::Subagent && !finished.contains(call_id))
                .then(|| {
                    activities
                        .get(call_id)
                        .or_else(|| self.ledger_activity.get(call_id))
                        .cloned()
                })
                .flatten();
            let output = self.task_row_output(transcript, task, kind);
            if kind == TaskKind::Subagent {
                activity_keys.insert(call_id.to_string());
            }
            rows.push(TaskLedgerRow {
                kind,
                label: task_row_label(transcript, task, kind),
                started_at: task.started_at,
                // A shell row's elapsed is its only liveness, and a
                // job-sourced row shows its total whatever its kind (ADR-0118)
                // — a `subagent` job included. A tool-part subagent row's
                // liveness is its child's fragment, so it renders none.
                render_elapsed: task.is_job_sourced() || kind.renders_elapsed(),
                // A task the runtime could not confirm (issue #454): the row
                // renders its own facts plus the unconfirmed marker, and stays
                // live until its Wake or a positive terminal verdict retires it.
                unconfirmed: Self::shows_unconfirmed(transcript, task),
                child_job: child_job_owner(task),
                activity,
                output,
            });
        }
        // A child-only run has no Background Task to name it (Codex): its own
        // row follows the Background Tasks, in run order. A client-terminal run
        // that still names a child owes an ending (its evidence read or a
        // Cleanup), so it keeps its row — marked ⚠️ while unconfirmed — until
        // that ending is derived. A childless run has no evidence read at all,
        // so its ⚠️ row is its only exit: it stays visible until a Cleanup
        // retires it, on whichever Turn's card is waiting on it. The "already
        // represented" test is the SAME one rule the row join above uses, so
        // the two cannot disagree about which runs still owe a row.
        // The Turn this card renders: a run launched before it is history, not
        // a live row. A live run always shows (a background child may outlive
        // its launching Turn); a terminal one only when it belongs to the
        // current Turn, and a terminal run with no start cannot be placed, so
        // it is not history either. Without an anchor, the newest user message
        // is the same bound for a Session Card.
        let cutoff = self.turn_anchor().map(|anchor| anchor.created_ms).or_else(|| {
            transcript
                .messages
                .iter()
                .rev()
                .find(|message| message.role == crate::backend::MessageRole::User)
                .and_then(|message| message.time.as_ref().map(|time| time.created))
        });
        for run in transcript.runs.iter().filter(|run| {
            transcript.unconfirmed_tasks.contains(run.ending_key())
                || run.is_live()
                || cutoff.is_none_or(|cut| run.started_at.is_none_or(|start| start >= cut))
        }) {
            if transcript
                .background_tasks
                .iter()
                .any(|task| transcript.run_is_task(run, task))
            {
                continue;
            }
            rows.push(self.run_row(transcript, activities, finished, run, &mut activity_keys, false));
        }
        // Keep the cache to the live runs (a retired run's fragment leaves with
        // its row) and fold in this read's fresh successes — a failed child
        // read contributed no entry, so its key keeps its last successful
        // fragment above.
        let live_subagents = activity_keys;
        self.ledger_activity
            .retain(|call_id, _| live_subagents.contains(call_id.as_str()) && !finished.contains(call_id));
        for (call_id, liveness) in activities {
            if live_subagents.contains(call_id.as_str()) {
                self.ledger_activity.insert(call_id.clone(), liveness.clone());
            }
        }
        // The output cache follows the same rule (spec #592): pruned to the
        // live shells, folded with this read's windows, and cleared for a shell
        // the read spent on and found nothing — so a failed read's window
        // leaves rather than posing as current, and the throttled reads
        // between cycles keep rendering the last real one.
        let live_shells: std::collections::HashSet<&str> = transcript
            .background_tasks
            .iter()
            .filter(|task| task_kind(task) == TaskKind::Shell)
            .filter_map(|task| task.shell_id.as_deref())
            .collect();
        self.ledger_outputs
            .retain(|shell_id, _| live_shells.contains(shell_id.as_str()));
        for (shell_id, output) in &transcript.shell_outputs {
            if !live_shells.contains(shell_id.as_str()) {
                continue;
            }
            // Only a readable window with text is established; an empty
            // capture and an unavailable record both clear the stored window,
            // so a failed or empty read's window leaves rather than posing as
            // current, and the throttled reads between cycles keep rendering
            // the last real one.
            match output.window() {
                Some(window) => {
                    self.ledger_outputs.insert(shell_id.clone(), window.clone());
                }
                None => {
                    self.ledger_outputs.remove(shell_id);
                }
            }
        }
        rows
    }

    /// One live run's ledger row (spec #1057's P4): the run's own label, start
    /// and `activity`. The activity comes from this read's shared gather (keyed
    /// by the run's id or the launch call id) when it established one, else
    /// from the last successful gather, else from the activity the run itself
    /// carries. The row's type word stays `subagent` whatever producer named
    /// it.
    fn run_row(
        &self,
        transcript: &SessionTranscript,
        activities: &HashMap<String, TaskLiveness>,
        finished: &std::collections::HashSet<String>,
        run: &crate::backend::AgentRun,
        activity_keys: &mut std::collections::HashSet<String>,
        render_elapsed: bool,
    ) -> TaskLedgerRow {
        let launch = run.launched_by.first().map(|call| call.call_id.as_str());
        let key = run.run_id.as_str();
        // The gather may key this run's fragment by the run id (the run-child
        // pair) or by its launch call id (a background task's pair). Retention
        // follows the SAME keys the read uses, so a fragment cannot be pruned
        // by the row that just read it — but only a LIVE run retains one: a
        // terminal run is authoritative-absent, and its last fragment must not
        // outlive it.
        if run.is_live() {
            activity_keys.insert(key.to_string());
            if let Some(call) = launch {
                activity_keys.insert(call.to_string());
            }
        }
        let keys = [Some(key), launch];
        // A finished child (or the client's terminal statement) is
        // authoritative-absent: the gathered map has no entry for it, so
        // without this the cache would keep the last live-looking line.
        let child_finished = finished.contains(key) || launch.is_some_and(|call| finished.contains(call));
        let activity = if child_finished || !run.is_live() {
            None
        } else {
            keys.into_iter()
                .flatten()
                .find_map(|key| activities.get(key).cloned())
                .or_else(|| {
                    keys.into_iter()
                        .flatten()
                        .find_map(|key| self.ledger_activity.get(key).cloned())
                })
                .or_else(|| run.activity.as_ref().map(TaskLiveness::from_run))
        };
        TaskLedgerRow {
            kind: TaskKind::Subagent,
            label: Some(run.label.clone()).filter(|label| !label.trim().is_empty()),
            started_at: run.started_at,
            // A run the job list owns renders its total like any job row; a
            // tool-part subagent row's liveness stays its child's fragment.
            render_elapsed,
            unconfirmed: run.ids().any(|id| transcript.unconfirmed_tasks.contains(id))
                && !Self::child_busy(transcript, run.child_id.as_deref()),
            // A run-sourced row is the session's own child, never a job a
            // descendant owns: no `↳` marker (ADR-0118).
            child_job: None,
            activity,
            output: None,
        }
    }

    /// The shell output window a task's row renders (spec #592): the read's own
    /// outcome when it spent one, the last established window when the shared
    /// cycle's throttle spent nothing. An empty capture is a success the row
    /// still omits (spec #588, review) — only the entry's own read tells it
    /// apart from 「输出已不可用」. Only a shell task carries one: a job's row has
    /// no shell record to tail.
    fn task_row_output(
        &self,
        transcript: &SessionTranscript,
        task: &BackgroundTask,
        kind: TaskKind,
    ) -> Option<crate::backend::ShellOutputWindow> {
        if kind != TaskKind::Shell {
            return None;
        }
        task.shell_id.as_deref().and_then(|shell_id| {
            match transcript.shell_outputs.get(shell_id) {
                // The read spent a tail read and found nothing renderable: an
                // empty capture or an unavailable record. The window is
                // omitted, and any stored one leaves with it — never a stale
                // window posing as current, never a placeholder.
                Some(read) => read.window().cloned(),
                // No tail read this cycle (the shared throttle): the last
                // established window stands, exactly like a subagent's stored
                // activity fragment.
                None => self.ledger_outputs.get(shell_id).cloned(),
            }
        })
    }

    /// Build the whole card (tests + simple callers). Assembles the full
    /// timeline with the tail sections (inline interactions, buttons, footer).
    #[cfg(test)]
    pub(super) fn build_card(&self) -> serde_json::Value {
        self.build_card_inner(0, self.timeline.len(), true, None).0
    }

    /// Build the card from `render_from` onward, splitting when the estimated
    /// component count would exceed Feishu's card limit. When `full`, the card
    /// is finalized with the "部分完成，继续中…" header state and `render_from`
    /// has advanced past the split point — the caller then sends a fresh
    /// continuation card. When not full, the card includes the tail sections
    /// and is the turn's final visible card. The spans name each live
    /// interaction block's element range, for the card handle (ADR-0038,
    /// rule 2).
    pub(super) fn build_card_with_info(&mut self) -> BuiltCard {
        let start = self.render_from();
        // The slice that fits on its own. When items remain, it must hold at
        // least one: an empty slice would leave `render_from` frozen and the
        // flush loop would re-send empty "部分完成" cards forever.
        let mut split = self.estimate_split_index(start, false);
        if start < self.timeline.len() {
            split = split.max(start + 1);
        }
        let mut full = split < self.timeline.len();
        // The tail rides only a non-full (live) card. When the remainder fits
        // without the tail but not with it — a long todo list, or running tool
        // panels (ADR-0045) — this card finalizes without the tail, sized so
        // the next card can carry it, instead of overflowing Feishu's limit.
        if !full {
            let with_tail = self.estimate_split_index(start, true);
            if with_tail < split {
                split = with_tail.max(start + 1).min(split);
                full = true;
            }
        }
        let state = if full { Some(CardState::Continued) } else { None };
        // The ledger entries THIS slice renders (issue #671, ticket #672): a
        // prefix's confirmation may mark only these, never the continuation's.
        let rendered_endings = self.rendered_ledger_keys(start, split);
        let rendered_compactions = self.rendered_compactions(start, split);
        let (card, spans, cursor, gap) = self.build_card_inner(start, split, !full, state);
        // Advance `render_from` ONLY on an actual split: while the card still
        // fits, subsequent flushes must re-render from the SAME start so the
        // content accumulates instead of only showing the latest delta.
        if full {
            self.timeline.set_render_from(split);
        }
        BuiltCard {
            card,
            full,
            end: split,
            slice: self.slice_fingerprint(start, split),
            spans,
            cursor,
            gap,
            rendered_endings,
            rendered_compactions,
        }
    }

    /// [`Self::build_card_with_info`] for callers that don't need the block
    /// spans (the click ack's split probe, tests).
    pub(super) fn build_card_with_split(&mut self) -> (serde_json::Value, bool) {
        let built = self.build_card_with_info();
        (built.card, built.full)
    }

    /// Build the whole live slice for a card that must NOT split — the yielded
    /// ledger refresh (ADR-0060, ticket #419): the remaining timeline PLUS the
    /// tail, rendered as the tracked card, with `render_from` untouched so the
    /// next flush still renders from the same place and no continuation is
    /// ever owed. Used only where a ledger-only change must not post a new
    /// card; the delta such a change adds (one entry, one row less, a second's
    /// elapsed) sits inside the splitter's own reserve margin, so the card
    /// stays under Feishu's hard cap even when its estimate crosses the split
    /// budget.
    pub(super) fn build_card_unsplit(&self) -> BuiltCard {
        let start = self.render_from();
        let end = self.timeline.len();
        let (card, spans, cursor, gap) = self.build_card_inner(start, end, true, None);
        BuiltCard {
            card,
            full: false,
            end,
            slice: self.slice_fingerprint(start, end),
            spans,
            cursor,
            gap,
            rendered_endings: self.rendered_ledger_keys(start, end),
            rendered_compactions: self.rendered_compactions(start, end),
        }
    }

    /// Build the card's LIVE slice (`render_from` to the end) as a finalized
    /// card — no tail — and ADVANCE `render_from` past it. A Supplement forces
    /// this split even though the slice fits (ADR-0043): the finalized card
    /// keeps everything before the split, and the continuation renders only
    /// the delta appended afterwards — the same handoff a size split performs.
    /// Receipts queued after this build land past the new boundary, so they
    /// ride the continuation. `state` overrides the header for the finalized
    /// card (`None` takes the standard 「部分完成，继续中…」); a terminal card
    /// keeps its own recorded ending when the ledger handover still owes it a
    /// PATCH (ADR-0060).
    pub(super) fn build_finalized_handoff(&mut self, state: Option<CardState>) -> BuiltCard {
        let start = self.render_from();
        let end = self.timeline.len();
        let built = self.build_card_inner(start, end, false, Some(state.unwrap_or(CardState::Continued)));
        self.timeline.set_render_from(end);
        BuiltCard {
            card: built.0,
            full: false,
            end,
            slice: self.slice_fingerprint(start, end),
            spans: built.1,
            cursor: built.2,
            gap: built.3,
            rendered_endings: self.rendered_ledger_keys(start, end),
            rendered_compactions: self.rendered_compactions(start, end),
        }
    }

    /// The request ids of every block the accumulator still awaits. A block
    /// resident here is the accumulator's own render source — the sweep
    /// resolves it through the timeline, not through the card handle.
    pub(super) fn live_request_ids(&self) -> Vec<&str> {
        self.interactions
            .iter()
            .filter(|b| b.is_live())
            .map(InteractionBlock::request_id)
            .collect()
    }

    /// The timeline index the current card starts rendering from — the
    /// projection arm's remaining-slice probe and the flush's failed-write
    /// restore read it.
    pub(super) fn render_from(&self) -> usize {
        self.timeline.render_from()
    }

    /// The content identity of `start..end` (issue #886): what a refused
    /// payload's [`BuiltCard::slice`] is compared against before the flush
    /// skips it.
    pub(super) fn slice_fingerprint(&self, start: usize, end: usize) -> SliceFingerprint {
        SliceFingerprint::of(self.timeline.range(start, end), &self.tools)
    }

    /// Rewind the render boundary to `from` when the build still left it at
    /// `to` — the failed- and fenced-write restore (spec #561, review #569):
    /// the slice the build already advanced past reached no card, so
    /// re-rendering it from `from` is what keeps it from being silently
    /// skipped. The equality check keeps a boundary moved elsewhere (defensive;
    /// the card-write lock serializes flushes) from being rewound. Returns
    /// whether the boundary moved. Production writers: the flush's finalized
    /// fenced retry and its failed continuation create.
    pub(super) fn restore_render_boundary(&mut self, from: usize, to: usize) -> bool {
        self.timeline.restore_render_boundary(from, to)
    }

    /// Rewind the render boundary to `to` unconditionally: the projection arm's
    /// fenced retry re-renders its first body from scratch, so the boundary
    /// goes back to it (spec #561, review #569). Production writer:
    /// `fenced_projected_slice`.
    pub(super) fn rewind_render_boundary(&mut self, to: usize) {
        self.timeline.rewind_render_boundary(to);
    }

    /// Whether any timeline entry is an Interaction Receipt whose line starts
    /// with `prefix` (ADR-0038, rule 4) — a test read for the sweep rig's
    /// receipt probe. Test-gated because its only caller is the test seam
    /// [`Turn::has_receipt_prefix`], which itself lives in the
    /// `#[cfg(test)] impl Turn` block in `mod.rs`.
    #[cfg(test)]
    pub(super) fn has_receipt_prefix(&self, prefix: &str) -> bool {
        self.timeline.has_receipt_prefix(prefix)
    }

    /// Whether a still-running seeded call (spec #561's live set) is omitted
    /// from the card being built under `state`: it rides the tail only while a
    /// live renderer owns the card — once the card is settled (or yielded), no
    /// renderer will ever update the panel again, so it must not keep showing
    /// a `⏳` that can never move; it never outlives the Turn. `state` is the
    /// caller's EFFECTIVE state (the builder's `state_override` included), so
    /// the split estimator's tail reserve and the card builder's tail decide
    /// on the same state their card is built with and cannot drift; the
    /// estimator passes `self.card_state`. The reserve therefore never charges
    /// for what the build will not render. A seeded call that settled before
    /// the end is a timeline entry and is not covered by this rule.
    fn omitted_live_seeded(&self, state: &CardState, call_id: &str) -> bool {
        !state.is_render_owned() && self.seeded_calls.contains(call_id)
    }

    /// The markdown lead a text entry needs when it restarts a part's text
    /// after a card split or a panel (issue #1096): its previous text entry —
    /// the nearest earlier one of the same part — may have ended inside a
    /// fence or table, and the new element must re-establish that construct.
    /// The entry's own `lead` covers the split inside one push; this covers a
    /// part that grew after its card was finalized.
    fn part_continuation_lead(&self, index: usize) -> Option<String> {
        let current = self.timeline.iter().nth(index)?;
        let TimelineKind::Text(text) = current.kind() else {
            return None;
        };
        let previous = self.timeline.iter().take(index).rev().find(|item| {
            matches!(item.kind(), TimelineKind::Text(_))
                && crate::bridge::turn::timeline::same_source(item.source(), current.source())
        })?;
        let TimelineKind::Text(previous_text) = previous.kind() else {
            return None;
        };
        let prefix = format!("{}{}", previous.lead().unwrap_or_default(), previous_text);
        crate::feishu::card::sanitize::neutralize_tail(&prefix, text)
    }

    /// The element count and byte estimate of the live permission blocks. The
    /// body is charged once and its routing triple once per button (see
    /// [`crate::feishu::card::question::permission_block_estimate`]), so
    /// charging only the element would let a near-budget card append a long
    /// command or a long directory past Feishu's hard limit.
    fn charge_permission_blocks(&self) -> (usize, usize) {
        let mut components = 0;
        let mut size = 0;
        for block in &self.interactions {
            if let InteractionBlock::Permission(p) = block {
                components += crate::feishu::card::question::permission_block_components(
                    p.always_supported,
                    p.decision,
                );
                size += crate::feishu::card::question::permission_block_estimate(
                    &p.body,
                    p.always_supported,
                    p.decision,
                    p.summary_digest.is_some(),
                    &p.request_id,
                    &p.session_id,
                    &p.directory,
                );
            }
        }
        (components, size)
    }

    /// First timeline index whose items would push the estimated component
    /// count over `MAX_CARD_COMPONENTS`, the estimated JSON size over
    /// `MAX_CARD_JSON_CHARS`, or the accumulated text over
    /// `MAX_CARD_TEXT_CHARS` (Feishu caps total card size too, not just the
    /// element count). Returns `timeline.len()` when everything fits.
    ///
    /// The size estimate is in **UTF-8 bytes** — Feishu rejects on bytes, not
    /// characters, so CJK content (3 bytes/char) counts 3x what a char-count
    /// estimate would. It adds each element's serialized JSON overhead
    /// (measured ~260-340 bytes for a collapsible panel, ~35 for a markdown
    /// element) so the estimate trails the real card size by only a few
    /// hundred bytes — the `MAX_CARD_JSON_CHARS` margin absorbs the rest.
    ///
    /// `reserve_tail` charges the panels the built card will ALSO carry in its
    /// tail — the todo list, the Background Task Ledger (ADR-0060), every
    /// running tool's panel (ADR-0045) and the live permission blocks — to the
    /// same budget, keeping the card and its tail together under the cap.
    /// Callers pass it only when the slice is the final, tail-carrying one —
    /// see [`Self::build_card_with_info`].
    fn estimate_split_index(&self, start: usize, reserve_tail: bool) -> usize {
        let mut comps = 0usize;
        let mut size = 0usize;
        let mut card_text = 0usize;
        if reserve_tail {
            // The tail rides only the live card, but it counts against that
            // card's budget: the todo list, the Background Task Ledger, then
            // every running tool's panel (ADR-0045). When they don't fit, the
            // card finalizes without the tail and the continuation carries it.
            // A still-running seeded panel is excluded on a card no live
            // renderer owns, exactly as `build_card_inner` omits it
            // ([`Self::omitted_live_seeded`]): the reserve must not charge for
            // what the build will not render.
            if !self.capabilities().plan.is_absent()
                && let Some(todo) = &self.todo_panel
            {
                let session = self.session_id.as_deref();
                let step_ended = self.card_state.retires_live_controls();
                comps += match todo {
                    TodoPanel::List { .. } => 1,
                    // A malformed `todowrite` fallback is an ordinary Tool
                    // Panel, so it carries the same extras the build renders.
                    TodoPanel::Tool(panel) => {
                        1 + panel.embedded_file_count() + panel.open_button_count(session)
                    }
                };
                size += todo_panel_estimate(todo, self.todo_shown_at, Some("todo"), session, step_ended);
            }
            if !self.ledger.is_empty() {
                comps += 1;
                size += crate::feishu::card::ledger::task_ledger_estimate(&self.ledger);
            }
            for call_id in self.live_tools.keys() {
                if self.omitted_live_seeded(&self.card_state, call_id) {
                    continue;
                }
                if let Some(panel) = self.tools.get(call_id) {
                    let session = self.session_id.as_deref();
                    comps += 1 + panel.embedded_file_count() + panel.open_button_count(session);
                    size += panel_estimate(panel, session);
                }
            }
            // The Turn's change index (#477) rides this same tail: the settled
            // line and its complete-diff button, which only a terminal card
            // carries (ADR-0087). Charged from exactly the elements the build
            // renders, so a near-budget card splits instead of being rejected
            // by Feishu. Absent when the build renders neither element
            // ([`Self::turn_diff_index`]).
            if let Some((stats, anchor)) = self.turn_diff_index() {
                comps += crate::feishu::card::turn_diff::index_components();
                size += crate::feishu::card::turn_diff::index_estimate(
                    stats,
                    self.session_id.as_deref().unwrap_or_default(),
                    anchor.as_str(),
                    self.directory.as_deref().unwrap_or_default(),
                );
            }
            let (block_components, block_size) = self.charge_permission_blocks();
            comps += block_components;
            size += block_size;
        }
        for (i, item) in self.timeline.iter().enumerate().skip(start) {
            let (c, s, t) = match item.kind() {
                TimelineKind::Reasoning(r) => (4, 300 + first_n_chars_bytes(r, 800), 0),
                TimelineKind::Tool(call_id) => {
                    // The panel's own elements plus one `img` per embedded File
                    // Content (`with_tool_at` pushes them after the panel,
                    // ADR-0076) plus one 「📂 打开」 button inside a `write`/`edit`
                    // panel (ADR-0083 §8 amendment, #766) — missing any of them
                    // would let a near-budget card be rejected by Feishu instead
                    // of splitting. The size side comes from `panel_estimate`,
                    // which charges each image's, the folded header's file
                    // detail and the button's serialized bytes too.
                    let panel = self.tools.get(call_id);
                    let session = self.session_id.as_deref();
                    let images = panel.map(ToolPanel::embedded_file_count).unwrap_or(0);
                    let open = panel.map(|p| p.open_button_count(session)).unwrap_or(0);
                    (
                        4 + images + open,
                        panel.map(|p| panel_estimate(p, session)).unwrap_or(400),
                        0,
                    )
                }
                // Text is chunked to ≤ MAX_CARD_TEXT_CHARS per item, so a
                // single item never exceeds the per-card budget; the budget
                // accumulates across items and splits at the boundary. The
                // component estimate is a LOWER bound: `with_text` chunks at
                // the card element's budget but a construct lead or line-boundary
                // slack can add an element, and the budget's own margin
                // absorbs it.
                TimelineKind::Text(t) => {
                    let chars = t.chars().count();
                    let elements = chars.div_ceil(crate::feishu::card::budget::CARD_ELEMENT.max);
                    (elements, t.len() + 40, chars)
                }
                // A receipt is one small markdown line.
                TimelineKind::Receipt(line) => (1, line.len() + 40, 0),
                // The External Message's user block is one quoted markdown
                // element (the preview is capped at 80 characters on the arm
                // path, so it never chunks).
                TimelineKind::UserMessage(text) => {
                    let block = crate::feishu::card::user_message_block(text);
                    (1, block.len() + 40, block.chars().count())
                }
                // A completion entry is one folded panel: its estimate is owned
                // beside its render, like the ledger section's.
                TimelineKind::LedgerEntry(entry, _) => {
                    (4, crate::feishu::card::ledger::task_entry_estimate(entry), 0)
                }
                // A Compaction row is one element (a plain live/failure line) or
                // a folded panel plus one markdown element per summary chunk:
                // its estimate is owned beside its render, like the ledger
                // entry's, and the summary is charged in JSON bytes rather than
                // as card text — a fold body cannot be split the way streamed
                // text can.
                TimelineKind::Compaction(compaction) if self.capabilities().compaction => (
                    crate::feishu::card::compaction::compaction_components(compaction),
                    crate::feishu::card::compaction::compaction_estimate(compaction),
                    0,
                ),
                TimelineKind::Compaction(_) => (0, 0, 0),
            };
            comps += c;
            size += s;
            card_text += t;
            if comps > crate::feishu::card::MAX_CARD_COMPONENTS
                || size > crate::feishu::card::MAX_CARD_JSON_CHARS
                || card_text > crate::feishu::card::MAX_CARD_TEXT_CHARS
            {
                return i;
            }
        }
        self.timeline.len()
    }

    /// The one recovery action a terminal card may offer (ADR-0120,
    /// ADR-0062): the Error/Interrupted/Lost contact card's Continue or the
    /// Unreceived card's 重新发起.
    /// The Continue payload carries the session, the Turn anchor and the
    /// directory — no prompt, no skills, no reply target — so a restart cannot
    /// kill the click (#510). `None` for every state without an action, a Wake
    /// continuation (ADR-0059), a promptless external ending (#568), an
    /// anchorless ending (freshness cannot be decided), and a card whose
    /// Continue was refused as stale.
    fn recovery_button(&self) -> Option<crate::feishu::card::CardActionButton> {
        let sid = self.session_id.as_deref()?;
        match self.card_state {
            CardState::Error | CardState::Interrupted | CardState::LostContact
                if !self.wake_continuation
                    && !self.continue_suppressed
                    && self.prompt.as_deref().is_some_and(|prompt| !prompt.is_empty()) =>
            {
                self.turn_anchor()
                    .map(|anchor| crate::feishu::card::CardActionButton {
                        text: "▶️ 继续".to_string(),
                        kind: "primary",
                        value: serde_json::json!({
                            "action": "continue",
                            "session_id": sid,
                            "anchor": {
                                "message_id": anchor.message_id.as_str(),
                                "created_ms": anchor.created_ms,
                            },
                            "directory": self.directory.clone().unwrap_or_default(),
                        }),
                    })
            }
            CardState::Unreceived => Some(crate::feishu::card::CardActionButton {
                text: "重新发起".to_string(),
                kind: "primary",
                value: serde_json::json!({ "action": "resume", "session_id": sid }),
            }),
            _ => None,
        }
    }

    /// Render the tail's live permission/question blocks (ADR-0038) onto
    /// `builder`, returning it with each rendered block's element span. On a
    /// card whose step is over (`retired`, ADR-0120 §4, #1241) a block keeps
    /// its prose and loses every control, with one [`RETIRED_CONTROLS_LINE`]
    /// saying why; the span is still recorded, so a racing click and the
    /// repaint machinery find the block by its request id.
    fn render_interactions(
        &self,
        mut builder: CardBuilder,
        retired: bool,
    ) -> (CardBuilder, Vec<crate::bridge::card_handles::BlockSpan>) {
        let mut spans: Vec<crate::bridge::card_handles::BlockSpan> = Vec::new();
        for block in &self.interactions {
            let start = builder.body_len();
            match block {
                InteractionBlock::Permission(p) => {
                    builder = builder.with_text(&format!("🔐 **权限请求**\n{}", p.body));
                    if retired {
                        builder = builder.with_text(RETIRED_CONTROLS_LINE);
                    } else {
                        for btn in crate::feishu::card::question::permission_buttons(
                            &p.session_id,
                            &p.request_id,
                            &p.directory,
                            p.always_supported,
                            p.decision,
                            p.summary_digest,
                        ) {
                            builder = builder.with_element(btn);
                        }
                    }
                }
                InteractionBlock::Question(q) => {
                    // A client that no longer declares a question surface must
                    // not render a stored block (ADR-0106): the reattach
                    // removed it, and the card would otherwise keep a form it
                    // cannot answer. `Session` mode also drops the
                    // directory-owned Location Form (its empty session id),
                    // which only `SessionAndLocation` keeps.
                    let questions = self.capabilities().questions;
                    if questions.is_absent()
                        || (questions == crate::backend::QuestionMode::Session && q.session_id.is_empty())
                    {
                        continue;
                    }
                    let elements = if retired {
                        crate::feishu::card::question::question_prose_elements(
                            &q.title,
                            q.uncollectable,
                            &q.questions,
                            &q.answers,
                            &q.done,
                        )
                    } else {
                        crate::feishu::card::question::question_elements(
                            &q.title,
                            q.uncollectable,
                            &q.request_id,
                            &q.session_id,
                            &q.questions,
                            &q.directory,
                            &q.answers,
                            &q.done,
                            q.open,
                            &q.drafts,
                        )
                    };
                    for el in elements {
                        builder = builder.with_element(el);
                    }
                    if retired {
                        builder = builder.with_text(RETIRED_CONTROLS_LINE);
                    }
                }
                InteractionBlock::Receipt(_) => continue,
            }
            spans.push(crate::bridge::card_handles::BlockSpan {
                request_id: block.request_id().to_string(),
                start,
                end: builder.body_len(),
            });
        }
        (builder, spans)
    }

    /// Assemble the card JSON for `timeline[start..end]`. `include_tail` adds
    /// the non-timeline sections (inline permission/question, error, retry
    /// button) — only the live card should carry them. `state_override` forces
    /// the header state (e.g. "部分完成" on split cards). Returns the card, the
    /// element range of every live block the tail rendered (empty without a
    /// tail), and the Rendered Cursor this body delivers (spec #561).
    fn build_card_inner(
        &self,
        start: usize,
        end: usize,
        include_tail: bool,
        state_override: Option<CardState>,
    ) -> (
        serde_json::Value,
        Vec<crate::bridge::card_handles::BlockSpan>,
        RenderedCursor,
        Option<GapCoverage>,
    ) {
        let state = state_override.unwrap_or_else(|| self.card_state.clone());
        // The body's Rendered Cursor, captured before the builder consumes
        // nothing but `&self`: position and identity only (spec #561).
        let cursor = self.cursor_for_slice(end, include_tail, &state);
        // How far THIS body carries the chain's orphan gap (spec #561, review
        // #569): per body, never per accumulator — a gap split across cards
        // must not read as delivered.
        let gap = self.gap_coverage(end);
        // The header shows the Turn's running tool even when THIS slice has no
        // panel for it (a split continuation after `sleep 30` started): pass
        // the accumulator's global selection as the builder's override. The
        // state is cloned for the builder so the tail below can keep reading
        // the EFFECTIVE state through `omitted_live_seeded` after the move.
        let mut builder = CardBuilder::new()
            .with_state(state.clone())
            .with_progress(self.header_progress())
            .with_fenced_markdown(self.card_fallback.fenced())
            .with_header_running_tool_view(self.running_tool());

        // The card is a reply to the user's message, so the session/thread name
        // goes in the subtitle and the question is NOT echoed again. The date
        // anchor is the turn's SERVER time (#183 follow-up) — never cola's —
        // so it can't disagree with the panels and stays stable across flushes.
        builder = builder.with_subtitle(&self.title);
        if let Some(date) = self
            .turn_anchor()
            .and_then(|anchor| crate::feishu::card::fmt_local_date(anchor.created_ms))
        {
            builder = builder.with_date(&date);
        }

        // Render text, reasoning, tool panels and receipts in the timeline's
        // key order (interleaved), like OpenChamber shows the parts. Text is
        // chunked at push time and bounded per card by `estimate_split_index`,
        // so everything in [start..end) renders in full — no preview
        // truncation, no separate plain-text message.
        let mut pending = String::new();
        for (index, item) in self.timeline.iter().take(end).enumerate().skip(start) {
            match item.kind() {
                TimelineKind::Reasoning(r) => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    // A seeded reasoning entry carries the lead its cut needs
                    // (spec #561): the construct the delivered prefix left
                    // open is closed inside this panel. The whole-card fenced
                    // fallback renders this content as code, where a synthetic
                    // markdown line would only appear literally (#1096).
                    let r = match item.lead() {
                        Some(lead) if !self.card_fallback.fenced() => format!("{lead}{r}"),
                        _ => r.clone(),
                    };
                    builder = builder.with_reasoning_at(
                        &r,
                        item.shown_at(),
                        Some(&format!("reason_{}", item.seq())),
                    );
                }
                TimelineKind::Text(t) => {
                    // A text run that restarts here (a card split, or another
                    // part's text/panel between) re-establishes the construct
                    // this part's previous text left open, so code stays code
                    // (#1096). Skip when the pending blob already carries the
                    // construct: the lead would only reopen it mid-blob. The
                    // fenced fallback renders the text as code, so no lead.
                    if !self.card_fallback.fenced() {
                        if item.lead().is_none()
                            && crate::feishu::card::sanitize::neutralize_tail(&pending, t).is_none()
                            && let Some(lead) = self.part_continuation_lead(index)
                        {
                            pending.push_str(&lead);
                        }
                        if let Some(lead) = item.lead() {
                            pending.push_str(lead);
                        }
                    }
                    pending.push_str(t);
                }
                TimelineKind::Tool(call_id) => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    if let Some(panel) = self.tools.get(call_id) {
                        builder = builder.with_tool_at(
                            panel.clone(),
                            item.shown_at(),
                            Some(&format!("tool_{call_id}")),
                            self.session_id.as_deref(),
                        );
                    }
                }
                // A resolved block's residue: one receipt line, no controls,
                // in the transcript position it was resolved at (ADR-0038,
                // rule 4).
                TimelineKind::Receipt(line) => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    builder = builder.with_text(line);
                }
                // The External Message's own block (ADR-0028): its own element,
                // never merged into the reply's text run, and quoted so the
                // message reads as the user's — not as part of the answer.
                TimelineKind::UserMessage(text) => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    builder = builder.with_text(&crate::feishu::card::user_message_block(text));
                }
                // A completed Background Task's ledger entry (ADR-0060): one
                // folded panel in the Wake's own position, its `entry_{seq}`
                // id keeping the reader's fold state across re-renders.
                TimelineKind::LedgerEntry(entry, _) => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    builder = builder.with_task_entry(entry, Some(&format!("entry_{}", item.seq())));
                }
                // One Compaction (ADR-0082): a folded row naming its reason, a
                // live row while it runs, a failure row carrying the Backend's
                // error — in its own server-time position among the parts. Its
                // `compaction_{seq}` id keeps the reader's fold state across the
                // in-place update from the live row to its terminal one.
                TimelineKind::Compaction(compaction) if self.capabilities().compaction => {
                    if !pending.is_empty() {
                        builder = builder.with_text(&pending);
                        pending.clear();
                    }
                    builder =
                        builder.with_compaction(compaction, Some(&format!("compaction_{}", item.seq())));
                }
                // A client that no longer declares compaction renders no row,
                // even for a stored entry (ADR-0106): the surface came from the
                // attachment, and the reattach removed it.
                TimelineKind::Compaction(_) => {}
            }
        }
        if !pending.is_empty() {
            builder = builder.with_text(&pending);
        }

        let mut spans: Vec<crate::bridge::card_handles::BlockSpan> = Vec::new();
        if include_tail {
            // The live todo list opens the tail: it is the turn's current plan,
            // and the tail is the one section every flush re-renders, so the
            // list always lands on the LIVE card (a timeline row would freeze
            // on a finalized one). The block spans below are recorded from
            // `builder.body_len()`, so they stay correct with it in front.
            if !self.capabilities().plan.is_absent()
                && let Some(todo) = &self.todo_panel
            {
                builder = builder.with_todo_at(
                    todo.clone(),
                    self.todo_shown_at,
                    Some("todo"),
                    self.session_id.as_deref(),
                );
            }
            // The Background Task Ledger follows the todo list (ADR-0060): the
            // Session's live tasks, kept on the newest card by the tail's own
            // handover. Empty renders nothing, so V1 (no Background Task
            // facts) shows exactly what it always did.
            builder = builder.with_task_ledger(&self.ledger);
            // The cleanup exit (spec #588, ticket #590): a Waiting card that
            // carries at least one ⚠️ 状态待确认 row offers ONE section-level
            // button right below the ledger — the wait's home, never a live or
            // terminal card — and the button disappears with the last
            // unconfirmed row, because its presence is derived from the same
            // rows the ledger renders. The click's handler re-derives the rows
            // from the transcript (the card's own list is only the affordance).
            if state == CardState::Waiting
                && self.ledger_has_unconfirmed()
                && let Some(sid) = &self.session_id
            {
                builder = builder.with_element(crate::feishu::card::ledger::cleanup_button(sid));
            }
            // Running tools are live content, so their panels ride the tail —
            // after the todo list and before the interaction blocks, keeping a
            // running tool's Permission/Question below its own panel. A split
            // finalizes the card without them; they continue on the newest
            // card and join the timeline once they settle (ADR-0045).
            //
            // A still-running seeded panel (spec #561's live set) is omitted
            // when no live renderer owns the card ([`Self::omitted_live_seeded`],
            // under this build's effective `state`); a seeded call that
            // settled before the end is a timeline entry and still renders
            // below/above like any other.
            for (call_id, live) in &self.live_tools {
                if self.omitted_live_seeded(&state, call_id) {
                    continue;
                }
                if let Some(panel) = self.tools.get(call_id) {
                    builder = builder.with_tool_at(
                        panel.clone(),
                        live.shown_at(),
                        Some(&format!("tool_{call_id}")),
                        self.session_id.as_deref(),
                    );
                }
            }
            // The card's tail: the live interaction blocks, in accumulated
            // order (ADR-0038). Resolved blocks are timeline receipts above, not
            // here — their entry is only a tombstone that keeps a racing poll
            // from re-surfacing the request. Each live block's element range is
            // recorded for the card handle.
            let (rendered, interaction_spans) =
                self.render_interactions(builder, state.retires_live_controls());
            builder = rendered;
            spans = interaction_spans;

            if let Some(ref err) = self.error {
                builder = builder.with_text(&crate::feishu::card::error_line(err));
            }

            // The Continue marker (ADR-0120): this failed attempt was continued
            // on a new card below. All failed content stays; the marker line is
            // the card's terminal stamp.
            if self.card_state == CardState::FollowedUp {
                builder = builder.with_text("已继续，见下方新卡片");
            }

            // A stale Continue refusal (ADR-0120): the Session already moved
            // past this card's anchor, so the button is stripped and the refusal
            // is recorded on the card — the click told the Host with a toast,
            // this leaves the same fact on the card.
            if self.card_state.offers_continue() && self.continue_suppressed {
                builder = builder.with_text("这张卡已经过期，会话已经继续过了");
            }

            // The ONE recovery action a terminal card may offer (ADR-0120,
            // ADR-0062): see `recovery_button` for its gates and payload.
            if self.card_state.offers_recovery()
                && let Some(button) = self.recovery_button()
            {
                builder = builder.with_recovery_buttons(vec![button]);
            }

            // The Turn's change index (spec #797, ticket #477; ADR-0087): the
            // settle-read line and its complete-diff button, together, after
            // every tool panel and before the footer (which `build` appends
            // below, keeping the recovery buttons after it). Only a terminal
            // card carries it ([`Self::turn_diff_index`]); a split's finalized
            // prefix carries no tail, and an empty/unreadable anchorless Turn
            // renders neither element.
            if let Some((stats, anchor)) = self.turn_diff_index() {
                for element in crate::feishu::card::turn_diff::index_elements(
                    stats,
                    self.session_id.as_deref().unwrap_or_default(),
                    anchor.as_str(),
                    self.directory.as_deref().unwrap_or_default(),
                ) {
                    builder = builder.with_element(element);
                }
            }
        }

        // Card footer — work context (ADR-0019). The 📁 segment (project ·
        // branch · dirty) is captured at turn start — so a wrong-branch run is
        // visible before it completes — and refreshed at turn end, so the final
        // card shows where the turn landed (a branch the AI created or switched
        // to, and whether it left uncommitted work). The 🤖 model and the 📊
        // context usage are captured while the turn streams, so both render on
        // EVERY card — including a split "部分完成" one — from the moment their
        // data exists (ADR-0020, ADR-0044).
        let mut footer_parts: Vec<String> = Vec::new();
        if let Some(dir) = &self.directory {
            let name = self.project_name.as_deref().unwrap_or(dir);
            let mut segment = format!("📁 {}", crate::feishu::message::strip_mention_tokens(name));
            if self.worktree {
                segment.push_str(" 🌲");
            }
            match (&self.branch, self.dirty) {
                (Some(branch), true) => segment.push_str(&format!(" · {} ⚠", branch)),
                (Some(branch), false) => segment.push_str(&format!(" · {}", branch)),
                // git.rs guarantees dirty is only set alongside a branch
                // (ADR-0019: the halves are omitted together), so a missing
                // branch renders just the project name.
                (None, _) => {}
            }
            footer_parts.push(segment);
        }
        if let Some(model) = &self.model_id {
            let label = match self.provider_id.as_deref() {
                Some(p) => format!("{}/{}", p, model),
                None => model.clone(),
            };
            // The variant appends as `provider/model@variant` — provider is
            // part of model identity, and the variant is what cola sent
            // this turn (ADR-0020).
            let label = match &self.variant {
                Some(v) => format!("{}@{}", label, v),
                None => label,
            };
            footer_parts.push(format!("🤖 {}", label));
        }
        if let Some(segment) = self.context_segment() {
            footer_parts.push(segment);
        }
        if !footer_parts.is_empty() {
            builder = builder.with_footer(&footer_parts.join(" · "));
        }

        (builder.build(), spans, cursor, gap)
    }

    /// The part characters this accumulator's timeline delivers for `source`
    /// (spec #561, review #569): the un-rendered prefix a first entry's
    /// `delivered_before` carries, plus every same-source entry's own model
    /// characters. The push semantics keep the entries disjoint — only a
    /// part's FIRST entry may carry a nonzero offset, every later entry (a
    /// server-grown snapshot, a split past the size budget) carries none — so
    /// the offset is counted once, never once per entry.
    pub(super) fn source_extent(&self, source: &PartSource) -> usize {
        self.timeline.source_extent_in(source, self.timeline.len())
    }

    /// The timeline key of the entry this accumulator already holds for
    /// `source`, when it holds one. A part's key is fixed once it is placed: a
    /// later read must not move it — a `Now` key or a borrowed floor can differ
    /// between reads, and re-keying would split the part into two entries
    /// (issue #1022).
    pub(super) fn entry_key_of(&self, source: &PartSource) -> Option<i64> {
        self.timeline.entry_key_of(source)
    }

    /// [`Self::source_extent`] over the timeline prefix `..end`: one body's
    /// Rendered Cursor reads only what that body delivers.
    fn source_extent_in(&self, source: &PartSource, end: usize) -> usize {
        self.timeline.source_extent_in(source, end)
    }

    /// The part CONTENT this accumulator has pushed, counted from the part's
    /// start — the seeded cut's unit (issue #1025). Unlike
    /// [`Self::source_extent`] it applies no display cap: the cut decides what
    /// still has to be pushed, and an entry whose shown prefix was capped
    /// still HOLDS every character it carries. Cutting at the capped extent
    /// instead pushed those characters a second time, and a >cap reasoning
    /// frontier replayed itself on every render pass.
    pub(super) fn source_held_chars(&self, source: &PartSource) -> usize {
        self.timeline.source_held_chars(source)
    }

    /// Stamp the delivered-prefix digest a seeded push owes (issue #1025), read
    /// back from the extent this body will actually report rather than from a
    /// second formula: `CursorFrontier::delivered_chars` and its
    /// `prefix_digest` must describe the SAME prefix, or `CursorSeed::resolve`
    /// can never verify the cursor and every pass replays the part.
    pub(super) fn stamp_source_digest(&mut self, source: &PartSource, full: &str) {
        let extent = self.source_extent(source).min(full.chars().count());
        let digest =
            crate::bridge::chain::cursor_prefix_digest(&full.chars().take(extent).collect::<String>());
        let stamped = self.timeline.stamp_source_digest(source, digest);
        // The caller has just pushed this part: no entry to stamp would mean
        // the push placed nothing and the cursor stays digestless — exactly the
        // replay symptom this reads back to avoid, so surface it in tests.
        debug_assert!(stamped, "a seeded push left no timeline entry to stamp");
    }

    /// Whether any timeline entry names the part `source` (spec #561, review
    /// #569): the ordinary render reads this to tell a part's first push from
    /// a later one when the entry carries a seed offset and yields no plain
    /// rendered text.
    pub(super) fn has_source(&self, source: &PartSource) -> bool {
        self.timeline.has_source(source)
    }

    /// Whether the read's part text still carries what this accumulator (and
    /// the chain's cursor) delivered for `source` (spec #561, review #569): the
    /// newest same-part entry's digest — recorded over the part's whole
    /// delivered extent at its push — must hash the read's prefix of that
    /// extent. `false` when the part has no entry here, that entry carries no
    /// digest, the read is shorter than the extent, or the prefix no longer
    /// hashes to it: the caller must then cut at zero, because appending the
    /// read's `extent..` suffix would skip content the card never showed.
    pub(super) fn source_prefix_holds(&self, source: &PartSource, text: &str, extent: usize) -> bool {
        let prefix: String = text.chars().take(extent).collect();
        if prefix.chars().count() < extent {
            return false;
        }
        self.source_digest(source)
            .is_some_and(|digest| digest == crate::bridge::chain::cursor_prefix_digest(&prefix))
    }

    /// The prefix offset the part's entries carry (spec #561's seeded cut): the
    /// characters a PREVIOUS card delivered before them. `0` for the ordinary,
    /// offset-free render.
    pub(super) fn source_delivered_before(&self, source: &PartSource) -> usize {
        self.timeline.source_delivered_before(source)
    }

    /// The prefix digest of `source`'s newest timeline entry — the one whose
    /// push last covered the part's whole delivered extent (spec #561, review
    /// #569). `None` when the part has no entry here, or that entry carries
    /// none: the caller then cannot tell a growth from a rewrite.
    fn source_digest(&self, source: &PartSource) -> Option<u64> {
        self.timeline.source_digest(source)
    }

    /// The part content this accumulator's timeline already shows for `source`
    /// — the concatenation of its entries, in order — when that content is a
    /// plain prefix of the part (every entry offset-free). `None` when the
    /// part has no entry here, or a seeded entry carries a prefix the card
    /// does not hold: the caller can then tell neither a growth nor its
    /// remainder. The delta test the ordinary render reads (review #569).
    pub(super) fn source_rendered(&self, source: &PartSource) -> Option<String> {
        self.timeline.source_rendered(source)
    }

    /// Whether `text` is a REWRITE of the part `source` (spec #561, review
    /// #569): the timeline holds content for the part and the new snapshot
    /// does not extend it. The render must then REPLACE the part's entries —
    /// the old content is gone from the read — instead of accumulating the
    /// new snapshot on top, which would double-count the part and leave the
    /// Rendered Cursor digestless.
    pub(super) fn source_rewritten(&self, source: &PartSource, text: &str) -> bool {
        self.source_rendered(source)
            .is_some_and(|rendered| !rendered.is_empty() && !text.starts_with(&rendered))
    }

    /// Replace `source`'s timeline entries with a fresh run of `text` (spec
    /// #561, review #569) — the server rewrote the part, so the replacement is
    /// its whole content now. The new run lands where the old one began
    /// (chunked like any push, ordered at `key_at` and displaying `shown_at`),
    /// its source carrying the new content's prefix digest and no offset: the
    /// cursor records the part's new full extent, and a restart resolves it.
    #[cfg(test)]
    pub(super) fn replace_text_run(
        &mut self,
        source: &PartSource,
        text: &str,
        key_at: Option<i64>,
        shown_at: Option<i64>,
    ) {
        let facts = PartFacts {
            form: PartForm::Text,
            key_at: self.entry_key_of(source).or(key_at),
            shown_at,
            source: Some(self.rewrite_source(source, text, None)),
        };
        let read_order = HashMap::new();
        let message = self.scripted_transcript();
        let mut walk = Timeline::walk(&read_order);
        let mut scope = walk.message(
            &self.timeline,
            message.time.map(|time| time.created),
            &message.id,
            &[],
        );
        self.replace_text_scoped(&mut scope, source, facts, text.to_string())
            .expect("the scripted message scope accepts its own rewrite");
    }

    /// [`Self::replace_text_run`] for a rewritten reasoning part.
    #[cfg(test)]
    pub(super) fn replace_reasoning_run(
        &mut self,
        source: &PartSource,
        text: &str,
        key_at: Option<i64>,
        shown_at: Option<i64>,
    ) {
        let facts = PartFacts {
            form: PartForm::Reasoning,
            key_at: self.entry_key_of(source).or(key_at),
            shown_at,
            source: Some(self.rewrite_source(
                source,
                text,
                Some(crate::feishu::card::budget::REASONING_ELEMENT.max),
            )),
        };
        let read_order = HashMap::new();
        let message = self.scripted_transcript();
        let mut walk = Timeline::walk(&read_order);
        let mut scope = walk.message(
            &self.timeline,
            message.time.map(|time| time.created),
            &message.id,
            &[],
        );
        self.replace_reasoning_scoped(&mut scope, source, facts, text.to_string())
            .expect("the scripted message scope accepts its own rewrite");
    }

    /// The source a rewritten part's fresh run carries: its position with the
    /// new content's prefix digest and no offset. `cap` is the part's visible
    /// character cap (a reasoning element's), so the digest covers exactly
    /// what the card can display — the same prefix [`Self::source_extent`]
    /// counts (issue #1025). A digest over the whole >cap part could never be
    /// verified against that extent, and every pass took the rewrite branch.
    pub(super) fn rewrite_source(&self, source: &PartSource, text: &str, cap: Option<usize>) -> PartSource {
        let shown = text.chars().count().min(cap.unwrap_or(usize::MAX));
        PartSource::new(
            source.message_id().clone(),
            source.index(),
            0,
            Some(crate::bridge::chain::cursor_prefix_digest(
                &text.chars().take(shown).collect::<String>(),
            )),
        )
    }

    /// The Rendered Cursor of the card body [`Self::build_card_inner`] is
    /// about to render for `timeline[..end]` (spec #561): the chain's
    /// confirmed cursor plus what this body adds. The frontier names the
    /// newest delivered-final item included — text/reasoning with its
    /// cumulative delivered character extent, or a settled tool by position,
    /// the extent then carried from the newest text/reasoning part before it
    /// (review #569) — a body with none of its own keeps the base frontier
    /// (it must never regress). The live set adds the running calls this
    /// body's tail delivers and removes the calls it delivers settled into the
    /// timeline; a call the body omits (a finalized slice has no tail, a
    /// settled card omits a carried `⏳`) keeps its last delivered state.
    /// The newest entry before `end` whose source `wanted` accepts, as a
    /// [`CursorFrontier`] (spec #561): the chain cursor's own frontier on an
    /// ordinary body, and the gap's progress on a body that carries gap
    /// content (the `wanted` predicate tells the two sets apart). `None` when
    /// the body carries no such entry — the cursor keeps its base.
    fn frontier_for(&self, end: usize, wanted: impl Fn(&PartSource) -> bool) -> Option<CursorFrontier> {
        let end = end.min(self.timeline.len());
        let (idx, source, kind, started_at) =
            self.timeline
                .range(0, end)
                .iter()
                .enumerate()
                .rev()
                .find_map(|(idx, item)| {
                    let source = item.source()?;
                    if !wanted(source) {
                        return None;
                    }
                    let kind = match item.kind() {
                        TimelineKind::Text(_) => CursorPartKind::Text,
                        TimelineKind::Reasoning(_) => CursorPartKind::Reasoning,
                        // A timeline tool entry is settled by construction: a
                        // running panel lives in the tail, not the timeline.
                        TimelineKind::Tool(_) => CursorPartKind::Tool,
                        // A delivered Compaction is a frontier position of its
                        // own (ADR-0082, ticket #722): without it the frontier
                        // would park before a compaction-only tail and every
                        // restart projection would replay the row. It has no
                        // text extent — the empty prefix is its whole delivered
                        // content, so resolution verifies rather than falls back.
                        TimelineKind::Compaction(_) => CursorPartKind::Compaction,
                        _ => return None,
                    };
                    Some((idx, source, kind, item.shown_at()))
                })?;
        let (delivered_chars, prefix_digest) = match kind {
            // The settled tool has no extent of its own: the frontier
            // carries the newest text/reasoning part's, so that part still
            // renders its growth after a restart (review #569).
            CursorPartKind::Tool => {
                match self
                    .timeline
                    .range(0, idx)
                    .iter()
                    .rev()
                    .find_map(|item| match item.kind() {
                        TimelineKind::Text(_) | TimelineKind::Reasoning(_) => item.source(),
                        _ => None,
                    })
                    .filter(|source| wanted(source))
                {
                    Some(source) => (self.source_extent_in(source, end), source.prefix_digest()),
                    // No text part to fingerprint: the empty prefix.
                    None => (0, Some(crate::bridge::chain::cursor_prefix_digest(""))),
                }
            }
            // A compaction has no extent of its own either (ADR-0082, ticket
            // #722): the empty prefix is its delivered content, exactly like a
            // tool with no text before it, so the cursor resolves on the next
            // read instead of falling back.
            CursorPartKind::Compaction => (0, Some(crate::bridge::chain::cursor_prefix_digest(""))),
            _ => (self.source_extent_in(source, end), source.prefix_digest()),
        };
        Some(CursorFrontier {
            message_id: source.message_id().clone(),
            part_index: source.index(),
            kind,
            started_at,
            delivered_chars,
            prefix_digest,
        })
    }

    /// How far the body ending at timeline index `end` carries the chain's
    /// pending orphan gap (spec #561, review #569): the newest gap entry it
    /// includes, and whether that already reaches the gap's last entry — only
    /// then is the whole gap on a card and the durable fact consumable. A body
    /// that stops mid-gap reports `complete: false`, so its confirmation only
    /// advances the gap and the remaining tail stays owed.
    fn gap_coverage(&self, end: usize) -> Option<GapCoverage> {
        let frontier = self.frontier_for(end, |source| self.gap_messages.contains(source.message_id()))?;
        let complete = !self.gap_truncated
            && self
                .timeline
                .iter()
                .rposition(|item| {
                    item.source()
                        .is_some_and(|source| self.gap_messages.contains(source.message_id()))
                })
                .is_some_and(|last| last < end.min(self.timeline.len()));
        Some(GapCoverage { frontier, complete })
    }

    fn cursor_for_slice(&self, end: usize, include_tail: bool, state: &CardState) -> RenderedCursor {
        let mut cursor = self.cursor.clone();
        // The chain cursor never names a gap entry (spec #561, review #569):
        // the gap's content sits EARLIER in the read than the confirmed
        // frontier, so taking it would lower the cursor below content a later
        // card already showed.
        if let Some(frontier) =
            self.frontier_for(end, |source| !self.gap_messages.contains(source.message_id()))
        {
            cursor.frontier = Some(frontier);
        }
        for item in self.timeline.range(0, end) {
            if let TimelineKind::Tool(call_id) = item.kind() {
                cursor.live_calls.remove(call_id);
            }
        }
        if include_tail {
            for call_id in self.live_tools.keys() {
                if !self.omitted_live_seeded(state, call_id) {
                    cursor.live_calls.insert(call_id.clone());
                }
            }
        }
        cursor
    }
}

/// Whether `block` belongs to `kind` — the one InteractionKind → block-family
/// predicate the kind wrappers, the session collector and the resolver share.
pub(super) fn block_of_kind(
    kind: crate::bridge::request::kind::InteractionKind,
    block: &InteractionBlock,
) -> bool {
    use crate::bridge::request::kind::InteractionKind;
    match kind {
        InteractionKind::Permission => matches!(block, InteractionBlock::Permission(_)),
        InteractionKind::Question => matches!(block, InteractionBlock::Question(_)),
    }
}

/// Whether `block` is one the vanished pass resolves: live, left the pending
/// list, not cola's own settlement, and its directory listed successfully. One
/// predicate, shared by the session collector and the resolver, so the
/// classifier and the resolution can never disagree about what vanished.
fn is_vanished(
    block: &InteractionBlock,
    pending: &std::collections::HashSet<String>,
    failed_dirs: &std::collections::HashSet<String>,
    cola_claimed: &std::collections::HashSet<String>,
) -> bool {
    block.is_live()
        && !pending.contains(block.request_id())
        && !cola_claimed.contains(block.request_id())
        && !failed_dirs.contains(block.directory())
}

/// The owning sessions (with their directory) of the live blocks
/// [`resolve_vanished_blocks`] would resolve — the sweep classifies these
/// before choosing the receipt line. Same predicate, so a block can never be
/// classified without being resolved or vice versa.
pub(super) fn vanished_block_sessions(
    acc: &StreamAccumulator,
    pending: &std::collections::HashSet<String>,
    failed_dirs: &std::collections::HashSet<String>,
    cola_claimed: &std::collections::HashSet<String>,
    own: impl Fn(&InteractionBlock) -> bool,
) -> Vec<(String, String)> {
    acc.interactions
        .iter()
        .filter(|b| own(b) && is_vanished(b, pending, failed_dirs, cola_claimed))
        .map(|b| (b.session_id().to_string(), b.directory().to_string()))
        .collect()
}

/// The shared sweep shape for both kinds (#175): resolve every LIVE block the
/// kind owns (`own`) whose request vanished, writing `line`'s Interaction
/// Receipt — the sweep classifies the owning session's run state and passes
/// the neutral or the interrupted line. A block owned by a directory whose
/// list call failed stays: that directory said nothing, so its request may
/// still be pending (#130, #144). A block cola itself is answering (or
/// answered) also stays: its disappearance from the pending list is cola's own
/// doing, and the sweep's line would be a lie — the settlement leaves the true
/// receipt. Returns how many were resolved — the caller repaints each affected
/// card so the receipt lands within one poll.
pub(super) fn resolve_vanished_blocks(
    acc: &mut StreamAccumulator,
    pending: &std::collections::HashSet<String>,
    failed_dirs: &std::collections::HashSet<String>,
    cola_claimed: &std::collections::HashSet<String>,
    own: impl Fn(&InteractionBlock) -> bool,
    line: impl Fn(&InteractionBlock) -> String,
) -> usize {
    acc.resolve_vanished(
        |block| own(block) && is_vanished(block, pending, failed_dirs, cola_claimed),
        line,
    )
}

/// Refresh the live card's work context at turn end (ADR-0019): re-read the
/// session directory's git state so the final card shows where the turn landed
/// — a branch the AI created or switched to, and whether it left uncommitted
/// work. The read shells out to git, so it runs OUTSIDE the cards lock; the
/// lock only wraps the field swap. Best effort: a missing card or directory is
/// a no-op, and a failed read keeps the start capture (`apply_git_state`).
pub(super) async fn refresh_work_context(cards: &CardsHandle, session_id: &str) {
    let dir = { cards.card(session_id).await.and_then(|c| c.acc.directory.clone()) };
    let Some(dir) = dir else { return };
    let state = crate::git::read_state(&dir).await;
    apply_read_at(cards, session_id, &dir, state).await;
}

/// Land a full git read on the card, but only while the card is still captured
/// at `dir`. The move-follow may have re-pointed it while the read was in
/// flight (#450): applying the state then would restore the pre-move branch.
/// Returns whether the read landed — a vanished or re-pointed card keeps its
/// state (and a failed read is a no-op inside `apply_git_state`).
async fn apply_read_at(
    cards: &CardsHandle,
    session_id: &str,
    dir: &str,
    state: crate::git::GitState,
) -> bool {
    let Some(mut card) = cards.card(session_id).await else {
        return false;
    };
    if card.acc.directory.as_deref() != Some(dir) {
        return false;
    }
    let landed = state.branch.is_some();
    card.acc.apply_git_state(state);
    landed
}

/// Refresh a live card's git halves mid-turn when HEAD moved (#1219). The
/// cheap [`crate::git::probe_head`] compares the branch display and commit
/// hash against the card's last full snapshot; only a difference pays for a
/// full [`crate::git::read_state`], and the halves land in ONE
/// [`StreamAccumulator::apply_git_state`] swap. Returns whether the card took
/// a full read — a failed read keeps the previous snapshot and returns false,
/// so the next probe retries.
///
/// The read runs OUTSIDE the cards lock; the lock only wraps the field swap,
/// and the swap is gated on the card still being captured at the directory
/// this probe started for — a move-follow is the one other writer that can
/// re-point the halves mid-drain (#450), and it changes the directory. No
/// other writer touches the git halves while a Turn drains, so re-checking the
/// directory is enough to keep this read from landing on another checkout.
pub(super) async fn probe_work_context(cards: &CardsHandle, session_id: &str) -> bool {
    let Some((dir, branch, head)) = cards.card(session_id).await.and_then(|card| {
        card.acc
            .directory
            .clone()
            .map(|dir| (dir, card.acc.branch.clone(), card.acc.head.clone()))
    }) else {
        return false;
    };
    let probe = match tokio::time::timeout(WORK_CONTEXT_READ_BOUND, crate::git::probe_head(&dir)).await {
        Ok(probe) => probe,
        Err(_) => {
            tracing::warn!("work-context probe: HEAD read timed out for {dir}");
            return false;
        }
    };
    let Some(probe) = probe else {
        return false;
    };
    if Some(probe.branch.as_str()) == branch.as_deref() && Some(probe.head.as_str()) == head.as_deref() {
        return false;
    }
    let state = match tokio::time::timeout(WORK_CONTEXT_READ_BOUND, crate::git::read_state(&dir)).await {
        Ok(state) => state,
        Err(_) => {
            tracing::warn!("work-context probe: full read timed out for {dir}; keeping the last snapshot");
            return false;
        }
    };
    apply_read_at(cards, session_id, &dir, state).await
}

/// The probe's per-read bound (ADR-0123): a HEAD probe or a full read that
/// stalls — a `status` scanning a huge tree, a hung mount — cannot wedge the
/// probe task past the footer's refresh promise. A timed-out read keeps the
/// last snapshot and the next cadence retries.
const WORK_CONTEXT_READ_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

/// Re-point a live card whose turn started at `from` to `to` after the Session
/// Sync followed a location move (#450, #433): the card's captured directory is
/// the turn-start path, so without this the card that settles later still shows
/// the pre-move branch in its footer. Only a card still captured at `from` is
/// re-pointed — a card that started after the move, or was already re-pointed
/// by an earlier pass, is left alone. The capture (directory, project name, git
/// state) is read outside the cards lock; the second check under the lock keeps
/// a concurrent update from being overwritten. A target that is already gone
/// again (a worktree removed between the list read and here) is still the
/// Session's location: the card moves there with no git facts rather than
/// keeping the previous checkout's branch and 🌲.
pub(super) async fn follow_work_context(cards: &CardsHandle, session_id: &str, from: &str, to: &str) {
    let captured = { cards.card(session_id).await.and_then(|c| c.acc.directory.clone()) };
    if captured.as_deref() != Some(from) {
        return;
    }
    let ctx = followed_context(to).await;
    if let Some(mut card) = cards.card(session_id).await
        && card.acc.directory.as_deref() == Some(from)
    {
        card.acc.replace_work_context(ctx);
    }
}

/// The work context for a followed directory (#450). A path that no longer
/// exists still yields a context naming it, with empty git facts: the store
/// followed the Session there, so the card must not keep pointing at the
/// pre-move checkout (its branch and 🌲 belong to another path). The next
/// prompt then answers with #450's gone-directory ending.
async fn followed_context(directory: &str) -> WorkContext {
    let usable = tokio::fs::metadata(directory)
        .await
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false);
    if usable {
        return StreamAccumulator::capture_work_context(directory).await;
    }
    WorkContext {
        directory: directory.to_string(),
        project_name: crate::git::project_name(directory),
        git: crate::git::GitState::default(),
    }
}

/// Test seam for #450's follow: capture a live card's work context at
/// `directory`, standing in for the Turn that started there.
#[cfg(test)]
pub(super) async fn seed_work_context(cards: &CardsHandle, session_id: &str, directory: &str) {
    let ctx = StreamAccumulator::capture_work_context(directory).await;
    if let Some(mut card) = cards.card(session_id).await {
        card.acc.apply_work_context(ctx);
    }
}

/// Test seam for #450's follow and #1219's probe: the card's captured
/// `(directory, branch, worktree, dirty, project name)`. The fields are private
/// to this module; `dirty` is exposed so a mid-turn refresh can be asserted to
/// move both git halves together.
#[cfg(test)]
pub(super) async fn card_work_context(
    cards: &CardsHandle,
    session_id: &str,
) -> Option<(Option<String>, Option<String>, bool, bool, Option<String>)> {
    cards.card(session_id).await.map(|card| {
        (
            card.acc.directory.clone(),
            card.acc.branch.clone(),
            card.acc.worktree,
            card.acc.dirty,
            card.acc.project_name.clone(),
        )
    })
}

/// Fetch and memoize the answering model's context-window size for the live
/// turn (ADR-0044) — the denominator of the footer's 📊 segment. The lookup is
/// the only cost of the live refresh and is paid at most once per
/// (provider, model) per turn: the accumulator remembers what it was fetched
/// for, so later polls are a no-op. The request runs OUTSIDE the cards lock
/// (network); the lock only wraps the memo swap. Best effort: a missing card,
/// no usage yet, or a failed request leaves the memo unset so a later poll
/// retries.
pub(super) async fn refresh_context_window(
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
) {
    let key = {
        let Some(card) = cards.card(session_id).await else {
            return;
        };
        let acc = &card.acc;
        // Before the first usage there is nothing any card could show.
        if acc.context_tokens <= 0 {
            return;
        }
        let (Some(provider), Some(model)) = (&acc.provider_id, &acc.model_id) else {
            return;
        };
        let key = (provider.clone(), model.clone());
        if acc.context_window_key.as_ref() == Some(&key) {
            return;
        }
        key
    };
    let Ok(window) = backend.model_context_window(&key.0, &key.1).await else {
        return;
    };
    if let Some(mut card) = cards.card(session_id).await
        // A concurrent refresh may have moved the memo to a newer model while
        // this request was in flight; never clobber it with a stale answer.
        && card
            .acc
            .context_window_key
            .as_ref()
            .is_none_or(|current| current == &key)
    {
        card.acc.context_window_key = Some(key);
        card.acc.context_window = window;
    }
}

/// The ledger kind of a Background Task's tool, and the label its originating
/// tool input names — the read-model pair the ledger row, the completion entry
/// and the durable ending's identity all derive a task from. Re-exported from
/// the Background Task State module (ADR-0080), the one home `TaskKind` already
/// has, so `super::state::task_kind` keeps resolving for the render.
pub(super) use crate::bridge::tasks::{child_job_owner, task_kind, task_label};

/// The label a task's ledger row renders: the originating tool part's input by
/// the task's call id when the read still carries it, else the task's own
/// neutral label — the only fact a job-sourced task has, because its launch
/// joins by `metadata.jobID` rather than by its call id (ADR-0118). `None` when
/// neither names one, so a bare row invents nothing.
fn task_row_label(transcript: &SessionTranscript, task: &BackgroundTask, kind: TaskKind) -> Option<String> {
    task_label(kind, transcript.tool_input(task.tool.call_id.as_str()))
        .or_else(|| task.label.clone().filter(|label| !label.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackgroundTask, FileAction, FileEdit, ToolIdentity, ToolStatus};
    use crate::feishu::card::element::{self, ElementTag};
    use std::collections::HashSet;

    /// A terminal run launched before the Turn this card renders is history:
    /// only the current Turn's runs (and any live one) become ledger rows.
    #[test]
    fn historical_terminal_runs_are_not_ledger_rows() {
        let user = |id: &str, at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new(id),
            role: crate::backend::MessageRole::User,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Text(crate::backend::TextPart {
                text: "prompt".into(),
                started_at: Some(at),
            })],
        };
        let launch = |id: &str, child: &str, at: i64, label: &str| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new(id),
            role: crate::backend::MessageRole::Assistant,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                identity: crate::backend::ToolIdentity {
                    name: "task".into(),
                    call_id: format!("call_{id}"),
                },
                status: ToolStatus::Completed,
                started_at: Some(at),
                input: Some(serde_json::json!({"description": label})),
                detail: crate::backend::ToolDetail::Delegation {
                    runs: vec![crate::backend::AgentRunRef {
                        run_id: child.into(),
                        status: None,
                    }],
                    effect: crate::backend::DelegationEffect::Launch,
                },
                ..crate::backend::ToolCall::default()
            })],
        };
        let transcript = crate::backend::SessionTranscript::new(vec![
            user("msg_u1", 1_000),
            launch("msg_old", "ses_old", 2_000, "old work"),
            user("msg_u2", 5_000),
            launch("msg_new", "ses_new", 6_000, "current work"),
        ]);
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::new(),
                &HashSet::new(),
                7_000,
                LedgerCadence::Minute,
            )
            .owes()
        );
        assert_eq!(
            acc.ledger.len(),
            1,
            "only the current Turn's run: {:?}",
            acc.ledger
        );
        assert!(
            acc.ledger[0]
                .label
                .as_deref()
                .is_some_and(|label| label.contains("current work"))
        );
    }

    /// Issue #599's fixture: one live subagent task whose child's latest
    /// notice is pending, with the read's unconfirmed marker set. The caller
    /// decides whether the child owns a running job.
    fn pending_child_task_transcript() -> crate::backend::SessionTranscript {
        let mut transcript =
            crate::backend::SessionTranscript::new(vec![crate::backend::TranscriptMessage {
                id: crate::backend::MessageId::new("msg_u1"),
                role: crate::backend::MessageRole::User,
                time: Some(crate::backend::MessageTime {
                    created: 1_000,
                    completed: None,
                }),
                model: None,
                tokens: None,
                error: None,
                parts: vec![],
            }])
            .with_background_tasks(vec![BackgroundTask {
                tool: ToolIdentity {
                    name: "subagent".into(),
                    call_id: "call_sub".into(),
                },
                shell_id: None,
                child_id: Some("ses_child".into()),
                started_at: Some(1_000),
                ..Default::default()
            }])
            .with_wakes(vec![crate::backend::Wake {
                id: crate::backend::MessageId::new("msg_notice"),
                created_ms: Some(2_000),
                source: crate::backend::WakeSource::Subagent,
                shell_id: None,
                job_id: None,
                child_id: Some("ses_child".into()),
                state: Some("running".into()),
                label: None,
            }]);
        transcript.unconfirmed_tasks.insert("call_sub".into());
        transcript
    }

    /// The accumulator's ledger for one read.
    fn ledger_for(transcript: &crate::backend::SessionTranscript) -> StreamAccumulator {
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        acc.set_ledger_from_read(
            transcript,
            &HashMap::new(),
            &HashSet::new(),
            7_000,
            LedgerCadence::Minute,
        );
        acc
    }

    /// Issue #599: a child that owns a running background job is provably
    /// working, even though its session reads idle while it waits on that job.
    /// The row must not read `⚠️ 状态待确认` (the job list is the parent's
    /// evidence; the runtime cannot see into the child).
    #[test]
    fn a_child_with_running_background_work_hides_the_unconfirmed_marker() {
        let mut transcript = pending_child_task_transcript();
        transcript.busy_sessions.insert("ses_child".into());

        let acc = ledger_for(&transcript);

        assert_eq!(acc.ledger.len(), 1, "the live row stays: {:?}", acc.ledger);
        assert!(
            !acc.ledger[0].unconfirmed,
            "the child owns a running job: the row is not unconfirmed"
        );
    }

    /// Issue #599: a pending notice is NOT proof on its own. With no running
    /// job the row keeps `⚠️ 状态待确认`, so the cleanup button that ends a
    /// stale wait stays available (a lost terminal report must not wedge it).
    #[test]
    fn a_pending_notice_without_running_work_keeps_the_cleanup_exit() {
        let transcript = pending_child_task_transcript();

        let acc = ledger_for(&transcript);

        assert_eq!(acc.ledger.len(), 1, "the live row stays: {:?}", acc.ledger);
        assert!(
            acc.ledger[0].unconfirmed,
            "no running job: the row keeps its cleanup exit"
        );
    }

    /// Issue #599: the run-row half of the same rule — a child-only run whose
    /// child owns a running background job is not `⚠️ 状态待确认`.
    #[test]
    fn a_run_with_running_background_work_hides_the_unconfirmed_marker() {
        let transcript = crate::backend::SessionTranscript::new(vec![
            crate::backend::TranscriptMessage {
                id: crate::backend::MessageId::new("msg_u1"),
                role: crate::backend::MessageRole::User,
                time: Some(crate::backend::MessageTime {
                    created: 1_000,
                    completed: None,
                }),
                model: None,
                tokens: None,
                error: None,
                parts: vec![],
            },
            crate::backend::TranscriptMessage {
                id: crate::backend::MessageId::new("msg_launch"),
                role: crate::backend::MessageRole::Assistant,
                time: Some(crate::backend::MessageTime {
                    created: 1_500,
                    completed: None,
                }),
                model: None,
                tokens: None,
                error: None,
                parts: vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                    identity: ToolIdentity {
                        name: "task".into(),
                        call_id: "call_spawn".into(),
                    },
                    status: ToolStatus::Running,
                    started_at: Some(1_500),
                    detail: crate::backend::ToolDetail::Delegation {
                        runs: vec![crate::backend::AgentRunRef {
                            run_id: "ses_child".into(),
                            status: None,
                        }],
                        effect: crate::backend::DelegationEffect::Launch,
                    },
                    ..Default::default()
                })],
            },
        ]);
        let mut transcript = transcript;
        transcript.unconfirmed_tasks.insert("ses_child".into());
        transcript.busy_sessions.insert("ses_child".into());

        let acc = ledger_for(&transcript);

        assert_eq!(
            acc.ledger.len(),
            1,
            "the live run keeps its row: {:?}",
            acc.ledger
        );
        assert!(
            !acc.ledger[0].unconfirmed,
            "the child owns a running job: the run is not unconfirmed"
        );
    }

    /// A childless run's ⚠️ row is the affordance for its only exit (the
    /// Cleanup click): it stays in the ledger even when it belongs to an
    /// earlier Turn, so the Waiting card can offer the button.
    #[test]
    fn an_unconfirmed_childless_run_keeps_its_row_across_turns() {
        let user = |id: &str, at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new(id),
            role: crate::backend::MessageRole::User,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Text(crate::backend::TextPart {
                text: "prompt".into(),
                started_at: Some(at),
            })],
        };
        let activity = |at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new("msg_activity"),
            role: crate::backend::MessageRole::Assistant,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                identity: crate::backend::ToolIdentity {
                    name: "codex/sub_agent_activity".into(),
                    call_id: "call_activity".into(),
                },
                status: ToolStatus::Running,
                started_at: Some(at),
                input: Some(serde_json::json!({"kind": "started"})),
                detail: crate::backend::ToolDetail::Delegation {
                    runs: Vec::new(),
                    effect: crate::backend::DelegationEffect::Report,
                },
                ..crate::backend::ToolCall::default()
            })],
        };
        let mut transcript = crate::backend::SessionTranscript::new(vec![
            user("msg_u1", 1_000),
            activity(2_000),
            user("msg_u2", 5_000),
        ]);
        transcript.unconfirmed_tasks.insert("call_activity".into());
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::new(),
                &HashSet::new(),
                7_000,
                LedgerCadence::Minute,
            )
            .owes()
        );
        assert_eq!(acc.ledger.len(), 1, "the orphan keeps its row: {:?}", acc.ledger);
        assert!(acc.ledger[0].unconfirmed, "the row carries the ⚠️ marker");
    }

    /// A child transcript that reported a terminal finish is an
    /// authoritative-absent line: the row renders no activity and the cached
    /// fragment leaves, so a later read cannot resurrect the last `waiting`.
    #[test]
    fn a_finished_child_clears_the_ledger_line_and_its_cache() {
        let user = |id: &str, at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new(id),
            role: crate::backend::MessageRole::User,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Text(crate::backend::TextPart {
                text: "prompt".into(),
                started_at: Some(at),
            })],
        };
        let launch = |id: &str, child: &str, at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new(id),
            role: crate::backend::MessageRole::Assistant,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                identity: crate::backend::ToolIdentity {
                    name: "task".into(),
                    call_id: format!("call_{id}"),
                },
                status: ToolStatus::Running,
                started_at: Some(at),
                input: Some(serde_json::json!({"description": "child work"})),
                detail: crate::backend::ToolDetail::Delegation {
                    runs: vec![crate::backend::AgentRunRef {
                        run_id: child.into(),
                        status: None,
                    }],
                    effect: crate::backend::DelegationEffect::Launch,
                },
                ..crate::backend::ToolCall::default()
            })],
        };
        let transcript = crate::backend::SessionTranscript::new(vec![
            user("msg_u1", 1_000),
            launch("msg_child", "ses_child", 2_000),
        ]);
        let fragment = TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Tool {
                name: "shell".into(),
                started_at: Some(2_000),
            },
            last_activity_ms: Some(2_000),
            wait: None,
        };
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        acc.set_ledger_from_read(
            &transcript,
            &HashMap::from([("ses_child".to_string(), fragment)]),
            &HashSet::new(),
            3_000,
            LedgerCadence::Minute,
        );
        assert!(
            acc.ledger[0].activity.is_some(),
            "the live child line is established first"
        );

        acc.set_ledger_from_read(
            &transcript,
            &HashMap::new(),
            &HashSet::from(["ses_child".to_string()]),
            4_000,
            LedgerCadence::Minute,
        );
        assert!(
            acc.ledger[0].activity.is_none(),
            "the finished child's line is gone: {:?}",
            acc.ledger
        );
        assert!(
            !acc.ledger_activity.contains_key("ses_child"),
            "the cached fragment leaves with the line"
        );
    }

    /// A client-terminal run is authoritative-absent: its row keeps the label
    /// and start but not the last `waiting` fragment, and the cache entry
    /// leaves so a later read cannot resurrect it. (The panel clears through
    /// `clear_missing`; the ledger must not disagree.)
    #[test]
    fn a_terminal_run_clears_its_ledger_line_and_cache() {
        let user = |at: i64| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new("msg_u1"),
            role: crate::backend::MessageRole::User,
            time: Some(crate::backend::MessageTime {
                created: at,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Text(crate::backend::TextPart {
                text: "prompt".into(),
                started_at: Some(at),
            })],
        };
        let launch = |status: ToolStatus| crate::backend::TranscriptMessage {
            id: crate::backend::MessageId::new("msg_child"),
            role: crate::backend::MessageRole::Assistant,
            time: Some(crate::backend::MessageTime {
                created: 2_000,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: vec![crate::backend::Part::Tool(crate::backend::ToolCall {
                identity: crate::backend::ToolIdentity {
                    name: "task".into(),
                    call_id: "call_child".into(),
                },
                status,
                started_at: Some(2_000),
                input: Some(serde_json::json!({"description": "child work"})),
                detail: crate::backend::ToolDetail::Delegation {
                    runs: vec![crate::backend::AgentRunRef {
                        run_id: "ses_child".into(),
                        status: None,
                    }],
                    effect: crate::backend::DelegationEffect::Launch,
                },
                ..crate::backend::ToolCall::default()
            })],
        };
        let fragment = TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Tool {
                name: "shell".into(),
                started_at: Some(2_000),
            },
            last_activity_ms: Some(2_000),
            wait: None,
        };
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        let live = crate::backend::SessionTranscript::new(vec![user(1_000), launch(ToolStatus::Running)]);
        acc.set_ledger_from_read(
            &live,
            &HashMap::from([("ses_child".to_string(), fragment)]),
            &HashSet::new(),
            3_000,
            LedgerCadence::Minute,
        );
        assert!(acc.ledger[0].activity.is_some(), "the live line is cached");

        let terminal =
            crate::backend::SessionTranscript::new(vec![user(1_000), launch(ToolStatus::Completed)]);
        acc.set_ledger_from_read(
            &terminal,
            &HashMap::new(),
            &HashSet::new(),
            4_000,
            LedgerCadence::Minute,
        );
        assert_eq!(acc.ledger.len(), 1, "the row stays");
        assert!(
            acc.ledger[0].activity.is_none(),
            "a terminal run renders no live line: {:?}",
            acc.ledger
        );
        assert!(
            !acc.ledger_activity.contains_key("ses_child"),
            "the cached fragment leaves with the terminal run"
        );
    }

    fn write_panel(path: &str, content: &str, output: Option<&str>) -> ToolPanel {
        let lines: Vec<&str> = content.lines().collect();
        let diff = (!lines.is_empty()).then(|| {
            let mut diff = format!("@@ -0,0 +1,{} @@\n", lines.len());
            for line in lines {
                diff.push('+');
                diff.push_str(line);
                diff.push('\n');
            }
            diff.trim_end_matches(['\r', '\n']).to_string()
        });
        ToolPanel::for_test_file_edits(
            "write",
            ToolStatus::Completed,
            Some(serde_json::json!({"filePath": path, "content": content})),
            output,
            vec![FileEdit {
                path: path.to_string(),
                action: FileAction::Add,
                rename_to: None,
                diff,
            }],
        )
    }

    fn edit_panel(path: &str, diff: &str) -> ToolPanel {
        ToolPanel::for_test_file_edits(
            "edit",
            ToolStatus::Completed,
            Some(serde_json::json!({"filePath": path})),
            Some("Edit applied successfully."),
            vec![FileEdit {
                path: path.to_string(),
                action: FileAction::Update,
                rename_to: None,
                diff: crate::backend::file_edit_hunks(diff),
            }],
        )
    }

    /// The slice fingerprint hashes VALUES, not lengths (issue #886 review): a
    /// compaction summary rewritten to a same-length sentence changes the
    /// fingerprint, so an in-flight rewrite is never skipped.
    #[test]
    fn a_same_length_compaction_rewrite_changes_the_slice_fingerprint() {
        let source = || PartSource::at(crate::backend::MessageId::new("msg_1"), 0);
        let compaction = |summary: &str| crate::backend::Compaction {
            status: crate::backend::CompactionStatus::Running,
            reason: crate::backend::CompactionReason::Auto,
            summary: summary.to_string(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let mut acc = StreamAccumulator::new("test");
        acc.push_compaction_at(Some(1_000), source(), &compaction("abc"));
        let before = acc.slice_fingerprint(0, acc.timeline_len());
        acc.push_compaction_at(Some(1_000), source(), &compaction("xyz"));
        let after = acc.slice_fingerprint(0, acc.timeline_len());
        assert_eq!(acc.timeline_len(), 1, "the row was replaced in place");
        assert_ne!(before, after, "a same-length rewrite must change the fingerprint");

        let with_usage = crate::backend::Compaction {
            usage: Some(crate::backend::TokenUsage {
                input: 1,
                output: 2,
                total: 3,
                cache_read: 4,
                cache_write: 5,
            }),
            ..compaction("xyz")
        };
        acc.push_compaction_at(Some(1_000), source(), &with_usage);
        let after_usage = acc.slice_fingerprint(0, acc.timeline_len());
        assert_ne!(after, after_usage, "the row's usage changes the fingerprint too");
    }

    /// A settled tool panel's File Delivery resolves asynchronously (ADR-0076);
    /// a change during the refused write must change the fingerprint, or the
    /// continuation would skip the newly embedded image (issue #886 review).
    #[test]
    fn a_tool_panels_async_file_delivery_changes_the_slice_fingerprint() {
        let item = TimelineItem::test_item(1, None, 1, 1, TimelineKind::Tool("call_1".into()), None, None);
        let mut tools = indexmap::IndexMap::new();
        tools.insert(
            "call_1".to_string(),
            crate::feishu::card::tool_render::ToolPanel::for_test_with_files("read", &[("shot.png", b"ABC")]),
        );
        let before = SliceFingerprint::of(std::slice::from_ref(&item), &tools);
        tools.get_mut("call_1").unwrap().set_file_delivery(
            0,
            crate::feishu::card::tool_render::FileDelivery::Embedded {
                image_key: "img_1".into(),
            },
        );
        let after = SliceFingerprint::of(std::slice::from_ref(&item), &tools);
        assert_ne!(
            before, after,
            "the resolved image must be visible to the fingerprint"
        );
    }

    #[test]
    fn card_footer_shows_directory_model_and_context() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/root/workspace/dev/cola".into());
        acc.provider_id = Some("opencode-go".into());
        acc.model_id = Some("deepseek-v4-flash".into());
        acc.context_tokens = 84_200;
        acc.context_window = Some(200_000);
        acc.context_window_key = Some(("opencode-go".into(), "deepseek-v4-flash".into()));
        acc.push_text("结果");

        let card = acc.build_card();
        let text = card.to_string();
        assert!(
            text.contains("📁 /root/workspace/dev/cola"),
            "dir missing: {}",
            text
        );
        assert!(
            text.contains("🤖 opencode-go/deepseek-v4-flash"),
            "model missing: {}",
            text
        );
        assert!(
            text.contains("📊 上下文 84k/200k (42%)"),
            "context segment missing: {}",
            text
        );
    }

    /// ADR-0044: when the server reports no window size the segment degrades
    /// to the used tokens alone — no percentage against an unknown denominator.
    #[test]
    fn card_footer_shows_used_tokens_when_the_window_is_unknown() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.provider_id = Some("opencode-go".into());
        acc.model_id = Some("deepseek-v4-flash".into());
        acc.context_tokens = 84_200;
        acc.context_window = None;
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(text.contains("📊 上下文 84k"), "used tokens missing: {}", text);
        assert!(!text.contains("84k/"), "no denominator expected: {}", text);

        // Nothing to show before the first usage lands.
        let mut fresh = StreamAccumulator::new("test");
        fresh.provider_id = Some("opencode-go".into());
        fresh.model_id = Some("m".into());
        fresh.context_window = Some(200_000);
        fresh.push_text("结果");
        assert!(!fresh.build_card().to_string().contains("📊"));
    }

    /// ADR-0044: a window memoized for ANOTHER model is never paired with the
    /// current model's usage (the denominator would silently lie). It stays
    /// used-only until the current model's lookup lands.
    #[test]
    fn stale_window_for_another_model_is_ignored() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.provider_id = Some("p".into());
        acc.model_id = Some("m2".into());
        acc.context_tokens = 42_000;
        acc.context_window = Some(200_000);
        acc.context_window_key = Some(("p".into(), "m1".into()));
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(
            text.contains("📊 上下文 42k") && !text.contains("42k/"),
            "a stale denominator must not render: {text}"
        );
    }

    /// The footer model line renders the full identity `provider/model@variant`
    /// (ADR-0020): provider is part of model identity, and the variant is what
    /// cola sent this turn. Without a variant the line is just `provider/model`.
    #[test]
    fn card_footer_shows_model_with_variant() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/root/workspace/dev/cola".into());
        acc.provider_id = Some("opencode-go".into());
        acc.model_id = Some("deepseek-v4-flash".into());
        acc.variant = Some("high".into());
        acc.push_text("结果");

        let card = acc.build_card();
        let text = card.to_string();
        assert!(
            text.contains("🤖 opencode-go/deepseek-v4-flash@high"),
            "model@variant missing: {}",
            text
        );

        let mut no_variant = StreamAccumulator::new("test");
        no_variant.card_state = CardState::Done;
        no_variant.provider_id = Some("opencode-go".into());
        no_variant.model_id = Some("deepseek-v4-flash".into());
        no_variant.push_text("结果");
        let text2 = no_variant.build_card().to_string();
        assert!(
            text2.contains("🤖 opencode-go/deepseek-v4-flash") && !text2.contains("@"),
            "unset variant must not render @: {}",
            text2
        );
    }

    /// `apply_footer_model` always advances the model id, but an EMPTY provider
    /// (V1's decoder emits `""` for "none") or an absent variant leaves the last
    /// known fact in place — the footer never drops a provider/variant it had
    /// (ADR-0019, ADR-0044).
    #[test]
    fn apply_footer_model_keeps_the_last_provider_and_variant() {
        let mut acc = StreamAccumulator::new("test");
        acc.apply_footer_model("m1", "provider-a", Some("high"));
        assert_eq!(acc.model_id.as_deref(), Some("m1"));
        assert_eq!(acc.provider_id.as_deref(), Some("provider-a"));
        assert_eq!(acc.variant.as_deref(), Some("high"));

        // A later message with an empty provider and no variant keeps both.
        acc.apply_footer_model("m2", "", None);
        assert_eq!(
            acc.model_id.as_deref(),
            Some("m2"),
            "the model id always advances"
        );
        assert_eq!(
            acc.provider_id.as_deref(),
            Some("provider-a"),
            "an empty provider is not a provider"
        );
        assert_eq!(
            acc.variant.as_deref(),
            Some("high"),
            "an absent variant leaves the last one"
        );

        // A reported provider/variant replaces them.
        acc.apply_footer_model("m3", "provider-b", Some("low"));
        assert_eq!(acc.provider_id.as_deref(), Some("provider-b"));
        assert_eq!(acc.variant.as_deref(), Some("low"));
    }

    /// The work-context 📁 segment (ADR-0019): project basename + branch + dirty
    /// marker, merged into one segment on the footer.
    #[test]
    fn card_footer_shows_project_branch_and_dirty() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/root/workspace/dev/cola".into());
        acc.project_name = Some("cola".into());
        acc.branch = Some("main".into());
        acc.dirty = true;
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(text.contains("📁 cola · main ⚠"), "missing: {}", text);
    }

    #[test]
    fn card_footer_branch_shows_clean_without_marker() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/root/workspace/dev/cola".into());
        acc.project_name = Some("cola".into());
        acc.branch = Some("main".into());
        acc.dirty = false;
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(text.contains("📁 cola · main"), "missing: {}", text);
        assert!(!text.contains("⚠"), "clean tree must not show ⚠: {}", text);
    }

    /// #433: a session running in a linked worktree shows 🌲 between the
    /// project name and the branch — the project name is the worktree
    /// directory's basename, the branch is what it checks out.
    #[test]
    fn card_footer_marks_a_worktree() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/root/workspace/dev/cola/.worktrees/zh-user-guide".into());
        acc.project_name = Some("zh-user-guide".into());
        acc.branch = Some("docs/zh-user-guide".into());
        acc.worktree = true;
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(
            text.contains("📁 zh-user-guide 🌲 · docs/zh-user-guide"),
            "missing: {text}"
        );
    }

    /// Non-git directory: only the project name, no branch/dirty halves.
    #[test]
    fn card_footer_non_git_shows_project_only() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.directory = Some("/tmp/plain-dir".into());
        acc.project_name = Some("plain-dir".into());
        acc.push_text("结果");

        let text = acc.build_card().to_string();
        assert!(text.contains("📁 plain-dir"), "missing: {}", text);
        assert!(!text.contains("⚠"), "no dirty marker expected: {}", text);
    }

    /// ADR-0019: the turn-end refresh overwrites both git halves (branch moves,
    /// dirty flips), while an unresolved read keeps the last known state so the
    /// footer never degrades below the start capture.
    #[test]
    fn apply_git_state_refreshes_halves_and_never_regresses() {
        use crate::git::GitState;

        let start_head = "a".repeat(40);
        let end_head = "b".repeat(40);
        let mut acc = StreamAccumulator::new("test");
        acc.apply_git_state(GitState {
            branch: Some("main".into()),
            head: Some(start_head.clone()),
            dirty: true,
            worktree: false,
        });
        assert_eq!(acc.branch.as_deref(), Some("main"));
        assert_eq!(acc.head.as_deref(), Some(start_head.as_str()));
        assert!(acc.dirty);
        assert!(!acc.worktree);

        // Failed/empty end read: the start capture stays, commit hash included.
        acc.apply_git_state(GitState::default());
        assert_eq!(acc.branch.as_deref(), Some("main"));
        assert_eq!(acc.head.as_deref(), Some(start_head.as_str()));
        assert!(acc.dirty);
        assert!(!acc.worktree);

        // Successful end read: the AI switched branch and committed.
        acc.apply_git_state(GitState {
            branch: Some("feat/ai-work".into()),
            head: Some(end_head.clone()),
            dirty: false,
            worktree: true,
        });
        assert_eq!(acc.branch.as_deref(), Some("feat/ai-work"));
        assert_eq!(acc.head.as_deref(), Some(end_head.as_str()));
        assert!(!acc.dirty);
        assert!(acc.worktree, "the worktree marker rides the refreshed halves");
    }

    /// ADR-0019/ADR-0044: the 📁 segment, the 🤖 model line and the 📊 context
    /// segment all render on every card once their data exists — including a
    /// finalized 「部分完成」 slice (`include_tail = false`), which cannot be
    /// updated afterwards.
    #[test]
    fn work_context_model_and_context_show_before_final_card() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Streaming;
        acc.directory = Some("/root/workspace/dev/cola".into());
        acc.project_name = Some("cola".into());
        acc.branch = Some("feat/x".into());
        acc.dirty = true;
        acc.provider_id = Some("opencode-go".into());
        acc.model_id = Some("deepseek-v4-flash".into());
        acc.context_tokens = 84_200;
        acc.context_window = Some(200_000);
        acc.context_window_key = Some(("opencode-go".into(), "deepseek-v4-flash".into()));
        acc.push_text("结果");

        let mid = acc
            .build_card_inner(0, acc.timeline.len(), false, None)
            .0
            .to_string();
        assert!(mid.contains("📁 cola · feat/x ⚠"), "mid missing: {}", mid);
        assert!(
            mid.contains("🤖 opencode-go/deepseek-v4-flash"),
            "model must show mid-turn: {}",
            mid
        );
        assert!(
            mid.contains("📊 上下文 84k/200k (42%)"),
            "context must show mid-turn: {}",
            mid
        );

        acc.card_state = CardState::Done;
        let final_card = acc.build_card().to_string();
        assert!(
            final_card.contains("🤖 opencode-go/deepseek-v4-flash"),
            "final: {}",
            final_card
        );
        assert!(
            final_card.contains("📊 上下文 84k/200k (42%)"),
            "final: {}",
            final_card
        );
    }

    /// While the card fits the component budget, successive flushes must
    /// ACCUMULATE — each build re-renders from the same start, so earlier
    /// reasoning/tools/text stay on the card (not just the latest delta).
    #[test]
    fn successive_builds_accumulate_without_splitting() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;

        acc.push_reasoning("先想想。");
        acc.push_text("第一条文本。");
        let (card, full) = acc.build_card_with_split();
        assert!(!full);
        assert!(card.to_string().contains("第一条文本"));
        assert!(card.to_string().contains("推理"));

        // More content arrives on the next poll.
        acc.push_tool(
            "call_1",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Completed,
                Some(serde_json::json!("ls")),
                Some("src"),
            ),
        );
        acc.push_text("第二条文本。");
        let (card2, full2) = acc.build_card_with_split();
        assert!(!full2);
        let text2 = card2.to_string();
        assert!(
            text2.contains("第一条文本") && text2.contains("第二条文本"),
            "content must accumulate, not only show the delta: {}",
            text2
        );
        assert!(text2.contains("推理"), "reasoning must persist");
        assert!(text2.contains("bash"), "tool must persist");
    }

    /// When a turn has too many parts to fit one card (Feishu component limit),
    /// the card splits: the first is finalized with a "to be continued" marker
    /// and a continuation card renders the remaining timeline.
    #[test]
    fn card_splits_into_continuation_when_over_component_limit() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        for i in 0..50 {
            acc.push_tool(
                &format!("call_{}", i),
                ToolPanel::for_test(&format!("tool{}", i), ToolStatus::Completed, None, None),
            );
        }
        acc.push_text("最后的结论。");

        let (card, full) = acc.build_card_with_split();
        assert!(full, "50 tools must exceed the component budget");
        let card_text = card.to_string();
        assert!(
            card_text.contains("部分完成，继续中"),
            "split card must show a partial header: {}",
            card_text
        );
        assert!(acc.render_from() > 0, "render_from must advance past the split");

        // The continuation holds the remaining content, nothing duplicated.
        let (rest, full2) = acc.build_card_with_split();
        assert!(!full2, "rest should fit: {:?}", rest);
        assert!(
            rest.to_string().contains("最后的结论。"),
            "conclusion must appear on a continuation"
        );
    }

    /// A tool panel that embeds File Contents contributes one extra `img`
    /// element per embedded image (`with_tool_at`, ADR-0076). The split estimate
    /// must charge them: otherwise a card whose real body crosses Feishu's
    /// component limit is sent and rejected (ErrCode 11310), which the fenced
    /// content fallback cannot fix.
    #[test]
    fn card_split_charges_embedded_image_components() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // 31 panels, each embedding ONE image: 31 × (4 + 1) = 155 components,
        // over the 150 budget, while the panels alone (31 × 4 = 124) would fit.
        // Only charging the images makes this split.
        for i in 0..31 {
            let mut panel = ToolPanel::for_test_with_files(&format!("tool{i}"), &[("shot.png", b"ABC")]);
            panel.set_file_delivery(
                0,
                FileDelivery::Embedded {
                    image_key: "img_x".into(),
                },
            );
            acc.push_tool(&format!("call_{i}"), panel);
        }

        let (_card, full) = acc.build_card_with_split();
        assert!(
            full,
            "the embedded images must push the card over the component budget"
        );
        assert!(acc.render_from() > 0, "render_from must advance past the split");
    }

    /// The File Content tracking block is part of the panel body (ADR-0076), so
    /// a panel whose tracking lines are large must be charged for them: a
    /// near-budget card splits instead of being rejected by Feishu on the
    /// JSON-size cap.
    #[test]
    fn card_split_charges_file_tracking_line_bytes() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // One panel whose file NAME alone is ~30KB: its record line pushes the
        // panel's estimate past MAX_CARD_JSON_CHARS, which the 400-byte panel
        // overhead alone would never do. A trailing item gives the splitter
        // somewhere to split to (it must keep at least one item per card).
        let long_name = "n".repeat(30_000);
        acc.push_tool(
            "call_read",
            ToolPanel::for_test_with_files("read", &[(&long_name, b"ABC")]),
        );
        acc.push_text("最后的结论。");

        let (_card, full) = acc.build_card_with_split();
        assert!(
            full,
            "the tracking line's bytes must count toward the size budget"
        );
    }

    /// The folded panel header's File Content marker (ADR-0076 amendment) is
    /// card JSON too: `panel_estimate` must charge its bytes, or a panel with a
    /// quote-heavy filename in the header would pass the size check while the
    /// serialized card exceeds Feishu's cap.
    #[test]
    fn panel_estimate_charges_the_header_file_marker() {
        let quotes = "\"".repeat(24);
        let files: Vec<(&str, &[u8])> = vec![(quotes.as_str(), &b"ABC"[..])];
        let mut with_files = ToolPanel::for_test_with_files("read", &files);
        // The marker exists only for a file the card does NOT show, so the file
        // must be delivered as a File Message (not left `Unresolved`, which
        // carries no marker).
        with_files.set_file_delivery(0, FileDelivery::SentAsFile);
        let without = ToolPanel::for_test("read", ToolStatus::Completed, None, None);
        let marker = crate::feishu::card::tool_render::file_header_marker_estimate(&with_files);
        assert!(marker > 0, "a file panel has a header marker");

        assert_eq!(
            panel_estimate(&with_files, None),
            panel_estimate(&without, None)
                + crate::feishu::card::tool_render::file_tracking_estimate(&with_files)
                + crate::feishu::card::tool_render::file_image_estimate(&with_files)
                + marker,
            "panel_estimate must charge the header marker's bytes"
        );
    }

    /// A `write`/`edit` panel's 「📂 打开」 button (ADR-0083 §8, #743) is card
    /// JSON too: `panel_estimate` charges its serialized bytes — exactly what
    /// renders, so a turn heavy on written files cannot pass the size check
    /// while the serialized card exceeds Feishu's cap. A panel with no usable
    /// path, or one rendered with no Session to route by, carries no button
    /// and charges nothing.
    #[test]
    fn panel_estimate_charges_the_open_button() {
        let written = write_panel("report.md", "hi", Some("written"));
        let button = crate::feishu::card::tool_render::tool_open_button_estimate(&written, Some("ses_1"));
        assert!(button > 0, "a written file's button has a byte cost");
        // The same panel with and without a Session differs by exactly the
        // button: the estimate charges what renders, no more.
        assert_eq!(
            panel_estimate(&written, Some("ses_1")),
            panel_estimate(&written, None) + button,
            "panel_estimate must charge the button's bytes"
        );
        let pathless =
            ToolPanel::for_test_file_edits("write", ToolStatus::Completed, None, Some("written"), Vec::new());
        assert_eq!(
            crate::feishu::card::tool_render::tool_open_button_estimate(&pathless, Some("ses_1")),
            0,
            "no usable path, no button, no charge"
        );
        assert_eq!(
            panel_estimate(&pathless, Some("ses_1")),
            panel_estimate(&pathless, None),
            "without a button the Session changes nothing"
        );
        assert_eq!(
            crate::feishu::card::tool_render::tool_open_button_estimate(&written, None),
            0,
            "no Session to route by, no button, no charge"
        );
    }

    /// A file `read` panel's 「📂 打开」 AND the note its clipped body appends
    /// (ADR-0083 §8 amendment, #770) are card JSON too: `panel_estimate`
    /// charges both — exactly what renders, so a clipped read cannot pass the
    /// split check while the serialized card carries bytes nothing counted.
    /// The Session-less panel renders neither, so it is charged neither.
    #[test]
    fn panel_estimate_charges_a_read_panels_button_and_note() {
        // A body well past the panel's own budget: the panel clips it, so the
        // note renders beside the button.
        let clipped = ToolPanel::for_test_read(
            ToolStatus::Completed,
            Some("/x/big.rs"),
            Some(&format!("Read file /x/big.rs, lines 1-1\n{}", "x".repeat(4_000))),
        );
        let button = crate::feishu::card::tool_render::tool_open_button_estimate(&clipped, Some("ses_1"));
        let note =
            crate::feishu::card::tool_render::preview_truncation_note_estimate(&clipped, Some("ses_1"));
        assert!(button > 0, "a file read's button has a byte cost");
        assert!(note > 0, "and its clipped body's note has one too");
        assert_eq!(
            panel_estimate(&clipped, Some("ses_1")),
            panel_estimate(&clipped, None) + button + note,
            "panel_estimate must charge the read panel's button and note"
        );

        // A body that fits carries no note: only the button is charged.
        let small = ToolPanel::for_test_read(
            ToolStatus::Completed,
            Some("/x/small.rs"),
            Some("Read file /x/small.rs, lines 1-1\n1: fn main() {}"),
        );
        let button = crate::feishu::card::tool_render::tool_open_button_estimate(&small, Some("ses_1"));
        assert_eq!(
            crate::feishu::card::tool_render::preview_truncation_note_estimate(&small, Some("ses_1")),
            0,
            "nothing was clipped, no note to charge"
        );
        assert_eq!(
            panel_estimate(&small, Some("ses_1")),
            panel_estimate(&small, None) + button,
            "the button alone is charged"
        );
    }

    /// #788: a `write` panel's Output section is the call's own `content`, not
    /// its one-line success sentence, so `panel_estimate` must charge those
    /// bytes — the raw input cap alone would leave up to `budget::TOOL_PANEL.max`
    /// uncharged, and a card of written files could exceed Feishu's size cap
    /// instead of splitting.
    #[test]
    fn panel_estimate_charges_a_write_panels_content_body() {
        let write = |content: &str| write_panel("big.rs", content, Some("Wrote file successfully."));
        let max = crate::feishu::card::budget::TOOL_PANEL.max;
        let long = write(&"x".repeat(max));
        let short = write("x");
        let body = crate::feishu::card::tool_render::panel_output_estimate(&long)
            - crate::feishu::card::tool_render::panel_output_estimate(&short);
        assert!(body >= max - 1, "the rendered content body is charged: {body}");
        assert!(
            panel_estimate(&long, None) - panel_estimate(&short, None) >= body,
            "panel_estimate must carry the content body's bytes"
        );
        // The Session adds only the button: the body charge is routing-neutral,
        // and a body at the cap renders no truncation note.
        assert_eq!(
            panel_estimate(&long, Some("ses_1")),
            panel_estimate(&long, None)
                + crate::feishu::card::tool_render::tool_open_button_estimate(&long, Some("ses_1")),
            "the content body is charged exactly once, whatever the Session"
        );
    }

    /// #788: a single `write` panel carries TWO preview sections — the file's
    /// content and the tool's trailing note — and a single panel cannot be
    /// split, so its worst case must fit Feishu's card budget on its own. The
    /// widest JSON escape (a control character, six bytes) in both sections is
    /// that worst case; the note's own cap is what keeps the pair inside the
    /// budget.
    #[test]
    fn a_write_panels_content_and_note_stay_under_the_card_budget() {
        let widest = "\u{1}";
        let panel = ToolPanel::for_test(
            "write",
            ToolStatus::Completed,
            Some(serde_json::json!({
                "filePath": "x.md",
                "content": widest.repeat(crate::feishu::card::budget::TOOL_PANEL.max * 2),
            })),
            Some(&format!(
                "Wrote file successfully.\n\n{}",
                widest.repeat(crate::feishu::card::budget::TOOL_PANEL.max),
            )),
        );
        let estimate = panel_estimate(&panel, Some("ses_1"));
        assert!(
            estimate < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "a lone panel cannot split, so its worst case must fit the budget: {estimate}"
        );
    }

    /// #792: a file-editing panel's diff body is capped in JSON-ESCAPED bytes
    /// (12,000, the worst character escaping to six), so a lone panel — which
    /// cannot be split — still fits the card budget even with a worst-case
    /// diff, and the bytes the clip note adds are charged beside the button.
    #[test]
    fn a_diff_panels_body_and_note_stay_under_the_card_budget() {
        let widest = "\u{1}".repeat(9_000);
        let panel = edit_panel("big.rs", &format!("@@ -1,1 +1,1 @@\n+{widest}\n"));
        let estimate = panel_estimate(&panel, Some("ses_1"));
        assert!(
            estimate < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "a lone panel cannot split, so its worst case must fit the budget: {estimate}"
        );
        // The clipped diff's note is charged with or without a Session: unlike
        // a `read` preview's note it promises no way-in, so it needs no button.
        let note = crate::feishu::card::tool_render::preview_truncation_note_estimate(&panel, Some("ses_1"));
        assert_eq!(
            note,
            crate::feishu::card::tool_render::DIFF_TRUNCATION_NOTE.len(),
            "the clipped diff's note is charged"
        );
        assert_eq!(
            crate::feishu::card::tool_render::preview_truncation_note_estimate(&panel, None),
            note,
            "and it is charged on a routeless panel too"
        );
        let button = crate::feishu::card::tool_render::tool_open_button_estimate(&panel, Some("ses_1"));
        assert_eq!(
            panel_estimate(&panel, Some("ses_1")),
            panel_estimate(&panel, None) + button,
            "the Session adds only the button, never a second note"
        );
        // The built card serializes under Feishu's own cap.
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.set_session("ses_1");
        acc.push_tool("call_edit", panel);
        let card = acc.build_card().to_string();
        assert!(
            card.len() < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the rendered card fits: {}",
            card.len()
        );
    }

    /// #792 review: the diff byte cap covers the dynamic FENCE, not just the
    /// body. A hunk carrying one long backtick run would otherwise clip at
    /// 12 KB of body and then demand ~24 KB of fence — ~36 KB for a lone
    /// panel, past both the card estimate ceiling and Feishu's hard limit,
    /// and a panel cannot split away from itself.
    #[test]
    fn a_backtick_diff_body_and_its_fence_stay_under_the_card_budget() {
        let diff = format!(
            "Index: src/main.rs\n--- src/main.rs\n+++ src/main.rs\n@@ -1,1 +1,1 @@\n+{}\n",
            "`".repeat(25_000)
        );
        let panel = edit_panel("src/main.rs", &diff);
        let estimate = panel_estimate(&panel, Some("ses_1"));
        assert!(
            estimate < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the fence is inside the cap, not beside it: {estimate}"
        );
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.set_session("ses_1");
        acc.push_tool("call_edit", panel);
        let card = acc.build_card().to_string();
        assert!(
            card.len() < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the rendered card fits: {}",
            card.len()
        );
    }

    /// The folded header's file detail (ADR-0083 §8 amendment, #766) is card
    /// JSON too: `panel_estimate` charges its serialized bytes, so dropping the
    /// term would let a near-budget card omit what the header renders. The two
    /// panels carry the SAME input and output — only the tool name differs, and
    /// `panel_estimate` does not read it — so the difference is exactly the
    /// detail's charge.
    #[test]
    fn panel_estimate_charges_the_header_file_detail() {
        let named = write_panel("a \"quoted\".md", "", Some("ok"));
        let anonymous = ToolPanel::for_test(
            "bash",
            ToolStatus::Completed,
            Some(serde_json::json!({"filePath": "a \"quoted\".md"})),
            Some("ok"),
        );
        let detail = crate::feishu::card::tool_render::panel_file_detail_estimate(&named);
        assert!(detail > 0, "a named file's header detail has a byte cost");
        assert_eq!(
            crate::feishu::card::tool_render::panel_file_detail_estimate(&anonymous),
            0,
            "a tool that names no file charges no detail"
        );
        let input = named
            .input()
            .map(|input| input.to_string())
            .map(|input| first_n_chars_bytes(&input, 400))
            .unwrap_or(0);
        let expected = 400
            + input
            + crate::feishu::card::tool_render::panel_output_estimate(&named)
            + crate::feishu::card::tool_render::file_tracking_estimate(&named)
            + crate::feishu::card::tool_render::file_image_estimate(&named)
            + crate::feishu::card::tool_render::file_header_marker_estimate(&named)
            + detail
            + crate::feishu::card::tool_render::panel_target_detail_estimate(&named)
            + crate::feishu::card::tool_render::tool_open_button_estimate(&named, None)
            + crate::feishu::card::tool_render::preview_truncation_note_estimate(&named, None);
        assert_eq!(
            panel_estimate(&named, None),
            expected,
            "panel_estimate includes the header detail's bytes exactly"
        );
    }

    /// A turn with many `write` calls stays within the card's element budget
    /// (#743): each button is one more component, so 35 tiny panels fit
    /// without their buttons (35 × 4 = 140) but split with them (35 × 5 =
    /// 175) — and every card the split produces fits both the element and
    /// the size budget.
    #[test]
    fn card_splits_on_the_open_button_component_cost() {
        fn written_turn(session: Option<&str>) -> StreamAccumulator {
            let mut acc = StreamAccumulator::new("test");
            acc.card_state = CardState::Done;
            if let Some(session) = session {
                acc.set_session(session);
            }
            for i in 0..35 {
                acc.push_tool(
                    &format!("call_{i}"),
                    write_panel(&format!("r{i}.md"), "", Some("ok")),
                );
            }
            acc
        }
        // Without a Session no button renders: 35 × 4 components fit one card.
        let mut plain = written_turn(None);
        let (card, full) = plain.build_card_with_split();
        assert!(!full, "35 button-less panels fit one card");
        assert_eq!(
            card["body"]["elements"].as_array().unwrap().len(),
            35,
            "one element per panel and nothing else"
        );

        // With a Session each panel carries its button: the estimate must
        // split, and every card stays within both budgets.
        let mut acc = written_turn(Some("ses_1"));
        let mut cards = Vec::new();
        let mut full = true;
        while full {
            let (card, f) = acc.build_card_with_split();
            full = f;
            cards.push(card);
        }
        assert!(cards.len() >= 2, "35 buttoned panels must split: {}", cards.len());
        for (i, card) in cards.iter().enumerate() {
            let elements = card["body"]["elements"].as_array().unwrap().len();
            assert!(
                elements <= crate::feishu::card::MAX_CARD_COMPONENTS,
                "card {i} exceeds the element budget: {elements}"
            );
            let bytes = serde_json::to_string(card).unwrap().len();
            assert!(
                bytes < crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
                "card {i} exceeds Feishu's 30KB card limit: {bytes} bytes"
            );
        }
    }

    /// The tracking-line estimate must charge the JSON-ESCAPED bytes, not the
    /// raw UTF-8 length: the panel body is embedded in the card's JSON `content`
    /// string, where each `"` becomes `\"`. A 16,000-quote filename is ~16KB raw
    /// (under the 25KB budget, so a raw estimate would not split) but ~32KB
    /// escaped (over it), so only an escaping-aware estimate splits the card
    /// before Feishu rejects it on size — which the fenced content fallback
    /// cannot repair.
    #[test]
    fn card_split_charges_escaped_tracking_line_bytes() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        let quotes = "\"".repeat(16_000);
        acc.push_tool(
            "call_read",
            ToolPanel::for_test_with_files("read", &[(&quotes, b"ABC")]),
        );
        acc.push_text("最后的结论。");

        let (_card, full) = acc.build_card_with_split();
        assert!(
            full,
            "the tracking line's ESCAPED bytes must count toward the size budget"
        );
        assert!(acc.render_from() > 0, "render_from must advance past the split");
    }

    /// A panel's embedded images emit one `img` element each (ADR-0076), and
    /// each element carries a short file-name `title` — serialized into
    /// the card's JSON. The split estimate must charge those bytes: a panel of
    /// many embedded images whose images the estimate ignores can cross
    /// Feishu's JSON-size cap while staying under the component budget, and
    /// Feishu rejects the card instead of the renderer splitting it (the fenced
    /// content fallback cannot repair a size rejection).
    #[test]
    fn card_split_charges_embedded_image_bytes() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // ONE panel embedding 80 images with ~150-char names: the `img` elements
        // serialize to ~13 KB, and together with the tracking lines the panel
        // crosses MAX_CARD_JSON_CHARS, while the component count (1 panel + 80
        // images = 81) stays under the 150 budget — so charging the image bytes
        // is what makes this split. The tracking lines share the names but stay
        // well under the budget on their own, so the assert below pins the
        // images as the decisive charge.
        let names: Vec<String> = (0..80).map(|i| format!("{i:0>3}_{}", "n".repeat(150))).collect();
        let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"ABC"[..])).collect();
        let mut panel = ToolPanel::for_test_with_files("read", &files);
        for i in 0..names.len() {
            panel.set_file_delivery(
                i,
                FileDelivery::Embedded {
                    image_key: format!("img_{i}"),
                },
            );
        }
        let with_images = panel_estimate(&panel, None);
        let image_bytes = crate::feishu::card::tool_render::file_image_estimate(&panel);
        assert!(
            with_images - image_bytes < crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the tracking lines alone must fit, or the test does not isolate the image bytes"
        );
        assert!(
            with_images > crate::feishu::card::MAX_CARD_JSON_CHARS,
            "the embedded images' serialized bytes must push the panel over the size budget"
        );
        acc.push_tool("call_read", panel);
        acc.push_text("最后的结论。");

        let (_card, full) = acc.build_card_with_split();
        assert!(
            full,
            "the embedded images' serialized bytes must count toward the size budget"
        );
        assert!(acc.render_from() > 0, "render_from must advance past the split");
    }

    /// A resolved delivery attaches by content hash, not by position (ADR-0076):
    /// a panel the transcript replaced while the resolution was in flight must
    /// not have a different file at that index marked with the stale delivery.
    #[test]
    fn stale_file_resolve_does_not_mark_a_different_file() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.push_tool(
            "call_read",
            ToolPanel::for_test_with_files("read", &[("shot.png", b"ABC")]),
        );

        // A resolve whose hash no longer matches the panel's file is ignored.
        let other = FileContent::decode(
            "data:image/png;base64,T1RIRVI=",
            Some("image/png"),
            Some("shot.png"),
        )
        .unwrap();
        let stale_hash = file_content_hash(&other, b"OTHER");
        acc.set_file_delivery("call_read", 0, stale_hash, &FileDelivery::SentAsFile);
        acc.set_file_delivery("call_read", 0, stale_hash, &FileDelivery::Undelivered);
        assert_eq!(
            acc.tools().get("call_read").unwrap().files()[0].delivery,
            FileDelivery::Unresolved,
            "a stale hash must not mark the panel's file"
        );

        // The matching hash attaches as before.
        let live =
            FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some("shot.png")).unwrap();
        let live_hash = file_content_hash(&live, b"ABC");
        acc.set_file_delivery(
            "call_read",
            0,
            live_hash,
            &FileDelivery::Embedded {
                image_key: "img_live".into(),
            },
        );
        assert_eq!(
            acc.tools().get("call_read").unwrap().files()[0].delivery,
            FileDelivery::Embedded {
                image_key: "img_live".into()
            }
        );
    }

    /// Feishu rejects cards whose serialized body approaches 30KB (documented
    /// limit; a real 44KB card fails with 230099 / "create universal card
    /// fail"). A turn heavy on tool panels must split on the JSON-size budget —
    /// not just the component count — so every card stays under the cap.
    #[test]
    fn card_splits_on_json_size_budget() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // Each full-size tool panel serializes to ~3.4KB; 12 of them (~41KB of
        // body) exceed MAX_CARD_JSON_CHARS but not MAX_CARD_COMPONENTS, so only
        // the size budget can catch the overflow.
        let big_output = "o".repeat(crate::feishu::card::budget::TOOL_PANEL.max);
        for i in 0..12 {
            acc.push_tool(
                &format!("call_{}", i),
                ToolPanel::for_test(
                    &format!("tool{}", i),
                    ToolStatus::Completed,
                    Some(serde_json::json!("in")),
                    Some(&big_output),
                ),
            );
        }
        acc.push_text("最后的结论。");

        let mut cards = Vec::new();
        let mut full = true;
        while full {
            let (card, f) = acc.build_card_with_split();
            full = f;
            cards.push(card);
        }
        assert!(cards.len() >= 2, "12 big panels must split: {}", cards.len());
        for (i, card) in cards.iter().enumerate() {
            let bytes = serde_json::to_string(card).unwrap().len();
            assert!(
                bytes < crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
                "card {} exceeds Feishu's 30KB card limit: {} bytes",
                i,
                bytes
            );
        }
        let last = cards.last().unwrap();
        assert!(
            last.to_string().contains("最后的结论。"),
            "conclusion must survive on a continuation: {}",
            last
        );
    }

    /// The size budget is measured in UTF-8 BYTES, not characters: a CJK panel
    /// is ~3 bytes per char, so a card that "fits" by char count can still blow
    /// past Feishu's byte limit. A card heavy on Chinese tool output must split
    /// on the byte budget.
    #[test]
    fn card_splits_on_byte_budget_for_multibyte_content() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // 7 panels of Chinese output: the CHAR estimate is 7 * ~3.4K = ~23.8K
        // chars (fits under MAX_CARD_JSON_CHARS), but the BYTE estimate is
        // 7 * ~9.4K = ~66K bytes (way over) — a char-counted estimate would
        // wrongly ship one ~66KB card and Feishu would reject it.
        let cjk_output = "中".repeat(crate::feishu::card::budget::TOOL_PANEL.max);
        for i in 0..7 {
            acc.push_tool(
                &format!("call_{}", i),
                ToolPanel::for_test(
                    &format!("tool{}", i),
                    ToolStatus::Completed,
                    Some(serde_json::json!("入参")),
                    Some(&cjk_output),
                ),
            );
        }
        acc.push_text("最后的结论。");

        let mut cards = Vec::new();
        let mut full = true;
        while full {
            let (card, f) = acc.build_card_with_split();
            full = f;
            cards.push(card);
        }
        assert!(
            cards.len() >= 2,
            "CJK panels must split on bytes: {}",
            cards.len()
        );
        for (i, card) in cards.iter().enumerate() {
            let bytes = serde_json::to_string(card).unwrap().len();
            assert!(
                bytes < crate::feishu::card::FEISHU_CARD_LIMIT_BYTES,
                "card {} exceeds Feishu's 30KB card limit: {} bytes",
                i,
                bytes
            );
        }
    }

    /// A long answer flows across continuation cards instead of being truncated
    /// to a preview (there is no plain-text fallback anymore). Text is chunked
    /// at push time so the split lands between chunks, and every chunk renders.
    #[test]
    fn long_text_splits_across_continuation_cards() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        let long = "很长的回答。".repeat(2000); // 12_000 chars > one card budget
        acc.push_text(&long);

        // First card: text-budget split marks it "to be continued".
        let (card, full) = acc.build_card_with_split();
        assert!(full, "long text must split past one card's budget");
        assert!(
            card.to_string().contains("部分完成，继续中"),
            "split card must show the partial header: {}",
            card
        );
        assert!(acc.render_from() > 0, "render_from must advance");

        // The continuation carries the tail; between them all text is present.
        let (rest, full2) = acc.build_card_with_split();
        assert!(!full2, "tail should fit: {:?}", rest);
        let card_text = card.to_string();
        let rest_text = rest.to_string();
        let joined_len =
            card_text.chars().filter(|c| *c != '"').count() + rest_text.chars().filter(|c| *c != '"').count();
        assert!(
            joined_len >= long.chars().count(),
            "all text must survive the split (card={} rest={} long={})",
            card_text.len(),
            rest_text.len(),
            long.chars().count()
        );
        assert!(
            rest_text.contains("很长的回答。"),
            "tail text must appear on the continuation: {}",
            rest_text
        );
    }

    /// Issue #1096: a part that grows AFTER its card was finalized starts a
    /// fresh entry on the continuation, with no push-time lead. The card
    /// boundary itself must re-open the fence the previous card's tail left
    /// open, or the continuation renders its code as prose.
    #[test]
    fn a_fence_reopens_when_a_part_grows_after_its_card_was_finalized() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Streaming;
        acc.push_text("说明\n```python\nprint(<before>)\n");
        // The card holding the part finalized and handed every entry off; the
        // part then keeps streaming onto the continuation.
        let boundary = acc.timeline().len();
        acc.test_set_render_from(boundary);
        acc.push_text("print(<after>)\n```\n后的 <文字>");

        let (card, _) = acc.build_card_with_split();
        let elements = card["body"]["elements"].as_array().unwrap();
        let continuation = elements
            .iter()
            .filter_map(|element| element["content"].as_str())
            .find(|content| content.contains("after"))
            .expect("the continuation renders");
        assert!(
            continuation.starts_with("```\nprint(<after>)"),
            "the continuation starts bare: {continuation:?}"
        );
        assert!(
            continuation.contains("&#60;文字>"),
            "prose swallowed into code: {continuation:?}"
        );
    }

    /// Issue #1096, the interleaved shape: the continuation card can begin
    /// with another part's panel (a clamped later arrival), so the part's
    /// reopened text is not the card's first item. The lead is derived from the
    /// part's own previous text, not from the adjacent item.
    #[test]
    fn a_fence_reopens_when_a_panel_sits_between_the_parts_split_text() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Streaming;
        let source = PartSource::at(MessageId::new("msg_1096"), 0);
        acc.push_text_at_key(
            Some(1_000),
            Some(1_000),
            Some(source.clone()),
            "说明\n```python\nprint(<before>)\n",
            None,
        );
        let boundary = acc.timeline().len();
        acc.test_set_render_from(boundary);
        // The panel reaches the live slice first; the part then continues after
        // it, so the card starts with the panel.
        acc.push_reasoning_at_key(Some(2_000), Some(2_000), None, "想一想", None);
        acc.push_text_at_key(
            Some(3_000),
            Some(3_000),
            Some(source),
            "print(<after>)\n```\n后的 <文字>",
            None,
        );

        let (card, _) = acc.build_card_with_split();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert_eq!(
            element::tag(&elements[0]),
            Some(ElementTag::Panel),
            "the arrangement the test pins: the panel is the card's first item"
        );
        let continuation = elements
            .iter()
            .filter_map(|element| element["content"].as_str())
            .find(|content| content.contains("after"))
            .expect("the continuation renders");
        assert!(
            continuation.starts_with("```\nprint(<after>)"),
            "the interleaved continuation starts bare: {continuation:?}"
        );
        assert!(
            continuation.contains("&#60;文字>"),
            "prose swallowed into code: {continuation:?}"
        );
    }

    /// Issue #1096, the preceding-text shape (Codex gate round 1): the
    /// continuation card starts with ANOTHER part's text, so `pending` is
    /// non-empty when the split part resumes. The pending blob is neutral, so
    /// the part's own construct must still be re-opened at the junction.
    #[test]
    fn a_fence_reopens_after_another_parts_text_on_the_continuation_card() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Streaming;
        let split = PartSource::at(MessageId::new("msg_1096"), 0);
        let other = PartSource::at(MessageId::new("msg_1096"), 1);
        acc.push_text_at_key(
            Some(1_000),
            Some(1_000),
            Some(split.clone()),
            "说明\n```python\nprint(<before>)\n",
            None,
        );
        let boundary = acc.timeline().len();
        acc.test_set_render_from(boundary);
        // Another part's text reaches the live slice first; the split part
        // resumes after it, in the same pending markdown run.
        acc.push_text_at_key(
            Some(2_000),
            Some(2_000),
            Some(other),
            "另一个部分的说明。\n",
            None,
        );
        acc.push_text_at_key(
            Some(3_000),
            Some(3_000),
            Some(split),
            "print(<after>)\n```\n后的 <文字>",
            None,
        );

        let (card, _) = acc.build_card_with_split();
        let continuation = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|element| element["content"].as_str())
            .find(|content| content.contains("after"))
            .expect("the continuation renders");
        assert!(
            continuation.contains("```\nprint(<after>)"),
            "the continuation lost its re-opened fence: {continuation:?}"
        );
        assert!(
            continuation.contains("&#60;文字>"),
            "prose swallowed into code: {continuation:?}"
        );
    }

    /// Issue #1096: the whole-card fenced fallback (#886) renders every
    /// markdown element as code, so a synthetic lead must not ride it — the
    /// opener would show up literally inside the fallback block.
    #[test]
    fn the_fenced_fallback_renders_no_synthetic_lead() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Streaming;
        acc.push_text_at_key(
            Some(1_000),
            Some(1_000),
            None,
            "print(1)\n",
            Some("```\n".to_string()),
        );
        assert!(acc.advance_card_fallback(), "the card falls back to fenced");
        let card = acc.build_card();
        let content = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|element| element["content"].as_str())
            .find(|content| content.contains("print(1)"))
            .expect("the text renders");
        assert_eq!(
            content, "```\nprint(1)\n\n```",
            "the lead must not ride the fallback: {content:?}"
        );
    }

    /// The yielded-refresh guard (ADR-0060, ticket #419): `build_card_unsplit`
    /// renders the whole live slice — tail included — on the tracked card and
    /// leaves `render_from` untouched, so a ledger-only change can never
    /// finalize the card and owe a continuation, even when the estimate
    /// crosses the split budget.
    #[test]
    fn build_card_unsplit_keeps_the_whole_slice_on_one_card() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Waiting;
        acc.set_ledger(
            vec![TaskLedgerRow {
                kind: TaskKind::Shell,
                render_elapsed: true,
                child_job: None,
                label: Some("npm run build".into()),
                started_at: None,
                unconfirmed: false,
                activity: None,

                output: None,
            }],
            0,
            LedgerCadence::Minute,
        );
        acc.push_text(&"很长的回答。".repeat(2000)); // over one card's budget

        // The normal build finalizes this slice and advances the boundary.
        let (finalized, full) = acc.build_card_with_split();
        assert!(full, "the oversized slice must split");
        let boundary = acc.render_from();
        assert!(boundary > 0, "the split advances the boundary");
        assert!(
            finalized.to_string().contains("部分完成，继续中"),
            "the split card finalizes: {finalized}"
        );

        // The unsplit build keeps the remainder AND the tail on the tracked
        // card, with the boundary untouched: nothing is owed a continuation.
        let unsplit = acc.build_card_unsplit();
        assert!(!unsplit.full, "an unsplit build never finalizes");
        assert_eq!(acc.render_from(), boundary, "the boundary is untouched");
        let text = unsplit.card.to_string();
        assert!(
            !text.contains("部分完成，继续中"),
            "the card keeps its own header: {}",
            unsplit.card
        );
        assert!(
            text.contains("⏳ 后台任务（1）") && text.contains("npm run build"),
            "the ledger tail rides the unsplit card: {}",
            unsplit.card
        );
    }

    /// Spec #588 / #590: the cleanup button rides the ledger section of a
    /// WAITING card carrying ≥1 unconfirmed row — one section-level element
    /// right below the ledger panel — and is absent for a confirmed-only
    /// ledger, a card without a session id, and every non-waiting state (a live
    /// card stays click-free).
    #[test]
    fn the_cleanup_button_rides_a_waiting_card_with_unconfirmed_rows_only() {
        let row = |unconfirmed: bool| TaskLedgerRow {
            kind: TaskKind::Shell,
            render_elapsed: true,
            child_job: None,
            label: Some("npm run build".into()),
            started_at: None,
            unconfirmed,
            activity: None,

            output: None,
        };
        let cleanup_element = |card: &serde_json::Value| {
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .position(|el| el["value"]["action"] == "cleanup")
        };
        let build = |state: CardState, session: Option<&str>, unconfirmed: bool| {
            let mut acc = StreamAccumulator::new("test");
            acc.card_state = state;
            acc.session_id = session.map(str::to_string);
            acc.set_ledger(vec![row(unconfirmed)], 0, LedgerCadence::Minute);
            acc.build_card_unsplit().card
        };

        let waiting = build(CardState::Waiting, Some("ses_1"), true);
        let button = cleanup_element(&waiting).expect("the waiting card offers the cleanup button");
        let ledger = waiting["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .position(|el| el["element_id"] == "task_ledger")
            .expect("the ledger panel");
        assert!(
            button > ledger,
            "the button sits below the ledger section: {waiting}"
        );
        assert_eq!(
            waiting["body"]["elements"][button]["value"]["session_id"], "ses_1",
            "the click names the session it clears"
        );

        assert!(
            cleanup_element(&build(CardState::Waiting, Some("ses_1"), false)).is_none(),
            "no unconfirmed row, no button"
        );
        assert!(
            cleanup_element(&build(CardState::Waiting, None, true)).is_none(),
            "no session id, no actionable button"
        );
        assert!(
            cleanup_element(&build(CardState::Streaming, Some("ses_1"), true)).is_none(),
            "a live card stays click-free: the cleanup lives on the wait's home only"
        );
    }

    /// The ledger's clock records what the card last rendered — each row's
    /// elapsed in whole seconds — and each path compares it at its own cadence
    /// (ADR-0060, #423): two reads inside one rendered second owe nothing
    /// either way; the yielded path (whole seconds) owes the moment a rendered
    /// second moves, while the live path (whole minutes) waits for the minute
    /// and so gains no per-render clock churn.
    #[test]
    fn the_ledger_clock_owes_a_flush_at_each_paths_cadence() {
        let start = 1_800_000_000_000;
        let rows = || {
            vec![TaskLedgerRow {
                kind: TaskKind::Shell,
                render_elapsed: true,
                child_job: None,
                label: Some("npm run build".into()),
                started_at: Some(start),
                unconfirmed: false,
                activity: None,

                output: None,
            }]
        };
        let cadence = |acc: &mut StreamAccumulator, at: i64, cadence| acc.set_ledger(rows(), at, cadence);
        let mut acc = StreamAccumulator::new("test");

        // The first read is a membership change (empty -> one row).
        assert!(cadence(&mut acc, start, LedgerCadence::Minute));
        // Two reads inside one rendered second owe nothing, either cadence.
        assert!(!cadence(&mut acc, start + 999, LedgerCadence::Second));
        assert!(!cadence(&mut acc, start + 999, LedgerCadence::Minute));
        // A rendered second moving owes the yielded PATCH, not the live one.
        assert!(cadence(&mut acc, start + 1_000, LedgerCadence::Second));
        assert!(!cadence(&mut acc, start + 1_000, LedgerCadence::Minute));
        // The seconds inside the minute keep owing on the yielded path and
        // never on the live one...
        for secs in [2_000, 30_000, 59_000] {
            assert!(cadence(&mut acc, start + secs, LedgerCadence::Second));
            assert!(!cadence(&mut acc, start + secs, LedgerCadence::Minute));
        }
        // ...until the whole minute turns, which owes the live flush too.
        assert!(cadence(&mut acc, start + 60_000, LedgerCadence::Minute));
        // A retired task is a membership change on both paths: the row leaves.
        assert!(acc.set_ledger(Vec::new(), start + 61_000, LedgerCadence::Minute));
        assert!(acc.set_ledger(rows(), start + 61_000, LedgerCadence::Second));
        // The same read repeated never owes one, on either cadence.
        assert!(!cadence(&mut acc, start + 61_500, LedgerCadence::Minute));
        assert!(!cadence(&mut acc, start + 61_500, LedgerCadence::Second));
    }

    /// Spec #588 / #592: the output window's cutoff is a rendered clock — a
    /// re-read inside the minute the label shows owes nothing, a crossing
    /// minute owes its flush through the CLOCK half only (a silent shell's
    /// window must not renew the renderer's idle bound, #457), and different
    /// tail text is a rendered-fact change on the row half.
    #[test]
    fn the_windows_cutoff_owes_only_a_clock_flush() {
        let start = 1_800_000_000_000;
        let row = |captured_ms: i64, text: &str| TaskLedgerRow {
            kind: TaskKind::Shell,
            render_elapsed: true,
            child_job: None,
            label: Some("npm run build".into()),
            started_at: None,
            unconfirmed: false,
            activity: None,
            output: Some(crate::backend::ShellOutputWindow {
                text: text.into(),
                clipped: false,
                captured_ms,
            }),
        };
        let mut acc = StreamAccumulator::new("test");
        assert!(
            acc.set_ledger_change(vec![row(start, "a")], start, LedgerCadence::Minute)
                .owes()
        );

        let change = acc.set_ledger_change(
            vec![row(start + 30_000, "a")],
            start + 30_000,
            LedgerCadence::Minute,
        );
        assert!(
            !change.owes() && !change.rows && !change.clock,
            "a re-read inside the label's minute moved nothing: {change:?}"
        );

        let change = acc.set_ledger_change(
            vec![row(start + 60_000, "a")],
            start + 60_000,
            LedgerCadence::Minute,
        );
        assert!(
            change.clock && !change.rows,
            "the cutoff crossing a minute is a clock-only flush: {change:?}"
        );

        let change = acc.set_ledger_change(
            vec![row(start + 60_000, "b")],
            start + 60_000,
            LedgerCadence::Minute,
        );
        assert!(
            change.rows && !change.clock,
            "different tail text is a row change: {change:?}"
        );
    }

    /// #457: the live render's idle-bound renewal reads the ledger's `rows`
    /// half only. A silent task's rendered elapsed/age crossing a whole minute
    /// is clock churn — it owes the flush but must not renew the bound, or the
    /// card of a run that stopped producing would stay live forever.
    #[test]
    fn a_ledger_clock_turn_is_not_progress() {
        let start = 1_800_000_000_000;
        let rows = || {
            vec![TaskLedgerRow {
                kind: TaskKind::Shell,
                render_elapsed: true,
                child_job: None,
                label: Some("npm run build".into()),
                started_at: Some(start),
                unconfirmed: false,
                activity: None,

                output: None,
            }]
        };
        let mut acc = StreamAccumulator::new("test");
        // The first read is a membership change: progress.
        let first = acc.set_ledger_change(rows(), start, LedgerCadence::Minute);
        assert!(first.rows, "membership is progress");
        // The rendered minute turns with the same rows: clock only.
        let minute = acc.set_ledger_change(rows(), start + 60_000, LedgerCadence::Minute);
        assert!(!minute.rows, "a ticking elapsed is not progress");
        assert!(minute.clock && minute.owes(), "it still owes the live flush");
        // A visible fact moving is progress again.
        let mut relabelled = rows();
        relabelled[0].label = Some("npm run test".into());
        let moved = acc.set_ledger_change(relabelled, start + 60_000, LedgerCadence::Minute);
        assert!(moved.rows, "a visible fact is progress");
    }

    /// The flush decision reads the RENDERED row, not the gathered liveness's
    /// hidden timestamps (spec #501): a child's newest-part time moving inside
    /// the rendered second the card already shows owes nothing, while a
    /// rendered second turning — or the fragment's words changing — owes the
    /// PATCH. The freshest timestamps are stored either way, so the next age
    /// counts from the latest read, never from a stale accepted one.
    #[test]
    fn a_hidden_activity_timestamp_inside_the_rendered_second_owes_nothing() {
        let start = 1_800_000_000_000;
        let row = |activity: TaskLiveness| {
            vec![TaskLedgerRow {
                kind: TaskKind::Subagent,
                render_elapsed: false,
                child_job: None,
                label: Some("review the diff".into()),
                // No elapsed: the activity age is the card's only rendered
                // number, so each assertion isolates it.
                started_at: None,
                unconfirmed: false,
                activity: Some(activity),

                output: None,
            }]
        };
        let thinking = |last_activity_ms: i64| TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Phase(crate::backend::Phase::Waiting),
            last_activity_ms: Some(last_activity_ms),
            wait: None,
        };
        let mut acc = StreamAccumulator::new("test");

        // The first read is a membership change (empty -> one row).
        assert!(acc.set_ledger(row(thinking(start)), start, LedgerCadence::Second));
        // A new child part 400 ms later: the fragment still renders `waiting 0s`,
        // so no PATCH — and the fresh timestamp IS stored.
        assert!(!acc.set_ledger(row(thinking(start + 400)), start + 400, LedgerCadence::Second));
        assert_eq!(
            acc.ledger[0].activity.as_ref().unwrap().last_activity_ms,
            Some(start + 400),
            "the fresh timestamp is stored without a PATCH"
        );
        // The rendered second turns: 0s -> 1s, which owes.
        assert!(acc.set_ledger(row(thinking(start + 400)), start + 1_400, LedgerCadence::Second));
        // A shape change at the same instant owes too: the phase word...
        let replying = |at: i64| TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Phase(crate::backend::Phase::Responding),
            last_activity_ms: Some(at),
            wait: None,
        };
        assert!(acc.set_ledger(row(replying(start + 1_400)), start + 1_400, LedgerCadence::Second));
        // ...and a wait joining an otherwise identical fragment.
        let mut waiting = row(replying(start + 1_400));
        waiting[0].activity.as_mut().unwrap().wait = Some(crate::feishu::card::AwaitingAction::Permission);
        assert!(acc.set_ledger(waiting, start + 1_400, LedgerCadence::Second));
    }

    /// The LIVE path's flush rule (spec #501, ticket #504): the activity age
    /// grows by whole seconds on every render, but the live card compares its
    /// clock at whole minutes, so the seconds alone never owe a PATCH — only
    /// the age's minute turning does (the same gate a shell row's elapsed has).
    /// A typed liveness change — a tool switch, a wait joining the fragment,
    /// the gather establishing or losing the child — is a rendered change and
    /// owes its flush at once, inside the same minute.
    #[test]
    fn live_ledger_activity_seconds_never_owe_but_typed_changes_do() {
        let start = 1_800_000_000_000;
        let row = |activity: Option<TaskLiveness>| {
            vec![TaskLedgerRow {
                kind: TaskKind::Subagent,
                render_elapsed: false,
                child_job: None,
                label: Some("review the diff".into()),
                // No elapsed: the activity age is the card's only rendered
                // number, so each assertion isolates it.
                started_at: None,
                unconfirmed: false,
                activity,
                output: None,
            }]
        };
        let tool = |name: &str, wait: Option<crate::feishu::card::AwaitingAction>| TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Tool {
                name: name.into(),
                started_at: Some(start),
            },
            last_activity_ms: Some(start),
            wait,
        };
        let mut acc = StreamAccumulator::new("test");

        // The first read: the row arrives before its child is established.
        assert!(acc.set_ledger(row(None), start, LedgerCadence::Minute));
        // The gather establishes the child's running tool: a typed change owes.
        assert!(acc.set_ledger(row(Some(tool("bash", None))), start, LedgerCadence::Minute));
        // The age grows through the rendered minute: the live card's gate
        // never owes a PATCH for the seconds alone.
        assert!(!acc.set_ledger(
            row(Some(tool("bash", None))),
            start + 30_000,
            LedgerCadence::Minute
        ));
        // The age's whole minute turning owes — the same gate as the elapsed.
        assert!(acc.set_ledger(
            row(Some(tool("bash", None))),
            start + 60_000,
            LedgerCadence::Minute
        ));
        // A typed change inside the same minute owes at once: the tool switches…
        assert!(acc.set_ledger(
            row(Some(tool("edit", None))),
            start + 60_100,
            LedgerCadence::Minute
        ));
        // …a wait joins the otherwise identical fragment…
        assert!(acc.set_ledger(
            row(Some(tool(
                "edit",
                Some(crate::feishu::card::AwaitingAction::Permission)
            ))),
            start + 60_200,
            LedgerCadence::Minute
        ));
        // …the wait leaves again — a rendered change like the wait joining…
        assert!(acc.set_ledger(
            row(Some(tool("edit", None))),
            start + 60_300,
            LedgerCadence::Minute
        ));
        // …and the gather losing the child renders the bare row again.
        assert!(acc.set_ledger(row(None), start + 60_400, LedgerCadence::Minute));
    }

    /// ADR-0118: a job-sourced row takes its neutral label from the task (the
    /// read carries no tool part keyed by the job id), renders the job's own
    /// kind, and a **Child Job** carries its owner marker — both the resolved
    /// label and the neutral fallback.
    #[test]
    fn a_job_rows_label_and_child_marker_come_from_the_task() {
        let start = 1_800_000_000_000;
        let job = |id: &str, kind: &str, label: &str, child: bool, owner: Option<&str>| BackgroundTask {
            tool: ToolIdentity {
                name: kind.into(),
                call_id: id.into(),
            },
            started_at: Some(start),
            job_id: Some(id.into()),
            job_sourced: true,
            label: Some(label.into()),
            owner_label: owner.map(str::to_string),
            child_job: child,
            ..Default::default()
        };
        let owner = BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            child_id: Some("ses_child".into()),
            started_at: Some(start - 1_000),
            label: Some("review the diff".into()),
            ..Default::default()
        };
        let transcript = SessionTranscript::default().with_background_tasks(vec![
            owner,
            job("job_cc", "codemode", "const answer = 42", false, None),
            job(
                "job_img",
                "image",
                "/work/out/apple",
                true,
                Some("review the diff"),
            ),
            job("job_orphan", "video", "/tmp/orphan.mp4", true, None),
        ]);

        let mut acc = StreamAccumulator::new("test");
        acc.set_ledger_from_read(
            &transcript,
            &HashMap::new(),
            &HashSet::new(),
            start,
            LedgerCadence::Minute,
        );
        let kinds: Vec<TaskKind> = acc.ledger.iter().map(|row| row.kind).collect();
        assert_eq!(
            kinds,
            [
                TaskKind::Subagent,
                TaskKind::CodeMode,
                TaskKind::Image,
                TaskKind::Video
            ],
            "the job's own kind is the row's type word"
        );
        assert_eq!(
            acc.ledger[1].label.as_deref(),
            Some("const answer = 42"),
            "the task's neutral label stands in for the absent part"
        );
        assert_eq!(acc.ledger[1].child_job, None, "the session's own job");
        assert_eq!(
            acc.ledger[2].child_job,
            Some(crate::feishu::card::ledger::ChildJobOwner::Named(
                "review the diff".into()
            )),
            "a child job carries its owning subagent's label"
        );
        assert_eq!(
            acc.ledger[3].child_job,
            Some(crate::feishu::card::ledger::ChildJobOwner::Unnamed),
            "a child no row names falls back to the neutral marker"
        );
        assert_eq!(acc.ledger[3].label.as_deref(), Some("/tmp/orphan.mp4"));
    }

    /// Read recovery on the live path (spec #501, ticket #504): a FAILED gather
    /// (an empty map) keeps the last established fragment and owes nothing —
    /// the stored row still renders — while the gather healing to a new typed
    /// activity owes its flush at once, on the live path's minute gate.
    #[test]
    fn live_ledger_read_recovery_owes_a_flush() {
        let start = 1_800_000_000_000;
        let transcript = SessionTranscript::default().with_background_tasks(vec![BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: None,
            ..Default::default()
        }]);
        let bash = TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Tool {
                name: "bash".into(),
                started_at: Some(start),
            },
            last_activity_ms: Some(start),
            wait: None,
        };
        let mut acc = StreamAccumulator::new("test");

        // The child is established (membership: empty -> a row with a fragment).
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::from([("call_sub".to_string(), bash.clone())]),
                &HashSet::new(),
                start,
                LedgerCadence::Minute
            )
            .owes()
        );
        // The gather fails: the stored fragment is kept, so the same rendered
        // row owes nothing — a failed read is not a change.
        assert!(
            !acc.set_ledger_from_read(
                &transcript,
                &HashMap::new(),
                &HashSet::new(),
                start + 30_000,
                LedgerCadence::Minute
            )
            .owes()
        );
        assert!(
            acc.ledger[0].activity.is_some(),
            "a failed gather keeps the last established fragment"
        );
        // The gather heals to a new typed activity: that change owes at once.
        let replying = TaskLiveness {
            activity: crate::feishu::card::tool_view::ChildActivity::Phase(crate::backend::Phase::Responding),
            last_activity_ms: Some(start + 31_000),
            wait: None,
        };
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::from([("call_sub".to_string(), replying.clone())]),
                &HashSet::new(),
                start + 31_000,
                LedgerCadence::Minute
            )
            .owes()
        );
        // A wait joins the healed fragment, then leaves it: each is a rendered
        // change and owes its flush.
        let mut waiting = replying.clone();
        waiting.wait = Some(crate::feishu::card::AwaitingAction::Permission);
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::from([("call_sub".to_string(), waiting)]),
                &HashSet::new(),
                start + 31_100,
                LedgerCadence::Minute
            )
            .owes()
        );
        assert!(
            acc.set_ledger_from_read(
                &transcript,
                &HashMap::from([("call_sub".to_string(), replying)]),
                &HashSet::new(),
                start + 31_200,
                LedgerCadence::Minute
            )
            .owes()
        );
    }

    /// The flush decision compares only what the row RENDERS (spec #501,
    /// acceptance 5): a label differing past the renderer's clip, an empty
    /// label where none renders, and a start clock moving inside the displayed
    /// minute and elapsed second all render identically and owe nothing —
    /// while the clip itself changing, or the displayed minute or a rendered
    /// second moving, owes.
    #[test]
    fn rendered_label_and_clock_differences_never_owe_a_flush() {
        let base = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2);
        let shell = |label: Option<&str>, started_at: Option<i64>| {
            vec![TaskLedgerRow {
                kind: TaskKind::Shell,
                render_elapsed: true,
                child_job: None,
                label: label.map(str::to_string),
                started_at,
                unconfirmed: false,
                activity: None,

                output: None,
            }]
        };
        let clipped = "x".repeat(crate::feishu::card::ledger::TASK_LABEL_CHARS);

        // Labels: a difference beyond the clip is not on the row.
        let mut acc = StreamAccumulator::new("test");
        assert!(acc.set_ledger(
            shell(Some(&format!("{clipped}AAA")), Some(base)),
            base,
            LedgerCadence::Second
        ));
        assert!(
            !acc.set_ledger(
                shell(Some(&format!("{clipped}BBB")), Some(base)),
                base,
                LedgerCadence::Second
            ),
            "text past the clip is clipped off the row"
        );
        // The visible prefix changing still owes.
        assert!(acc.set_ledger(shell(Some("short"), Some(base)), base, LedgerCadence::Second));
        // An empty label renders as no label at all — `None` is the same row.
        assert!(acc.set_ledger(shell(Some(""), Some(base)), base, LedgerCadence::Second));
        assert!(
            !acc.set_ledger(shell(None, Some(base)), base, LedgerCadence::Second),
            "an empty label and no label render the same row"
        );

        // Starts: the row shows `HH:MM`; the elapsed is the render clock's.
        let mut acc = StreamAccumulator::new("test");
        assert!(acc.set_ledger(shell(None, Some(base)), base, LedgerCadence::Second));
        assert!(
            !acc.set_ledger(shell(None, Some(base + 200)), base + 200, LedgerCadence::Second),
            "a start moving inside the displayed minute and second renders the same row"
        );
        // A start whose displayed minute moved owes, even where the (clamped)
        // elapsed second is unchanged.
        assert!(
            acc.set_ledger(
                shell(None, Some(base + 60_000)),
                base + 30_000,
                LedgerCadence::Second
            ),
            "the displayed minute is a visible fact"
        );
        // A rendered second crossing owes through the render clock (the read
        // clock has now passed the start's own second).
        assert!(acc.set_ledger(
            shell(None, Some(base + 60_000)),
            base + 61_200,
            LedgerCadence::Second
        ));
    }

    /// A subagent row never renders its total runtime (spec #501 format), so a
    /// start moving — even by whole seconds — can never owe a flush: only the
    /// fragment's age ticks. (The displayed start minute is still a visible
    /// fact, like any row's.)
    #[test]
    fn a_subagents_elapsed_movement_never_owes_a_flush() {
        // Mid-minute, so a few seconds of movement stay inside one `HH:MM`.
        let base = crate::feishu::card::test_local_ms(2026, 9, 29, 14, 2) + 30_000;
        let row = |started_at: i64, activity_at: i64| {
            vec![TaskLedgerRow {
                kind: TaskKind::Subagent,
                render_elapsed: false,
                child_job: None,
                label: Some("review the diff".into()),
                started_at: Some(started_at),
                unconfirmed: false,
                activity: Some(TaskLiveness {
                    activity: crate::feishu::card::tool_view::ChildActivity::Phase(
                        crate::backend::Phase::Waiting,
                    ),
                    last_activity_ms: Some(activity_at),
                    wait: None,
                }),

                output: None,
            }]
        };
        let mut acc = StreamAccumulator::new("test");
        // Membership: empty -> one row, age 0s.
        assert!(acc.set_ledger(row(base, base), base, LedgerCadence::Second));
        // The start moves 5 s back (same displayed minute): a shell row's
        // elapsed would owe here — the subagent renders no elapsed, so it
        // does not.
        assert!(
            !acc.set_ledger(row(base - 5_000, base), base, LedgerCadence::Second),
            "a subagent row's elapsed is not rendered, so it cannot owe"
        );
        // The fragment's rendered second turning still owes.
        assert!(
            acc.set_ledger(row(base - 5_000, base), base + 1_000, LedgerCadence::Second),
            "the fragment's age is the subagent row's rendered clock"
        );
    }

    /// A row with no start time has no clock: a read that only re-reports it
    /// (the same label, no start) never owes a flush on either cadence — the
    /// clock tracks the rendered numbers, and there are none.
    #[test]
    fn a_start_less_row_never_ticks_the_ledger_clock() {
        let rows = || {
            vec![TaskLedgerRow {
                kind: TaskKind::Subagent,
                render_elapsed: false,
                child_job: None,
                label: Some("review the diff".into()),
                started_at: None,
                unconfirmed: false,
                activity: None,

                output: None,
            }]
        };
        let mut acc = StreamAccumulator::new("test");
        assert!(acc.set_ledger(rows(), 1_000, LedgerCadence::Minute));
        for at in [1_000, 5_000, 90_000] {
            assert!(!acc.set_ledger(rows(), at, LedgerCadence::Minute));
            assert!(!acc.set_ledger(rows(), at, LedgerCadence::Second));
        }
    }

    /// Text and tool calls must render interleaved (chronological), not all
    /// tools on top and all text below — matching OpenChamber's presentation.
    #[test]
    fn card_interleaves_text_and_tools_in_timeline_order() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        acc.push_text("先看一下目录。");
        acc.push_tool(
            "call_1",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Completed,
                Some(serde_json::json!("ls")),
                Some("src"),
            ),
        );
        acc.push_text("再看一下配置。");
        acc.push_tool(
            "call_2",
            ToolPanel::for_test(
                "read",
                ToolStatus::Completed,
                Some(serde_json::json!("cola.toml")),
                Some("[bridge]"),
            ),
        );
        acc.push_text("结论是...");

        let card = acc.build_card();
        let elements = card["body"]["elements"].as_array().unwrap();
        // Element order: text, tool, text, tool, text.
        let kinds: Vec<&str> = elements
            .iter()
            .map(|e| {
                if element::is(e, ElementTag::Panel) {
                    "tool"
                } else {
                    "text"
                }
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["text", "tool", "text", "tool", "text"],
            "text/tools must interleave: {:?}",
            elements
        );
        assert!(elements[0]["content"].as_str().unwrap().contains("先看一下目录"));
        assert!(
            elements[1]["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("bash")
        );
        assert!(elements[2]["content"].as_str().unwrap().contains("再看一下配置"));
        assert!(
            elements[3]["header"]["title"]["content"]
                .as_str()
                .unwrap()
                .contains("read")
        );
        assert!(elements[4]["content"].as_str().unwrap().contains("结论是"));
    }

    /// The markdown hygiene and table budget are per CARD, shared by every
    /// element and panel the build emits: tables arriving through a tool panel
    /// count against the budget the text already consumed, and a tool output's
    /// raw markdown (a websearch body) is escaped like any other model text.
    #[test]
    fn card_markdown_hygiene_spans_text_and_tool_panels() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        let text = (1..=5)
            .map(|i| format!("| t{i} | b |\n|---|---|\n| 1 | 2 |"))
            .collect::<Vec<_>>()
            .join("\n\n");
        acc.push_text(&text);
        acc.push_tool(
            "call_web",
            ToolPanel::for_test(
                "websearch",
                ToolStatus::Completed,
                None,
                Some("see <number_tag> and\n\n| p | q |\n|---|---|\n| 1 | 2 |"),
            ),
        );

        let card = acc.build_card();
        let joined = card.to_string();
        assert!(
            joined.contains("&#60;number_tag>"),
            "panel markdown is escaped: {joined}"
        );
        assert!(
            joined.contains("```\\n| p | q |\\n|---|---|\\n| 1 | 2 |\\n```"),
            "the panel's table exceeds the card's budget and is fenced: {joined}"
        );
    }

    /// Re-rendering the same tool (running → completed) must NOT duplicate its
    /// timeline marker.
    #[test]
    fn tool_state_update_does_not_duplicate_timeline_marker() {
        let mut acc = StreamAccumulator::new("test");
        acc.push_tool(
            "call_1",
            ToolPanel::for_test("bash", ToolStatus::Running, Some(serde_json::json!("ls")), None),
        );
        acc.push_tool(
            "call_1",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Completed,
                Some(serde_json::json!("ls")),
                Some("src"),
            ),
        );
        assert_eq!(acc.tools.len(), 1);
        assert_eq!(acc.timeline.len(), 1, "one tool marker, no duplicates");
    }

    /// #243 / ADR-0045: a tool that is still running is LIVE content. A card
    /// split finalizes without its panel, and the continuation — the new live
    /// card — carries it, so the completion can never strand on a closed card.
    #[test]
    fn a_running_tool_panel_rides_the_live_continuation() {
        let bash = |status: ToolStatus, output: Option<&str>| {
            ToolPanel::for_test(
                "bash",
                status,
                Some(serde_json::json!({ "command": "sleep 30" })),
                output,
            )
        };
        let mut acc = StreamAccumulator::new("test");
        acc.push_tool("call_bash", bash(ToolStatus::Running, None));
        // Enough text to push the timeline past one card's budget.
        acc.push_text(&"很长的回答。".repeat(2000));

        let (finalized, full) = acc.build_card_with_split();
        assert!(full, "long text must split");
        assert!(
            !finalized.to_string().contains("bash"),
            "a finalized card must not carry a running panel: {finalized}"
        );

        // The live continuation takes the panel over; completing it later
        // renders there, not on a card that can no longer change.
        let (continuation, full2) = acc.build_card_with_split();
        assert!(!full2, "the continuation should fit");
        assert!(
            continuation.to_string().contains("bash"),
            "the live continuation must carry the running panel: {continuation}"
        );
    }

    /// The header phase (ADR-0014) follows state transitions: Loading until the
    /// first part, Reasoning while thinking, and a running tool gets its own
    /// Tool phase whose timer resets when it completes.
    #[test]
    fn header_phase_follows_state_transitions() {
        let mut acc = StreamAccumulator::new("test");
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Loading));
        acc.card_state = CardState::Reasoning;
        acc.refresh_phase();
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Reasoning));
        acc.card_state = CardState::Streaming;
        acc.refresh_phase();
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Streaming));
        // A running tool is its own phase.
        acc.push_tool(
            "call_1",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Running,
                Some(serde_json::json!("cargo test")),
                None,
            ),
        );
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Tool));
        // Tool completes → back to plain streaming (timer resets).
        acc.push_tool(
            "call_1",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Completed,
                Some(serde_json::json!("cargo test")),
                Some("ok"),
            ),
        );
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Streaming));
        // A running todowrite is a tail panel, not a timeline tool, but it is
        // still a running tool: it gets the Tool phase too, and a completed one
        // drops back. (Mutation audit, state.rs:548 — the todo_panel status
        // comparison survived the tools-only coverage.)
        acc.todo_panel = Some(TodoPanel::new(
            crate::backend::TodoList {
                explanation: None,
                steps: vec![crate::backend::TodoStep {
                    text: "working".to_string(),
                    status: crate::backend::TodoStatus::InProgress,
                }],
            },
            true,
        ));
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Tool));
        acc.todo_panel = Some(TodoPanel::new(
            crate::backend::TodoList {
                explanation: None,
                steps: vec![crate::backend::TodoStep {
                    text: "done".to_string(),
                    status: crate::backend::TodoStatus::Completed,
                }],
            },
            false,
        ));
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Streaming));
        // A resumed card (ADR-0066) works on like streaming — same phase, same
        // timer: entering it resets the clock the waiting yield stopped.
        acc.card_state = CardState::Resuming;
        acc.refresh_phase();
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Streaming));
        // A tool of the resumed run is its own phase, like on a live card.
        acc.push_tool(
            "call_2",
            ToolPanel::for_test("bash", ToolStatus::Running, None, None),
        );
        assert_eq!(acc.active_phase(), Some(HeaderPhase::Tool));
        // Finished turns show no timer phase.
        acc.card_state = CardState::Done;
        acc.refresh_phase();
        assert_eq!(acc.active_phase(), None);
        // A stopped turn is terminal too: the stop terminal carries no timer
        // (#394).
        acc.card_state = CardState::Stopped;
        acc.refresh_phase();
        assert_eq!(acc.active_phase(), None);
        assert_eq!(acc.current_phase(), None);
    }

    /// The one ending application (spec #538, #539): every disposition stamps
    /// its card state and failure line, a stop clears a recorded error, `Done`
    /// and `Waiting` leave it as it was, and `Observe` stamps nothing at all.
    #[test]
    fn apply_ending_stamps_every_disposition() {
        let apply = |disposition: &Disposition| {
            let mut acc = StreamAccumulator::new("test");
            acc.error = Some("previous failure".into());
            acc.apply_ending(disposition);
            (acc.card_state.clone(), acc.error.clone())
        };
        assert_eq!(
            apply(&Disposition::Observe),
            (CardState::Loading, Some("previous failure".into())),
            "Observe is no ending: nothing is stamped"
        );
        assert_eq!(
            apply(&Disposition::Waiting),
            (CardState::Waiting, Some("previous failure".into())),
            "the waiting yield leaves a recorded failure as it was"
        );
        assert_eq!(apply(&Disposition::Unreceived), (CardState::Unreceived, None));
        assert_eq!(
            apply(&Disposition::Done),
            (CardState::Done, Some("previous failure".into())),
            "the true end leaves a recorded failure as it was"
        );
        assert_eq!(
            apply(&Disposition::Failed("503".into())),
            (CardState::Error, Some("503".into()))
        );
        // An interrupted step is silent: it stamps its own state and records no
        // failure line of its own, leaving any earlier one as it was.
        assert_eq!(
            apply(&Disposition::Interrupted),
            (CardState::Interrupted, Some("previous failure".into())),
            "an interruption is not a failure: it adds no line"
        );
        assert_eq!(apply(&Disposition::Stopped), (CardState::Stopped, None));
        // Lost contact is cola's own blindness, not the Turn's failure: it
        // stamps its own state, records no line, and clears any earlier one so
        // the card never accuses a run that may be healthy (ADR-0120, #1242).
        assert_eq!(
            apply(&Disposition::LostContact),
            (CardState::LostContact, None),
            "lost contact is not a failure: it records no line and clears an earlier one"
        );
    }

    /// Issue #917: only a live question field that renders an input counts —
    /// a permission card has no form, a finalized field's controls are gone,
    /// and a resolved block is a receipt.
    #[test]
    fn awaits_typed_answer_names_only_a_live_question_form() {
        let mut acc = StreamAccumulator::new("test");
        let question = |done: bool, custom: Option<bool>| {
            InteractionBlock::Question(PendingQuestion {
                request_id: "q".into(),
                session_id: "s".into(),
                title: String::new(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "备注?".into(),
                    header: "备注".into(),
                    // A field with an option has a clickable control; one with
                    // none renders only its input.
                    options: if custom == Some(false) {
                        vec![crate::backend::types::QuestionOption {
                            label: "/a".into(),
                            ..Default::default()
                        }]
                    } else {
                        Vec::new()
                    },
                    kind: crate::backend::types::FormFieldKind::String,
                    custom,
                    ..Default::default()
                }],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None],
                done: vec![done],
                open: 0,
                drafts: vec![String::new()],
                asked_at: None,
            })
        };
        assert!(!acc.awaits_typed_answer(), "no block, no input");
        acc.add_interaction(InteractionBlock::Permission(PendingPermission {
            session_id: "s".into(),
            request_id: "p".into(),
            body: "bash".into(),
            target: "⚡ 执行 Shell 命令 `ls -la`".into(),
            directory: "/w".into(),
            always_supported: true,
            decision: Default::default(),
            summary_digest: None,
            asked_at: None,
        }));
        assert!(
            !acc.awaits_typed_answer(),
            "a permission card renders buttons, never a form input"
        );
        // A finalized field rendered no form: its controls are gone.
        acc.add_interaction(question(true, None));
        assert!(!acc.awaits_typed_answer(), "a done field has no controls");
        acc.interactions.clear();
        acc.add_interaction(question(false, Some(false)));
        assert!(
            !acc.awaits_typed_answer(),
            "custom disabled: options only, nothing to type into"
        );
        acc.interactions.clear();
        acc.add_interaction(question(false, None));
        assert!(acc.awaits_typed_answer(), "the custom-answer box is an input");
        // Resolving the request leaves its receipt behind — no controls.
        assert!(acc.dismiss_interaction("q"));
        assert!(!acc.awaits_typed_answer());
    }

    /// ADR-0128: the restart's confirmation counts a pending request whether it
    /// renders on a live card (inline) or as a standalone card, so the card's
    /// own unanswered blocks are a source of that count.
    #[test]
    fn live_request_ids_list_the_cards_unanswered_blocks() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_permission_block());
        acc.add_interaction(pending_question_block());
        let card = CardSession::new(acc, None);
        assert_eq!(card.live_request_ids().len(), 2);
    }

    /// ADR-0128: a live ledger row is what a runtime restart kills, so the
    /// confirmation's run count is the card's live rows — and an empty ledger
    /// (a finished chain) counts nothing.
    #[test]
    fn live_run_count_is_the_cards_live_ledger_rows() {
        let acc = StreamAccumulator::new("test");
        let card = CardSession::new(acc, None);
        assert_eq!(card.live_run_count(), 0);
        // `acc` moved into the card; build another with a row instead.
        let mut acc = StreamAccumulator::new("test");
        acc.set_ledger(
            vec![TaskLedgerRow {
                kind: TaskKind::Shell,
                render_elapsed: true,
                child_job: None,
                label: Some("npm run build".into()),
                started_at: None,
                unconfirmed: false,
                activity: None,
                output: None,
            }],
            0,
            LedgerCadence::Minute,
        );
        let card = CardSession::new(acc, None);
        assert_eq!(card.live_run_count(), 1);
    }

    /// ADR-0120 §4 (#1241): a question block on an ended card renders no input,
    /// so the typed-answer freeze must not engage — otherwise the ending's own
    /// repaint (which carries the retirement line) could never land.
    #[test]
    fn a_terminal_card_has_no_typed_answer_to_freeze_for() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_question_block());
        assert!(acc.awaits_typed_answer(), "a live card protects its box");
        for state in [
            CardState::Error,
            CardState::Interrupted,
            CardState::Stopped,
            CardState::Done,
            CardState::FollowedUp,
            CardState::Unreceived,
        ] {
            acc.set_card_state(state.clone());
            assert!(
                !acc.awaits_typed_answer() && !acc.has_open_typed_answer(),
                "{state:?} renders no box to freeze for"
            );
        }
        // Lost contact keeps the control (and so the freeze) alive.
        acc.set_card_state(CardState::LostContact);
        assert!(acc.awaits_typed_answer());
    }

    fn pending_permission_block() -> InteractionBlock {
        InteractionBlock::Permission(PendingPermission {
            session_id: "s".into(),
            request_id: "per_1".into(),
            body: "rm -rf target".into(),
            target: "⚡ 执行 Shell 命令 `rm -rf target`".into(),
            directory: "/w".into(),
            always_supported: true,
            decision: Default::default(),
            summary_digest: None,
            asked_at: None,
        })
    }

    fn pending_question_block() -> InteractionBlock {
        InteractionBlock::Question(PendingQuestion {
            request_id: "que_1".into(),
            session_id: "s".into(),
            title: "请确认".into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "选择目录".into(),
                header: "目录".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "/a".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        })
    }

    /// Issue #1294: the inline Session-card path shares `question_elements`, so
    /// a Boolean block's 是/否 render as top-level card elements — never inside
    /// a form Feishu would reject for having no submit (230099). A second block
    /// with a non-`None` marker pins the pass-through of `q.uncollectable`.
    #[test]
    fn an_inlined_boolean_question_block_renders_without_a_form() {
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(crate::backend::AgentCapabilities::full());
        let boolean = |n: usize| crate::backend::types::QuestionInfo {
            question: format!("允许操作吗 {n}"),
            header: format!("确认 {n}"),
            kind: crate::backend::types::FormFieldKind::Boolean,
            ..Default::default()
        };
        acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "que_bool".into(),
            session_id: "s".into(),
            title: "确认操作".into(),
            questions: vec![boolean(1)],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        }));
        acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "que_action".into(),
            session_id: "s".into(),
            title: "需要客户端".into(),
            questions: vec![boolean(2)],
            uncollectable: Some(crate::backend::types::UncollectableReason::ActionRequired),
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        }));
        let card = acc.build_card_unsplit().card.to_string();
        assert!(
            !card.contains("\"tag\":\"form\""),
            "a boolean block has no submit, so the inline card keeps no form: {card}"
        );
        assert_eq!(
            card.matches("\"reply\":\"answer\"").count(),
            2,
            "only the collectable block renders controls; the ActionRequired block \
             must receive its marker unchanged: {card}"
        );
        assert!(
            card.contains("请到原始客户端或 Desktop"),
            "the request's ActionRequired reason reaches the inline card: {card}"
        );
        assert!(
            !card.contains("允许操作吗 2"),
            "an uncollectable block renders no question controls: {card}"
        );
        assert_eq!(
            card.matches("\"reply\":\"reject\"").count(),
            2,
            "each block keeps its reject control: {card}"
        );
    }

    /// ADR-0120 §4 / #1241: a card whose step is over renders its live
    /// permission and question blocks as prose only — no permission button, no
    /// question form/input — each with the 「已随运行结束失效」 line, while the
    /// block spans stay recorded so a racing click and the repaint machinery
    /// still find the block by request id.
    #[test]
    fn every_ended_step_retires_live_controls_but_keeps_prose_and_spans() {
        for state in [
            CardState::Error,
            CardState::Interrupted,
            CardState::Stopped,
            CardState::Done,
            CardState::FollowedUp,
            CardState::Unreceived,
        ] {
            let mut acc = StreamAccumulator::new("test");
            acc.set_capabilities(crate::backend::AgentCapabilities::full());
            acc.add_interaction(pending_permission_block());
            acc.add_interaction(pending_question_block());
            acc.set_card_state(state.clone());
            let built = acc.build_card_unsplit();
            let card = built.card.to_string();
            assert!(card.contains("🔐 **权限请求**"), "{state:?}: {card}");
            assert!(card.contains("rm -rf target"), "{state:?}: {card}");
            assert!(card.contains("选择目录"), "{state:?}: {card}");
            assert!(
                card.contains("请确认"),
                "the question title stays: {state:?}: {card}"
            );
            assert!(
                !card.contains("\"action\":\"perm\""),
                "{state:?} must render no permission control: {card}"
            );
            assert!(
                !card.contains("\"action\":\"question\"") && !card.contains("\"tag\":\"form\""),
                "{state:?} must render no question control: {card}"
            );
            assert!(
                !card.contains("\"tag\":\"input\"") && !card.contains("\"tag\":\"overflow\""),
                "{state:?} must render no input: {card}"
            );
            assert_eq!(
                card.matches("已随运行结束失效").count(),
                2,
                "one retirement line per block: {state:?}: {card}"
            );
            let ids: Vec<&str> = built.spans.iter().map(|s| s.request_id.as_str()).collect();
            assert_eq!(
                ids,
                ["per_1", "que_1"],
                "the block spans stay recorded for a racing click: {state:?}"
            );
        }
    }

    /// The one exception (ADR-0120 §4): a Lost contact card's run may still be
    /// alive, so its live controls stay answerable — and a live card keeps
    /// them too.
    #[test]
    fn a_lost_contact_or_live_card_keeps_its_controls() {
        for state in [CardState::LostContact, CardState::Streaming] {
            let mut acc = StreamAccumulator::new("test");
            acc.set_capabilities(crate::backend::AgentCapabilities::full());
            acc.add_interaction(pending_permission_block());
            acc.add_interaction(pending_question_block());
            acc.set_card_state(state.clone());
            let card = acc.build_card_unsplit().card.to_string();
            assert!(
                card.contains("\"action\":\"perm\""),
                "{state:?} keeps the permission controls: {card}"
            );
            assert!(
                card.contains("\"tag\":\"form\"") && card.contains("\"tag\":\"input\""),
                "{state:?} keeps the question controls: {card}"
            );
            assert!(
                !card.contains("已随运行结束失效"),
                "{state:?} retires nothing: {card}"
            );
        }
    }

    /// Issue #1103: a live block whose carrying write Feishu refused is not on
    /// the card, so its box holds nothing and the freeze must not guard it —
    /// otherwise no pass ever writes the block again. The carve-out is bounded:
    /// each refused attempt spends one retry and the freeze comes back, and a
    /// delivered write settles it at once.
    #[test]
    fn an_owed_block_arrival_lifts_the_typed_answer_freeze_until_settled() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "q".into(),
            session_id: "s".into(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注?".into(),
                header: "备注".into(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: Some(true),
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        }));
        assert!(acc.awaits_typed_answer(), "the box protects what the Host types");

        acc.owe_block_arrival("q");
        assert!(
            !acc.awaits_typed_answer(),
            "a refused arrival is not on the card, so nothing is being typed into it"
        );
        acc.block_arrival_handle()
            .0
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(acc.awaits_typed_answer(), "a delivered write ends the retry");

        acc.owe_block_arrival("q");
        assert!(!acc.awaits_typed_answer(), "the retry is still owed");
        let (open, deadline) = acc.block_arrival_handle();
        open.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(
            acc.awaits_typed_answer(),
            "a closed window hands the card back to the freeze"
        );
        open.store(true, std::sync::atomic::Ordering::Relaxed);
        deadline.store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(
            acc.awaits_typed_answer(),
            "an expired window hands the card back to the freeze, never to a repaint loop"
        );
    }

    /// Issue #1208's claim guard reads the raw premise, not the freeze: an owed
    /// arrival window lifts `awaits_typed_answer` (the new block is not on the
    /// card), but a finalized-prefix claim must still assume an OLDER delivered
    /// body may be showing a box, so `has_open_typed_answer` stays true.
    #[test]
    fn an_owed_arrival_does_not_hide_a_typed_box_from_the_prefix_claim() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "q".into(),
            session_id: "s".into(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注?".into(),
                header: "备注".into(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: Some(true),
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        }));
        assert!(acc.has_open_typed_answer());
        assert!(acc.awaits_typed_answer());
        acc.owe_block_arrival("q");
        assert!(
            !acc.awaits_typed_answer(),
            "the freeze lifts while the arrival is owed"
        );
        assert!(
            acc.has_open_typed_answer(),
            "but the prefix claim must still assume the old card shows the box"
        );
        assert!(acc.dismiss_interaction("q"));
        assert!(!acc.has_open_typed_answer(), "a resolved question has no input");
    }

    /// When the window expires, the predicate that closes the freeze reports it
    /// once, naming the block (issue #1103): no write runs after that point, so
    /// this is the only place the expiry can be observed.
    #[tokio::test]
    async fn an_expired_arrival_window_warns_once_and_names_the_block() {
        use std::sync::atomic::Ordering;
        let block = |id: &str| {
            InteractionBlock::Question(PendingQuestion {
                request_id: id.into(),
                session_id: "s".into(),
                title: String::new(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "备注?".into(),
                    header: "备注".into(),
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: Some(true),
                    ..Default::default()
                }],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None],
                done: vec![false],
                open: 0,
                drafts: vec![String::new()],
                asked_at: None,
            })
        };
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(block("que_first"));
        acc.add_interaction(block("que_named"));
        acc.owe_block_arrival("que_named");
        let (_, deadline) = acc.block_arrival_handle();
        deadline.store(0, Ordering::Relaxed);

        // Two reads: the freeze is engaged both times, the warning fires once.
        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            assert!(
                acc.awaits_typed_answer(),
                "the expired window hands the card to the freeze"
            );
            assert!(acc.awaits_typed_answer(), "and keeps it there");
        })
        .await;
        assert_eq!(
            logs.matches("still undelivered").count(),
            1,
            "the expiry is reported once: {logs}"
        );
        assert!(
            logs.contains("que_named"),
            "and names the block the window was armed for: {logs}"
        );
        assert!(
            !logs.contains("que_first"),
            "not merely the first question on the card: {logs}"
        );
    }

    /// Issue #917: the card folds every question but the first unanswered one,
    /// so only THAT field can hold unsubmitted text. A typed field sitting
    /// folded behind an open button-only question must not freeze the clock.
    #[test]
    fn awaits_typed_answer_reads_only_the_open_question() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let boolean = QuestionInfo {
            question: "确定吗".into(),
            header: "确认".into(),
            kind: FormFieldKind::Boolean,
            ..Default::default()
        };
        let typed = QuestionInfo {
            question: "备注?".into(),
            header: "备注".into(),
            kind: FormFieldKind::String,
            ..Default::default()
        };
        let block = |done: &[bool]| {
            InteractionBlock::Question(PendingQuestion {
                request_id: "q".into(),
                session_id: "s".into(),
                title: String::new(),
                questions: vec![boolean.clone(), typed.clone()],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None, None],
                done: done.to_vec(),
                open: 0,
                drafts: vec![String::new(); 2],
                asked_at: None,
            })
        };
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(block(&[false, false]));
        assert!(
            !acc.awaits_typed_answer(),
            "the open boolean question renders buttons; the typed one is folded"
        );
        acc.interactions.clear();
        acc.add_interaction(block(&[true, false]));
        assert!(
            acc.awaits_typed_answer(),
            "answering the first question opens the typed one"
        );
    }

    /// Issue #917 part 3: which question is open is the reader's choice, so the
    /// freeze must read THAT one — not the first unanswered one.
    #[test]
    fn awaits_typed_answer_follows_the_switched_open_question() {
        use crate::backend::types::{FormFieldKind, QuestionInfo};
        let typed = QuestionInfo {
            question: "备注?".into(),
            header: "备注".into(),
            kind: FormFieldKind::String,
            ..Default::default()
        };
        let boolean = QuestionInfo {
            question: "确定吗".into(),
            header: "确认".into(),
            kind: FormFieldKind::Boolean,
            ..Default::default()
        };
        let block = |open: usize| {
            InteractionBlock::Question(PendingQuestion {
                request_id: "q".into(),
                session_id: "s".into(),
                title: String::new(),
                questions: vec![typed.clone(), boolean.clone()],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None, None],
                done: vec![false, false],
                open,
                drafts: vec![String::new(); 2],
                asked_at: None,
            })
        };
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(block(0));
        assert!(
            acc.awaits_typed_answer(),
            "the typed question is open, its box must be protected"
        );
        // A switch to the boolean question renders no box: background repaints
        // are safe again.
        acc.interactions.clear();
        acc.add_interaction(block(1));
        assert!(
            !acc.awaits_typed_answer(),
            "the open question renders buttons only"
        );
    }

    /// The header signature carries the phase label, and flips to a title
    /// naming exactly which request kind is pending inline.
    #[test]
    fn header_sig_reflects_awaiting_kind_and_phase() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Reasoning;
        acc.refresh_phase();
        assert!(
            acc.header_sig()
                .contains(crate::feishu::card::vocab::PHASE_REASONING),
            "reasoning phase in sig: {}",
            acc.header_sig()
        );
        let question = InteractionBlock::Question(PendingQuestion {
            request_id: "q".into(),
            session_id: "s".into(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "继续?".into(),
                header: "确认".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "继续".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: None,
        });
        acc.add_interaction(question);
        assert_eq!(acc.awaiting_action(), AwaitingAction::Question);
        assert!(
            acc.header_sig()
                .contains(crate::feishu::card::AWAITING_QUESTION_TITLE),
            "pending question must name the answer wait: {}",
            acc.header_sig()
        );
        acc.add_interaction(InteractionBlock::Permission(PendingPermission {
            session_id: "s".into(),
            request_id: "p".into(),
            body: "bash".into(),
            target: "⚡ 执行 Shell 命令 `ls -la`".into(),
            directory: "/w".into(),
            always_supported: true,
            decision: Default::default(),
            summary_digest: None,
            asked_at: None,
        }));
        assert_eq!(acc.awaiting_action(), AwaitingAction::Both);
        assert!(
            acc.header_sig()
                .contains(crate::feishu::card::AWAITING_BOTH_TITLE),
            "permission + question must name both: {}",
            acc.header_sig()
        );
        // Resolving one of the two leaves the other kind's title.
        assert!(acc.dismiss_interaction("p"));
        assert_eq!(acc.awaiting_action(), AwaitingAction::Question);
        assert!(
            acc.header_sig()
                .contains(crate::feishu::card::AWAITING_QUESTION_TITLE),
            "resolving the permission must leave the question wait: {}",
            acc.header_sig()
        );
        // Resolving every live block lifts the awaiting title.
        assert!(acc.dismiss_interaction("q"));
        assert_eq!(acc.awaiting_action(), AwaitingAction::None);
        assert!(
            acc.header_sig()
                .contains(crate::feishu::card::vocab::PHASE_REASONING),
            "awaiting title must lift back to the phase label: {}",
            acc.header_sig()
        );
    }

    /// The Error card's Continue button (ADR-0120) is gated by the card's KIND
    /// and by its having a prompt AND a Turn anchor to carry: an ordinary Error
    /// offers it, while a Wake continuation never does — there is no question
    /// to resume (ADR-0059) — and neither does a promptless or anchorless card
    /// (an external follow's ending, #568), where the render must not offer an
    /// action the claim refuses. An Interrupted step (#1239) and a Lost contact
    /// (#1242) are the SAME button with the SAME gates: the ending differs, the
    /// action does not.
    #[test]
    fn an_ending_card_offers_continue_only_with_a_prompt_and_an_anchor() {
        let ending_card =
            |state: CardState, wake_continuation: bool, prompt: Option<&str>, anchored: bool| {
                let mut acc = StreamAccumulator::new("test");
                acc.card_state = state;
                acc.session_id = Some("ses_1".into());
                acc.wake_continuation = wake_continuation;
                acc.prompt = prompt.map(str::to_string);
                if anchored {
                    acc.turn_anchor = Some(TurnAnchor {
                        message_id: MessageId::new("msg_cola_user"),
                        created_ms: 1_000,
                    });
                }
                acc.build_card().to_string()
            };
        for state in [CardState::Error, CardState::Interrupted, CardState::LostContact] {
            assert!(
                ending_card(state.clone(), false, Some("跑一下 CI"), true).contains("继续"),
                "{state:?} with its prompt and anchor offers Continue"
            );
            assert!(
                !ending_card(state.clone(), true, Some("跑一下 CI"), true).contains("继续"),
                "a Wake continuation never offers Continue ({state:?})"
            );
            assert!(
                !ending_card(state.clone(), false, None, true).contains("继续"),
                "a promptless {state:?} card (an external follow) offers no dead Continue"
            );
            assert!(
                !ending_card(state, false, Some("跑一下 CI"), false).contains("继续"),
                "an anchorless card cannot decide freshness, so it offers no Continue"
            );
        }
    }

    /// The Continue re-attach (ADR-0120) accepts exactly the endings that offer
    /// Continue — Error, Interrupted and Lost contact (#1242) — and only with a
    /// Turn anchor to follow: a lost-contact card whose run turns out to still
    /// be alive re-attaches like an Error card, and no other ending (nor an
    /// anchorless card) can be re-armed.
    #[test]
    fn reattach_accepts_only_the_continuable_endings() {
        let card = |state: CardState, anchored: bool| {
            let mut acc = StreamAccumulator::new("test");
            acc.card_state = state;
            acc.session_id = Some("ses_1".into());
            if anchored {
                acc.turn_anchor = Some(TurnAnchor {
                    message_id: MessageId::new("msg_cola_user"),
                    created_ms: 1_000,
                });
            }
            CardSession::new(acc, Some("om_card".into()))
        };
        for state in [CardState::Error, CardState::Interrupted, CardState::LostContact] {
            let mut session = card(state.clone(), true);
            let (anchor, directory) = session
                .reattach(Some("/w".into()))
                .unwrap_or_else(|| panic!("{state:?} follows its live run again"));
            assert!(anchor.is_some(), "{state:?} keeps the anchor it followed");
            assert_eq!(directory, "/w");
            assert_ne!(
                session.acc.card_state, state,
                "{state:?} leaves its ending on a re-attach"
            );
        }
        for state in [
            CardState::Loading,
            CardState::Done,
            CardState::FollowedUp,
            CardState::Stopped,
            CardState::Unreceived,
        ] {
            assert!(
                card(state.clone(), true).reattach(None).is_none(),
                "{state:?} has no live run to re-attach"
            );
        }
        assert!(
            card(CardState::LostContact, false).reattach(None).is_none(),
            "an anchorless card has nothing to order the follow against"
        );
    }

    /// The anchored question block the receipt tests click; the ask time is the
    /// only field they vary.
    fn pending_question(request_id: &str, asked_at: i64) -> InteractionBlock {
        InteractionBlock::Question(PendingQuestion {
            request_id: request_id.into(),
            session_id: "s".into(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "继续?".into(),
                header: "继续".into(),
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/w".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            drafts: vec![String::new()],
            asked_at: Some(asked_at),
        })
    }

    /// A failed reply drops the click's reservation (issue #1023): its floor
    /// must not outlive a receipt that never lands, and the retry must reserve
    /// a fresh key.
    #[test]
    fn forgetting_a_reservation_drops_its_floor_and_frees_its_key() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_question("q", 1_000));
        let token = acc.reserve_receipt("q").expect("the click reserves");
        let floor = acc.timeline().receipt_cuts().last().expect("a floor cut").key();
        assert!(
            acc.next_order() > floor,
            "the floor key is consumed, so an unrelated receipt cannot take it"
        );
        acc.forget_reservation("q", token);
        assert!(
            acc.timeline().receipt_cuts().is_empty(),
            "the floor goes with the reservation"
        );
        assert!(acc.reserved_receipts.is_empty());
    }

    /// A stale click's cleanup names its own token: a retry's fresh reservation
    /// for the same request must survive it (issue #1023).
    #[test]
    fn a_stale_cleanup_cannot_delete_a_retry_reservation() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(InteractionBlock::Permission(PendingPermission {
            session_id: "s".into(),
            request_id: "p".into(),
            body: String::new(),
            target: "⚡ ls".into(),
            directory: "/w".into(),
            always_supported: true,
            decision: Default::default(),
            summary_digest: None,
            asked_at: Some(1_000),
        }));
        let stale = acc.reserve_receipt("p").expect("the first click reserves");
        let retry = acc.reserve_receipt("p").expect("the retry reserves");
        acc.forget_reservation("p", stale);
        assert!(
            acc.reserved_receipts.contains_key("p"),
            "the retry's reservation survives the stale cleanup"
        );
        assert_eq!(
            acc.reserved_receipts.get("p").map(|reserved| reserved.token),
            Some(retry)
        );
    }

    /// A retried click replaces its abandoned reservation: the first click
    /// wrote no receipt, so its floor must not cut content the Host saw before
    /// the retry; the fresh key sits below that content (issue #1023).
    #[test]
    fn a_retried_click_takes_a_fresh_reservation() {
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_question("q", 1_000));
        assert!(acc.reserve_receipt("q").is_some());
        let first_floor = acc
            .timeline()
            .receipt_cuts()
            .last()
            .expect("the first floor")
            .key();
        // Content rendered after the failed click, floored past the first key.
        acc.script_message(Some(1_100));
        acc.push_text_at(Some(1_100), "失败后可见");
        acc.script_message(None);
        // The Host retries: a fresh key, and the abandoned floor is gone.
        assert!(acc.reserve_receipt("q").is_some());
        assert!(
            acc.timeline()
                .receipt_cuts()
                .iter()
                .all(|cut| cut.key() != first_floor),
            "the abandoned reservation's floor is dropped"
        );
        assert!(acc.resolve_interaction("q", |_| "✅ 已回答".to_string(), true));
        let card = acc.build_card().to_string();
        assert!(
            card.find("失败后可见").unwrap() < card.find("✅ 已回答").unwrap(),
            "content visible before the retry stays above its receipt: {card}"
        );
    }

    /// A local click's reservation mints BOTH keys in the Timeline (spec
    /// #1040, ticket #1044): `take_reserved_receipt`'s `receipt_key` is the
    /// synthetic admission's `at`, so the receipt keeps it — and a split past
    /// it clamps the receipt to the live slice's first key instead of lifting
    /// it above the body. `reserved_receipts` stays the accumulator's, keyed by
    /// `request_id`.
    #[test]
    fn a_reserved_click_receipt_keeps_its_key_and_clamps_after_a_split() {
        let receipt_index = |acc: &StreamAccumulator| {
            acc.timeline()
                .iter()
                .position(|item| matches!(item.kind(), TimelineKind::Receipt(text) if text.starts_with("✅")))
                .expect("the click's receipt landed")
        };
        let receipt_key = |acc: &StreamAccumulator| acc.timeline().entries()[receipt_index(acc)].key();

        // No split: the admission takes exactly the reserved key.
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_question("q", 5_000));
        assert!(acc.reserve_receipt("q").is_some(), "the click reserves");
        let reserved = acc
            .reserved_receipts
            .get("q")
            .expect("the reservation")
            .keys
            .receipt_key;
        assert!(acc.resolve_interaction("q", |_| "✅ 已回答".to_string(), true));
        assert!(
            acc.reserved_receipts.is_empty(),
            "the resolution took the reservation"
        );
        assert_eq!(
            receipt_key(&acc),
            reserved,
            "the receipt keeps the key its click reserved"
        );

        // A split past the reserved key: the synthetic admission's clamp seats
        // the receipt at the live slice's first key.
        let mut acc = StreamAccumulator::new("test");
        acc.add_interaction(pending_question("q", 5_000));
        assert!(acc.reserve_receipt("q").is_some(), "the click reserves");
        let reserved = acc
            .reserved_receipts
            .get("q")
            .expect("the reservation")
            .keys
            .receipt_key;
        acc.push_text_at(Some(reserved + 5_000), "已发送");
        acc.push_text_at(Some(reserved + 6_000), "继续");
        acc.test_set_render_from(1);
        assert_eq!(acc.render_from(), 1);
        let slice_key = acc.timeline().entries()[1].key();
        assert!(slice_key > reserved, "the live slice is past the reservation");
        assert!(acc.resolve_interaction("q", |_| "✅ 已回答".to_string(), true));
        assert_eq!(
            receipt_key(&acc),
            slice_key,
            "a split past the reservation clamps the receipt to the slice start"
        );

        // A post-click part still floors at the OLD cut (`reserved + 1`), which
        // is behind the live slice, so its insert clamps to the receipt's key
        // too. The class rule keeps the source-bearing part after the
        // source-less receipt (ADR-0038 rule 4).
        let post = TranscriptMessage {
            id: MessageId::new("msg_post"),
            role: crate::backend::MessageRole::Assistant,
            time: Some(crate::backend::MessageTime {
                created: 5_100,
                completed: None,
            }),
            model: None,
            tokens: None,
            error: None,
            parts: Vec::new(),
        };
        let read_positions = HashMap::from([("msg_post", 1usize)]);
        let facts = PartFacts {
            form: PartForm::Text,
            key_at: Some(reserved + 1),
            shown_at: Some(reserved + 1),
            source: Some(PartSource::at(post.id.clone(), 0)),
        };
        let mut walk = Timeline::walk(&read_positions);
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            post.time.map(|time| time.created),
            &post.id,
            &pinned,
        );
        acc.push_text_scoped(&mut scope, facts, "点击后到达".into(), None)
            .expect("the post-click part places");
        let content = acc
            .timeline()
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(text) if text == "点击后到达"))
            .expect("the post-click content landed");
        let receipt = receipt_index(&acc);
        assert!(
            receipt < content,
            "post-click content stays below the clamped receipt: receipt={receipt}, content={content}"
        );
    }

    /// The run one test's synthetic retirement belongs to (ADR-0080).
    fn ending_run(call_id: &str) -> RunKey {
        RunKey {
            key: call_id.to_string(),
            call_id: Some(call_id.to_string()),
            shell_id: None,
            child_id: None,
            job_id: None,
            wake_id: None,
        }
    }

    /// The announcement split (spec #588, review PR #595; issue #671): a
    /// synthetic retirement marks the chain's exactly-once set BY ITS ENDING
    /// (ADR-0080) and stages NOTHING into the Wake Watermark — the watermark
    /// stays Wake-scoped (ADR-0061), so a late real Wake at or below a synthetic
    /// clock is never read as covered after a restart — while a real Wake still
    /// stages its durable mark.
    #[test]
    fn a_synthetic_announcement_marks_exactly_once_and_stages_no_watermark() {
        let mut acc = StreamAccumulator::new("test");
        assert!(
            acc.announce_ending(&ending_run("call_1"), TaskEndingClass::Evidence),
            "the first synthetic mark lands"
        );
        assert!(
            !acc.announce_ending(&ending_run("call_1"), TaskEndingClass::Evidence),
            "a repeated synthetic announce never doubles"
        );
        assert!(acc.ending_announced(&ending_run("call_1"), TaskEndingClass::Evidence));
        // The run matches by ANY of its ids: the alias a Wake names it by is the
        // same run.
        assert!(acc.ending_announced_any(&ending_run("call_1")));
        assert!(!acc.ending_announced_any(&ending_run("call_other")));
        assert_eq!(
            acc.pending_watermark_id(),
            None,
            "a synthetic entry stages no durable Wake Watermark"
        );

        assert!(acc.announce_wake("msg_wake_1", 1_000));
        let id = acc.pending_watermark_id();
        let staged = id
            .and_then(|id| acc.take_staged_watermark(id))
            .expect("a real Wake stages its durable mark");
        assert_eq!(staged.wake_id, "msg_wake_1");
        assert_eq!(staged.created_ms, 1_000);
    }

    /// ADR-0080: a stage hands back exactly the endings its own body rendered —
    /// nothing a body that did not render the entry can claim — and a stale stage
    /// (a newer confirmation already won) is refused outright, so its pairs never
    /// reach the durable record unclaimed.
    #[test]
    fn a_stage_hands_back_only_its_own_endings() {
        let mut acc = StreamAccumulator::new("test");
        let stage = acc.stage_cursor(
            Some("om_card"),
            RenderedCursor::default(),
            None,
            vec![(ending_run("call_1"), TaskEndingClass::Evidence)],
            Vec::new(),
        );
        let confirmed = acc
            .take_staged_cursor(
                "om_card",
                StagedCursorId {
                    id: stage,
                    awaiting_seq: None,
                },
            )
            .expect("the exact stage confirms");
        assert_eq!(
            confirmed.rendered_endings,
            vec![(ending_run("call_1"), TaskEndingClass::Evidence)],
            "the body's own endings come back for the durable write"
        );

        // A body that rendered no entry stages none.
        let empty = acc.stage_cursor(
            Some("om_card"),
            RenderedCursor::default(),
            None,
            Vec::new(),
            Vec::new(),
        );
        let confirmed = acc
            .take_staged_cursor(
                "om_card",
                StagedCursorId {
                    id: empty,
                    awaiting_seq: None,
                },
            )
            .expect("the second stage confirms");
        assert!(confirmed.rendered_endings.is_empty());

        // A stale stage's confirmation is refused: its pairs never reach the
        // durable record.
        let older = acc.stage_cursor(
            Some("om_card"),
            RenderedCursor::default(),
            None,
            vec![(ending_run("call_2"), TaskEndingClass::Cleanup)],
            Vec::new(),
        );
        let newer = acc.stage_cursor(
            Some("om_card"),
            RenderedCursor::default(),
            None,
            Vec::new(),
            Vec::new(),
        );
        assert!(
            acc.take_staged_cursor(
                "om_card",
                StagedCursorId {
                    id: newer,
                    awaiting_seq: None,
                },
            )
            .is_some()
        );
        // The stale stage hands back the BASE's cursor — writing it is a no-op —
        // and no gap, but its own endings still ride the caller's single write
        // for their shown bits.
        let base = acc.cursor().clone();
        let stale = acc
            .take_staged_cursor(
                "om_card",
                StagedCursorId {
                    id: older,
                    awaiting_seq: None,
                },
            )
            .expect("a delivered body's stage is never dropped");
        assert_eq!(stale.cursor, base, "the superseded cursor never moves");
        assert!(stale.gap.is_none(), "a superseded gap is dropped");
        assert_eq!(
            stale.rendered_endings,
            vec![(ending_run("call_2"), TaskEndingClass::Cleanup)],
            "its delivered endings still owe their shown bits"
        );
    }

    /// ADR-0080: the attribution itself. A body claims the endings of the entries
    /// it RENDERED — so a size split's prefix claims only the entries before the
    /// cut, and the continuation claims the rest.
    #[test]
    fn a_body_claims_the_ledger_endings_it_rendered() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Done;
        // Enough text to force a split, then the entry past the cut: the prefix
        // renders the text, the continuation the entry.
        acc.push_text(&"很长的回答。".repeat(2000));
        acc.push_ledger_entry_at(
            None,
            crate::feishu::card::ledger::TaskCompletionEntry {
                kind: crate::feishu::card::ledger::TaskKind::Subagent,
                label: Some("review the diff".into()),
                id: Some("ses_child".into()),
                started_at: Some(1_000),
                finished_at: Some(2_000),
                ending: crate::feishu::card::ledger::TaskEnding::RuntimeEnded,
                output: None,
            },
            Some((ending_run("call_1"), TaskEndingClass::Evidence)),
        );

        let prefix = acc.build_card_with_info();
        assert!(prefix.full, "the oversized text must split the body");
        assert!(
            prefix.rendered_endings.is_empty(),
            "the prefix renders no ledger entry, so it claims none: {:?}",
            prefix.rendered_endings
        );

        let continuation = acc.build_card_with_info();
        assert!(
            !continuation.full,
            "the continuation carries the rest of the timeline"
        );
        assert_eq!(
            continuation.rendered_endings,
            vec![(ending_run("call_1"), TaskEndingClass::Evidence)],
            "the continuation claims the ending it renders"
        );
    }

    /// The #1210 fixture: the user message a Wake continues plus the Wake's own
    /// synthetic message.
    fn wake_continuation_transcript() -> crate::backend::SessionTranscript {
        use crate::backend::MessageRole;
        crate::backend::SessionTranscript::new(vec![
            crate::bridge::test_support::typed_message(
                "msg_user",
                MessageRole::User,
                Some(1_000),
                Vec::new(),
            ),
            crate::bridge::test_support::typed_message(
                "msg_wake",
                MessageRole::Other("synthetic".into()),
                Some(2_000),
                Vec::new(),
            ),
        ])
    }

    fn wake_anchor() -> TurnAnchor {
        TurnAnchor {
            message_id: MessageId::new("msg_wake"),
            created_ms: 2_000,
        }
    }

    fn settled_continuation(scope: &crate::backend::SessionTranscript) -> StreamAccumulator {
        let anchor = wake_anchor();
        let mut acc = StreamAccumulator::new("test");
        acc.set_card_state(CardState::Done);
        acc.set_session("ses_test");
        acc.repoint_turn_anchor(&anchor);
        acc.set_turn_diff_stats(TurnDiffStats {
            files: 1,
            additions: 1,
            deletions: 0,
        });
        acc.arm_diff_scope(scope, &anchor);
        acc
    }

    /// #1210: a continuation card's Turn Diff is scoped at the user message the
    /// Wake continues, never the card's synthetic Wake anchor.
    #[test]
    fn a_continuation_scopes_its_turn_diff_at_the_user_message_it_continues() {
        let acc = settled_continuation(&wake_continuation_transcript());
        let (_, anchor) = acc.turn_diff_index().expect("the continuation carries its index");
        assert_eq!(
            anchor.as_str(),
            "msg_user",
            "the synthetic Wake anchor is never the diff scope"
        );
    }

    /// #1210: a read that carried no user message before the Wake has no valid
    /// `from`, so the card renders no index at all.
    #[test]
    fn a_continuation_with_no_user_message_before_the_wake_renders_no_index() {
        let acc = settled_continuation(&crate::backend::SessionTranscript::new(vec![
            crate::bridge::test_support::typed_message(
                "msg_wake",
                crate::backend::MessageRole::Other("synthetic".into()),
                Some(2_000),
                Vec::new(),
            ),
        ]));
        assert!(acc.turn_diff_index().is_none());
    }

    /// Ticket #477's size-budget acceptance: a card near the JSON budget stays
    /// whole WITHOUT the change index and splits once the index line and
    /// button are charged — proving `estimate_split_index` counts exactly the
    /// elements the build renders (the split decision cannot regress by
    /// forgetting them).
    #[test]
    fn the_turn_diff_index_is_charged_to_the_tail_budget() {
        let stats = TurnDiffStats {
            files: 2,
            additions: 3,
            deletions: 1,
        };
        let mut acc = StreamAccumulator::new("test");
        acc.set_card_state(CardState::Done);
        acc.set_session("ses_test");
        acc.directory = Some("/repo/cola".into());
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_user"),
            created_ms: 1_000,
        });

        let index =
            crate::feishu::card::turn_diff::index_estimate(stats, "ses_test", "msg_user", "/repo/cola");
        assert!(index > 0, "the index elements have a measurable size");

        // One receipt whose estimate leaves the index's bytes as the only
        // thing between the card and the JSON budget (a receipt's estimate is
        // its own length plus the element overhead).
        let line_len = crate::feishu::card::MAX_CARD_JSON_CHARS - index + 10 - 40;
        acc.push_receipt(&"x".repeat(line_len));

        acc.set_turn_diff_stats(TurnDiffStats::default());
        assert_eq!(
            acc.estimate_split_index(0, true),
            1,
            "the near-budget card fits without the change index"
        );

        acc.set_turn_diff_stats(stats);
        assert_eq!(
            acc.estimate_split_index(0, true),
            0,
            "the index line and button must push the same card over the budget"
        );

        // A running card carries no index at all (ADR-0087): even with settled
        // stats, the same near-budget card fits because the terminal gate hides
        // the pair.
        acc.set_card_state(CardState::Streaming);
        assert_eq!(
            acc.estimate_split_index(0, true),
            1,
            "a running card charges no change index"
        );
    }

    /// Ticket #477's ordering acceptance: the index row sits after the content
    /// and before the footer, and the footer/recovery-button order is
    /// untouched — hr + footer first, the Error card's retry last.
    #[test]
    fn the_change_index_precedes_the_footer_and_the_recovery_button() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Error;
        acc.prompt = Some("请重试".into());
        acc.set_session("ses_test");
        acc.directory = Some("/repo/cola".into());
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_user"),
            created_ms: 1_000,
        });
        acc.set_turn_diff_stats(TurnDiffStats {
            files: 2,
            additions: 3,
            deletions: 1,
        });
        acc.push_text("失败的尝试");

        let card = acc.build_card();
        let elements = card["body"]["elements"].as_array().unwrap();
        let position = |predicate: &dyn Fn(&serde_json::Value) -> bool| {
            elements.iter().position(predicate).expect("element renders")
        };
        let index = position(&|element| element["value"]["op"] == "turn_diff");
        let hr = position(&|element| element::is(element, ElementTag::Hr));
        let footer = position(&|element| {
            element["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("📁 /repo/cola"))
        });
        let recovery = position(&|element| element["text"]["content"] == "▶️ 继续");

        assert!(index < hr, "the index precedes the footer's hr");
        assert!(hr < footer, "hr precedes the footer line");
        assert!(footer < recovery, "recovery buttons stay after the footer");
        assert_eq!(elements.len(), footer + 2, "footer and recovery end the card");
    }

    /// A projected successor's delivered `todowrite` must not reintroduce a
    /// plan panel for a client that declares no plan surface.
    #[test]
    fn a_delivered_plan_part_is_ignored_when_plan_is_absent() {
        let mut acc = StreamAccumulator::new("test");
        acc.set_capabilities(AgentCapabilities {
            plan: crate::backend::PlanMode::None,
            ..AgentCapabilities::full()
        });
        let call = ToolCall {
            identity: crate::backend::ToolIdentity {
                name: "todowrite".into(),
                call_id: "call_plan".into(),
            },
            kind: crate::backend::ToolKind::Other,
            detail: crate::backend::ToolDetail::None,
            status: crate::backend::ToolStatus::Completed,
            input: Some(serde_json::json!({"todos": [{"content": "task", "status": "pending"}]})),
            ..ToolCall::default()
        };
        acc.mark_delivered_part(&MessageId::new("msg_plan"), &Part::Tool(call));
        assert!(
            acc.todo_panel.is_none(),
            "no plan surface, no delivered plan panel"
        );
        assert!(
            !acc.build_card().to_string().contains("📋"),
            "the card renders no plan section"
        );
    }

    /// ADR-0106: a reattach can remove a surface mid-chain. The declaration
    /// change drops the stored state each lost axis owned, and a stored
    /// question block is omitted by the render (the ledger has its own test).
    #[test]
    fn a_capability_loss_clears_the_gated_stored_surfaces() {
        let mut acc = StreamAccumulator::new("test");
        acc.set_todo_panel(
            crate::feishu::card::tool_render::ToolPanel::for_test(
                "todowrite",
                crate::backend::ToolStatus::Completed,
                None,
                None,
            ),
            Some(1_000),
        );
        acc.set_turn_diff_stats(TurnDiffStats {
            files: 2,
            additions: 3,
            deletions: 1,
        });
        acc.set_context_tokens(84_200);
        let question = |request_id: &str, session_id: &str, text: &str| {
            InteractionBlock::Question(PendingQuestion {
                request_id: request_id.into(),
                session_id: session_id.into(),
                title: String::new(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: text.into(),
                    header: "h".into(),
                    custom: Some(true),
                    ..Default::default()
                }],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None],
                done: vec![false],
                open: 0,
                drafts: vec![String::new()],
                asked_at: None,
            })
        };
        assert!(acc.add_interaction(question("q_session", "s", "UNIQUE_QUESTION_TEXT")));
        assert!(acc.add_interaction(question("q_location", "", "UNIQUE_LOCATION_FORM")));
        let compaction = crate::backend::Compaction {
            status: crate::backend::CompactionStatus::Completed,
            reason: crate::backend::CompactionReason::Auto,
            summary: "UNIQUE_COMPACTION_SUMMARY".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        acc.push_compaction_at(
            Some(1_000),
            PartSource::at(MessageId::new("msg_1"), 0),
            &compaction,
        );
        assert!(acc.todo_panel.is_some());
        assert_eq!(acc.turn_diff_stats.files, 2);
        assert_eq!(acc.context_tokens, 84_200);
        assert!(
            acc.awaits_typed_answer(),
            "the unanswered custom-answer field freezes renders"
        );
        let full = acc.build_card().to_string();
        assert!(full.contains("UNIQUE_QUESTION_TEXT"));
        assert!(full.contains("UNIQUE_LOCATION_FORM"));
        assert!(full.contains("UNIQUE_COMPACTION_SUMMARY"));

        // `Session` drops the directory-owned Location Form but keeps the
        // session-backed question (the gate table's location scope).
        let session_only = AgentCapabilities {
            questions: crate::backend::QuestionMode::Session,
            ..AgentCapabilities::full()
        };
        acc.set_capabilities(session_only);
        let session = acc.build_card().to_string();
        assert!(
            session.contains("UNIQUE_QUESTION_TEXT"),
            "a session question stays: {session}"
        );
        assert!(
            !session.contains("UNIQUE_LOCATION_FORM"),
            "a location form is omitted for `Session`: {session}"
        );

        let without = AgentCapabilities {
            plan: crate::backend::PlanMode::None,
            diffs: false,
            usage: crate::backend::UsageMode::None,
            questions: crate::backend::QuestionMode::None,
            compaction: false,
            ..AgentCapabilities::full()
        };
        acc.set_capabilities(without);

        assert!(acc.todo_panel.is_none(), "the plan surface is gone");
        assert_eq!(
            acc.turn_diff_stats,
            TurnDiffStats::default(),
            "the change index is gone"
        );
        assert_eq!(acc.context_tokens, 0, "the usage figure is gone");
        let text = acc.build_card().to_string();
        assert!(
            !text.contains("UNIQUE_QUESTION_TEXT") && !text.contains("UNIQUE_LOCATION_FORM"),
            "a stored question block is omitted when its surface is absent: {text}"
        );
        assert!(
            !text.contains("UNIQUE_COMPACTION_SUMMARY"),
            "a stored compaction row is omitted when its surface is absent: {text}"
        );
        assert!(
            !acc.awaits_typed_answer(),
            "the lost question surface also clears the typed-answer freeze"
        );
        assert!(
            acc.interactions
                .iter()
                .all(|block| !matches!(block, InteractionBlock::Question(_))),
            "the unanswerable question blocks are dropped"
        );
    }

    /// The Continue button's payload (ADR-0120): exactly the action, the
    /// session, the Turn anchor and the directory — no prompt, no skills, no
    /// reply target — so a restart cannot kill the click (#510). The Error card
    /// renders it once; a FollowedUp card keeps its content but none.
    #[test]
    fn the_error_card_offers_the_continue_payload_and_followed_up_drops_it() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Error;
        acc.prompt = Some("原始问题".into());
        acc.set_session("ses_test");
        acc.directory = Some("/repo/cola".into());
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_cola_user"),
            created_ms: 1_000,
        });
        acc.push_text("失败的尝试");

        let card = acc.build_card();
        let button = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| element::is(element, ElementTag::Button))
            .expect("an Error card with a prompt and an anchor offers Continue");
        assert_eq!(button["text"]["content"].as_str().unwrap(), "▶️ 继续");
        assert_eq!(
            button["value"],
            serde_json::json!({
                "action": "continue",
                "session_id": "ses_test",
                "anchor": { "message_id": "msg_cola_user", "created_ms": 1_000 },
                "directory": "/repo/cola",
            })
        );

        // Without a prompt (an external Turn) there is no button at all.
        acc.prompt = None;
        assert!(
            acc.build_card()["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|element| !element::is(element, ElementTag::Button)),
            "a promptless Error offers no Continue"
        );

        // FollowedUp keeps the failed content, adds the marker line and drops
        // the button.
        acc.prompt = Some("原始问题".into());
        acc.mark_followed_up();
        let card = acc.build_card();
        let elements = card["body"]["elements"].as_array().unwrap();
        assert!(
            elements
                .iter()
                .all(|element| !element::is(element, ElementTag::Button)),
            "a FollowedUp card offers no Continue: {card}"
        );
        assert!(
            card.to_string().contains("已继续，见下方新卡片"),
            "the FollowedUp card records where the new attempt is: {card}"
        );
    }

    /// A stale Continue click rewrites the card without the button and records
    /// the refusal; the state stays the ending the card wore (ADR-0120).
    #[test]
    fn a_stale_continue_repaint_drops_the_button_and_records_the_refusal() {
        let mut acc = StreamAccumulator::new("test");
        acc.card_state = CardState::Error;
        acc.prompt = Some("原始问题".into());
        acc.set_session("ses_test");
        acc.directory = Some("/repo/cola".into());
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_cola_user"),
            created_ms: 1_000,
        });

        acc.mark_continue_stale();
        let card = acc.build_card();
        assert_eq!(
            card["header"]["title"]["content"].as_str().unwrap(),
            "❌ 出错",
            "a stale click does not invent a new ending"
        );
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|element| !element::is(element, ElementTag::Button)),
            "the stale card loses its Continue button: {card}"
        );
        assert!(
            card.to_string().contains("这张卡已经过期，会话已经继续过了"),
            "the stale refusal is recorded on the card: {card}"
        );
    }
}
