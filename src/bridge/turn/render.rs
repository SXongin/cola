//! The Turn's render internals (spec #298, A2b).
//!
//! The render poll loop, the part rendering, and the session subtitle/title
//! refresh live here, behind the Turn's interface (`Turn::session_subtitle` /
//! `Turn::render_and_flush` in the parent module) and its private
//! [`RenderPoll`] task. Nothing here is reachable from outside the Turn module.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::Instrument;

use crate::backend::runs::{
    RetireCause, RetireRead, RunKey, TaskEnding as DurableEnding, TaskEndingClass, TaskEndingEvidence,
    TaskEndingState, TaskRunIdentity,
};
use crate::backend::{
    BackgroundTask, Compaction, CompactionStatus, FileContent, MessageId, Part, SessionTranscript,
    TaskRetirementEnding, ToolStatus, TranscriptMessage, TurnAnchor, Wake,
};
use crate::bridge::chain::{DeliveredCompaction, EndingFacts, EndingKey};
use crate::bridge::core::SESSION_INFO_TIMEOUT;
use crate::bridge::handles::{
    CONTENT_CACHE_CAP, CardsHandle, ContentCell, ContentCellCache, ContentCellHold, FILE_MESSAGE_SENDS_CAP,
    FileMessageSends, RequestsHandle, SessionsHandle, TurnHandles, content_cell, evict_oldest_idle,
};
use crate::bridge::span;
use crate::bridge::turn::state;
use crate::bridge::turn::state::{
    CompactionRow, LedgerCadence, LedgerChange, RenderedPart, StreamAccumulator,
};
use crate::bridge::turn::timeline::{
    MessageScope, PartFacts, PartForm, PartSource, Timeline, part_order_times,
};
use crate::config::ThreadKey;
use crate::feishu::card::compaction::{revision_digest, same_row};
use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind, TaskOutput};
use crate::feishu::card::tool_render::FileDelivery;
use crate::feishu::card::tool_view::TaskLiveness;

use super::Turn;
use super::flush::FlushOutcome;

/// How long one completion entry's output read may take (spec #588, #593): the
/// entry renders once, so the read is spent exactly once, but it must not park
/// a render pass on a half-open connection. Matches the flows' own request
/// bound (`ExternalFlow::request_timeout_ms`).
const ENTRY_OUTPUT_READ_TIMEOUT_MS: u64 = 30_000;

/// The session/thread name shown as the card subtitle, formatted as
/// `<title> · <id-tail>` (e.g. "你好 · 01ba0ed"). The OpenCode server's OWN
/// session title (what OpenChamber shows) is the single source of truth
/// (ADR-0007) — fetched on demand, never cached locally. While the server
/// still has the default `New session - ...` title (or the title is empty),
/// the id-tail alone identifies the session; the current prompt is never
/// echoed (the reply context already shows it).
pub(super) async fn session_subtitle(
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    thread_key: &crate::config::ThreadKey,
    text: &str,
) -> String {
    let prompt_preview: String = text.chars().take(50).collect();
    let Some(entry) = sessions.active_entry(thread_key).await else {
        return String::new();
    };
    let session_id = entry.session_id.clone();
    let mut name = String::new();
    if let Ok(Ok(info)) = tokio::time::timeout(
        SESSION_INFO_TIMEOUT,
        backend
            .clone()
            .for_directory(&entry.directory)
            .session_info(&session_id),
    )
    .await
        && let Some(t) = info.title.filter(|t| !t.is_empty())
    {
        name = crate::feishu::card::clean_session_label(&t);
    }
    let id_tail: String = session_id
        .strip_prefix("ses_")
        .unwrap_or(&session_id)
        .chars()
        .take(7)
        .collect();
    if name.is_empty() || name == prompt_preview {
        // No echo of the current prompt, but still identify the session.
        id_tail
    } else {
        format!("{} · {}", name, id_tail)
    }
}

/// Refresh the streaming card's subtitle from the server's live session
/// title, returning true if it changed (and the card was re-flushed).
///
/// OpenCode/OpenChamber automatically summarize and rename a session after a
/// turn; cola's card subtitle is only captured when the prompt starts, so it
/// would otherwise stay on the "new session" default title until restart.
/// Called periodically from the render poll loop, so the title follows the
/// server within a poll interval.
async fn refresh_session_title(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
) -> bool {
    // Only meaningful while a turn is actively streaming on a live card.
    let acc_present = cards.has(session_id).await;
    if !acc_present {
        return false;
    }
    let thread_key = sessions.thread_for_session(session_id).await;
    let Some(thread_key) = thread_key else {
        return false;
    };
    // The subtitle is formatted with the session id-tail; recompute it now
    // and keep whatever the server currently reports.
    let fresh = session_subtitle(sessions, backend, &thread_key, "").await;
    if fresh.is_empty() {
        return false;
    }
    let Some(mut card) = cards.card(session_id).await else {
        return false;
    };
    if card.acc.title() == fresh {
        return false;
    }
    tracing::info!(
        "session {} title updated: {:?} -> {:?}",
        session_id,
        card.acc.title(),
        fresh
    );
    card.acc.set_title(&fresh);
    drop(card);
    Turn::flush_card(cards, session_id).await;
    // The topic cover card is the chat-list topic entry — sync it the MOMENT
    // the server title changes mid-turn (not only at turn end), so the list
    // entry updates as early as the title agent finishes (ADR-0023). Only
    // fires on this change tick; the per-tick cost is unchanged.
    crate::bridge::topic::sync_topic_cover_title(cards, sessions, backend, session_id).await;
    true
}

/// Whether `part` would render into `acc`: the dedup half of [`render_part`],
/// so the content-diff probe (Session Sync's "did the chain miss anything")
/// reads exactly the rule the rendering applies — without rendering, and
/// without cloning the accumulator. The apply half re-checks nothing and
/// assumes this returned true.
///
/// A Compaction is the one part this answers position-free (`true`): its dedup
/// needs the part's transcript position, which this predicate does not carry, so
/// the Session-scoped walk applies it instead ([`owed_compactions`]) — and the
/// apply half never sees one, because a compaction is no Turn-window part.
fn renders_part(acc: &StreamAccumulator, part: &Part) -> bool {
    match part {
        // Reasoning/text parts are written with empty text first, then updated
        // with the full content. Only render once they have content, otherwise
        // we'd freeze the placeholder version.
        Part::Text(text) => {
            !text.text.is_empty() && !acc.has_rendered_part(&RenderedPart::Text(text.text.clone()))
        }
        Part::Reasoning(reasoning) => {
            !reasoning.text.is_empty()
                && !acc.has_rendered_part(&RenderedPart::Reasoning(reasoning.text.clone()))
        }
        Part::Tool(call) => {
            // A plan absent from this client's capabilities renders nothing at
            // the source (ADR-0106): its `todowrite` list is not consumed, so
            // no empty panel or stale section can appear.
            if crate::feishu::card::tool_render::is_plan_call(call) && acc.capabilities().plan.is_absent() {
                return false;
            }
            // An addressing call is a one-line receipt on its run, never a
            // panel (ADR-0106 §4); a report updates its run and leaves no
            // timeline row at all.
            if crate::feishu::card::tool_render::is_report_call(call) {
                return false;
            }
            if crate::feishu::card::tool_render::is_receipt_call(call) {
                return !acc.receipt_rendered(&crate::feishu::card::tool_render::receipt_key(call));
            }
            // The current panel IS the call's rendered revision: an update
            // (running → completed, a late output, or a todowrite list
            // rewritten with same-length items) differs from it and
            // re-renders; an unchanged poll skips. The dedup rule — the
            // `todowrite` tail with its clock, or the `tools` map — lives in
            // the accumulator ([`StreamAccumulator::tool_panel_current`]).
            //
            // The comparison is against the typed call BEFORE the panel is
            // built: an unchanged poll (the common case) must not deep-copy
            // the call's raw payloads into a panel only to drop it.
            !acc.tool_panel_current(call)
        }
        // A compaction is renderable content of its own (ADR-0082): the row is
        // Session-scoped, and the read that newly delivered it must not be the
        // read an ending is decided on. Its dedup is POSITION-aware — the row the
        // card already carries at that transcript position, at that rendered
        // revision ([`owed_compactions`]) — so it needs a position this predicate
        // does not carry: a compaction never travels the Turn-window walks this
        // answer serves, and the walk that does render it applies its own dedup.
        Part::Compaction(_) => true,
        // Step boundaries, patches, file attachments and part kinds this build
        // does not model render nothing — there is no content to add or dedupe.
        Part::StepStart(_) | Part::StepFinish(_) | Part::Patch(_) | Part::File(_) | Part::Other(_) => false,
    }
}

/// Render one typed part into the accumulator, applying the dedup rules
/// ([`renders_part`]): text and reasoning are tracked by their content
/// (OpenCode part payloads carry NO `id`, AGENTS.md pitfall `wire-shapes`), and a tool call
/// re-renders exactly when its typed panel revision changed. A part the SEED
/// already delivered in this very message is skipped whatever the read's
/// positions say (spec #561, review #569): the resolved positions can shift
/// under a later read, and the same content in ANOTHER message — the new
/// Turn's own answer — still renders. `source` is the part's own position in
/// the transcript, recorded on text/reasoning timeline
/// entries for the Rendered Cursor frontier (spec #561); callers without one
/// (synthetic batches, the seeded live-set join) pass `None`. `order_at` is the
/// position's timeline key from [`part_order_times`] (`None` → the render-order
/// fallback); the seeded live-set join resolves its part the same way, so every
/// placement shares one policy. Returns true when the part rendered (not
/// skipped as duplicate/empty).
///
/// Test-only since #1043: every production walk places its parts through a
/// message scope ([`render_part_scoped`] and its siblings), so this source-less
/// helper survives for the batch fixtures that render a bare part list.
#[cfg(test)]
fn render_part(
    acc: &mut StreamAccumulator,
    source: Option<PartSource>,
    part: &Part,
    order_at: Option<i64>,
) -> bool {
    if let Some(source) = source.as_ref()
        && acc.part_seeded_delivered(source.message_id(), part)
    {
        return false;
    }
    if !renders_part(acc, part) {
        return false;
    }
    match part {
        Part::Text(text) => {
            acc.mark_rendered(RenderedPart::Text(text.text.clone()));
            if let Some(rewritten) = source
                .as_ref()
                .filter(|source| acc.source_rewritten(source, &text.text))
            {
                // The server rewrote the part: replace its entry run (spec
                // #561, review #569) — appending the new snapshot would
                // double-count the part and leave the cursor digestless.
                acc.replace_text_run(rewritten, &text.text, order_at, text.started_at);
            } else {
                let (source, chunk) = source_chunk(acc, source, &text.text, None);
                acc.push_text_at_key(order_at, text.started_at, source, &chunk, None);
            }
            acc.mark_streaming();
        }
        Part::Reasoning(reasoning) => {
            acc.mark_rendered(RenderedPart::Reasoning(reasoning.text.clone()));
            if let Some(rewritten) = source
                .as_ref()
                .filter(|source| acc.source_rewritten(source, &reasoning.text))
            {
                acc.replace_reasoning_run(rewritten, &reasoning.text, order_at, reasoning.started_at);
            } else {
                let (source, chunk) = source_chunk(
                    acc,
                    source,
                    &reasoning.text,
                    Some(crate::feishu::card::budget::REASONING_ELEMENT.max),
                );
                acc.push_reasoning_at_key(order_at, reasoning.started_at, source, &chunk, None);
            }
            acc.mark_reasoning();
        }
        Part::Tool(call) => {
            if crate::feishu::card::tool_render::is_report_call(call) {
                // A report updates its run; it is not a timeline row.
            } else if crate::feishu::card::tool_render::is_receipt_call(call) {
                acc.push_delegation_receipt(call);
            } else if crate::feishu::card::tool_render::is_plan_call(call) {
                // A live status section, not a transcript row: the latest call
                // replaces the panel the card tail renders (on the live card,
                // so a split can't strand an outdated list). The clock is
                // always reassigned — a payload without a server time shows no
                // clock rather than the previous call's, which would read as a
                // write time this list never had. A client with no plan axis
                // renders no section at all (ADR-0106).
                if !acc.capabilities().plan.is_absent() {
                    acc.record_todo_call(call);
                }
            } else {
                // The panel is a view over the typed call; the Platform
                // assembles the output text and status icon from it (ADR-0042,
                // ADR-0053).
                let panel = crate::feishu::card::tool_render::ToolPanel::new(call.clone());
                acc.push_tool_at_key(order_at, call.started_at, &call.identity.call_id, panel, source);
            }
            if call.status == ToolStatus::Running {
                acc.mark_streaming();
            }
        }
        Part::StepStart(_) | Part::StepFinish(_) | Part::Patch(_) | Part::File(_) | Part::Other(_) => {
            return false;
        }
        // A compaction never travels the Turn window's walks: it is a
        // Session-scoped fact on a message of its own, rendered by
        // [`render_compactions`], which is also the one place with the MESSAGE's
        // server time in hand (a part carries none, ADR-0082).
        Part::Compaction(_) => return false,
    }
    // card_state / running-tool changes reset the header phase timer.
    acc.refresh_phase();
    true
}

/// Render one typed part through the Timeline's message scope (spec #1040):
/// the walks' only content path. It mirrors [`render_part`]'s dedup and rewrite
/// rules, but placement and the floors ride the scope's `Placement` /
/// `TranscriptKind` — no caller arms a floor by hand.
fn render_part_scoped(
    acc: &mut StreamAccumulator,
    message: &crate::backend::TranscriptMessage,
    index: usize,
    part: &Part,
    order_at: Option<i64>,
    scope: &mut MessageScope<'_, '_>,
) -> bool {
    let source = PartSource::at(message.id.clone(), index);
    if acc.part_seeded_delivered(source.message_id(), part) {
        return false;
    }
    if !renders_part(acc, part) {
        return false;
    }
    match part {
        Part::Text(text) => {
            acc.mark_rendered(RenderedPart::Text(text.text.clone()));
            if acc.source_rewritten(&source, &text.text) {
                let key = acc.entry_key_of(&source).or(order_at);
                let rewritten = acc.rewrite_source(&source, &text.text, None);
                let facts = PartFacts {
                    form: PartForm::Text,
                    key_at: key,
                    shown_at: text.started_at,
                    source: Some(rewritten),
                };
                acc.replace_text_scoped(scope, &source, facts, text.text.clone())
                    .expect("the message scope accepts its own rewrite");
            } else {
                let (source, chunk) = source_chunk(acc, Some(source), &text.text, None);
                let facts = PartFacts {
                    form: PartForm::Text,
                    key_at: order_at,
                    shown_at: text.started_at,
                    source,
                };
                acc.push_text_scoped(scope, facts, chunk, None)
                    .expect("the message scope accepts its own placement");
            }
            acc.mark_streaming();
        }
        Part::Reasoning(reasoning) => {
            acc.mark_rendered(RenderedPart::Reasoning(reasoning.text.clone()));
            if acc.source_rewritten(&source, &reasoning.text) {
                let key = acc.entry_key_of(&source).or(order_at);
                let rewritten = acc.rewrite_source(
                    &source,
                    &reasoning.text,
                    Some(crate::feishu::card::budget::REASONING_ELEMENT.max),
                );
                let facts = PartFacts {
                    form: PartForm::Reasoning,
                    key_at: key,
                    shown_at: reasoning.started_at,
                    source: Some(rewritten),
                };
                acc.replace_reasoning_scoped(scope, &source, facts, reasoning.text.clone())
                    .expect("the message scope accepts its own rewrite");
            } else {
                let (source, chunk) = source_chunk(
                    acc,
                    Some(source),
                    &reasoning.text,
                    Some(crate::feishu::card::budget::REASONING_ELEMENT.max),
                );
                let facts = PartFacts {
                    form: PartForm::Reasoning,
                    key_at: order_at,
                    shown_at: reasoning.started_at,
                    source,
                };
                acc.push_reasoning_scoped(scope, facts, chunk, None)
                    .expect("the message scope accepts its own placement");
            }
            acc.mark_reasoning();
        }
        Part::Tool(call) => {
            if crate::feishu::card::tool_render::is_report_call(call) {
                // A report updates its run; it is not a timeline row.
            } else if crate::feishu::card::tool_render::is_receipt_call(call) {
                acc.push_delegation_receipt(call);
            } else if crate::feishu::card::tool_render::is_plan_call(call) {
                if !acc.capabilities().plan.is_absent() {
                    acc.record_todo_call(call);
                }
            } else {
                let panel = crate::feishu::card::tool_render::ToolPanel::new(call.clone());
                let facts = PartFacts {
                    form: PartForm::Tool,
                    key_at: order_at,
                    shown_at: call.started_at,
                    source: Some(source),
                };
                acc.push_tool_scoped(scope, facts, &call.identity.call_id, panel)
                    .expect("the message scope accepts its own tool placement");
            }
            if call.status == ToolStatus::Running {
                acc.mark_streaming();
            }
        }
        Part::StepStart(_) | Part::StepFinish(_) | Part::Patch(_) | Part::File(_) | Part::Other(_) => {
            return false;
        }
        Part::Compaction(_) => return false,
    }
    acc.refresh_phase();
    true
}

/// The seeded frontier part through the Timeline's message scope (spec #1040).
fn render_seeded_part_scoped(
    acc: &mut StreamAccumulator,
    message: &crate::backend::TranscriptMessage,
    index: usize,
    part: &Part,
    delivered: usize,
    order_at: Option<i64>,
    scope: &mut MessageScope<'_, '_>,
) -> bool {
    let message_id = message.id.clone();
    let (full, started_at, is_text) = match part {
        Part::Text(text) => (text.text.as_str(), text.started_at, true),
        Part::Reasoning(reasoning) => (reasoning.text.as_str(), reasoning.started_at, false),
        _ => {
            acc.mark_delivered_part(&message_id, part);
            return false;
        }
    };
    let full_len = full.chars().count();
    let delivered = delivered.min(full_len);
    let source = PartSource::at(message_id.clone(), index);
    let held = acc.source_held_chars(&source);
    let extent = acc.source_extent(&source);
    let cap = (!is_text).then_some(crate::feishu::card::budget::REASONING_ELEMENT.max);
    if held > 0 && !acc.source_prefix_holds(&source, full, extent) {
        acc.mark_delivered_part(&message_id, part);
        let key = acc.entry_key_of(&source).or(order_at);
        let rewritten = acc.rewrite_source(&source, full, cap);
        let facts = PartFacts {
            form: if is_text {
                PartForm::Text
            } else {
                PartForm::Reasoning
            },
            key_at: key,
            shown_at: started_at,
            source: Some(rewritten),
        };
        let result = if is_text {
            acc.replace_text_scoped(scope, &source, facts, full.to_string())
        } else {
            acc.replace_reasoning_scoped(scope, &source, facts, full.to_string())
        };
        result.expect("the message scope accepts its own rewrite");
        if is_text {
            acc.mark_streaming();
        } else {
            acc.mark_reasoning();
        }
        record_seed_extent(acc, &source, delivered);
        return !full.is_empty();
    }
    let (cut, before) = if held == 0 {
        (delivered, delivered)
    } else {
        (held, 0)
    };
    let prefix: String = full.chars().take(cut).collect();
    let suffix: String = full.chars().skip(cut).collect();
    acc.mark_delivered_part(&message_id, part);
    if !suffix.is_empty() {
        let lead = crate::feishu::card::sanitize::neutralize_tail(&prefix, &suffix);
        let source = PartSource::new(message_id.clone(), index, before, None);
        let facts = PartFacts {
            form: if is_text {
                PartForm::Text
            } else {
                PartForm::Reasoning
            },
            key_at: order_at,
            shown_at: started_at,
            source: Some(source.clone()),
        };
        let result = if is_text {
            acc.push_text_scoped(scope, facts, suffix.clone(), lead)
        } else {
            acc.push_reasoning_scoped(scope, facts, suffix.clone(), lead)
        };
        result.expect("the message scope accepts its own placement");
        if is_text {
            acc.mark_streaming();
        } else {
            acc.mark_reasoning();
        }
        acc.stamp_source_digest(&source, full);
    }
    record_seed_extent(acc, &source, delivered);
    !suffix.is_empty()
}

/// The chunk an ordinary source-carrying text/reasoning render still owes the
/// card (spec #561, Codex review on PR #569): the server re-sends a grown part
/// WHOLE, so only the characters this accumulator has not delivered yet are
/// pushed — appended to the part's existing entry, or as its next chunk. The
/// returned source carries no offset (the timeline already holds everything
/// before the chunk, so the part's entries stay disjoint and the Rendered
/// Cursor's extent stays the part's own character count) but it does carry the
/// delivered prefix's digest (review #569: the same-slot replacement guard a
/// part with no server start time needs). A synthetic push (`source: None`) and
/// a part's first render push whole, exactly as the content-keyed dedup always
/// did. A REWRITE never reaches this function: [`render_part`] replaces the
/// part's entry run instead (the old content is gone from the read), and the
/// offset-entry case — a seeded part this accumulator only holds the tail of —
/// keeps no digest, so resolution falls back rather than trust an ambiguous
/// prefix.
fn source_chunk(
    acc: &StreamAccumulator,
    source: Option<PartSource>,
    text: &str,
    cap: Option<usize>,
) -> (Option<PartSource>, String) {
    let Some(source) = source else {
        return (None, text.to_string());
    };
    let rendered = acc.source_rendered(&source);
    // The chunk to push and the delivered prefix's digest, when it is
    // unambiguous: a part's FIRST render pushes the whole snapshot, an append
    // pushes its tail, and both leave the new snapshot as the delivered prefix.
    // A seeded offset entry keeps no digest — resolution then falls back rather
    // than trust an ambiguous prefix (a rewrite never reaches here: it replaced
    // the part's run). `cap` is the entry's visible-character cap (a reasoning
    // element's): the digest then covers exactly the delivered prefix the card
    // showed, never characters beyond it (spec #561, review #569).
    let shown = |chars: usize| match cap {
        Some(cap) => chars.min(cap),
        None => chars,
    };
    let merging = matches!(&rendered, Some(rendered) if !rendered.is_empty() && text.starts_with(rendered));
    let (chunk, fresh_source) = match &rendered {
        Some(rendered) if merging => (text[rendered.len()..].to_string(), false),
        _ => (text.to_string(), !acc.has_source(&source)),
    };
    // The digest covers EXACTLY the delivered prefix the card shows after this
    // push (spec #561, review #569): an entry merged with its predecessor holds
    // the whole snapshot — so a part growing past the cap fingerprints
    // `min(part length, cap)`, never `delivered + cap` — while a fresh entry
    // holds only its chunk, on top of the offset a seeded entry carries.
    let entry_chars = if merging {
        text.chars().count()
    } else {
        chunk.chars().count()
    };
    let delivered_before = if merging {
        acc.source_delivered_before(&source)
    } else {
        0
    };
    let digest = (fresh_source || merging).then(|| {
        let len = (delivered_before + shown(entry_chars)).min(text.chars().count());
        crate::bridge::chain::cursor_prefix_digest(&text.chars().take(len).collect::<String>())
    });
    (
        Some(PartSource::new(
            source.message_id().clone(),
            source.index(),
            0,
            digest,
        )),
        chunk,
    )
}

/// Render a batch of typed parts into the accumulator, skipping anything
/// already rendered (same dedup as the poll loop). Returns true if anything
/// new was rendered. Test-only since the async-native Turn reconciles from the
/// settled transcript instead of a prompt response's inline parts (ADR-0056).
#[cfg(test)]
pub(super) fn render_parts(acc: &mut StreamAccumulator, parts: &[Part]) -> bool {
    let mut rendered_any = false;
    for part in parts {
        if render_part(acc, None, part, None) {
            rendered_any = true;
        }
    }
    rendered_any
}

/// Capture one assistant message's model facts into the card footer: the
/// answering model, and — when the decoder reports one — its variant. V2's
/// message model ref carries the variant (the session's selection at the time
/// the message ran); V1's decoder deliberately reports none, so V1 keeps its
/// turn-time capture (ADR-0019). Both the render poll and the final reconcile
/// go through here, so the two cannot drift.
pub(super) fn capture_footer_model(acc: &mut StreamAccumulator, message: &crate::backend::TranscriptMessage) {
    let Some(model) = &message.model else {
        return;
    };
    // The decoder reports an absent provider as an empty string; an empty
    // value leaves the last known provider in place.
    acc.apply_footer_model(&model.model_id, &model.provider_id, model.variant.as_deref());
}

/// The Background Task one Wake retires in this read, when the read still
/// carries its launch record: the ONE join ([`Wake::retires`] over each part's
/// derived task) a Wake's completion is named by, so the entry that renders it
/// ([`wake_completion_entry`]) and the retirement that suppresses a doubled one
/// ([`plan_wake_entries`], issue #659) can never disagree about which run the
/// Wake completed. The read is oldest-first (V2 reads `order=asc` and the
/// decoder never re-sorts), so the NEWEST match wins — the same survivor the
/// live list keeps when a resumed subagent's later launch supersedes the
/// earlier one, whose interrupted run has no completion to report (#552).
/// `None` when no launch matches — a read whose launch scrolled past the page
/// cap, or one that carries no launch — and callers fall back to the Wake's own
/// named keys, never to an invented identity.
fn wake_retired_task(wake: &Wake, transcript: &SessionTranscript) -> Option<BackgroundTask> {
    transcript
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            Part::Tool(call) => call.background_task(),
            _ => None,
        })
        // The read is oldest-first, so the LAST match is the run the live list
        // keeps (`rfind` searches from the back for the first match).
        .rfind(|task| wake.retires(task))
}

/// The completion entry a shell/subagent/job Wake leaves on the card that
/// hosted its task (ADR-0060, ADR-0118): the retired task's kind and label, its
/// identity, and the run's own server-time span. `None` for a Wake that is not
/// a task completion — a restart notice, an interruption continuation, a
/// notice that reports the work is still running ([`Wake::reports_pending_work`],
/// issue #599), or a source this build does not know — and the label is never
/// invented: a Wake that named none renders the bare completion line.
///
/// The retired task is joined back from the read through the backend's own
/// correlation ([`wake_retired_task`]), so the entry can only name a run the
/// Wake actually completed; the launch's start time gives the fold's duration.
/// A job-sourced run has no tool-part task to retire, so its launch is joined by
/// `metadata.jobID` ([`job_launch`]) for the label (a script's first line, a
/// saved path) and the start clock, and its id is the job id. The notice's own
/// facts name the entry first — an image/video's saved path is exact, where the
/// launch's `metadata.path` may be only a requested stem — then the launching
/// part (a Code Mode script's first line, whose notice names none), then the
/// durable ending's captured identity ([`EndingFacts::identity`], ADR-0080).
/// `finished_at` is the Wake's server time — the caller's own, already checked
/// for orderability, so the entry's clock is never guessed here.
fn wake_completion_entry(
    wake: &Wake,
    retired: Option<&BackgroundTask>,
    launch: Option<&crate::backend::ToolCall>,
    finished_at: i64,
    durable: Option<&TaskRunIdentity>,
) -> Option<TaskCompletionEntry> {
    // A progress notice is not a completion: the child's own background work
    // is still running, so no entry and no run ending is owed yet (issue #599).
    if wake.reports_pending_work() {
        return None;
    }
    let kind = crate::bridge::tasks::wake_task_kind(&wake.source)?;
    let job = matches!(kind, TaskKind::CodeMode | TaskKind::Image | TaskKind::Video);
    // The retired task's own identity is the read's fact; the durable ending's
    // captured ids are the fallback when the launch is no longer in the read, and
    // the Wake's own named keys the last resort. Never a made-up id — and never a
    // Wake key that names a different run when the read's task is right there.
    let id = match retired {
        Some(task) => match kind {
            TaskKind::Shell => task.shell_id.clone().or_else(|| Some(task.tool.call_id.clone())),
            TaskKind::Subagent => task.child_id.clone().or_else(|| Some(task.tool.call_id.clone())),
            // A job's own id is its call identity (ADR-0118).
            TaskKind::CodeMode | TaskKind::Image | TaskKind::Video => Some(task.tool.call_id.clone()),
        },
        None => match kind {
            TaskKind::Shell => durable
                .and_then(|identity| identity.shell_id.clone())
                .or_else(|| wake.shell_id.clone())
                .or_else(|| wake.job_id.clone()),
            TaskKind::Subagent => durable
                .and_then(|identity| identity.child_id.clone())
                .or_else(|| wake.child_id.clone()),
            // The Wake names the job; a durable ending captured it as the
            // launch's call id.
            TaskKind::CodeMode | TaskKind::Image | TaskKind::Video => wake
                .job_id
                .clone()
                .or_else(|| durable.and_then(|identity| identity.call_id.clone())),
        },
    };
    Some(TaskCompletionEntry {
        kind,
        // A shell or subagent's own text names its work. A job's notice names
        // it first — an image/video's saved path is exact, where the launch's
        // `metadata.path` may be only the requested stem — then the launching
        // part (a Code Mode script's first line, whose notice names none), then
        // the durable identity's captured label. A job notice that names none
        // renders bare — the label is never invented.
        label: if job {
            wake.label
                .clone()
                .or_else(|| launch.and_then(|launch| launch.job_launch_label()))
                .or_else(|| durable.and_then(|identity| identity.label.clone()))
        } else {
            wake.label
                .clone()
                .or_else(|| durable.and_then(|identity| identity.label.clone()))
        },
        id,
        started_at: retired
            .and_then(|task| task.started_at)
            .or_else(|| launch.and_then(|launch| launch.started_at))
            .or_else(|| durable.and_then(|identity| identity.started_at)),
        finished_at: Some(finished_at),
        ending: TaskEnding::Wake {
            state: wake.state.clone(),
        },
        output: None,
    })
}

/// The part that launched the job a completion Wake names (ADR-0118): the
/// `execute` / `generate_image` / `generate_video` call whose recorded
/// `metadata.jobID` is the Wake's job id. It gives the entry its label — a
/// script's first line, a saved path — and the run's start clock. `None` when
/// the read no longer carries the launch (a compacted read, the V2 page cap, or
/// a Child Job, whose launch lives in the descendant session's read).
fn job_launch<'a>(wake: &Wake, transcript: &'a SessionTranscript) -> Option<&'a crate::backend::ToolCall> {
    let job_id = wake.job_id.as_deref()?;
    transcript
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .find_map(|part| match part {
            Part::Tool(call) if call.job_launch_id() == Some(job_id) => Some(call),
            _ => None,
        })
}

/// What a [`PlannedEntry`]'s commit announces (spec #588, review PR #595): the
/// exactly-once class decides whether the durable Wake Watermark may move.
pub(super) enum PlannedAnnounce {
    /// A real Wake's completion: its own id (the Wake's announce gate) and
    /// server time — the commit stages the durable Wake Watermark (ADR-0061), so
    /// a restart never re-announces a Wake a card already showed — plus the
    /// facts its **Wake ending** is recorded with (ADR-0080). Nothing else
    /// durable is staged, so a restart still continues a genuinely
    /// un-announced late Wake at or below the synthetic clock (#590).
    Wake {
        id: String,
        created_ms: i64,
        /// What the Wake reported (`completed` / `cancelled` / `error`), when it
        /// reported anything — the recorded ending's own evidence.
        state: Option<String>,
        /// The identity the run's Wake ending is recorded with: the launch's own
        /// facts when the read still carries it, else what the Wake itself names.
        identity: TaskRunIdentity,
    },
    /// A synthetic retirement — a runtime verdict, a child's own terminal
    /// transcript, or the user's cleanup (ADR-0080): the ending's own announce
    /// gate. Nothing durable is staged, so a restart still continues a genuinely
    /// un-announced late Wake at or below the synthetic clock (#590: "a late
    /// Wake for a cleared task behaves as before; nothing is suppressed").
    Synthetic,
}

/// The durable **Task Ending** facts a render's plan and commit read (ADR-0080):
/// the Session and, when the venue has one, the cards handle its Chain Record
/// lives behind. A Wake's own ending is *written* through the run lifecycle's
/// owner the cards handle carries (ADR-0111 §2), at the same commit. `None` for
/// the venues that must not touch durability (the synchronous test render),
/// whose gates then see nothing recorded and plan every entry.
#[derive(Clone)]
pub(super) struct Endings<'a> {
    cards: Option<&'a CardsHandle>,
    session_id: &'a str,
    /// The tests' in-hand snapshot: the seam reads a Chain Record in
    /// production, while a unit test hands the gate the records it built.
    #[cfg(test)]
    facts: Option<crate::bridge::chain::EndingFacts>,
}

impl<'a> Endings<'a> {
    /// The production seam: the Session and its cards handle.
    pub(super) fn of(cards: &'a CardsHandle, session_id: &'a str) -> Self {
        Self {
            cards: Some(cards),
            session_id,
            #[cfg(test)]
            facts: None,
        }
    }

    /// The test-only synchronous render's seam (and the unit tests'): no Chain
    /// Record to read, so the gates see nothing recorded and plan every entry.
    #[cfg(test)]
    pub(super) fn none() -> Self {
        Self {
            cards: None,
            session_id: "",
            facts: None,
        }
    }

    /// A test seam: the snapshot the gates read, with no card behind it.
    #[cfg(test)]
    pub(super) fn with_facts(facts: crate::bridge::chain::EndingFacts) -> Self {
        Self {
            cards: None,
            session_id: "",
            facts: Some(facts),
        }
    }

    /// The snapshot the gates read (ADR-0080): the Session's run records, plus
    /// the endings a delivered-but-unrecorded body still owes (which are SHOWN —
    /// the card really showed them, the drain just has not written the bit yet).
    /// ONE read for the gate that asks of it.
    pub(super) fn facts(&self) -> crate::bridge::chain::EndingFacts {
        #[cfg(test)]
        if let Some(facts) = &self.facts {
            return facts.clone();
        }
        let Some(cards) = self.cards else {
            return crate::bridge::chain::EndingFacts::default();
        };
        let (records, owed) = cards.chains.endings_and_owed(self.session_id);
        let mut facts = crate::bridge::chain::EndingFacts::new(records);
        // A queued/owed payload whose delivery is verified is already on the
        // card: a plan built before that delivery must not re-show its entry.
        for (card, owed) in owed {
            if cards.feishu.delivery().card_write_delivered(&card, owed.seq) {
                facts.note_owed(&owed.shown);
            }
        }
        facts
    }

    /// Record one run's **Wake** ending through the run lifecycle's owner
    /// ([`RunLifecycle::retire`](crate::backend::runs::RunLifecycle::retire),
    /// ADR-0111 §2), at the moment the run's completion is committed — the
    /// timing ADR-0080 pins. The owner records it and nothing else: the read
    /// prunes the run later through its own `observe`.
    fn record(&self, run: &RunKey, ending: DurableEnding) {
        let Some(cards) = self.cards else {
            return;
        };
        cards.tasks.runs().retire(
            self.session_id,
            RetireRead::Commit,
            run.key.as_str(),
            RetireCause::Wake {
                run: Box::new(run.clone()),
                ending: Box::new(ending),
            },
        );
    }
}

/// One completion entry a ledger read has planned but not yet inserted (spec
/// #588, #593): every exactly-once gate the insertion applies has passed, but
/// the shell output read is still owed. A venue plans under a brief read of the
/// card, spends the reads OUTSIDE the cards lock ([`read_planned_outputs`]) and
/// commits the surviving plan under the lock ([`commit_planned_entries`]) —
/// entries render at most once, so each spends at most one read, and a plan a
/// racing render beat to the announce is simply not committed.
pub(super) struct PlannedEntry {
    /// What the commit announces: a real Wake's completion (its id + clock,
    /// which also stage the durable Wake Watermark, and the facts its Wake
    /// ending is recorded with) or a synthetic retirement, whose ending's own
    /// announce gate is the plan's identity.
    announce: PlannedAnnounce,
    /// The **Task Ending** this entry renders (ADR-0080): the `(run, class)` pair
    /// the commit stages on the timeline entry, whose shown bit the delivering
    /// body flips. `None` when the read carries no id to name the run — the entry
    /// then claims nothing, exactly as before.
    ending: Option<EndingKey>,
    /// The timeline insert key.
    at: Option<i64>,
    /// The directory the shell output read routes under: the card's own work
    /// directory, when it carries one.
    directory: Option<String>,
    entry: TaskCompletionEntry,
}

/// Plan the completion entries a ledger read owes (spec #593): the Wakes whose
/// resumed work this render is about to show and the Background Tasks a runtime
/// reconciliation retired without a Wake (issue #454) — or the user's cleanup
/// retired (spec #588, #590). Every gate the insertion applies is checked here
/// (the anchor, the durable Wake floor, the announce set, the run's ending) but
/// NOTHING is mutated: a caller can plan under a short lock, read each shell's
/// output tail outside it and commit the plan the gates still admit. Without an
/// anchor no entry can be placed, so no plan is made at all.
pub(super) fn plan_ledger_entries(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    anchor: Option<&TurnAnchor>,
    endings: Endings<'_>,
) -> Vec<PlannedEntry> {
    let Some(anchor) = anchor else {
        return Vec::new();
    };
    let facts = endings.facts();
    let mut plans = plan_wake_entries(acc, transcript, anchor, &facts);
    plans.extend(plan_runtime_entries(acc, transcript, &facts));
    plans
}

/// Plan the completion entry for every Wake whose resumed work this render is
/// about to show, in the read's order. A Wake that opened the card itself was
/// already announced by its 承接 line, a Wake with no server time cannot be
/// ordered (so it is skipped before its entry is built — the guard supplies
/// `created_ms`), a Wake outside this card's Turn is not this render's content,
/// and a Wake completing a run whose EVIDENCE retirement is already recorded
/// is the same fact twice (issue #659; see the gate's own note) — all are
/// skipped. Each Wake marks at most once per chain
/// ([`StreamAccumulator::announce_wake`]), so a repeated poll never doubles an
/// entry.
fn plan_wake_entries(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    anchor: &TurnAnchor,
    facts: &crate::bridge::chain::EndingFacts,
) -> Vec<PlannedEntry> {
    let mut plans = Vec::new();
    for wake in &transcript.wakes {
        let Some(created_ms) = wake.created_ms else {
            continue;
        };
        if created_ms < anchor.created_ms {
            continue;
        }
        // A Wake at or below the durable Watermark's floor was already
        // announced by an earlier card (spec #561, review #569; ADR-0061): its
        // completion entry is never re-inserted, and no new announcement is
        // staged for it. A strictly newer Wake renders and announces normally.
        // The floor stays an ENTRY gate (ADR-0080): a Wake that opened a 承接
        // line announced without rendering an entry, so the Watermark — not the
        // ending's shown bit — is what answers "was this Wake's arrival
        // announced?".
        if acc.wake_floor().is_some_and(|floor| created_ms <= floor) {
            continue;
        }
        if acc.wake_announced(wake.id.as_str()) {
            continue;
        }
        // The run this Wake completed, named by every id the read still carries
        // (ADR-0080): the launch's own identity joins with the Wake's named keys,
        // and a Wake whose launch left the read (compaction, the V2 page cap)
        // names the run by its shell/child id alone. `None` when neither carries
        // an id — the entry then claims nothing and gates on nothing, exactly as
        // before.
        let retired = wake_retired_task(wake, transcript);
        let run = wake_run(wake, retired.as_ref());
        // Issue #659: the same run must not render TWO completion records — the
        // evidence retirement's 结束/已失联 and this Wake's 完成. The retirement
        // claims the run ended, so a Wake completing it is the same fact said
        // twice. The gate is the run's EVIDENCE CLASS (ADR-0080), read from the
        // run's durable record — across a restart included, where the
        // retirement's process-local overlay no longer exists — and from this
        // chain's announce set for a retirement committed in this life. The
        // class, not "has any ending": a user's 🧹 cleanup claims nothing about
        // how the run ended, so a cleaned run's late Wake still shows its own
        // completion (spec #590). Suppress the ENTRY only: the Wake's resumed
        // work is a separate handoff ([`StreamAccumulator::has_handed_over_wake`],
        // ADR-0066) and still renders, and NOTHING durable moves the Wake's
        // Watermark.
        if let Some(run) = &run
            && (facts.recorded(run, TaskEndingClass::Evidence)
                || acc.ending_announced(run, TaskEndingClass::Evidence))
        {
            continue;
        }
        // The run's OWN Wake ending is spoken for too (ADR-0080): a Wake whose
        // completion entry a card already SHOWED — or this chain already placed
        // in this life — must not be planned again. An OWED Wake ending is not
        // spoken for: the entry is exactly what the next card that can place it
        // owes. See [`wake_ending_spoken_for`] for why the shown bit, not the
        // Wake Watermark, is the gate.
        if let Some(run) = &run
            && wake_ending_spoken_for(facts, acc, run)
        {
            continue;
        }
        let input = retired
            .as_ref()
            .and_then(|task| transcript.tool_input(task.tool.call_id.as_str()));
        // The part a job Wake launched from, joined by `metadata.jobID`
        // (ADR-0118): the entry's label and start clock. `None` for an
        // own-session job whose launch left the read, and for a Child Job, whose
        // launch lives in the descendant session.
        let launch = job_launch(wake, transcript);
        // The identity the run's Wake ending is recorded with (ADR-0080): the
        // launch's own facts when the read still carries it, else what the Wake
        // itself names — plus, for a job Wake, the launching part's label and
        // start, which the job notice itself does not carry (ADR-0118), so a
        // compacted later read still names them.
        let identity = match &retired {
            Some(task) => crate::bridge::tasks::identity_of_task(task, input, None),
            None => {
                let mut identity = crate::bridge::tasks::identity_of_wake(wake);
                if let Some(launch) = launch {
                    identity.started_at = identity.started_at.or(launch.started_at);
                    identity.label = identity.label.or_else(|| launch.job_launch_label());
                }
                identity
            }
        };
        // The identity the entry falls back to when the read no longer carries
        // the launch: resolved per field from the run's endings (ADR-0080).
        let durable = run.as_ref().and_then(|run| facts.identity(run));
        let Some(entry) = wake_completion_entry(wake, retired.as_ref(), launch, created_ms, durable.as_ref())
        else {
            continue;
        };
        plans.push(PlannedEntry {
            announce: PlannedAnnounce::Wake {
                id: wake.id.as_str().to_string(),
                created_ms,
                state: wake.state.clone(),
                identity,
            },
            ending: run.map(|run| (run, TaskEndingClass::Wake)),
            // Keyed at the Wake's moment, so the entry sorts before the work it
            // announces, whose server times are at/after it (the 承接 line's own
            // lesson).
            at: Some(created_ms.saturating_sub(1)),
            directory: acc.directory().map(str::to_string),
            entry,
        });
    }
    plans
}

/// Whether the run's own **Wake** ending is already spoken for (ADR-0080) — i.e.
/// NOT renderable. Only an OWED ending is ever rendered, so an ending in any
/// OTHER state is spoken for: a SHOWN one was already displayed, and a
/// SURRENDERED one the saturation cap gave up is never re-offered. A run with NO
/// Wake ending yet is NOT spoken for — the Wake path records its ending at its
/// entry's commit, so "no ending yet" must still plan. The Wake's own
/// exactly-once gate, read by BOTH the plan ([`plan_wake_entries`]) and its
/// commit-time re-check ([`commit_planned_entries`]) — one predicate, so the two
/// can never disagree. The shown bit, not the Wake Watermark, is what survives a
/// crash between the confirmed write that flipped it and the later write that
/// persists the Watermark: the floor answers only "was this Wake's arrival
/// announced?", which a Wake that opened a 承接 line does without an entry.
fn wake_ending_spoken_for(
    facts: &crate::bridge::chain::EndingFacts,
    acc: &StreamAccumulator,
    run: &RunKey,
) -> bool {
    // The durable ending exists and is no longer OWED — SHOWN, or SURRENDERED by
    // the saturation cap.
    let not_owed = facts
        .ending(run, TaskEndingClass::Wake)
        .is_some_and(|ending| ending.state != TaskEndingState::Owed);
    not_owed
        // Adds the delivered-but-unrecorded payload's pair (the owed mirror); the
        // record's own SHOWN state is already caught above.
        || facts.shown(run, TaskEndingClass::Wake)
        || acc.ending_announced(run, TaskEndingClass::Wake)
}

/// The run a Wake completed, as every writer names it (ADR-0080): the launch's
/// own identity when the read still carries it, folded with the Wake's named keys
/// (its shell/child id, its job id and its Wake id); else the Wake's ids alone.
/// `None` when neither side names anything — the identity is never invented.
fn wake_run(wake: &Wake, retired: Option<&BackgroundTask>) -> Option<RunKey> {
    let from_wake = RunKey::of_wake(wake);
    match (retired, from_wake) {
        // The launch is the strongest identity (its call id is the key every
        // writer of that read agrees on); the Wake's ids ride along as aliases,
        // so the record it resolves already carries the Wake id too.
        (Some(task), from_wake) => {
            let mut run = RunKey::of_launch(task);
            if let Some(from_wake) = from_wake {
                run.absorb(&from_wake);
            }
            Some(run)
        }
        (None, from_wake) => from_wake,
    }
}

/// Plan the completion entry for every Background Task a runtime
/// reconciliation retired without a Wake (issue #454) — or the user's cleanup
/// click retired (spec #588, #590). The retired task has already left the live
/// list, so this entry is its one record when no Wake will ever arrive: the
/// runtime's own completion time when it reported one (the `Lost` ending
/// reports none), the task's launch and identity from the read, and the label
/// joined from the originating tool part's input by `call_id` (the live row's
/// own join). A cleaned retirement carries the click's own clock and renders
/// through the same site, so the runtime's endings and the manual one cannot
/// drift apart.
///
/// The entry renders on the chain that OBSERVED the retirement, whatever
/// anchor that chain has: the launch record never flips, so the observing chain
/// can be a later Turn — or, after a restart, the first chain on a store whose
/// launch card was already collected — and scoping the entry to the launching
/// Turn would silently swallow it (found in review on a real reboot,
/// 2026-10-01: the card settled ✅ with no entry). Exactly-once does not come
/// from the anchor: the read that carries a retirement records it in the
/// backend's process-local overlay, so no later read derives it again, and the
/// exactly-once gate is the run's own **Task Ending** (ADR-0080) — the
/// `(run, class)` pair this chain announced
/// ([`StreamAccumulator::ending_announced_any`]), or the durable **shown** bit
/// an earlier card's confirmed write left, the load-time
/// `runtime:`/`ended:`/`cleanup:` translations included. That ending advances
/// NO Wake Watermark — a retirement is not a Wake (ADR-0061) — and the shown
/// bit is what stops a restart from re-posting the entry.
fn plan_runtime_entries(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    facts: &EndingFacts,
) -> Vec<PlannedEntry> {
    let mut plans = Vec::new();
    for retirement in &transcript.task_retirements {
        let task = &retirement.task;
        // The ending this entry renders (ADR-0080): the retirement's own class —
        // an evidence ending claims the run ended (so it also suppresses a late
        // Wake's completion entry, [`plan_wake_entries`]), the user's cleanup
        // claims nothing of the sort (#590) — and the run the read names it by.
        let class = match retirement.ending {
            TaskRetirementEnding::Cleaned => TaskEndingClass::Cleanup,
            _ => TaskEndingClass::Evidence,
        };
        let run = RunKey::of_launch(task);
        // The one entry gate (ADR-0080): the run's ending is already SPOKEN FOR —
        // this chain placed the entry (whatever class wrote it: the family's rule
        // is one entry per run), or an earlier card's confirmed write SHOWED one
        // of the run's endings, the load-time `runtime:`/`ended:`/`cleanup:`
        // translations included (the LEGACY class is read here and nowhere else).
        // An OWED ending is not spoken for: the entry is exactly what the next
        // card that can place it owes, which is why the durable half is the
        // shown bit and never "a record exists".
        if acc.ending_announced_any(&run) || facts.shown_any(&run) {
            continue;
        }
        let kind = super::state::task_kind(task);
        let ending = match &retirement.ending {
            TaskRetirementEnding::Ended(_) => TaskEnding::RuntimeEnded,
            TaskRetirementEnding::Lost => TaskEnding::Lost,
            // The child session's own terminal transcript (#591, issue #464):
            // the runtime no longer lists the child active and its newest
            // assistant message finished — the same 结束 entry the runtime's
            // own shell ending renders.
            TaskRetirementEnding::ChildEnded => TaskEnding::RuntimeEnded,
            TaskRetirementEnding::ClientFailed => TaskEnding::ClientFailed,
            TaskRetirementEnding::ClientCancelled => TaskEnding::ClientCancelled,
            // The user's own cleanup (spec #588, #590): the click recorded the
            // overlay and synthesized the retirement, and the same render site
            // gives it its 🧹 entry — exactly once, through the ending's shown
            // bit.
            TaskRetirementEnding::Cleaned => TaskEnding::Cleaned,
        };
        // The label and the duration come from the read's own join when it still
        // carries the launch, and from the durable ending's captured identity
        // when it does not (compaction, a V2 page cap) — never invented.
        let durable = facts.identity(&run);
        let input = transcript.tool_input(task.tool.call_id.as_str());
        let id = match kind {
            TaskKind::Shell => task.shell_id.clone().or_else(|| Some(task.tool.call_id.clone())),
            TaskKind::Subagent => task.child_id.clone().or_else(|| Some(task.tool.call_id.clone())),
            // A job-sourced row's liveness is the job list read, never runtime
            // evidence, so it has no evidence retirement and owes no 结束 entry
            // (ADR-0118). #1223 keeps it out of every cleanup path; if a
            // retirement ever named one, the row would still retire silently.
            TaskKind::CodeMode | TaskKind::Image | TaskKind::Video => continue,
        };
        let entry = TaskCompletionEntry {
            kind,
            // The retiring run's own label first (spec #1057's P4): the ledger
            // row, the liveness line and the completion entry name one run by
            // one label. A Background Task keeps its originating input's
            // label, and the durable identity is the fallback a compacted read
            // leaves.
            label: retirement
                .label
                .clone()
                .or_else(|| super::state::task_label(kind, input))
                .or_else(|| durable.as_ref().and_then(|identity| identity.label.clone())),
            id,
            started_at: task
                .started_at
                .or_else(|| durable.as_ref().and_then(|identity| identity.started_at)),
            finished_at: retirement.finished_at,
            ending,
            output: None,
        };
        plans.push(PlannedEntry {
            announce: PlannedAnnounce::Synthetic,
            ending: Some((run, class)),
            at: retirement.finished_at,
            directory: acc.directory().map(str::to_string),
            entry,
        });
    }
    plans
}

/// Drop the planned entries a durable ending now covers (ADR-0080): a plan built
/// before an awaited output read can be stale when a queued card update delivers
/// in that window, so a caller re-checks the endings under its install lock
/// before committing the plan. Only synthetic retirements are gated HERE; a
/// Wake's entry is dropped by the commit's own evidence re-check
/// ([`commit_planned_entries`], issue #659), which reads the run's ending class.
pub(super) fn retain_unrecorded(plans: &mut Vec<PlannedEntry>, facts: &EndingFacts) {
    plans.retain(|plan| match plan.announce {
        PlannedAnnounce::Synthetic => !plan
            .ending
            .as_ref()
            .is_some_and(|(run, _class)| facts.shown_any(run)),
        PlannedAnnounce::Wake { .. } => true,
    });
}

/// Spend each planned shell completion's one output read (spec #588, #593):
/// the record's tail, or [`TaskOutput::Unavailable`] when the read fails or
/// there is no record to read (404) — the entry then says 「输出已不可用」
/// rather than posing an empty panel. A successful read that captured NOTHING
/// is a readable-empty window instead (spec #588, review): the entry stays
/// identity-only — the entry's read is the one place the two outcomes stay
/// apart, because only this path renders the copy. Runs OUTSIDE the cards lock
/// (the reads are network) and before the commit; a plan that never commits (a
/// racing render announced it first) still spends its read at most once.
/// Endings that show no output — a subagent, the 已失联 entry, the 🧹 cleanup —
/// are left identity-only and spend nothing.
pub(super) async fn read_planned_outputs(
    backend: &Arc<dyn crate::backend::Backend>,
    plans: &mut [PlannedEntry],
) {
    for plan in plans.iter_mut() {
        if !plan.entry.shows_output() {
            continue;
        }
        let output = match plan.entry.id.as_deref() {
            Some(shell_id) => match crate::bridge::bounded_call(
                "shell output read",
                ENTRY_OUTPUT_READ_TIMEOUT_MS,
                backend.shell_output(shell_id, plan.directory.as_deref()),
            )
            .await
            {
                // A readable-empty capture: the record answered and holds
                // nothing, so no output section is rendered at all.
                Some(Ok(Some(window))) if window.text.is_empty() => None,
                Some(Ok(Some(window))) => Some(TaskOutput::Window(window)),
                _ => Some(TaskOutput::Unavailable),
            },
            // The read has no identity to ask for: the record cannot be read,
            // so the entry says so instead of posing as output.
            None => Some(TaskOutput::Unavailable),
        };
        plan.entry.output = output;
    }
}

/// One File Content the render path is about to resolve (ADR-0076): the content,
/// the content `hash` that keys the process-local upload caches, and the panel
/// position it belongs to (`call_id`, `index`) so the send can re-validate the
/// LIVE panel before posting the file (#649). `embeddable` is the content's
/// intrinsic embeddability ([`crate::feishu::image::embeddable_image`]) — its
/// mime, size and dimensions alone, never this occurrence's position or the
/// number of images around it (ADR-0076 review round 4) — so every occurrence of
/// a content agrees and a supported image is embed-resolved in every panel that
/// shows it.
struct InFlightUpload {
    hash: u64,
    call_id: String,
    index: usize,
    embeddable: bool,
    content: FileContent,
}

/// Pre-resolve each newly rendered File Content's card delivery before the card
/// JSON is built (ADR-0076). An image within Feishu's caps is uploaded once —
/// cached process-locally by content hash, so identical bytes upload once and
/// every later PATCH reuses the key — and embedded as an `img` immediately
/// after its Tool Panel; anything else (a non-image, an image past the embed
/// caps, or an image whose embed upload failed) is uploaded once and posted as
/// exactly ONE File Message under the live card (#649). The reply OMITS
/// `reply_in_thread`, so Feishu keeps it in the card's own container — the
/// Session's topic when the card is already threaded, a plain reply that
/// creates no topic otherwise (ADR-0076's amendment) — or the content is left
/// `未发送` when it is past Feishu's 30MB cap or the send failed.
/// Best-effort: a failure leaves the panel's tracking line and never fails the
/// Turn. Runs OUTSIDE the cards lock for the uploads and the send (they are
/// network calls), like the planned-entry output reads. Returns whether any
/// delivery was attached — a change that owes its card PATCH.
async fn resolve_file_deliveries(cards: &CardsHandle, session_id: &str) -> bool {
    // 1. Collect the unresolved File Contents under a brief lock. No cache
    //    access here, so no nested lock; the reply target is read later, in the
    //    same critical section as the live-panel revalidation (see
    //    `live_file_reply_target`).
    let pending = {
        let Some(card) = cards.card(session_id).await else {
            return false;
        };
        card.acc.pending_file_deliveries()
    };
    if pending.is_empty() {
        return false;
    }
    // The caches this resolve will touch are trimmed on EVERY exit from here —
    // the normal return, an early return, and a cancelled resolve (the future
    // dropped mid-batch) alike (ADR-0076 review round 4). `content_cell`'s own
    // insertion trim only fires on the NEXT insert, so a batch whose cells were
    // all held through `join_all`/attachment would stay oversized indefinitely
    // with no later insert to reclaim it. The guard is declared before `holds`
    // (below), so it drops AFTER the batch's holds: every cell is idle again by
    // the time the trim runs.
    let _trim = ContentCacheTrimGuard {
        file_images: cards.file_images.clone(),
        file_uploads: cards.file_uploads.clone(),
    };
    // 2. One resolution per distinct content key, each cached process-locally
    //    (single-flight), so concurrent resolvers of one key await ONE upload
    //    and identical content resolves once. The distinct contents resolve
    //    CONCURRENTLY (ADR-0076 review, N2): each file's upload/send is
    //    independent async work, so N slow files no longer serialize N request
    //    timeouts before the card can flush. Each file's own send stays
    //    single-flight (its once-guard cell) and replies under the live card,
    //    omitting `reply_in_thread` so Feishu keeps it in the card's own
    //    container (ADR-0076's amendment); the deliveries are keyed by content
    //    hash and attached in panel order below, so the card's tracking lines
    //    stay correctly placed.
    //    The embed verdict rides the pending entry (the content's intrinsic
    //    embeddability, so every occurrence agrees — ADR-0076 review round 4);
    //    the dedup below keeps the first occurrence's `(call_id, index)` only to
    //    re-validate the live panel, never to recompute the verdict.
    let mut to_resolve: Vec<InFlightUpload> = Vec::new();
    let mut decided: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for delivery in &pending {
        if !decided.insert(delivery.hash) {
            continue;
        }
        to_resolve.push(InFlightUpload {
            hash: delivery.hash,
            call_id: delivery.call_id.clone(),
            index: delivery.index,
            embeddable: delivery.embeddable,
            content: delivery.content.clone(),
        });
    }
    let mut resolved: std::collections::HashMap<u64, FileDelivery> = std::collections::HashMap::new();
    let resolutions = futures_util::future::join_all(to_resolve.iter().map(|upload| {
        let cards = cards.clone();
        let session_id = session_id.to_string();
        async move {
            (
                upload.hash,
                resolve_file_delivery(&cards, &session_id, upload).await,
            )
        }
    }))
    .await;
    // Holds on the content cells, kept alive until the deliveries are attached:
    // eviction must not drop a cell whose resolver is still finishing, or a
    // concurrent resolver of the same content could re-upload and re-open B1's
    // embedded-and-sent split (ADR-0076 review round 2).
    let mut holds: Vec<ContentCellHold<Option<String>>> = Vec::new();
    for (hash, (delivery, resolution_holds)) in resolutions {
        holds.extend(resolution_holds);
        if let Some(delivery) = delivery {
            resolved.insert(hash, delivery);
        }
    }
    // 3. Attach the deliveries under a short lock, keyed by content hash so a
    //    panel the transcript replaced mid-resolution cannot be marked with
    //    another file's state. A content left unresolved (no live card to reply
    //    under yet) is simply skipped and retried on a later poll.
    let mut changed = false;
    {
        if let Some(mut card) = cards.card(session_id).await {
            for delivery in pending {
                let Some(outcome) = resolved.get(&delivery.hash) else {
                    continue;
                };
                if !card
                    .acc
                    .file_delivery_current(&delivery.call_id, delivery.index, delivery.hash)
                {
                    // The panel was replaced after the send landed (#649): the File
                    // Message went out for a file this card no longer shows — the
                    // residual, benign best-effort artifact documented at the check
                    // site. The setter's hash guard would no-op; log it at DEBUG.
                    tracing::debug!(
                        "file content {:?} was delivered but its panel was replaced mid-send",
                        delivery.content.name
                    );
                    continue;
                }
                card.acc
                    .set_file_delivery(&delivery.call_id, delivery.index, delivery.hash, outcome);
                changed = true;
            }
            if changed {
                // A resolved delivery is rendered content, not clock churn: it owes
                // its flush and counts as progress, like a part.
                card.acc.bump_progress_mark();
            }
        }
    }
    // The batch's holds (`holds`) drop at scope exit, before the trim guard:
    // every cell this pass inserted is idle again when the guard trims both
    // caches back to the cap (ADR-0076 review round 4).
    changed
}

/// Trim `cache` back to [`CONTENT_CACHE_CAP`] without awaiting, evicting idle
/// entries oldest-first (ADR-0076 review round 4). The synchronous half of the
/// resolve path's exit trim: a cache lock is normally uncontended at exit (a
/// resolve releases each cache lock before it awaits), so the guard trims in
/// place before its caller resumes. Returns `false` when the lock is contended —
/// another resolver inside [`content_cell`]'s brief await-free window — so the
/// guard can fall back to the async [`trim_content_cache`] rather than skip the
/// trim. Idle-only eviction means a cell another resolver still holds is never
/// dropped.
fn trim_content_cache_now<T>(cache: &ContentCellCache<T>) -> bool {
    let Ok(mut cache) = cache.try_lock() else {
        return false;
    };
    while cache.len() > CONTENT_CACHE_CAP && evict_oldest_idle(&mut cache, |entry| entry.is_idle()) {}
    true
}

/// Trim `cache` back to [`CONTENT_CACHE_CAP`], evicting idle entries
/// oldest-first (ADR-0076 review round 4). The guard's async fallback for a lock
/// contended at drop; see [`trim_content_cache_now`] for the common synchronous
/// path. Idle-only eviction means a cell another resolver still holds is never
/// dropped.
async fn trim_content_cache<T>(cache: &ContentCellCache<T>) {
    let mut cache = cache.lock().await;
    while cache.len() > CONTENT_CACHE_CAP && evict_oldest_idle(&mut cache, |entry| entry.is_idle()) {}
}

/// Trims both content caches back to [`CONTENT_CACHE_CAP`] when the resolve path
/// leaves its scope (ADR-0076 review round 4): the normal return, an early
/// return, and a cancelled resolve (the future dropped mid-batch) alike.
/// [`content_cell`]'s own insertion trim only fires on the NEXT insert, so a
/// batch whose cells were all held through `join_all`/attachment would stay
/// oversized indefinitely with no later insert to reclaim it. The guard is
/// declared before the batch's holds, so it drops after they release and every
/// cell is idle when the trim runs.
struct ContentCacheTrimGuard {
    file_images: ContentCellCache<Option<String>>,
    file_uploads: ContentCellCache<Option<String>>,
}

impl Drop for ContentCacheTrimGuard {
    fn drop(&mut self) {
        // Trim synchronously when the caches are uncontended (the common case),
        // so the exit trim lands before the caller resumes. A contended lock
        // falls back to a spawned async trim so the trim is never skipped; a drop
        // outside a runtime (runtime shutdown) simply leaves the trim to
        // `content_cell`'s next insertion.
        let images_trimmed = trim_content_cache_now(&self.file_images);
        let uploads_trimmed = trim_content_cache_now(&self.file_uploads);
        if images_trimmed && uploads_trimmed {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let file_images = self.file_images.clone();
            let file_uploads = self.file_uploads.clone();
            handle.spawn(async move {
                if !images_trimmed {
                    trim_content_cache(&file_images).await;
                }
                if !uploads_trimmed {
                    trim_content_cache(&file_uploads).await;
                }
            });
        }
    }
}

/// The single-flight cell for one File Message send, keyed by `(session_id,
/// content hash)` (#649): created if absent, evicting the oldest entry NO
/// resolver holds past [`FILE_MESSAGE_SENDS_CAP`] so the guard never grows
/// without limit. Concurrent resolvers of one key share one cell, so the first's
/// send is awaited by the rest — exactly ONE send attempt per key. The returned
/// hold marks the key in flight until it drops (cancellation included), so
/// eviction never removes a key whose send a resolver is still driving. The cell
/// is the same holder-counted [`ContentCell`] the per-content upload caches use,
/// with the once-guard's own `(session, content hash)` key and `FileDelivery`
/// value.
async fn file_message_cell(sends: &FileMessageSends, key: (String, u64)) -> ContentCellHold<FileDelivery> {
    let mut sends = sends.lock().await;
    if !sends.contains_key(&key) && sends.len() >= FILE_MESSAGE_SENDS_CAP {
        evict_oldest_idle(&mut sends, |entry| entry.is_idle());
    }
    let entry = Arc::clone(sends.entry(key).or_insert_with(|| Arc::new(ContentCell::new())));
    ContentCellHold::new(entry)
}

/// The live card's message id when its panel still holds `upload`'s content at
/// its position, else `None` (#649). The content-hash revalidation and the reply
/// target are read from ONE cards-lock critical section, so the File Message is
/// replied under the very card the check just approved — a card re-pointed (a
/// split, a re-adopt) while the upload was in flight replies under its NEW id,
/// not the stale one the resolve started with. `None` when the card is gone, has
/// no message id yet, or no longer holds the content — nothing to reply under.
async fn live_file_reply_target(
    cards: &CardsHandle,
    session_id: &str,
    upload: &InFlightUpload,
) -> Option<String> {
    let card = cards.card(session_id).await?;
    if !card
        .acc
        .file_delivery_current(&upload.call_id, upload.index, upload.hash)
    {
        return None;
    }
    card.card_message_id.clone()
}

/// Resolve ONE File Content's card delivery (ADR-0076, #649): embed an image
/// within Feishu's caps, else upload the bytes once and send one File Message
/// under the live card (omitting `reply_in_thread`, so Feishu keeps the reply in
/// the card's own container — the Session's topic when it is already threaded, a
/// plain reply otherwise; ADR-0076's amendment), else `Undelivered`.
/// Best-effort: every failure degrades along the ladder (embed upload → File
/// Message → `未发送`) and never errors. `None` leaves the content unresolved
/// for a later poll — a File Message with no live card to reply under yet, or
/// one whose live panel no longer holds the file; the upload itself is already
/// cached, so only the send is retried. Returns the resolver's holds on the
/// content cells it touched, which the caller keeps alive until the delivery is
/// attached so eviction cannot drop a cell a resolver is still driving
/// (ADR-0076 review round 2).
async fn resolve_file_delivery(
    cards: &CardsHandle,
    session_id: &str,
    upload: &InFlightUpload,
) -> (Option<FileDelivery>, Vec<ContentCellHold<Option<String>>>) {
    let mut holds: Vec<ContentCellHold<Option<String>>> = Vec::new();
    // Embed first: a supported image uploads once and every later PATCH reuses
    // the key. The embed decision is the content's intrinsic embeddability
    // (already carried on `upload.embeddable`, ADR-0076 review round 4), so it
    // never depends on the panel's position or the images around it. A
    // non-image (`Ok(None)`) or a failed embed upload degrades to the File
    // Message path. The initializer is INFALLIBLE on purpose (ADR-0076 review,
    // B1): a failed upload settles the cell as `None` — the same "not
    // embeddable" verdict a decided non-image gets — so every resolver, the one
    // that lost the single-flight race included, reads ONE verdict. Were the
    // failure left as an `Err`, a waiter could re-run the upload and succeed
    // while the failing resolver still fell back to a File Message: the same
    // bytes would be both embedded and sent.
    if upload.embeddable {
        let image_cell = content_cell(&cards.file_images, upload.hash).await;
        let image_key = image_cell
            .cell()
            .get_or_init(|| async {
                match cards.feishu.upload_image(&upload.content).await {
                    Ok(key) => key,
                    Err(error) => {
                        tracing::warn!(
                            "file content {:?} embed upload failed, degrading to a File Message: {error}",
                            upload.content.name
                        );
                        None
                    }
                }
            })
            .await
            .clone();
        holds.push(image_cell);
        if let Some(image_key) = image_key {
            return (Some(FileDelivery::Embedded { image_key }), holds);
        }
    }
    // File Message: upload once, then send ONE reply that omits
    // `reply_in_thread`, so Feishu places it in the target card's own
    // container — its thread when the card is already threaded, a plain
    // quoted reply in a lobby. `Ok(None)` means past Feishu's 30MB cap —
    // nothing was uploaded.
    let file_cell = content_cell(&cards.file_uploads, upload.hash).await;
    let file_key = match file_cell
        .cell()
        .get_or_try_init(|| async { cards.feishu.upload_file(&upload.content).await })
        .await
    {
        Ok(Some(file_key)) => file_key.clone(),
        Ok(None) => {
            holds.push(file_cell);
            return (Some(FileDelivery::Undelivered), holds);
        }
        Err(error) => {
            tracing::warn!(
                "file content {:?} file upload failed: {error}",
                upload.content.name
            );
            holds.push(file_cell);
            return (Some(FileDelivery::Undelivered), holds);
        }
    };
    holds.push(file_cell);
    // The send replies under the live card; without one, leave it unresolved so
    // a later poll (with the card) retries — the upload is already cached.
    // Once-guard, single-flight (#649): a content whose File Message already went
    // out for this Session never sends a second one (a cola restart may resend —
    // accepted), and two concurrent resolvers of one key await ONE send attempt
    // instead of both missing the guard and posting duplicate File Messages. The
    // init re-validates the LIVE panel and captures the reply target in ONE
    // cards-lock critical section, then releases the lock BEFORE the network
    // send. The lock is never held across a platform await — it would stall
    // every card update on a Feishu round-trip — so the residual window is: a
    // panel replaced between this check and the send landing still gets its File
    // Message. That is a benign, best-effort artifact — ADR-0076 frames delivery
    // as best-effort and permits a resend after a restart. The delivery status
    // is only attached if the panel still matches when the send returns (the
    // setter's hash guard), and the residual case is logged at DEBUG by the
    // caller. A check that fails sends nothing and leaves the cell
    // uninitialized for a later poll.
    let cell = file_message_cell(&cards.file_messages_sent, (session_id.to_string(), upload.hash)).await;
    let delivery = match cell
        .cell()
        .get_or_try_init(|| async {
            let Some(reply_target) = live_file_reply_target(cards, session_id, upload).await else {
                return Err(());
            };
            let content = serde_json::json!({ "file_key": file_key });
            match cards.feishu.reply_message(&reply_target, "file", &content).await {
                Ok(_) => Ok(FileDelivery::SentAsFile),
                Err(error) => {
                    tracing::warn!(
                        "file content {:?} File Message send failed: {error}",
                        upload.content.name
                    );
                    Ok(FileDelivery::Undelivered)
                }
            }
        })
        .await
    {
        Ok(delivery) => Some(delivery.clone()),
        // The panel no longer holds this content: nothing was sent.
        Err(()) => None,
    };
    (delivery, holds)
}

/// Commit a planned read (spec #593): announce each entry and insert it, under
/// the cards lock. The announce is the exactly-once gate, so a plan a racing
/// render already committed is skipped — the entry renders once, wherever the
/// read met it. The plan's own class decides what it stages (spec #588, review
/// PR #595): a real Wake's completion advances the durable Wake Watermark, a
/// synthetic retirement only marks the chain's announce set (ADR-0061). Returns
/// whether any entry was inserted.
pub(super) fn commit_planned_entries(
    acc: &mut StreamAccumulator,
    mut plans: Vec<PlannedEntry>,
    endings: Endings<'_>,
) -> bool {
    // The plan may predate an awaited output read, during which a queued card
    // update can deliver and flip a shown bit (ADR-0080). Re-read the endings
    // here, under the caller's install lock, and drop any synthetic entry an
    // ending now covers, so the entry never renders twice. (The reads already
    // spent are not wasted: the entry simply does not commit.)
    let facts = endings.facts();
    retain_unrecorded(&mut plans, &facts);
    let mut inserted = false;
    for plan in plans {
        // The same window, on the Wake's side (issue #659): the run this Wake
        // completes can be retired while the plan awaited its output read — a
        // concurrent venue's commit, or a queued update that delivered — so the
        // plan's evidence gate and its own Wake gate are re-checked here too,
        // against the endings re-read after the awaits. Without this a Wake
        // planned before a retirement (or before its own ending was shown)
        // landed renders a duplicate entry: the #659 duplicate this change
        // exists to stop, on either class.
        if matches!(plan.announce, PlannedAnnounce::Wake { .. })
            && let Some((run, _class)) = &plan.ending
            && (facts.recorded(run, TaskEndingClass::Evidence)
                || acc.ending_announced(run, TaskEndingClass::Evidence)
                || wake_ending_spoken_for(&facts, acc, run))
        {
            continue;
        }
        let announced = match &plan.announce {
            PlannedAnnounce::Wake { id, created_ms, .. } => acc.announce_wake(id, *created_ms),
            PlannedAnnounce::Synthetic => match &plan.ending {
                Some((run, class)) => acc.announce_ending(run, *class),
                // No identity to name the run: the entry claims nothing, so
                // nothing gates it (the pre-ADR shape, kept).
                None => true,
            },
        };
        if !announced {
            continue;
        }
        // The Wake's own ending class joins the chain's announce set (ADR-0080):
        // its entry is placed now, so a later plan for the same run's Wake
        // ending is suppressed in-life beside the durable shown bit — exactly
        // what a synthetic retirement already does through `announce_ending`.
        if let (PlannedAnnounce::Wake { .. }, Some((run, class))) = (&plan.announce, &plan.ending) {
            acc.announce_ending(run, *class);
        }
        // A Wake's own ending is recorded on the run NOW (ADR-0080): the entry is
        // committed, so the run ended, and the durable record is what carries
        // that fact — and whether its entry was shown — past a restart. The run
        // carries no evidence ending (the gate above would have dropped the
        // plan), so this is the run's own completion, never a second claim about
        // how it ended; a 🧹 cleanup recorded on the same run is a different
        // class and stays, which is exactly #590's "a cleaned run's late Wake is
        // its own ending".
        if let (
            PlannedAnnounce::Wake {
                created_ms,
                state,
                identity,
                ..
            },
            Some((run, class)),
        ) = (&plan.announce, &plan.ending)
        {
            endings.record(
                run,
                DurableEnding {
                    class: *class,
                    state: TaskEndingState::Owed,
                    finished_at: Some(*created_ms),
                    evidence: Some(TaskEndingEvidence::Wake(state.clone())),
                    identity: identity.clone(),
                },
            );
        }
        acc.push_ledger_entry_at(plan.at, plan.entry, plan.ending.clone());
        inserted = true;
    }
    inserted
}

/// The ledger facts a transcript read owes a card (ADR-0060): the read's
/// remaining live list — so a retired task's row leaves and the still-running
/// ones stay, on a continuation's very first payload or on a yielded card's
/// in-place refresh — and the completion entries the caller planned and read
/// ([`plan_ledger_entries`] + [`read_planned_outputs`]), committed here under
/// the same one-site primitive the live render uses. `activities` is the child
/// liveness this read gathered for the ledger's live subagents, keyed by call
/// id (spec #501) — empty on the paths that gather nothing, where a stored
/// fragment is kept rather than dropped. `now_ms` is the read's clock;
/// `cadence` is the granularity its ledger clock is compared at (the live
/// render and its Wake handover at whole minutes, the yielded refresh at whole
/// seconds — [`LedgerCadence`]).
///
/// A Wake handover calls this on the OUTGOING card before its chain splits;
/// Session Sync's in-place pass calls it on a yielded card. Returns what the
/// read moved, split ([`LedgerChange`]): `rows` is content — the list, a row's
/// words, an activity's words, a committed completion entry — and `clock` is
/// only a rendered number crossing `cadence`. A terminal card that moved still
/// owes its handover PATCH; a yielded card is only PATCHed for a real change,
/// and not at all when it renders an unanswered free-text field (issue #917) —
/// both halves are deferred there, never dropped.
#[allow(clippy::too_many_arguments)] // the read's ledger inputs: acc + read + gather + clock + cadence + endings + plans + capability
pub(super) fn apply_ledger_read(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    activities: &std::collections::HashMap<String, TaskLiveness>,
    finished: &std::collections::HashSet<String>,
    now_ms: i64,
    cadence: LedgerCadence,
    endings: Endings<'_>,
    plans: Vec<PlannedEntry>,
    live_runs: bool,
) -> LedgerChange {
    if !live_runs {
        // No live-run surface (`reports_live_runs`, ADR-0106): no ledger rows,
        // no completion entries and no `⚠️ 状态待确认` marker — the client
        // declared the surface absent, so the card renders no section rather
        // than an empty one. A reattach can remove the surface mid-chain, so a
        // ledger an earlier read stored must leave too (and owe its flush).
        return acc.clear_ledger();
    }
    let mut change = acc.set_ledger_from_read(transcript, activities, finished, now_ms, cadence);
    // A committed entry is rendered content, whatever the ledger's clock did.
    if commit_planned_entries(acc, plans, endings) {
        change.rows = true;
    }
    change
}

/// Render the parts of this turn's assistant messages that haven't been
/// rendered yet, and refresh the live Background Task ledger from the read
/// with NO gathered child liveness (the sync callers — tests, the turn-end
/// reconcile — have no gather): every `subagent` row keeps the last fragment
/// that established one. Completion entries commit through the same plan/commit
/// primitives the async venues use, with no output reads (this function has no
/// backend): a Wake/runtime entry renders identity-only. The live render's own
/// entry is [`render_turn_parts`], whose caller applies the ledger from the
/// render's shared gather; a caller WITH a backend plans, reads and commits
/// through [`plan_finalization_entries`] + [`read_planned_outputs`] +
/// [`render_new_turn_parts_committing`], so its entries carry their output
/// tails too (spec #588, #593). Returns true if anything new was rendered.
///
/// The fixture drives a chainless accumulator — the test module holds no Chain
/// Record, so no card write has been confirmed and nothing is known surfaced:
/// the compaction walk's bound is `None`, exactly as a brand-new session's
/// ([`rendered_bound`]). A test that needs the confirmed bound drives the real
/// bridge instead (see `tests::compaction`).
#[cfg(test)]
pub(super) fn render_new_turn_parts(acc: &mut StreamAccumulator, transcript: &SessionTranscript) -> bool {
    let rendered = render_turn_parts(acc, transcript, &CompactionDelivery::default());
    let plans = plan_ledger_entries(acc, transcript, acc.turn_anchor(), Endings::none());
    let entries = commit_planned_entries(acc, plans, Endings::none());
    rendered
        | refresh_ledger(
            acc,
            transcript,
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            true,
        )
        .owes()
        | entries
}

/// The completion entries a FINALIZATION read owes (spec #588, #593): capture
/// the read's Turn anchor first — the same idempotent capture
/// [`render_turn_parts`] runs, so a card whose anchor this read is the first
/// to establish can still place them — then plan every entry whose
/// exactly-once gates pass. The caller spends each entry's one output read
/// outside the cards lock ([`read_planned_outputs`]) and commits the surviving
/// plan with the final render ([`render_new_turn_parts_committing`]), exactly
/// like the live path ([`render_and_flush`]).
pub(super) fn plan_finalization_entries(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    endings: Endings<'_>,
) -> Vec<PlannedEntry> {
    acc.capture_turn_anchor(transcript);
    plan_ledger_entries(acc, transcript, acc.turn_anchor(), endings)
}

/// The finalization render, with the caller's already-planned (and already
/// output-read) entries committed under the same call: the finalization path
/// plans under a brief read of the card, spends the entries' output reads
/// OUTSIDE the cards lock and commits here, so a shell completion first seen
/// on the final read carries its tail — or 「输出已不可用」 — like every other
/// venue (spec #588, #593). The commit's announce gate keeps the entry exactly
/// once whatever racing venue announced it first. `delivery` is the Session's
/// compaction delivery facts ([`compaction_delivery`]) — the durable bound and
/// the revisions a confirmed write delivered — the same input
/// [`render_turn_parts`] scopes its session-scoped compaction walk with.
pub(super) fn render_new_turn_parts_committing(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    delivery: &CompactionDelivery,
    endings: Endings<'_>,
    plans: Vec<PlannedEntry>,
    live_runs: bool,
) -> bool {
    let rendered = render_turn_parts(acc, transcript, delivery);
    let entries = commit_planned_entries(acc, plans, endings);
    rendered
        | refresh_ledger(
            acc,
            transcript,
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            live_runs,
        )
        .owes()
        | entries
}

/// The read's message positions, keyed by message id (spec #1040): the
/// equal-key tie-break and each message scope's read floor order by them.
pub(super) fn read_position_map(transcript: &SessionTranscript) -> std::collections::HashMap<&str, usize> {
    transcript
        .messages
        .iter()
        .enumerate()
        .map(|(position, message)| (message.id.as_str(), position))
        .collect()
}

/// Render the parts of this turn's assistant messages that haven't been
/// rendered yet (the live Background Task ledger is the caller's: the render's
/// shared gather has to run between the parts and the ledger). Returns true if
/// anything new was rendered.
///
/// Turn membership is the Session Transcript's shared `turn_for_user`
/// projection, anchored on the Turn's own anchor — the SERVER's message
/// identity and time for this turn (#190). Filtering against cola's submit
/// clock instead dropped the new turn's parts when the server ran behind cola,
/// and bled the previous turn's parts into the new card when it ran ahead.
/// Until the anchor is observed none of the Turn's OWN content renders: with
/// two skewed clocks there is no threshold that tells the two turns apart.
/// The seed's live set is the exception — call identity, not time, resolves
/// it — so it reconciles before the gate ([`resolve_seeded_calls`]).
///
/// A message still in flight (no server completion stamp) is rendered while
/// it can still be producing: one created within the turn always is, and one
/// the previous run left streaming when this turn began stays live content
/// while its newest activity is recent (#310) — an orphan the server was
/// killed in goes quiet past the transcript's staleness window and stops
/// belonging, so it cannot replay its parts into every later turn (#378).
/// A completed message belongs to this turn when it finished at/after
/// the anchor — either created within the turn or still being produced as the
/// turn began — while one that finished before the anchor stays the previous
/// turn's and never bleeds in (#190).
///
/// `delivery` is the Session's compaction delivery facts ([`compaction_delivery`]):
/// the durable bound the walk skips past and the revisions a confirmed write has
/// delivered. It is the SESSION's delivered past, not this card's, which is why
/// it is passed in rather than read off `acc` — a fresh Turn's accumulator is
/// deliberately cursorless.
pub(super) fn render_turn_parts(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    delivery: &CompactionDelivery,
) -> bool {
    // Issue #1569: the surfacing drain has no renderer; keep a yielded card Waiting.
    let cast = state::DrainYielded::capture(acc);
    acc.capture_turn_anchor(transcript);
    // The orphan gap this accumulator owes (spec #561, review #569) renders
    // first, on the first read that can place its cursor: the content was never
    // on a card, while the chain's Rendered Cursor has already advanced past
    // the delivered content that follows it — one frontier cannot express both.
    let gap_rendered = render_pending_gap_once(acc, transcript);
    // The seed's live set (spec #561) reconciles on EVERY render read, before
    // the anchor gate below: a seeded call is resolved by call identity against
    // the whole read, so it needs no Turn anchor. In the canonical restart
    // window the fresh Turn's message is queued behind the still running
    // orphan run, leaving the anchor unobserved for as long as that run lasts —
    // gating the live set on it would freeze the panel at its takeover status
    // for exactly that window. The projection's seed and the message-first
    // seed enter the same set: its live-set calls resolve by identity here, a
    // settled one joining the timeline exactly once and a running one riding
    // the live tail display-only.
    // The live set reconciles on every read — `||` would skip it whenever the
    // gap rendered (spec #561, review #569).
    let mut rendered_any = resolve_seeded_calls(acc, transcript);
    rendered_any |= gap_rendered;
    // The Session's compaction facts (ADR-0082) render before the anchor gate,
    // for the same reason the live set does: a compaction is a fact of the
    // SESSION, not of this Turn's window, so one that ran while the session was
    // idle — before this Turn's anchor, or before the anchor is observed at all
    // — still belongs on this card, at its own server time. `delivery` carries
    // the Session's confirmed revisions and positional bound, so a row an
    // earlier card already showed is never replayed onto this one.
    rendered_any |= render_compactions(acc, transcript, delivery);
    // The seed (spec #561) resolves against THIS read: its at-or-before-the-
    // frontier rule uses the read's own message order. The positions map serves
    // both walks below — the seed's own scope and the accumulator's window.
    let message_positions: std::collections::HashMap<&str, usize> = if acc.seed().is_some() {
        read_position_map(transcript)
    } else {
        std::collections::HashMap::new()
    };
    // The seed's own Turn window (spec #561, ticket #565): a seed carried onto
    // a card whose Turn is a DIFFERENT one — the message-first race — walks the
    // orphaned Turn before the accumulator's own window, so the run's final
    // undelivered tail renders as a continuation. It runs before the anchor
    // gate below for the same reason the live set does: while the new message
    // is queued behind the orphan run the anchor is unobserved for as long as
    // that run lasts.
    let mut seeded_messages: std::collections::HashSet<MessageId> = std::collections::HashSet::new();
    if let Some(scope) = seed_scope(acc) {
        rendered_any |= render_seed_scope(acc, transcript, &scope, &message_positions, &mut seeded_messages);
    }
    let Some(anchor) = acc.turn_anchor().cloned() else {
        state::DrainYielded::restore(cast, acc);
        return rendered_any;
    };
    // The Turn's change index (#477) is NOT read here: it is resolved once at
    // the Turn's settle from the artifact's own source (ADR-0087), and the
    // card renders no estimate while the Turn runs (issue #830). An anchorless
    // card never reaches here, which is also why it can never offer the button.
    //
    // A merged Wake's completion entry (spec #593) is planned and committed by
    // the caller — [`plan_ledger_entries`] + [`read_planned_outputs`] +
    // [`commit_planned_entries`] — so its output read happens outside the cards
    // lock. The timeline keys the entry before the work it announces, so
    // committing it here or after the parts render is one card.
    let seed = acc.seed().cloned();
    let turn = transcript.turn_for_user(&anchor);
    let read_positions = read_position_map(transcript);
    // One walk for the whole pass (spec #1040): it carries the read's message
    // positions and nothing else, so the accumulator stays free for preparation
    // between placements.
    let mut walk = Timeline::walk(&read_positions);
    // A card rendering an unanswered free-text field must not consume this
    // background update: otherwise the first pass removes it from "new" and
    // the post-answer pass has nothing left to show (#917 / card-repaints).
    if !acc.awaits_typed_answer()
        && !acc.capabilities().plan.is_absent()
        && let Some(todo) = turn.todo
    {
        rendered_any |= acc.set_todo_list(todo, None, false);
    }
    // The order floor carries across the whole walk: a `Now` in an earlier
    // message must not leave a later message's part above it (issue #1022).

    let messages = &turn.messages;
    for message in messages.iter().copied() {
        // A message the seed's own scope already walked is done: walking it
        // again would render its frontier part's suffix twice in one pass.
        if seeded_messages.contains(&message.id) {
            continue;
        }
        // An error-card retry carries the failed attempt's baseline (#387):
        // its messages stay suppressed, so the rebuilt card streams only the
        // new attempt instead of replaying the old window. Every message this
        // attempt examines is recorded, so a later retry can suppress it too.
        if acc.baseline_suppresses(message.id.as_str()) {
            continue;
        }
        acc.observe_message(message.id.as_str());
        // Capture the answering model + token usage for the card footer.
        capture_footer_model(acc, message);
        // An in-flight step is its own assistant message and carries all-zero
        // usage until it finishes. Capturing that zero would wipe the last
        // completed step's figure and hide the footer's 📊 segment mid-turn.
        if let Some(tokens) = &message.tokens {
            let used = tokens.context_used();
            if used > 0 {
                acc.set_context_tokens(used);
            }
        }
        let message_pos = message_positions.get(message.id.as_str()).copied();
        // The part order keys this message's card entries sort by (issue #1022):
        // V2 text parts carry no time, so they borrow the previous part's. One
        // message scope serves every part of this message (spec #1040): it
        // applies the receipt cut, the read floor and the live-slice clamp, so
        // this loop never sets either floor by hand.
        let order_keys = part_order_times(message);
        let following: Vec<(usize, i64)> = order_keys
            .iter()
            .enumerate()
            .filter_map(|(index, key)| key.map(|key| (index, key)))
            .collect();
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            message.time.map(|time| time.created),
            &message.id,
            &pinned,
        );
        for (index, part) in message.parts.iter().enumerate() {
            let cut = match (seed.as_ref(), message_pos) {
                (Some(seed), Some(pos)) => seed.cut(pos, index),
                _ => crate::bridge::turn::state::SeedCut::Undelivered,
            };
            match cut {
                // At or before the frontier: already delivered. It is marked
                // delivered (not rendered), so the content-keyed dedup and the
                // content-diff probe both see the earlier body's delivery. A
                // tool here stays in the display-only seeded set when it is
                // still running (its identity reconciliation keeps it current)
                // — only a position the window actually renders retires it.
                crate::bridge::turn::state::SeedCut::Delivered => acc.mark_delivered_part(&message.id, part),
                crate::bridge::turn::state::SeedCut::Frontier(delivered) => {
                    if render_seeded_part_scoped(
                        acc,
                        message,
                        index,
                        part,
                        delivered,
                        order_keys[index],
                        &mut scope,
                    ) {
                        rendered_any = true;
                    }
                }
                crate::bridge::turn::state::SeedCut::Undelivered => {
                    // A seeded call the Turn's own window now renders is the
                    // Turn's own live panel again: it leaves the display-only
                    // seeded set, so the ordinary rules (the #284 live-panel
                    // guard included) apply to it exactly as they did before
                    // the seed existed.
                    if let Part::Tool(call) = part {
                        acc.retire_seeded_call(&call.identity.call_id);
                    }
                    // The part's own position identifies it for the Rendered
                    // Cursor frontier (spec #561): parts carry no id (AGENTS.md
                    // pitfall `wire-shapes`), so the message identity plus the
                    // ordinal is the whole position.
                    if render_part_scoped(acc, message, index, part, order_keys[index], &mut scope) {
                        rendered_any = true;
                    }
                }
            }
        }
        // Settled tools are seated after the message's parts, so a settle's
        // cap sees every later same-message entry.
        scope.finish(acc.timeline_mut(), &following);
    }
    hand_over_absorbed_wakes(acc, transcript, &read_positions, delivery, &anchor);
    state::DrainYielded::restore(cast, acc);
    rendered_any
}

/// Hand every Wake whose resumed work this card has now SHOWN over to it (issue
/// #1087): a COMPLETION that landed while the run was still going was absorbed
/// by that run, its work placed on the same card, and the card owes no
/// continuation for it once it ends. Without this mark a card's ending left the
/// Wake reading as an un-handed-over genuine resumption, and Session Sync's Wake
/// step opened a Fresh 「🔔 已恢复执行」 card that re-rendered the tail the
/// finished card already showed.
///
/// Completion sources only ([`WakeSource::is_completion`]): a restart or
/// interrupt Wake is a resumption, not a task completing where it lived, and
/// ADR-0066 keeps its 承接 split however much of the run the card rendered —
/// marking one would silently skip that split.
///
/// The mark belongs HERE, where the parts land, and not at the completion
/// entry's commit: a yielded card's ledger refresh places a Wake's entry while
/// its work is still unrendered (live 2026-10-01), and that entry is not a
/// handoff (ADR-0066, [`StreamAccumulator::hand_over_wake`]). A mark is
/// idempotent, so every later pass over the same card re-asks and writes
/// nothing — and a card whose work arrived in a read that placed no part (a
/// venue this walk never reached) is still judged by
/// [`wake_work_covered`]'s own content diff in the Wake step.
fn hand_over_absorbed_wakes(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    read_positions: &std::collections::HashMap<&str, usize>,
    delivery: &CompactionDelivery,
    anchor: &TurnAnchor,
) {
    let mut absorbed = Vec::new();
    for wake in &transcript.wakes {
        // Only this card's own window: a Wake older than the anchor belongs to
        // a card that has already dealt with it, and its work is not here.
        if !wake.source.is_completion()
            || !wake
                .created_ms
                .is_some_and(|created| created >= anchor.created_ms)
            || acc.has_handed_over_wake(wake.id.as_str())
        {
            continue;
        }
        if wake_work_covered(acc, transcript, read_positions, wake, delivery) {
            absorbed.push(wake.id.as_str().to_string());
        }
    }
    for wake_id in absorbed {
        acc.hand_over_wake(&wake_id);
    }
}

/// The Session Sync half of issue #1087's floor (the render walk's half is
/// [`hand_over_absorbed_wakes`]): a terminal chain card that already SHOWS the
/// newest completion Wake's work was handed that work over when it rendered, so
/// re-asking the same content diff here records the handoff for any card the
/// render walk never marked — one written before that mark existed, or whose
/// work reached it through a venue that placed no part. Without it the card
/// would read as a genuine un-handed-over resumption and the Fresh arm would
/// re-post work the card already carries. A restart/interrupt Wake is
/// deliberately outside this floor (ADR-0066 keeps its 承接 split), and a Wake
/// the card already handed over is a no-op.
pub(super) fn hand_over_absorbed_wake(
    card: &mut state::CardSession,
    transcript: &SessionTranscript,
    read_positions: &std::collections::HashMap<&str, usize>,
    newest_wake: Option<&Wake>,
    delivery: &CompactionDelivery,
) {
    if card.is_chain_card()
        && !card.is_running()
        && let Some(wake) = newest_wake
        && wake.source.is_completion()
        && !card.acc.has_handed_over_wake(wake.id.as_str())
        && wake_work_covered(&card.acc, transcript, read_positions, wake, delivery)
    {
        card.acc.hand_over_wake(wake.id.as_str());
    }
}

/// Whether this card already SHOWS the work the Wake's resumption produced
/// (issue #1087, ADR-0066): the Fresh probe's own content diff
/// ([`renders_new_content`]) run against THIS card's rendered state instead of
/// an empty accumulator, plus the fact that a part from a message the read
/// places after the Wake's own message is actually on the card. A Wake with no
/// rendered content after it is never covered — its work may still arrive, and
/// the continuation that renders it is exactly what stays owed. A read that no
/// longer carries the Wake's message (a page cap) or one that carried no usable
/// server time answers `false`: coverage is never inferred.
pub(super) fn wake_work_covered(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    read_positions: &std::collections::HashMap<&str, usize>,
    wake: &Wake,
    delivery: &CompactionDelivery,
) -> bool {
    let (Some(anchor), Some(wake_at)) = (wake.anchor(), read_positions.get(wake.id.as_str())) else {
        return false;
    };
    let shows_later = acc.timeline().iter().any(|item| {
        item.source()
            .and_then(|source| read_positions.get(source.message_id().as_str()))
            .is_some_and(|position| position > wake_at)
    });
    shows_later && !renders_new_content(acc, transcript, &anchor, delivery)
}

/// Whether the Wake's OWN content is unrendered on this card (issue #1229).
///
/// A job's completion notice is a `synthetic` message: V2 keeps that verbatim as
/// its role, so [`SessionTranscript::turn_for_user`] — whose membership is
/// assistant messages — never carries it, and [`renders_new_content`] cannot see
/// it. A yielded card whose job finishes while the model is idle (no assistant
/// follow-up) therefore read as "nothing new": the Wake step returned `None`,
/// the notice's completion entry waited for a ledger-refresh tick the next user
/// message could beat, and the notice was dropped.
///
/// The Wake counts when it is one that renders a completion entry of its own (a
/// job marker — a genuine resumption's work belongs to the Turn window, not this
/// check), its message is at/after the card's delivered frontier, its own text
/// is not already on the timeline, and its entry was neither announced nor
/// handed over — so a notice the card already shows never resumes it twice.
///
/// A run whose completion entry the plan suppresses has no content to render, so
/// its notice is not content either: an **Evidence** ending already recorded (or
/// announced by this chain for a retirement committed in this life — the same
/// fact twice, issue #659), or the run's own **Wake** ending already spoken for
/// ([`wake_ending_spoken_for`], ADR-0080 — one ending serves the run, so a
/// second Wake naming it plans nothing). Both gates, the run key and the exact
/// predicates are the plan's own ([`wake_run`]), so the probe and the plan
/// cannot disagree: counting the notice would resume the card with the resuming
/// header and an empty body (#1229).
pub(super) fn wake_renders_new_content(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    read_positions: &std::collections::HashMap<&str, usize>,
    facts: &EndingFacts,
    wake: &Wake,
    delivery: &CompactionDelivery,
) -> bool {
    if wake.source.is_genuine_resumption() || crate::bridge::tasks::wake_task_kind(&wake.source).is_none() {
        return false;
    }
    let Some(position) = read_positions.get(wake.id.as_str()).copied() else {
        return false;
    };
    if delivery.bound.is_some_and(|bound| position < bound) {
        return false;
    }
    // At or below the durable Wake Watermark: an earlier card already announced
    // it (ADR-0061), exactly as [`plan_wake_entries`] reads the floor.
    if acc
        .wake_floor()
        .zip(wake.created_ms)
        .is_some_and(|(floor, created)| created <= floor)
    {
        return false;
    }
    // The same Evidence-class suppression [`plan_wake_entries`] applies before
    // it builds the entry (issue #659, #1229): the retirement already claims the
    // run ended, so the notice's entry is the same fact twice and renders
    // nothing. Same run key ([`wake_run`]), same two gates — the durable record
    // and this chain's announce set — so the gate LOGIC cannot diverge. The plan
    // reads the facts again under the write lock; an ending recorded in that gap
    // is the bounded residue, not a second rule.
    let retired = wake_retired_task(wake, transcript);
    let run = wake_run(wake, retired.as_ref());
    if let Some(run) = &run
        && (facts.recorded(run, TaskEndingClass::Evidence)
            || acc.ending_announced(run, TaskEndingClass::Evidence))
    {
        return false;
    }
    // The run's OWN Wake ending being spoken for suppresses the entry too
    // (ADR-0080), and the gate is the run's, not the Wake's: two distinct
    // completion Wakes can name ONE run, and once the first Wake's ending is
    // SHOWN the plan skips the second's entry as well — even though that
    // second Wake's own id was never announced. The probe must ask the same
    // question, or it counts the second notice as content and resumes the card
    // with no entry to render (#1229).
    if let Some(run) = &run
        && wake_ending_spoken_for(facts, acc, run)
    {
        return false;
    }
    let shows_text = acc.timeline().iter().any(|item| {
        item.source()
            .is_some_and(|source| source.message_id().as_str() == wake.id.as_str())
    });
    !shows_text && !acc.wake_announced(wake.id.as_str()) && !acc.has_handed_over_wake(wake.id.as_str())
}

/// Render the orphan gap this accumulator owes, once (spec #561, review #569):
/// the first read whose cursor the gap's own Turn window can place renders the
/// tail, clears the in-memory pending value, and marks
/// [`StreamAccumulator::gap_rendered`] — the first confirmed write of a body
/// that includes the content clears the durable fact. A read that cannot place
/// it yet leaves the gap pending for the next one. One INFO line records the
/// landing (never content).
fn render_pending_gap_once(acc: &mut StreamAccumulator, transcript: &SessionTranscript) -> bool {
    // The accumulator keeps the durable gap (its cursor advances only through
    // confirmed writes): `gap_rendered` is the one-shot render gate, so a
    // partial render still leaves the fact — and its remaining tail — visible
    // to the re-point that carries it on.
    if acc.gap_rendered() {
        return false;
    }
    let Some(gap) = acc.pending_gap().cloned() else {
        return false;
    };
    // A TRUNCATED read is a prefix (spec #561, review #569): render what it
    // shows, but NEVER treat the gap as rendered through — its end may be
    // beyond the page cap, so nothing may mark it complete and the walk runs
    // again on the next read, until a complete one shows the end.
    acc.set_gap_truncated(transcript.truncated);
    if !render_pending_gap(acc, transcript, &gap) {
        return false;
    }
    if transcript.truncated {
        return true;
    }
    acc.mark_gap_rendered();
    tracing::info!(
        "orphan gap: session {} rendered its pending tail",
        acc.session_id().unwrap_or("")
    );
    true
}

/// The gap walk itself: the orphaned Turn's window, cut at the gap's cursor —
/// the same shape the message-first seed's scope uses, but with NO source on
/// the pushed entries. The chain's Rendered Cursor already covers everything
/// that follows the gap, so a successor built from them can never offer a
/// frontier older than it (spec #561, review #569).
fn render_pending_gap(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    gap: &crate::bridge::chain::PendingGap,
) -> bool {
    let cursor = &gap.cursor;
    let anchor = &gap.anchor;
    let Some(seed) = state::CursorSeed::for_orphan_resolving(transcript, cursor, anchor) else {
        return false;
    };
    if seed.frontier.is_none() {
        return false;
    }
    let message_positions = read_position_map(transcript);
    // One walk for the whole gap pass (spec #1040).
    let mut walk = Timeline::walk(&message_positions);
    // The gap's window ends where the NEXT Turn begins (spec #561, review
    // #569): `turn_for_user` has no upper end, so without a bound the walk
    // would swallow every later Turn — content a later card already showed,
    // which the durable cursor advanced past, and which must never be
    // re-rendered as part of the gap. The gap carries the Turn the chain moved
    // to when it was recorded; a gap that names no bound falls back to the
    // read's next user message after the gap's anchor.
    let bound_pos = gap
        .bound
        .as_ref()
        .and_then(|bound| message_positions.get(bound.as_str()).copied())
        .or_else(|| next_user_position(transcript, &message_positions, anchor));
    let mut rendered = false;

    let messages = transcript.turn_for_user(anchor).messages;
    for message in messages.iter().copied() {
        let Some(pos) = message_positions.get(message.id.as_str()).copied() else {
            continue;
        };
        if let Some(bound_pos) = bound_pos
            && pos >= bound_pos
        {
            continue;
        }
        let order_keys = part_order_times(message);
        let following: Vec<(usize, i64)> = order_keys
            .iter()
            .enumerate()
            .filter_map(|(index, key)| key.map(|key| (index, key)))
            .collect();
        // One message scope serves every part of this message (spec #1040).
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            message.time.map(|time| time.created),
            &message.id,
            &pinned,
        );
        for (index, part) in message.parts.iter().enumerate() {
            match seed.cut(pos, index) {
                crate::bridge::turn::state::SeedCut::Delivered => {
                    acc.mark_delivered_part(&message.id, part);
                }
                crate::bridge::turn::state::SeedCut::Frontier(delivered) => {
                    // A part the walk renders registers its message as gap
                    // content (spec #561, review #569): the chain cursor must
                    // never be built from these entries, while the gap's own
                    // progress is read from them.
                    acc.mark_gap_message(message.id.clone());
                    if render_gap_part_scoped(
                        acc,
                        message,
                        index,
                        part,
                        delivered,
                        order_keys[index],
                        &mut scope,
                    ) {
                        rendered = true;
                    }
                }
                crate::bridge::turn::state::SeedCut::Undelivered => {
                    acc.mark_gap_message(message.id.clone());
                    // A seeded call the gap renders is an ordinary settled
                    // panel again: it leaves the display-only seeded set,
                    // exactly as in the accumulator's own window.
                    if let Part::Tool(call) = part {
                        acc.retire_seeded_call(&call.identity.call_id);
                    }
                    if render_part_scoped(acc, message, index, part, order_keys[index], &mut scope) {
                        rendered = true;
                    }
                }
            }
        }
        scope.finish(acc.timeline_mut(), &following);
    }
    rendered
}

/// The read position of the user message that ends a gap's window when the gap
/// names none: the first user message after the gap's anchor (spec #561, review
/// #569), in the read's own order. `None` when the read carries no later user
/// message — the gap's Turn is then the last one and nothing follows to bound.
fn next_user_position(
    transcript: &SessionTranscript,
    message_positions: &std::collections::HashMap<&str, usize>,
    anchor: &TurnAnchor,
) -> Option<usize> {
    transcript
        .messages
        .iter()
        .filter(|message| message.role == crate::backend::MessageRole::User)
        .filter_map(|message| message_positions.get(message.id.as_str()).copied())
        .filter(|pos| {
            transcript.messages[*pos]
                .time
                .as_ref()
                .is_some_and(|time| time.created > anchor.created_ms)
        })
        .min()
}

/// One gap part whose cut is its frontier: the undelivered suffix (with its
/// markdown lead), pushed with its source so the gap's own progress can be read
/// back from the body — the chain cursor skips it by message
/// ([`StreamAccumulator::gap_messages`]), so it can still never lower the
/// chain's frontier.
fn render_gap_part_scoped(
    acc: &mut StreamAccumulator,
    message: &crate::backend::TranscriptMessage,
    index: usize,
    part: &Part,
    delivered: usize,
    order_at: Option<i64>,
    scope: &mut MessageScope<'_, '_>,
) -> bool {
    let message_id = message.id.clone();
    let (full, started_at, is_text) = match part {
        Part::Text(text) => (text.text.as_str(), text.started_at, true),
        Part::Reasoning(reasoning) => (reasoning.text.as_str(), reasoning.started_at, false),
        // The gap's cut resolved to a tool: render it whole — the ordinary
        // scoped render's own dedup decides.
        _ => return render_part_scoped(acc, message, index, part, order_at, scope),
    };
    let full_len = full.chars().count();
    // The CUT reads the content this accumulator already pushed, never the
    // card's display-capped extent (issue #1025): a >cap reasoning entry holds
    // characters its extent does not count, and cutting at the extent would
    // push them again on every read.
    let held = acc.source_held_chars(&PartSource::at(message_id.clone(), index));
    let cut = held.max(delivered).min(full_len);
    let prefix: String = full.chars().take(cut).collect();
    let suffix: String = full.chars().skip(cut).collect();
    acc.mark_delivered_part(&message_id, part);
    if suffix.is_empty() {
        return false;
    }
    let lead = crate::feishu::card::sanitize::neutralize_tail(&prefix, &suffix);
    let source = PartSource::new(message_id, index, cut, None);
    let facts = PartFacts {
        form: if is_text {
            PartForm::Text
        } else {
            PartForm::Reasoning
        },
        key_at: order_at,
        shown_at: started_at,
        source: Some(source.clone()),
    };
    if is_text {
        acc.push_text_scoped(scope, facts, suffix, lead)
            .expect("the message scope accepts its own placement");
        acc.mark_streaming();
    } else {
        acc.push_reasoning_scoped(scope, facts, suffix, lead)
            .expect("the message scope accepts its own placement");
        acc.mark_reasoning();
    }
    // The digest fingerprints EXACTLY the delivered prefix this body reports,
    // read back after the push (spec #561, review #569; issue #1025).
    acc.stamp_source_digest(&source, full);
    true
}

/// The seed's own Turn window, when it is not the accumulator's (spec #561,
/// ticket #565): the message-first seed carries the orphaned Turn's anchor, so
/// its walk runs in addition to — and before — the accumulator's own window.
/// The projection's seed has no scope (its Turn IS the accumulator's).
fn seed_scope(acc: &StreamAccumulator) -> Option<TurnAnchor> {
    acc.seed()
        .and_then(|seed| seed.scope.clone())
        .filter(|scope| acc.turn_anchor() != Some(scope))
}

/// Render the seed's own Turn window ([`seed_scope`]) through the cursor cut:
/// the frontier part renders its undelivered suffix, everything after it
/// renders normally, and everything at or before it is marked delivered. Every
/// message walked is recorded in `walked`, so the accumulator's own window
/// below skips it and one pass renders each part exactly once. A seed with no
/// frontier walks nothing — its live set alone resolves by identity, the
/// cursorless fallback. Returns whether content entered the card.
fn render_seed_scope(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    scope: &TurnAnchor,
    message_positions: &std::collections::HashMap<&str, usize>,
    walked: &mut std::collections::HashSet<MessageId>,
) -> bool {
    let Some(seed) = acc.seed().cloned() else {
        return false;
    };
    if seed.frontier.is_none() {
        return false;
    }

    // When the accumulator OWES the durable gap this scope is the window of
    // (spec #561, review #569), the seed's render IS the gap's render: its
    // entries are tagged so the chain cursor skips them and the gap's own
    // progress can be read back, and `gap_rendered` keeps the gap walk from
    // rendering the same tail again in-process — while the durable fact stays
    // until a confirmed write covers the gap's end.
    let gap_scope = acc
        .pending_gap()
        .is_some_and(|gap| gap.anchor.message_id == scope.message_id);
    let mut rendered = false;

    // One walk for the whole seed pass (spec #1040).
    let mut walk = Timeline::walk(message_positions);
    let messages = transcript.turn_for_user(scope).messages;
    for message in messages.iter().copied() {
        walked.insert(message.id.clone());
        let Some(pos) = message_positions.get(message.id.as_str()).copied() else {
            continue;
        };
        let order_keys = part_order_times(message);
        let following: Vec<(usize, i64)> = order_keys
            .iter()
            .enumerate()
            .filter_map(|(index, key)| key.map(|key| (index, key)))
            .collect();
        // One message scope serves every part of this message.
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            message.time.map(|time| time.created),
            &message.id,
            &pinned,
        );
        for (index, part) in message.parts.iter().enumerate() {
            match seed.cut(pos, index) {
                crate::bridge::turn::state::SeedCut::Delivered => acc.mark_delivered_part(&message.id, part),
                crate::bridge::turn::state::SeedCut::Frontier(delivered) => {
                    if gap_scope {
                        acc.mark_gap_message(message.id.clone());
                    }
                    if render_seeded_part_scoped(
                        acc,
                        message,
                        index,
                        part,
                        delivered,
                        order_keys[index],
                        &mut scope,
                    ) {
                        rendered = true;
                    }
                }
                crate::bridge::turn::state::SeedCut::Undelivered => {
                    // A seeded call this walk renders is an ordinary live panel
                    // again: it leaves the display-only seeded set, exactly as
                    // in the accumulator's own window.
                    if let Part::Tool(call) = part {
                        acc.retire_seeded_call(&call.identity.call_id);
                    }
                    if gap_scope {
                        acc.mark_gap_message(message.id.clone());
                    }
                    if render_part_scoped(acc, message, index, part, order_keys[index], &mut scope) {
                        rendered = true;
                    }
                }
            }
        }
        scope.finish(acc.timeline_mut(), &following);
    }
    if gap_scope && rendered {
        acc.mark_gap_rendered();
    }
    rendered
}

/// The Session's compaction delivery facts one render pass consults (ADR-0082
/// §3, issue #1049): the durable positional bound the pre-#1049 rule leaned on,
/// the revisions a **confirmed** card write has delivered, and the revisions a
/// queued (owed) payload is still delivering. The bound alone could not tell a
/// terminal revision's update from a replay across a split or a restart,
/// because a confirmed `running` row advances it too; the revision set can, and
/// falls back to the bound for a position it does not know (a version-1
/// sidecar, or one evicted past its cap).
#[derive(Clone, Debug, Default)]
pub(super) struct CompactionDelivery {
    /// The read position of the newest message a confirmed card write surfaced
    /// ([`rendered_bound`]).
    pub(super) bound: Option<usize>,
    /// The revisions a confirmed card write delivered, oldest-confirmed first.
    pub(super) delivered: Vec<DeliveredCompaction>,
    /// The revisions a recoverably-failed body's queued payload is delivering.
    /// A fact matching one is already on its way to a card; the walk must not
    /// seat it again while the payload's fate is open. If the payload never
    /// lands, the owed mirror clears and the next read re-owes it.
    pub(super) pending: Vec<DeliveredCompaction>,
}

impl CompactionDelivery {
    /// The revision recorded at `source`'s position, if one was delivered.
    fn recorded(&self, source: &PartSource) -> Option<&DeliveredCompaction> {
        self.delivered
            .iter()
            .find(|recorded| recorded.names(source.message_id(), source.index()))
    }

    /// Whether `fact` at `source` is already being delivered by a queued
    /// recoverably-failed body.
    fn pending(&self, source: &PartSource, fact: &Compaction) -> bool {
        let digest = revision_digest(fact);
        self.pending.iter().any(|pending| {
            pending.names(source.message_id(), source.index())
                && pending.status == fact.status
                && pending.digest == digest
        })
    }
}

/// Read the Session's compaction delivery facts (issue #1049) — the durable
/// bound, the revisions a confirmed write delivered, and the revisions a queued
/// payload is still delivering — under the caller's existing card lock, so the
/// probe and the render it guards see one instant.
pub(super) fn compaction_delivery(
    cards: &CardsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> CompactionDelivery {
    CompactionDelivery {
        bound: rendered_bound(cards, session_id, transcript),
        delivered: cards.chains.delivered_compactions(session_id),
        pending: cards
            .chains
            .owed_rendered()
            .into_iter()
            .filter(|(_, owed)| owed.session_id == session_id)
            .flat_map(|(_, owed)| owed.rendered_compactions)
            .collect(),
    }
}

/// Render the Session's compaction facts this card does not carry yet
/// (ADR-0082). A compaction is a fact of the **Session**, not of a Turn, so the
/// rows come from the transcript's own [`Part::Compaction`] positions — never
/// from [`SessionTranscript::turn_for_user`] — and one that precedes this Turn's
/// anchor (it ran while the session was idle) still belongs on this Turn's card,
/// at its own server time among the parts. The walk runs before the anchor gate
/// for the same reason: a compaction needs no Turn anchor to be placed.
///
/// A position whose terminal revision a confirmed write already delivered, or
/// whose row this card's live slice already carries at that revision, is
/// skipped; one the Session's timeline is already showing at an older revision
/// updates in place, and one a split finalized is placed fresh on the successor.
/// Returns whether a row entered the card.
fn render_compactions(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    delivery: &CompactionDelivery,
) -> bool {
    if !acc.capabilities().compaction {
        return false;
    }
    let owed = owed_compactions(acc, transcript, delivery);
    if owed.is_empty() {
        return false;
    }
    let read_positions = read_position_map(transcript);
    // One walk, one message scope per row: the row is keyed at its MESSAGE's
    // server time, and that scope's floor is the same message cut a turn part
    // gets (issue #1023). The admission's own `receipt_cut_floor(message_time)`
    // is the same cut, so applying both is idempotent.
    acc.place_compactions(&read_positions, owed);
    true
}

/// Whether the session-scoped compaction walk would add a row to `acc` — the
/// probe half of [`render_compactions`], so the settled-read gate and the render
/// it guards can never disagree. Both read the one [`CompactionDelivery`]
/// [`compaction_delivery`] resolves for the Session.
pub(super) fn renders_compactions(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    delivery: &CompactionDelivery,
) -> bool {
    if !acc.capabilities().compaction {
        return false;
    }
    transcript.messages.iter().enumerate().any(|(position, message)| {
        !acc.baseline_suppresses(message.id.as_str())
            && message.parts.iter().enumerate().any(|(index, part)| {
                let Part::Compaction(fact) = part else {
                    return false;
                };
                compaction_owed(
                    acc,
                    &PartSource::at(message.id.clone(), index),
                    position,
                    fact,
                    delivery,
                )
            })
    })
}

/// Whether the compaction `fact` at transcript `position` is owed this card
/// (ADR-0082 §3, issue #1049). The decision has three sources, strongest first:
///
/// 1. **This card's live slice** already carries the row at that position: the
///    fact updates it in place iff its rendered revision changed. A finalized
///    or sealed entry is not this card's, so it is not consulted — that is the
///    split case, where the row is on an earlier card.
/// 2. **A confirmed delivery** at the position: an identical revision is a
///    replay; a different terminal revision is the update the old positional
///    bound wrongly suppressed; a `running` fact after a delivered terminal
///    one is a stale read and must not regress the row. This is the restart
///    case.
/// 3. **Nothing delivered at the position**: the positional bound keeps
///    exactly-once for a pre-#1049 or evicted delivery, so a fresh Turn never
///    replays an older card's row.
fn compaction_owed(
    acc: &StreamAccumulator,
    source: &PartSource,
    position: usize,
    fact: &Compaction,
    delivery: &CompactionDelivery,
) -> bool {
    // The row this body's live slice already carries AT THIS POSITION, at
    // whatever revision. Two distinct compactions may render the same fields,
    // and only their positions tell them apart; a carried row is an UPDATE,
    // never a replay.
    if let Some(carried) = acc.live_compaction_row(source) {
        if same_row(carried, fact) {
            return false;
        }
        // A terminal row this card already shows is not regressed by a stale
        // `running` read, the same guard the delivered set applies below.
        return !(carried.status != CompactionStatus::Running && fact.status == CompactionStatus::Running);
    }
    // A recoverably-failed body's queued payload is already carrying this exact
    // revision to a card (a finalized split prefix, typically). Seating it here
    // too would show it twice when that payload lands; if the payload never
    // lands, the owed mirror clears and the next read re-owes it.
    if delivery.pending(source, fact) {
        return false;
    }
    if let Some(recorded) = delivery.recorded(source) {
        // A different revision at a position a confirmed write delivered is
        // owed — that is the terminal revision a split finalized or a restart
        // outlived. Equality is the row's own rendered revision, the same
        // identity `same_row` uses; `status` and the digest are both its
        // fields.
        let same = recorded.status == fact.status && recorded.digest == revision_digest(fact);
        if same {
            return false;
        }
        // A delivered terminal row read back as `running` is a stale read, not
        // a revision update: keep the terminal row rather than regress it.
        return !(recorded.status != CompactionStatus::Running && fact.status == CompactionStatus::Running);
    }
    !delivery.bound.is_some_and(|bound| position <= bound)
}

/// The compaction facts this read owes this card, in server order: every
/// [`compaction_owed`] part, with its message's server time. Messages an
/// error-card retry's baseline suppresses are skipped. The fact's server time is
/// its MESSAGE's: a part carries none.
fn owed_compactions(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    delivery: &CompactionDelivery,
) -> Vec<CompactionRow> {
    let mut owed = Vec::new();
    for (position, message) in transcript.messages.iter().enumerate() {
        if acc.baseline_suppresses(message.id.as_str()) {
            continue;
        }
        for (index, part) in message.parts.iter().enumerate() {
            let Part::Compaction(fact) = part else { continue };
            let source = PartSource::at(message.id.clone(), index);
            if !compaction_owed(acc, &source, position, fact, delivery) {
                continue;
            }
            owed.push(CompactionRow {
                source,
                at: message.time.map(|time| time.created),
                fact: fact.clone(),
            });
        }
    }
    owed
}

/// The bound the session-scoped compaction walk skips past (ADR-0082 §3): the
/// read position of the message the Session's **durable** delivered position
/// names, or `None` when nothing has been surfaced yet — or a position this read
/// cannot place. Nothing confirmed has surfaced content, and an unplaceable
/// position cannot be verified, so neither bounds the walk: it then renders every
/// compaction it sees, exactly as a cut-at-0 seed renders everything rather than
/// guessing where the delivered content ended.
///
/// Two durable facts name that position, and the NEWER one binds: the chain's
/// Rendered Cursor (while its record lives — a Turn in flight, a crash's reap)
/// and the Session's delivered position, which outlives the record a terminal
/// card releases ([`crate::bridge::chain::ChainRecords::delivered`], ADR-0082
/// §3). The record alone cannot bound a fact that must hold ACROSS Turns: after
/// every terminal ending the record is gone, and with it the frontier — the bug
/// where one compaction re-rendered on each later Turn's first card.
///
/// Both are advanced only by a CONFIRMED card write, never by a stage the flush
/// may evict or discard: a refused or merely owed write must leave the
/// compaction re-renderable, while one an earlier card surfaced is never
/// replayed onto a later card. Deliberately not `acc.cursor()`: a fresh Turn's
/// accumulator is cursorless because THAT card has shown nothing, while these are
/// what the SESSION has delivered.
pub(super) fn rendered_bound(
    cards: &CardsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> Option<usize> {
    let cursor_frontier = cards.chains.cursor(session_id).and_then(|cursor| cursor.frontier);
    let delivered = cards.chains.delivered(session_id);
    let mut bound = None;
    for message in [cursor_frontier.map(|frontier| frontier.message_id), delivered]
        .into_iter()
        .flatten()
    {
        if let Some(position) = transcript
            .messages
            .iter()
            .position(|candidate| candidate.id == message)
        {
            bound = Some(bound.map_or(position, |bound: usize| bound.max(position)));
        }
    }
    bound
}

/// Record what a seeded pass delivered as the seed frontier's extent (issue
/// #1025): the absolute extent the body now reports — the same number the
/// confirmed cursor will carry — or the cursor's own value when the pass
/// pushed nothing (the part was fully delivered by the previous card, so this
/// accumulator holds no entry for it and recording a zero extent would replay
/// the part on the next read).
fn record_seed_extent(acc: &mut StreamAccumulator, source: &PartSource, delivered: usize) {
    let extent = acc.source_extent(source);
    acc.record_seed_frontier_delivered(if extent == 0 { delivered } else { extent });
}

/// The projection seed's live set (spec #561): a takeover hands the successor
/// the tool call ids whose newest delivered state was running (or, for a
/// cursorless record, the orphaned Turn's still-live calls); every render read
/// resolves each seeded identity against the WHOLE read — PAST the Turn
/// window, whose membership would drop the long-running call's message — so
/// the panel keeps the transcript's current status and output, and its
/// settlement joins the timeline at the server start key it was born with
/// (ADR-0045). It runs on every read, before the anchor gate: the set is
/// display-only and identity, not time, resolves it, so it works while the
/// fresh Turn's own message is still queued behind a busy orphan run. The
/// ordinary tool dedup applies, so a call the window ALSO renders is not
/// duplicated and a repeated read of an unchanged call is skipped. Returns
/// true when any seeded call rendered.
///
/// The identity is live-only: once the transcript settles it the panel is an
/// ordinary timeline record, so it leaves the seeded set and the end-of-turn
/// omission (`build_card_inner`, the `has_live_tools` guard) no longer sees
/// it. A seeded call still running when the Turn ends never outlives it: the
/// settled card omits it, because no renderer will ever update that `⏳` again.
fn resolve_seeded_calls(acc: &mut StreamAccumulator, transcript: &SessionTranscript) -> bool {
    let mut rendered = false;
    let seeded_positions = read_position_map(transcript);
    // The seeded ids are a SET, so sort them by their read position before
    // placing them: two calls sharing a borrowed key would otherwise allocate
    // in hash order (issue #1022).
    let mut calls: Vec<(Option<(usize, usize)>, String)> = acc
        .seeded_call_ids()
        .into_iter()
        .map(|call_id| {
            let position = transcript
                .tool_call_position(&call_id)
                .and_then(|(message_id, index)| {
                    transcript
                        .messages
                        .iter()
                        .position(|message| message.id == message_id)
                        .map(|position| (position, index))
                });
            (position, call_id)
        })
        .collect();
    calls.sort_by_key(|(position, _)| *position);
    // One walk for the whole live-set pass (spec #1040); calls are sorted by
    // position, so one scope serves a message's whole run of calls.
    let mut walk = Timeline::walk(&seeded_positions);
    let mut index = 0;
    while index < calls.len() {
        let Some((message_pos, _)) = calls[index].0 else {
            let call_id = &calls[index].1;
            if acc.tool_settled(call_id) {
                acc.retire_seeded_call(call_id);
            }
            index += 1;
            continue;
        };
        let message = &transcript.messages[message_pos];
        let following: Vec<(usize, i64)> = part_order_times(message)
            .iter()
            .enumerate()
            .filter_map(|(index, key)| key.map(|key| (index, key)))
            .collect();
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            message.time.map(|time| time.created),
            &message.id,
            &pinned,
        );
        while index < calls.len() {
            let Some((pos, part_index)) = calls[index].0 else {
                break;
            };
            if pos != message_pos {
                break;
            }
            let call_id = &calls[index].1;
            // The call's typed position — the seeded panel keeps it, so once it
            // settles its timeline entry can become the Rendered Cursor
            // frontier (spec #561, review #569).
            if let Some(call) = transcript.tool_call(call_id) {
                let source = PartSource::at(message.id.clone(), part_index);
                let part = Part::Tool(call.clone());
                // The message scope carries the floor the settlement takes
                // (issue #1023): a post-click message's parts follow the
                // receipt, and the call's read position orders it, exactly
                // like the window walk (issue #1022).
                if !acc.part_seeded_delivered(source.message_id(), &part) && renders_part(acc, &part) {
                    if crate::feishu::card::tool_render::is_receipt_call(call) {
                        acc.push_delegation_receipt(call);
                        acc.refresh_phase();
                    } else if crate::feishu::card::tool_render::is_plan_call(call) {
                        if !acc.capabilities().plan.is_absent() {
                            acc.record_todo_call(call);
                        }
                        acc.refresh_phase();
                    } else {
                        let order_at = part_order_times(message).get(part_index).copied().flatten();
                        let facts = PartFacts {
                            form: PartForm::Tool,
                            key_at: order_at,
                            shown_at: call.started_at,
                            source: Some(source),
                        };
                        acc.push_tool_scoped(
                            &mut scope,
                            facts,
                            &call.identity.call_id,
                            crate::feishu::card::tool_render::ToolPanel::new(call.clone()),
                        )
                        .expect("the message scope accepts its own tool placement");
                    }
                    if call.status == ToolStatus::Running {
                        acc.mark_streaming();
                    }
                    rendered = true;
                }
            }
            if acc.tool_settled(call_id) {
                acc.retire_seeded_call(call_id);
            }
            index += 1;
        }
        // Apply this message's settled tools after all its calls are queued.
        scope.finish(acc.timeline_mut(), &following);
    }
    rendered
}

/// Apply one read's live Background Task Ledger to `acc` (ADR-0060), under the
/// same anchor gate the parts render uses: until the Turn's server anchor is
/// observed nothing renders, the ledger included. `activities` is the render's
/// shared child gather (spec #501, ticket #504), keyed by call id, or an empty
/// map on a caller that gathers nothing — then each row keeps its stored
/// fragment. The transcript read is the ledger's authority: a membership change
/// — or a rendered number (a shell row's elapsed, a fragment's age) crossing a
/// whole minute — owes a flush even
/// when no part moved. The clock is compared at the live path's whole-minute
/// cadence on purpose: this loop flushes on content, and a per-render second
/// clock would be churn. The decision's clock is this read's own; the card
/// renders the rows from its build clock, the same second. A fresh fragment is
/// a rendered change that owes its flush, while a gather that established
/// nothing keeps each row's stored fragment growing truthfully.
///
/// The read's completion entries are the caller's (spec #593): every venue
/// plans them on the same read ([`plan_ledger_entries`]), reads their output
/// tails outside the cards lock and commits them with their rows — the live
/// path must place each `🔔 shell 结束`/`已失联` entry on the very read that
/// observed it, because the process-local overlay filters every later read, and
/// the announce set keeps it exactly once whichever path renders that read.
/// This function owns the live list alone. Returns the split decision
/// ([`super::state::LedgerChange`]): a caller that only flushes reads `owes`,
/// while one telling new work from clock churn reads `rows` (#457).
fn refresh_ledger(
    acc: &mut StreamAccumulator,
    transcript: &SessionTranscript,
    activities: &std::collections::HashMap<String, TaskLiveness>,
    finished: &std::collections::HashSet<String>,
    live_runs: bool,
) -> super::state::LedgerChange {
    if !live_runs {
        // The client reports no live runs: the card carries no ledger at all
        // (never an empty `⏳ 后台任务（0）`, never a status row). A reattach can
        // remove the surface mid-chain, so a ledger an earlier read stored must
        // leave too (and owe its removal flush).
        return acc.clear_ledger();
    }
    if !acc.has_turn_anchor() {
        return super::state::LedgerChange::default();
    }
    acc.set_ledger_from_read(
        transcript,
        activities,
        finished,
        jiff::Timestamp::now().as_millisecond(),
        LedgerCadence::Minute,
    )
}

/// Whether rendering `transcript` scoped at `anchor` would add ANY part to
/// `acc` — the content diff Session Sync's Wake step decides on (ADR-0059):
/// the chain has missed something iff this is true. Reads the accumulator's
/// dedup state through the one renderability rule ([`renders_part`]); never
/// mutates it, so the caller does not build a throwaway clone of the card's
/// accumulator on every poll.
///
/// "Any part renders" is equivalent to running the real render: a part that
/// the real pass skips can only have been deduped by an EARLIER part with the
/// same content or revision, and that earlier part was itself renderable — so
/// the first renderable part this scan finds is exactly where a real render
/// would produce something.
///
/// The scan covers the same two scopes the real render walks: this Turn's own
/// window, and the Session's compaction facts ([`renders_compactions`]), which
/// no Turn window reaches because a compaction is a Session-scoped fact — both
/// reading the one [`CompactionDelivery`], so the probe and the render agree on
/// which revisions are already surfaced.
pub(super) fn renders_new_content(
    acc: &StreamAccumulator,
    transcript: &SessionTranscript,
    anchor: &TurnAnchor,
    delivery: &CompactionDelivery,
) -> bool {
    renders_compactions(acc, transcript, delivery)
        || transcript
            .turn_for_user(anchor)
            .messages
            .iter()
            .any(|message| message_owes_render(acc, message))
}

/// Whether one Turn-window message carries a part `acc` would render — the
/// per-message half of [`renders_new_content`], shared with the Fresh gate's
/// frontier-bounded walk (issue #1089) so the two probes cannot disagree on
/// what a part-renderability rule means.
pub(super) fn message_owes_render(acc: &StreamAccumulator, message: &TranscriptMessage) -> bool {
    !acc.baseline_suppresses(message.id.as_str())
        && message
            .parts
            .iter()
            .any(|part| renders_part(acc, part) && !acc.part_seeded_delivered(&message.id, part))
}

/// What one render pass did, for the loops that log it.
pub(crate) struct RenderStats {
    /// Parts appended to the card this pass (text/reasoning chunks).
    pub(crate) new_parts: usize,
    /// The card's cumulative text length after the pass (logging).
    pub(crate) text_len: usize,
    /// The card's cumulative reasoning length after the pass (logging).
    pub(crate) reasoning_len: usize,
    /// Whether this pass rendered turn parts the card did not already carry.
    /// The same-snapshot ending rule (#604) reads it: an ending may only be
    /// decided on a read that was rendered and shows no new part content, so a
    /// pass whose render added parts cannot settle. Completion entries are not
    /// counted: the settle decision was made on the same transcript that
    /// produced them, so a retirement does not gate.
    pub(crate) new_content: bool,
}

/// What one completed render pass did (review, PR #595): the stats the loops
/// log, and the disposition of the flush that carried this pass's committed
/// entries — the write-outcome half of ADR-0073's record-after-flush gate. A
/// caller that holds a reconcile pass reads [`Self::flush`] and commits only
/// on [`FlushOutcome::accepted`]; a permanently refused write records nothing.
pub(crate) struct RenderPass {
    /// The pass's rendering facts (logging).
    pub(crate) stats: RenderStats,
    /// What became of the flush this pass issued.
    pub(crate) flush: FlushOutcome,
}

/// What a [`render_and_flush_inner`] pass may do beyond rendering its read.
/// The two callers use exactly two modes — the axes move together — so one
/// named mode replaces the pair of booleans they used to pass.
#[derive(Clone, Copy)]
enum RenderMode {
    /// A normal streaming render: persist the captured anchor and flush when
    /// the pass owes a card write.
    Streaming,
    /// A settling drain tick (#604): render only — no anchor persist, no
    /// flush. Finalization's own render on the same read owns the card write,
    /// so the settle tick adds no second durable write and no out-of-order
    /// flush (a pending split still serves on finalization, as before). It also
    /// skips the live-form freeze: finalization's own write follows on this
    /// read, and the freeze exists to protect a write, not the apply.
    Settling,
    /// A surfacing drain (issue #1023): render the read so a request's
    /// pre-question text lands BEFORE the block freezes the card, but never
    /// write here. The caller flushes after its own timeout (ADR-0100: a card
    /// create carries no idempotency key, so it must not be abandoned by a
    /// timeout), re-checking the live-form freeze under the write lock. The
    /// apply still honours that freeze, so nothing is consumed for a card that
    /// would refuse the write.
    Draining,
}

impl RenderMode {
    /// Whether the pass persists the captured anchor on the durable record
    /// (ADR-0063). Only a normal streaming render does: a settling pass leaves
    /// it to finalization, and a draining pass to the next ordinary render —
    /// the drain is a bounded read, not a durable-write owner.
    fn persists_anchor(self) -> bool {
        matches!(self, Self::Streaming)
    }

    /// Whether the pass may issue a card write; a settling pass leaves it to
    /// finalization, a draining pass to its caller's bounded-then-flushed step.
    fn flushes(self) -> bool {
        matches!(self, Self::Streaming)
    }

    /// Whether the pass takes the card write lock and honours the live-form
    /// freeze before applying its read (issue #917). Only a settling pass is
    /// exempt: finalization writes on the same read and owns the whole step.
    fn guards_forms(self) -> bool {
        !matches!(self, Self::Settling)
    }

    /// Whether the pass may perform the side effects a render normally owns
    /// outside the flush: the session-title rename (which flushes the card) and
    /// the File Message deliveries. A draining pass (issue #1023) performs
    /// neither — both write to Feishu outside any card-write-lock check and
    /// inside the caller's timeout (ADR-0100, ADR-0076); the next ordinary
    /// render does them, and a pending delivery stays pending until it does.
    fn side_effects(self) -> bool {
        !matches!(self, Self::Draining)
    }
}

/// Follow the server's live title when this pass has side effects (OpenCode
/// auto-renames a session after a turn).
async fn refresh_title_if(
    mode: RenderMode,
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
) {
    if mode.side_effects() {
        refresh_session_title(cards, sessions, backend, session_id).await;
    }
}

/// [`render_and_flush`] for a drain tick that is settling (#604): it renders the
/// read into the accumulator but does not flush — finalization's own render on
/// the same read owns the card write, so the settle tick adds no second durable
/// write and no out-of-order flush (a pending split still serves on
/// finalization, exactly as before).
/// How one render pass is scoped (ADR-0113): the session-facing behaviour and,
/// for an out-of-turn renderer, the card chain the pass must still own.
#[derive(Clone, Copy)]
struct PassScope {
    mode: RenderMode,
    /// `Some(chain)` for a renderer that owns a lease: the pass writes nothing
    /// and stops when the Session's card has moved to a successor's chain.
    chain: Option<u64>,
}

pub(super) async fn render_and_flush_settling(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> Option<RenderPass> {
    render_and_flush_inner(
        cards,
        sessions,
        backend,
        requests,
        session_id,
        transcript,
        PassScope {
            mode: RenderMode::Settling,
            chain: None,
        },
    )
    .await
}

/// Render the session's transcript into the streaming card and flush it when
/// something changed. The shared heart of both render loops — `render_poll_loop`
/// (cola's own prompts) and the external-message renderer
/// (`bridge::external`) — so the two never drift apart.
///
/// Returns `Some(pass)` when the accumulator is still present; `None` when it
/// vanished (the caller should stop). `pass.flush` reports what became of the
/// write the pass issued (review, PR #595): the reconcile callers commit their
/// pass only on an accepted one. The pass bumps the accumulator's
/// observable-progress mark ([`StreamAccumulator::progress_mark`], exposed as
/// `Turn::progress_mark`) as each stage renders, which is what the external
/// renderer's idle bound renews on; a pass abandoned by a timeout still
/// leaves the marks its completed stages made.
pub(super) async fn render_and_flush(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> Option<RenderPass> {
    render_and_flush_inner(
        cards,
        sessions,
        backend,
        requests,
        session_id,
        transcript,
        PassScope {
            mode: RenderMode::Streaming,
            chain: None,
        },
    )
    .await
}

/// [`render_and_flush`] for an out-of-turn renderer that owns a card chain
/// (ADR-0113): the pass writes nothing and stops (`None`) when the Session's
/// card is no longer `chain` — a successor took the chain over, so this
/// renderer must never render its own transcript into the successor's
/// accumulator. Scoped under the same `cards` lock the takeover installs
/// under, so the check and the write cannot interleave with a takeover.
pub(super) async fn render_and_flush_in_chain(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
    chain: u64,
) -> Option<RenderPass> {
    render_and_flush_inner(
        cards,
        sessions,
        backend,
        requests,
        session_id,
        transcript,
        PassScope {
            mode: RenderMode::Streaming,
            chain: Some(chain),
        },
    )
    .await
}

/// [`render_and_flush`] for the request sweep's surfacing drain (issue #1023):
/// render the read into the accumulator BEFORE a request block freezes the
/// card, writing nothing itself. The caller bounds this pass and then flushes
/// with [`Turn::flush_card_unless_typed_answer`] outside that bound — a card
/// create must never be abandoned by a timeout (ADR-0100).
pub(super) async fn render_and_flush_draining(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> Option<RenderPass> {
    render_and_flush_inner(
        cards,
        sessions,
        backend,
        requests,
        session_id,
        transcript,
        PassScope {
            mode: RenderMode::Draining,
            chain: None,
        },
    )
    .await
}

async fn render_and_flush_inner(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
    scope: PassScope,
) -> Option<RenderPass> {
    // OpenCode auto-renames sessions after a turn; follow the server's live
    // title so the card subtitle doesn't stay on the "new session" default.
    refresh_title_if(scope.mode, cards, sessions, backend, session_id).await;
    let (changed, header_changed, new_parts, text_len, reasoning_len, anchor, mut plans, typing) = {
        // A scoped pass (an out-of-turn renderer's) stops the moment the chain
        // it was armed for is gone (ADR-0113).
        let mut card = Turn::card_in_chain(cards, session_id, scope.chain).await?;
        // The attachment's surface declaration, re-read each pass so a
        // reattach's new value governs the next render (ADR-0106). A change is
        // content the body owes (a stored plan/diff/usage/compaction surface
        // may disappear), even when no new part arrived.
        let capabilities_changed = card.acc.set_capabilities(backend.capabilities());
        let before = card.acc.rendered_part_count();
        // The anchor this read establishes (or already carries) is the scope
        // both the parts and the completion entries place against: capture it
        // BEFORE planning the entries, so their output reads can run outside
        // this lock below. `render_turn_parts` re-runs the same idempotent
        // capture.
        super::capture_turn_anchor(cards, session_id, &mut card.acc, transcript);
        // A card rendering an unanswered free-text answer field is not
        // repainted for background progress (issue #917) — and the read must
        // not be CONSUMED either: an entry inserted (and a ledger clock
        // advanced) for a body that is never written would leave the next read
        // seeing no difference to carry, so the fact would never reach a card
        // or the durable record. So while the form waits, this pass plans and
        // applies nothing; the first read after the answer finds the same delta
        // and lands it.
        let typing = card.acc.awaits_typed_answer();
        // The completion entries this read owes (spec #593): planned here
        // (pure), their output tails read below, committed before the flush —
        // the live path must render the retirement entry on the very read that
        // observed it.
        let plans = if typing {
            Vec::new()
        } else {
            plan_ledger_entries(
                &card.acc,
                transcript,
                card.acc.turn_anchor(),
                Endings::of(cards, session_id),
            )
        };
        // The Session's compaction delivery facts, read under the SAME lock that
        // renders: the walk skips every revision a confirmed write already
        // delivered, so a row an earlier card surfaced is never replayed onto
        // this one.
        let delivery = compaction_delivery(cards, session_id, transcript);
        let changed = render_turn_parts(&mut card.acc, transcript, &delivery) || capabilities_changed;
        if changed {
            // Mark the progress NOW: a later stage of this pass may be
            // abandoned by the caller's timeout (#457), and the external
            // renderer renews from the accumulator's mark, not from a flag a
            // cancelled pass can never return.
            card.acc.bump_progress_mark();
        }
        // The Turn anchor this render captured (or already carried) plus the
        // card it belongs to: the durable live-card record's anchor is written
        // below, outside the lock (ADR-0063).
        let anchor = card.card_message_id.clone().zip(card.acc.turn_anchor().cloned());
        // Re-flush when the header changed even without new content: the
        // progress timer keeps ticking, so an idle turn still proves it is
        // alive (ADR-0014). Whole-second timestamps bound this to at most one
        // flush per second. The cache itself is advanced by the WRITE that
        // carries the body (`advance_sent_signatures`): advancing it here would
        // record a header a suppressed or refused write never sent, and this
        // pass would then never retry it (issue #917's frozen form included).
        let header_changed = card.acc.header_sig() != card.last_header_sig;
        (
            changed,
            header_changed,
            card.acc.rendered_part_count() - before,
            card.acc.text().len(),
            card.acc.reasoning().len(),
            anchor,
            plans,
            typing,
        )
    };
    // Resolve every newly rendered File Content's card delivery (ADR-0076)
    // before the flush builds the card JSON: one upload per content, outside
    // the cards lock. Best-effort — a failure leaves the tracking line. An
    // attached delivery is a rendered change and owes its PATCH. The File
    // Message reply omits `reply_in_thread`, so Feishu keeps it in the live
    // card's own container (ADR-0076's amendment) — no Session mapping lookup,
    // so an adopt-mid-turn transition cannot fork the conversation.
    let file_changed = scope.mode.side_effects() && resolve_file_deliveries(cards, session_id).await;
    // One output read per planned entry, OUTSIDE the cards lock (the reads are
    // network). The entries themselves are COMMITTED below, together with the
    // ledger and the write (spec #593, issue #917): committing them here would
    // consume them for a write the guard may suppress.
    read_planned_outputs(backend, &mut plans).await;
    // Persist the captured anchor on the durable record (ADR-0063), so a
    // restart's reap can ask the transcript what became of this Turn's message
    // instead of probing for it. A no-op while the record names another card.
    // A caller that will finalize on this same read defers it (#604): the
    // finalization's own render names the anchor, and the extra write here
    // would be a second persist for one turn.
    if scope.mode.persists_anchor()
        && let Some((card_message_id, anchor)) = &anchor
    {
        cards.chains.set_anchor(session_id, card_message_id, anchor);
    }
    // Keep the footer's context segment current (ADR-0044): the token usage
    // landed in the render above, and the window lookup is memoized per
    // (provider, model) for the turn, so later polls are a field swap. Runs
    // outside the cards lock (network).
    crate::bridge::turn::state::refresh_context_window(cards, backend, session_id).await;
    // The live child liveness this render needs, gathered ONCE for both
    // surfaces that show it (spec #501, ticket #504): the card's live task
    // panels and the read's live background subagents. It runs AFTER the parts
    // render, so a panel that first appeared this poll is in the union; the
    // union means a child named by both is read — and its wait queried — at
    // most once this render, while a render that names no child at all (V1, a
    // session with no live task) spends no request. The fragment's age is
    // measured at the build clock. The early `typing` sample spares those
    // reads when the card already renders a waiting form (issue #917).
    let gathered = if typing {
        None
    } else {
        Some(gather_render_liveness(cards, backend, requests, session_id, transcript).await)
    };
    // The apply (entries, footer, ledger, panel activity) and the write share
    // ONE card-write-lock acquisition — the lock a question's block insertion
    // and the form's own flush also take. That is what makes "the card renders
    // no unanswered typed answer" a fact this pass can act on: a question
    // cannot land between the check and the build, and a pass that stands down
    // has APPLIED nothing, so nothing is consumed (issue #917).
    // The guard is held through the apply AND the build below: it is the
    // write lock a question's insertion and the form's own flush take, so a
    // form cannot appear between "no form on the card" and this pass's build.
    // A draining pass (issue #1023) takes the lock for the same check+apply but
    // writes nothing; its caller's flush re-checks the freeze under the lock,
    // so a form that lands in between still refuses the write.
    let write_lock = if scope.mode.guards_forms() {
        Some(cards.write_lock(session_id).await)
    } else {
        None
    };
    let _write_guard = match &write_lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    if scope.mode.guards_forms()
        && cards
            .card(session_id)
            .await
            .is_some_and(|card| card.acc.awaits_typed_answer())
    {
        return Some(RenderPass {
            stats: RenderStats {
                new_parts,
                text_len,
                reasoning_len,
                new_content: changed,
            },
            flush: FlushOutcome::Unwritten,
        });
    }
    let entries_changed = {
        match cards.card(session_id).await {
            Some(mut card) => {
                let inserted = commit_planned_entries(&mut card.acc, plans, Endings::of(cards, session_id));
                if inserted {
                    // An inserted entry is rendered content, not clock churn:
                    // it owes its flush and counts as progress, like a part.
                    card.acc.bump_progress_mark();
                }
                inserted
            }
            None => false,
        }
    };
    // A usage (or window) change must flush even when no part and no header
    // second changed: the 📊 segment is footer state the header signature
    // cannot see, and a silently-stale percentage is the bug this fixes.
    let context_changed = {
        match cards.card(session_id).await {
            Some(mut card) => {
                // The write advances the cache with the body it sends
                // (`advance_sent_signatures`): advancing it here would record a
                // footer a suppressed or refused write never sent, and this pass
                // would then never retry it (issue #917).
                let changed = card.last_context_sig != card.acc.context_sig();
                if changed {
                    card.acc.bump_progress_mark();
                }
                changed
            }
            None => false,
        }
    };
    let (ledger, liveness_changed) = match gathered {
        // Apply that ONE gather to both surfaces under one lock: the ledger's
        // `subagent` rows and every live task panel (ADR-0060/0054). A change on
        // either must flush even when no part, header second or context figure
        // moved — the line is the only thing that changed.
        Some(liveness) => {
            let RenderLiveness {
                panels: panel_children,
                gathered: liveness,
                finished,
                clear_missing,
            } = liveness;
            match cards.card(session_id).await {
                Some(mut card) => {
                    let ledger = refresh_ledger(
                        &mut card.acc,
                        transcript,
                        &liveness,
                        &finished,
                        backend.reports_live_runs(),
                    );
                    let liveness_changed = apply_task_liveness(
                        &mut card.acc,
                        &panel_children,
                        &liveness,
                        &finished,
                        clear_missing,
                    );
                    // Only the ROW half is progress: a rendered elapsed/age
                    // crossing its cadence (the clock half) must not renew the
                    // external renderer's idle bound, or a silent task's
                    // ticking age would keep its card live forever (#457).
                    if ledger.rows || liveness_changed {
                        card.acc.bump_progress_mark();
                    }
                    (ledger, liveness_changed)
                }
                None => (super::state::LedgerChange::default(), false),
            }
        }
        None => (super::state::LedgerChange::default(), false),
    };
    let owed = changed
        || file_changed
        || header_changed
        || context_changed
        || ledger.owes()
        || liveness_changed
        || entries_changed;
    let flush = if !scope.mode.flushes() {
        // A settling render (#604) leaves the card write to finalization, which
        // renders and flushes this same read: no carrier here.
        FlushOutcome::Unwritten
    } else if owed {
        // The write lock is already held (above) — the check and the build
        // cannot be interleaved by a form's arrival.
        super::flush::flush_card_locked(cards, session_id, super::flush::SplitPolicy::Allow).await
    } else {
        // Nothing this pass did owed a card write: no carrier, so nothing a
        // caller may read as accepted (review, PR #595).
        FlushOutcome::Unwritten
    };
    Some(RenderPass {
        stats: RenderStats {
            new_parts,
            text_len,
            reasoning_len,
            new_content: changed,
        },
        flush,
    })
}

/// A child transcript's live activity, or `None` when it has none to show.
/// ONE predicate for the render gather and its tests:
///
/// - a child whose newest step finish is terminal is not live, whatever
///   `RunStatus` that finish maps to — `Other("interrupted")` is `Unknown` for
///   the status but ended the step, so the panel shows the settled result and
///   a liveness line would claim progress that ended
///   (`child_run_finished`); `ToolCalls` and a missing reason are not terminal;
/// - a read with no timestamp at all proves no clock, so no line is better
///   than a made-up age.
fn child_activity(transcript: &SessionTranscript) -> Option<crate::backend::RunActivity> {
    if crate::backend::runs::child_run_finished(transcript) {
        return None;
    }
    crate::backend::runs::child_run_activity(transcript)
}

/// The card's view of [`child_activity`], the shape the render's tests pin.
#[cfg(test)]
fn child_liveness(transcript: &SessionTranscript) -> Option<TaskLiveness> {
    child_activity(transcript).map(|activity| TaskLiveness::from_run(&activity))
}

/// One batched gather of child-session liveness (ADR-0054, spec #501): every
/// distinct child in `children` costs exactly ONE transcript light read and,
/// on a successful read, one pending-wait query; every `(key, child)` pair
/// names its child's liveness in the returned map under its own key (one child
/// can be driven by several calls, and each renders the same state). A child
/// whose read fails — or whose transcript carries no timestamp — is absent
/// from the map, so its caller keeps whatever fragment it last rendered
/// instead of inventing one; a child named by several pairs is still read
/// once.
///
/// The read produces the neutral [`crate::backend::RunActivity`] (the run
/// fact, spec #1057's P4), with **both** waits as a set; the card's
/// [`TaskLiveness`] is its view, so the panel and the ledger read one value.
pub(super) async fn gather_child_liveness(
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    children: &[(String, String)],
) -> (
    std::collections::HashMap<String, TaskLiveness>,
    std::collections::HashSet<String>,
) {
    // Panel liveness is a child-agent surface (ADR-0106): a client with no
    // child-agent concept renders the plain panel and spends no child read.
    if backend.capabilities().child_agents == crate::backend::ChildAgentMode::None {
        return (std::collections::HashMap::new(), std::collections::HashSet::new());
    }
    let mut by_child: std::collections::HashMap<&str, Option<TaskLiveness>> =
        std::collections::HashMap::new();
    let mut gathered = std::collections::HashMap::new();
    let mut finished = std::collections::HashSet::new();
    for (key, child) in children {
        // The distinct-child cache holds failures too (`None`), so a child
        // whose read already failed is not read again for another key.
        if !by_child.contains_key(child.as_str()) {
            let liveness = match backend.transcript(child).await {
                Ok(transcript) => {
                    if crate::backend::runs::child_run_finished(&transcript) {
                        finished.insert(child.clone());
                    }
                    match child_activity(&transcript) {
                        Some(mut activity) => {
                            activity.awaiting = run_waits(requests.wait_for(child).await);
                            Some(TaskLiveness::from_run(&activity))
                        }
                        None => None,
                    }
                }
                Err(_) => None,
            };
            by_child.insert(child.as_str(), liveness);
        }
        if let Some(liveness) = by_child.get(child.as_str()).and_then(Option::as_ref) {
            gathered.insert(key.clone(), liveness.clone());
        }
    }
    (gathered, finished)
}

/// The header's wait words as the run's own set: both may be live at once
/// (spec #1057's `RunWaits`).
fn run_waits(action: Option<crate::feishu::card::AwaitingAction>) -> Option<crate::backend::RunWaits> {
    use crate::feishu::card::AwaitingAction;
    match action {
        Some(AwaitingAction::Permission) => Some(crate::backend::RunWaits {
            permission: true,
            question: false,
        }),
        Some(AwaitingAction::Question) => Some(crate::backend::RunWaits {
            permission: false,
            question: true,
        }),
        Some(AwaitingAction::Both) => Some(crate::backend::RunWaits {
            permission: true,
            question: true,
        }),
        Some(AwaitingAction::None) | None => None,
    }
}

/// The live background subagents a transcript read names, as the
/// `(call_id, child_session_id)` pairs the shared liveness gather consumes
/// (spec #501): a `subagent` Background Task that recorded a child, minus the
/// rows a runtime reconciliation marked unconfirmed — an unconfirmed row
/// renders no activity, so its child is never read. A shell task has no child.
pub(super) fn background_subagent_children(transcript: &SessionTranscript) -> Vec<(String, String)> {
    transcript
        .background_tasks
        .iter()
        .filter(|task| {
            super::state::task_kind(task) == TaskKind::Subagent
                && !transcript.unconfirmed_tasks.contains(task.tool.call_id.as_str())
        })
        .filter_map(|task| {
            task.child_id
                .as_deref()
                .map(|child| (task.tool.call_id.clone(), child.to_string()))
        })
        .collect()
}

/// The card's live `task`/`subagent` panels' `(call id, child Session id)`
/// pairs (ADR-0054), snapshotted under a short lock: the gather they feed is
/// network and never runs under it.
async fn live_panel_children(cards: &CardsHandle, session_id: &str) -> Vec<(String, String)> {
    match cards.card(session_id).await {
        Some(card) => card.acc.live_task_children(),
        None => Vec::new(),
    }
}

/// The liveness one render gathered for every surface that shows it, plus the
/// panel pairs it attaches to. `clear_missing` distinguishes the modes whose
/// map is authoritative for the line: an `ActivityReports` client (Codex) has
/// no child transcript to fall back on, so a missing run means the line is
/// gone, not stale.
struct RenderLiveness {
    panels: Vec<(String, String)>,
    gathered: std::collections::HashMap<String, TaskLiveness>,
    /// Every surface key whose child transcript reported a terminal finish.
    /// Its line is authoritative-absent even on a mode that keeps a failed
    /// read's last fragment (`clear_missing` is false for `ChildSessions`).
    finished: std::collections::HashSet<String>,
    clear_missing: bool,
}

/// The child liveness one live render needs, gathered ONCE for every surface
/// that shows it (spec #501, ticket #504; spec #1057's P4): the union of the
/// card's live run panels' children ([`live_panel_children`]), the read's live
/// background subagents ([`background_subagent_children`]) and the read's
/// child-only runs ([`SessionTranscript::run_children`]). One transcript light
/// read and one pending-wait query per distinct child, so a child named by a
/// panel, a ledger row and a run is read once; a render that names no child at
/// all spends no request. The map is keyed by every pair's own key — a panel's
/// call id, a Background Task's call id, a run's `run_id` — so each surface
/// reads the one gather.
///
/// The gate is the `child_agents` axis (ADR-0106). A child-session client
/// (OpenCode) reads the child transcript; an `ActivityReports` client (Codex)
/// merges the run's reported activity with the child transcript's live
/// `CallView` and pending wait, so the panel can read `shell 5s · 等待你的授权`.
/// A run that is no longer live clears the line
/// ([`RenderLiveness::clear_missing`]).
async fn gather_render_liveness(
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: &str,
    transcript: &SessionTranscript,
) -> RenderLiveness {
    let panels = live_panel_children(cards, session_id).await;
    match backend.capabilities().child_agents {
        crate::backend::ChildAgentMode::None => RenderLiveness {
            panels,
            gathered: std::collections::HashMap::new(),
            finished: std::collections::HashSet::new(),
            clear_missing: true,
        },
        crate::backend::ChildAgentMode::ActivityReports => {
            // The report states the activity, but the child transcript still
            // carries the live `CallView` (its tool token and start clock) and
            // the pending wait. Read each named child once and merge those two
            // facts; a run with no report yet uses the child's own read.
            let mut children = panels.clone();
            for pair in transcript.run_children() {
                if !children.contains(&pair) {
                    children.push(pair);
                }
            }
            let (child_liveness, finished) = if children.is_empty() {
                (std::collections::HashMap::new(), std::collections::HashSet::new())
            } else {
                gather_child_liveness(backend, requests, &children).await
            };
            // A finished child is authoritative-absent on every surface key
            // that named it — the panel's call id and the run's identity.
            let finished_keys = finished_keys(&children, &finished);
            let mut gathered = std::collections::HashMap::new();
            for run in &transcript.runs {
                // A finished child's line is gone even while the client still
                // reports the run live: `run_id` and `child_id` differ for a
                // call-keyed run, so the child id is the identity to test.
                if !run.is_live()
                    || run
                        .child_id
                        .as_deref()
                        .is_some_and(|child| finished.contains(child))
                {
                    continue;
                }
                let child = child_liveness.get(&run.run_id).cloned();
                let mut liveness = match run.activity.as_ref().map(TaskLiveness::from_run) {
                    Some(reported) => reported,
                    None => match child.clone() {
                        Some(child) => child,
                        None => continue,
                    },
                };
                if let Some(child) = child {
                    if matches!(
                        child.activity,
                        crate::feishu::card::tool_view::ChildActivity::Tool { .. }
                    ) {
                        liveness.activity = child.activity;
                    }
                    liveness.wait = child.wait;
                    if liveness.last_activity_ms.is_none() {
                        liveness.last_activity_ms = child.last_activity_ms;
                    }
                }
                gathered.insert(run.run_id.clone(), liveness.clone());
                for launch in &run.launched_by {
                    gathered.insert(launch.call_id.clone(), liveness.clone());
                }
            }
            // A terminal run no longer needs its child subscription; the live
            // ones keep theirs for the next pass. Release is best-effort and
            // idempotent (the runtime retirement paths release the same id).
            for run in transcript.runs.iter().filter(|run| !run.is_live()) {
                if let Some(child) = run.child_id.as_deref() {
                    crate::bridge::runtime::release_child_session(backend, child).await;
                }
            }
            RenderLiveness {
                panels,
                gathered,
                finished: finished_keys,
                clear_missing: true,
            }
        }
        crate::backend::ChildAgentMode::ChildSessions => {
            let mut children = panels.clone();
            children.extend(background_subagent_children(transcript));
            for pair in transcript.run_children() {
                if !children.contains(&pair) {
                    children.push(pair);
                }
            }
            if children.is_empty() {
                return RenderLiveness {
                    panels,
                    gathered: std::collections::HashMap::new(),
                    finished: std::collections::HashSet::new(),
                    clear_missing: false,
                };
            }
            let (gathered, finished) = gather_child_liveness(backend, requests, &children).await;
            RenderLiveness {
                panels,
                gathered,
                finished: finished_keys(&children, &finished),
                clear_missing: false,
            }
        }
    }
}

/// The surface keys (a panel's call id, a Background Task's call id, a run's
/// identity) whose child reported a terminal finish, from the pairs the gather
/// read and the child ids it found finished.
fn finished_keys(
    children: &[(String, String)],
    finished: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    children
        .iter()
        .filter(|(_, child)| finished.contains(child))
        .map(|(key, _)| key.clone())
        .collect()
}

/// Attach the render's gather to every live `task` panel in `acc` (ADR-0054).
/// Returns true when a panel changed. A child-session panel the gather could
/// not establish keeps its previous line (its stored activity time keeps the
/// age growing truthfully); an `ActivityReports` panel has no fallback read, so
/// a missing run clears the line instead of leaving it stale.
fn apply_task_liveness(
    acc: &mut StreamAccumulator,
    panels: &[(String, String)],
    gathered: &std::collections::HashMap<String, TaskLiveness>,
    finished: &std::collections::HashSet<String>,
    clear_missing: bool,
) -> bool {
    let mut changed = false;
    for (call_id, _) in panels {
        // A finished child is the one authoritative absence every mode shares:
        // its transcript ended, so the line leaves even while the call itself
        // still reads live (and even on a ChildSessions client, whose failed
        // read keeps the last fragment below).
        if finished.contains(call_id) {
            changed |= acc.set_tool_liveness(call_id, None);
            continue;
        }
        match gathered.get(call_id).cloned() {
            Some(liveness) => changed |= acc.set_tool_liveness(call_id, Some(liveness)),
            None if clear_missing => changed |= acc.set_tool_liveness(call_id, None),
            None => {}
        }
    }
    changed
}

/// Incremental renderer: while the submitted prompt is being admitted, poll
/// the session's transcript and flush the card as parts complete (reasoning,
/// tools, text). `done` stops the loop once the submit returns; the
/// post-prompt drain then owns the observation. `poll_ms` is the injected
/// cadence (`TurnConfig::turn_render_poll_ms`), so tests never wait on the
/// production 1.5 s.
async fn render_poll_loop(
    cards: &CardsHandle,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    requests: &RequestsHandle,
    session_id: String,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    poll_ms: u64,
) {
    use std::sync::atomic::Ordering;
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(poll_ms)).await;
        if done.load(Ordering::SeqCst) {
            return;
        }
        let transcript = match backend.transcript(&session_id).await {
            Ok(transcript) => transcript,
            Err(e) => {
                tracing::warn!("render poll transcript: {}", e);
                continue;
            }
        };
        match render_and_flush(cards, sessions, backend, requests, &session_id, &transcript).await {
            // Accumulator gone (turn completed and was cleaned up); keep polling
            // until the prompt returns so late parts are still caught.
            None => continue,
            Some(pass) => {
                let stats = pass.stats;
                if stats.new_parts > 0 {
                    tracing::info!(
                        "render poll: {} new parts, text={} reasoning={}",
                        stats.new_parts,
                        stats.text_len,
                        stats.reasoning_len
                    );
                }
            }
        }
    }
}

/// How long [`RenderPoll::stop`] waits for the poll task before aborting it
/// (issue #910): a read in flight must not stall the turn's finalization.
#[cfg(not(test))]
const RENDER_STOP_BOUND: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const RENDER_STOP_BOUND: std::time::Duration = std::time::Duration::from_millis(100);

/// One attempt's incremental renderer: the poll loop plus its stop flag. Owns
/// the spawn/stop pairing so an attempt cannot leak a running poll loop.
pub(super) struct RenderPoll {
    done: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl RenderPoll {
    pub(super) fn spawn(handles: &TurnHandles, session_id: &str, thread_key: &ThreadKey) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let cards = handles.cards.clone();
        let sessions = handles.sessions.clone();
        let backend = Arc::clone(&handles.backend);
        let requests = handles.requests.clone();
        let sid = session_id.to_string();
        let flag = Arc::clone(&done);
        let poll_ms = handles.config.render_poll_ms();
        // A spawn does not inherit the turn's span — the poll runs on its own
        // task — so it is instrumented explicitly with the same fields: its
        // lines must keep the session (ADR-0048). Rooted, because the ambient
        // parent here is the turn's span.
        let span = span::turn(session_id, thread_key, None);
        let handle = tokio::spawn(
            async move {
                render_poll_loop(&cards, &sessions, &backend, &requests, sid, flag, poll_ms).await;
            }
            .instrument(span),
        );
        Self { done, handle }
    }

    pub(super) async fn stop(self) {
        self.done.store(true, Ordering::SeqCst);
        // The loop checks the flag only **between iterations**: a transcript
        // read the server never answers keeps it — and now the turn handler that
        // awaits this stop — alive forever (issue #910). Bound the join and
        // abort a poll that will not come back; the turn's own work is done.
        let mut handle = self.handle;
        if tokio::time::timeout(RENDER_STOP_BOUND, &mut handle)
            .await
            .is_err()
        {
            tracing::debug!("render poll did not stop within {RENDER_STOP_BOUND:?}; aborting it");
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::runs::{RetireCause, RetireRead, RunLifecycle};
    use crate::feishu::card::element::{self, ElementTag};

    /// Issue #910 (the CI hang): a poll parked in a transcript read must not
    /// stall `RenderPoll::stop` — and therefore the turn's finalization — when
    /// the server never answers. The stop is bounded and aborts the task.
    #[tokio::test]
    async fn stop_is_bounded_when_the_poll_is_parked_in_a_read() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = MockBackend::new(realistic_parts());
        let hung = backend.hang_transcript.clone();
        let (app, _platform) = build_app(cfg, backend).await;
        app.turn_render_poll_ms
            .store(5, std::sync::atomic::Ordering::Relaxed);
        let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
        seed_entry(
            &app,
            crate::config::SessionEntry::new(key.clone(), "ses_test", "/work/cola"),
        )
        .await;

        let handles = app.turn_handles();
        let poll = RenderPoll::spawn(&handles, "ses_test", &key);
        // The one-shot hang is consumed once the poll's read has started.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while hung.load(std::sync::atomic::Ordering::SeqCst) != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the poll never reached its transcript read"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let started = tokio::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(1), poll.stop())
            .await
            .expect("stop is bounded even with a parked read");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "stop waited {:?}",
            started.elapsed()
        );
    }

    use crate::backend::runs::{TaskEndingState, TaskRunIdentity, TaskRunRecord};
    use crate::backend::{
        BackgroundTask, Compaction, CompactionReason, CompactionStatus, FileContent, FinishReason, MessageId,
        MessageRole, MessageTime, ReasoningPart, StepFinish, StepStart, TodoList, TodoStatus, TodoStep,
        ToolCall, ToolIdentity, ToolOutput, TranscriptMessage, TurnAnchor, TurnSettle, WakeSource,
    };
    use crate::backend::{ToolDetail, ToolKind};
    use crate::bridge::App;
    use crate::bridge::chain::{
        CursorFrontier, CursorPartKind, EndingFacts, PendingGap, RenderedCursor, cursor_prefix_digest,
    };
    use crate::bridge::test_support::{
        HostCardAction, MockBackend, PlatformCall, RecordingPlatform, build_app, card_text, final_card,
        perm_request, realistic_parts, seed_cover_title, seed_entry, seed_session, send_command_in,
        test_config, test_work_dir, text_part, turn_anchor, typed_message,
    };
    use crate::bridge::turn::state::{
        CursorSeed, InteractionBlock, PendingQuestion, StreamAccumulator, file_content_hash,
    };
    use crate::bridge::turn::timeline::TimelineKind;
    use crate::bridge::turn::wake::fresh_renders_new_content;
    use crate::feishu::card::CardState;
    use crate::feishu::card::tool_render::ToolPanel;
    use crate::feishu::card::tool_view::ChildActivity;

    /// The run one test's entry names (ADR-0080): the launch's call id, with the
    /// child session's own id riding along as the alias a Wake names it by.
    fn planned_run(call_id: &str) -> RunKey {
        RunKey {
            key: call_id.to_string(),
            call_id: Some(call_id.to_string()),
            shell_id: None,
            child_id: Some(format!("ses_{call_id}")),
            job_id: None,
            wake_id: None,
        }
    }

    /// One planned completion entry, as the planner builds it: the ending the
    /// entry renders (ADR-0080) — its run plus its class, the Wake's own
    /// announce data included.
    fn planned_entry(call_id: &str, class: TaskEndingClass) -> PlannedEntry {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding as EntryEnding, TaskKind};
        let announce = if class == TaskEndingClass::Wake {
            PlannedAnnounce::Wake {
                id: format!("msg_wake_{call_id}"),
                created_ms: 1_000,
                state: Some("completed".into()),
                identity: TaskRunIdentity::default(),
            }
        } else {
            PlannedAnnounce::Synthetic
        };
        PlannedEntry {
            announce,
            ending: Some((planned_run(call_id), class)),
            at: None,
            directory: None,
            entry: TaskCompletionEntry {
                kind: TaskKind::Subagent,
                label: None,
                id: None,
                started_at: None,
                finished_at: None,
                ending: EntryEnding::RuntimeEnded,
                output: None,
            },
        }
    }

    /// A snapshot carrying one run's ending in `state` (ADR-0080) — the durable
    /// half a gate reads.
    fn facts_with(call_id: &str, class: TaskEndingClass, state: TaskEndingState) -> EndingFacts {
        EndingFacts::new(vec![TaskRunRecord {
            run: planned_run(call_id),
            endings: vec![DurableEnding {
                class,
                state,
                finished_at: Some(2_000),
                evidence: None,
                identity: TaskRunIdentity::default(),
            }],
        }])
    }

    /// Issue #671 / ticket #672 / ADR-0080 (CI gate): a plan built before an
    /// awaited output read can be stale when a queued card update delivers in
    /// that window, so the caller re-checks it against the durable endings under
    /// its install lock. A synthetic entry whose run's ending is now SHOWN is
    /// dropped; a Wake is never gated here (its own evidence re-check is the
    /// commit's).
    #[test]
    fn a_stale_plan_drops_only_the_entries_an_ending_now_covers() {
        let mut plans = vec![
            planned_entry("call_1", TaskEndingClass::Evidence),
            planned_entry("call_2", TaskEndingClass::Evidence),
            planned_entry("call_sub", TaskEndingClass::Wake),
        ];

        retain_unrecorded(
            &mut plans,
            &facts_with("call_1", TaskEndingClass::Evidence, TaskEndingState::Shown),
        );

        let keys: Vec<&str> = plans
            .iter()
            .map(|plan| plan.ending.as_ref().expect("an ending").0.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec!["call_2", "call_sub"],
            "the shown synthetic entry is dropped, the Wake is not"
        );
    }

    /// Issue #659, the Wake side of that SAME window (the reason
    /// [`retain_unrecorded`] alone is not enough): the run a Wake plan completes
    /// can be retired while the plan awaits its output read — a concurrent venue's
    /// commit, or a queued update that delivered — so the commit re-checks the
    /// run's EVIDENCE ENDING and drops the entry. Without this the duplicate
    /// 结束 + 完成 pair comes straight back through the window. Dropping it must
    /// stage nothing: the Wake Watermark stays untouched.
    #[test]
    fn a_stale_wake_plan_is_dropped_once_its_run_carries_an_evidence_ending() {
        let wake_plan = || planned_entry("call_sub", TaskEndingClass::Wake);

        // The chain's own announce set carries the retirement: a venue that ran
        // while this plan awaited its read committed it.
        let mut announced = StreamAccumulator::new("test");
        announced.announce_ending(&planned_run("call_sub"), TaskEndingClass::Evidence);
        assert!(
            !commit_planned_entries(
                &mut announced,
                vec![wake_plan()],
                Endings::with_facts(EndingFacts::default())
            ),
            "the Wake's entry does not commit once its run is retired"
        );
        assert!(
            !announced.wake_announced("msg_wake_call_sub"),
            "a dropped Wake plan stages nothing — its Watermark stays where it was"
        );

        // ... or the run's durable record carries the evidence ending meanwhile:
        // the half the caller re-reads after the awaits. An OWED ending is
        // enough: the class claims the run ended, shown or not.
        for state in [TaskEndingState::Owed, TaskEndingState::Shown] {
            let mut recorded = StreamAccumulator::new("test");
            assert!(
                !commit_planned_entries(
                    &mut recorded,
                    vec![wake_plan()],
                    Endings::with_facts(facts_with("call_sub", TaskEndingClass::Evidence, state)),
                ),
                "a durable evidence ending alone drops the stale Wake plan too"
            );
        }

        // A CLEANUP ending is a different claim: the cleaned run's late Wake
        // still shows its own completion (#590).
        let mut cleaned = StreamAccumulator::new("test");
        assert!(
            commit_planned_entries(
                &mut cleaned,
                vec![wake_plan()],
                Endings::with_facts(facts_with(
                    "call_sub",
                    TaskEndingClass::Cleanup,
                    TaskEndingState::Shown
                )),
            ),
            "a cleanup never suppresses a late Wake's completion"
        );

        // The control: with neither, the very same plan commits.
        let mut clean = StreamAccumulator::new("test");
        assert!(
            commit_planned_entries(
                &mut clean,
                vec![wake_plan()],
                Endings::with_facts(EndingFacts::default())
            ),
            "an un-retired run still renders its Wake's completion"
        );
    }

    /// ADR-0080 / issue #659, the two halves of the SHOWN-Wake gate that only
    /// [`commit_planned_entries`] can apply: a plan built BEFORE its run's Wake
    /// ending became shown (a queued update delivered while it awaited its
    /// output read) must not place the entry, and two distinct Wakes completing
    /// ONE run must place ONE entry between them. `plan_wake_entries` cannot see
    /// either — it plans from an older snapshot — so this walks the commit.
    #[test]
    fn a_wake_plan_already_spoken_for_never_commits_a_second_entry() {
        /// A Wake completion plan for one run, keyed by its own Wake id.
        fn wake_plan(wake_id: &str) -> PlannedEntry {
            use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding as EntryEnding, TaskKind};
            PlannedEntry {
                announce: PlannedAnnounce::Wake {
                    id: wake_id.to_string(),
                    created_ms: 1_000,
                    state: Some("completed".into()),
                    identity: TaskRunIdentity::default(),
                },
                ending: Some((planned_run("call_sub"), TaskEndingClass::Wake)),
                at: None,
                directory: None,
                entry: TaskCompletionEntry {
                    kind: TaskKind::Subagent,
                    label: None,
                    id: None,
                    started_at: None,
                    finished_at: None,
                    ending: EntryEnding::RuntimeEnded,
                    output: None,
                },
            }
        }

        // The plan predates its run's shown Wake ending: the commit's re-read
        // sees it and drops the entry (the shown bit, not the Wake Watermark).
        let mut stale = StreamAccumulator::new("test");
        assert!(
            !commit_planned_entries(
                &mut stale,
                vec![wake_plan("msg_wake_1")],
                Endings::with_facts(facts_with(
                    "call_sub",
                    TaskEndingClass::Wake,
                    TaskEndingState::Shown
                )),
            ),
            "the run's shown Wake ending drops the stale plan at commit time"
        );
        assert!(
            !stale.wake_announced("msg_wake_1"),
            "a dropped Wake plan stages nothing — its Watermark stays where it was"
        );

        // Two distinct Wake ids for ONE run, committed together: the first
        // places the entry and announces the run's Wake class, so the second is
        // dropped — one entry, one announce, for one run.
        let mut both = StreamAccumulator::new("test");
        assert!(
            commit_planned_entries(
                &mut both,
                vec![wake_plan("msg_wake_1"), wake_plan("msg_wake_2")],
                Endings::with_facts(EndingFacts::default()),
            ),
            "the first Wake's completion commits"
        );
        assert!(both.wake_announced("msg_wake_1"), "the first Wake is announced");
        assert!(
            !both.wake_announced("msg_wake_2"),
            "the second Wake for the same run never places a second entry"
        );
    }

    /// A durable tier ONLY the run owner holds: it counts the Wake endings
    /// recorded through it and delegates every fact to the Chain Record. The
    /// completion commit's Wake route is `RunLifecycle::retire` (ADR-0111 §2), so
    /// a reverted direct `ChainRecords::record_ending` bypasses this store — its
    /// count staying 0 is the absence assertion, and its counterpart (`retire`)
    /// is the name in the failure message (ADR-0110 §2).
    struct OwnerOnlyStore {
        chains: Arc<crate::bridge::chain::ChainRecords>,
        wake_endings: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::backend::runs::RunEndingStore for OwnerOnlyStore {
        fn ended_at(&self, session_id: &str, run: &RunKey) -> Option<(Option<i64>, Option<i64>)> {
            crate::backend::runs::RunEndingStore::ended_at(&*self.chains, session_id, run)
        }

        fn record(&self, session_id: &str, run: &RunKey, ending: crate::backend::runs::TaskEnding) -> bool {
            if ending.class == TaskEndingClass::Wake {
                self.wake_endings
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            crate::backend::runs::RunEndingStore::record(&*self.chains, session_id, run, ending)
        }

        fn owed(&self, session_id: &str) -> Vec<crate::backend::runs::TaskRunRecord> {
            crate::backend::runs::RunEndingStore::owed(&*self.chains, session_id)
        }

        fn observe_run(&self, session_id: &str, held: &RunKey) -> bool {
            crate::backend::runs::RunEndingStore::observe_run(&*self.chains, session_id, held)
        }

        fn record_retirement(
            &self,
            session_id: &str,
            retirement: &crate::backend::TaskRetirement,
            input: Option<&serde_json::Value>,
        ) -> bool {
            crate::backend::runs::RunEndingStore::record_retirement(
                &*self.chains,
                session_id,
                retirement,
                input,
            )
        }
    }

    /// ADR-0080: the Wake path WRITES the run's Wake ending — one durable fact
    /// on the run, recorded where its completion is committed — and the entry it
    /// stages carries that same `(run, Wake)` pair, so the delivering body's
    /// confirmation flips its shown bit in the cursor's own write.
    ///
    /// The write's ROUTE is the owner's (`RunLifecycle::retire`, ADR-0111 §2):
    /// the store attached here is held only by the owner, so a completion that
    /// reverted to a direct `ChainRecords::record_ending` would record on disk
    /// and leave this count at 0.
    #[tokio::test]
    async fn a_committed_wake_records_the_runs_wake_ending() {
        use crate::bridge::chain::ChainRecords;
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let cards = app.cards_handle();
        let run = planned_run("call_sub");
        let mut acc = StreamAccumulator::new("test");
        let wake_endings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        cards.tasks.runs().attach_store(Arc::new(OwnerOnlyStore {
            chains: Arc::clone(&cards.chains),
            wake_endings: Arc::clone(&wake_endings),
        }));

        let inserted = commit_planned_entries(
            &mut acc,
            vec![planned_entry("call_sub", TaskEndingClass::Wake)],
            Endings::of(&cards, "ses_test"),
        );
        assert!(inserted, "the Wake's completion entry commits");

        let path = dir.path().join("chain_records.json");
        let records = ChainRecords::load(path.clone()).endings("ses_test");
        let record = records
            .iter()
            .find(|record| record.run.names("call_sub"))
            .expect("the Wake records the run's ending");
        let wake = record
            .endings
            .iter()
            .find(|ending| ending.class == TaskEndingClass::Wake)
            .expect("the recorded ending is the Wake class");
        assert_eq!(wake.state, TaskEndingState::Owed, "nothing has shown it yet");
        assert_eq!(wake.finished_at, Some(1_000), "the Wake's own clock");
        assert_eq!(
            wake_endings.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the completion records through `RunLifecycle::retire`, not a direct Chain Records write"
        );

        // The delivering body's confirmation is what flips the bit.
        cards
            .chains
            .record_shown("ses_test", &[(run.clone(), TaskEndingClass::Wake)], &[], None);
        assert!(
            ChainRecords::load(path).ending_shown("ses_test", &run, TaskEndingClass::Wake),
            "the confirmation flips the Wake ending's shown bit"
        );
    }

    /// ADR-0080: an entry whose read no longer carries the launch takes its
    /// label and duration from the run's durable identity — the facts captured
    /// at derivation — never from a re-read launch and never invented.
    #[test]
    fn an_entry_without_its_launch_takes_its_identity_from_the_ending() {
        let acc = StreamAccumulator::new("test");
        let mut transcript =
            SessionTranscript::new(vec![]).with_background_tasks(vec![live_subagent_task("call_sub")]);
        RunLifecycle::new().cleanup("", &mut transcript, &["call_sub".to_string()], 2_000);
        // The read carries no launch part, so `tool_input` joins nothing.
        assert!(transcript.tool_input("call_sub").is_none());

        let facts = EndingFacts::new(vec![TaskRunRecord {
            run: planned_run("call_sub"),
            endings: vec![DurableEnding {
                class: TaskEndingClass::Cleanup,
                state: TaskEndingState::Owed,
                finished_at: Some(2_000),
                evidence: None,
                identity: TaskRunIdentity {
                    tool: Some("subagent".into()),
                    call_id: Some("call_sub".into()),
                    shell_id: None,
                    child_id: Some("ses_call_sub".into()),
                    started_at: Some(1_000),
                    label: Some("review the diff".into()),
                },
            }],
        }]);

        let plans = plan_runtime_entries(&acc, &transcript, &facts);
        assert_eq!(plans.len(), 1, "the owed cleanup entry plans");
        assert_eq!(
            plans[0].entry.label.as_deref(),
            Some("review the diff"),
            "the label comes from the ending's captured identity"
        );
        assert_eq!(
            plans[0].entry.started_at,
            Some(1_000),
            "the duration comes from the ending's captured identity"
        );
    }

    /// The pending notice leaves its run's Wake ending unspoken, so the later
    /// terminal notice is the one that plans — exactly one entry, at its own
    /// clock (issue #599).
    #[test]
    fn the_terminal_notice_after_a_pending_one_plans_exactly_one_entry() {
        let acc = StreamAccumulator::new("test");
        let mut pending = subagent_wake("ses_child", 2_000);
        pending.state = Some("running".into());
        let done = subagent_wake("ses_child", 3_000);
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            1_000,
            vec![subagent_launch_part("call_sub", "ses_child", 1_000)],
        )])
        .with_wakes(vec![pending, done]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1, "one run, one completion entry");
        assert_eq!(
            plans[0].entry.finished_at,
            Some(3_000),
            "the entry is clocked by the terminal notice"
        );
    }

    /// Issue #599: OpenCode 2.3+ reports a subagent on every idle, and a
    /// pending report (`state="running"`) is progress, not completion: it
    /// plans no entry and leaves the run's Wake ending unspoken, so the later
    /// terminal report is the one that renders.
    #[test]
    fn a_pending_subagent_notice_plans_no_completion_entry() {
        let acc = StreamAccumulator::new("test");
        let mut pending = subagent_wake("ses_child", 2_000);
        pending.state = Some("running".into());
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            1_000,
            vec![subagent_launch_part("call_sub", "ses_child", 1_000)],
        )])
        .with_wakes(vec![pending]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert!(plans.is_empty(), "a pending notice owes no completion entry");
    }

    /// ADR-0080 (CI gate): the durable identity resolves PER FIELD, so a partial
    /// one never drops a field a fuller ending already captured.
    #[test]
    fn a_partial_identity_never_drops_a_captured_field() {
        // A Cleanup captured both a label and a start clock; a launchless Wake is
        // then recorded with a label but NO start clock — the completion entry
        // the Wake owes still keeps the Cleanup's start clock.
        let acc = StreamAccumulator::new("test");
        let transcript =
            SessionTranscript::new(vec![]).with_wakes(vec![subagent_wake("ses_call_sub", 3_000)]);
        let ending = |class: TaskEndingClass,
                      state: TaskEndingState,
                      started_at: Option<i64>,
                      label: &str| DurableEnding {
            class,
            state,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity {
                tool: Some("subagent".into()),
                call_id: Some("call_sub".into()),
                shell_id: None,
                child_id: Some("ses_call_sub".into()),
                started_at,
                label: Some(label.into()),
            },
        };
        let facts = EndingFacts::new(vec![TaskRunRecord {
            run: planned_run("call_sub"),
            endings: vec![
                // The Cleanup captured the run's start clock ...
                ending(
                    TaskEndingClass::Cleanup,
                    TaskEndingState::Shown,
                    Some(1_000),
                    "cleanup",
                ),
                // ... and the launchless Wake that follows carried no clock.
                ending(TaskEndingClass::Wake, TaskEndingState::Owed, None, "wake"),
            ],
        }]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &facts);
        assert_eq!(plans.len(), 1, "the Wake's completion plans");
        assert_eq!(
            plans[0].entry.started_at,
            Some(1_000),
            "the Cleanup's start clock survives the Wake's partial identity"
        );

        // The ID-only case: an ending that captured ONLY ids, then a later ending
        // that captured a label but no ids. The earlier ids must survive — the
        // launchless shell Wake, which names no shell of its own, takes the
        // durable shell id for its entry rather than the Wake's job-id fallback.
        let acc = StreamAccumulator::new("test");
        let wake = Wake {
            id: MessageId::new("msg_wake_shell"),
            created_ms: Some(3_000),
            source: WakeSource::Shell,
            shell_id: None,
            job_id: Some("job_1".into()),
            child_id: None,
            state: Some("completed".into()),
            label: None,
        };
        let transcript = SessionTranscript::new(vec![]).with_wakes(vec![wake]);
        let ids_only = DurableEnding {
            class: TaskEndingClass::Cleanup,
            state: TaskEndingState::Shown,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity {
                tool: Some("shell".into()),
                call_id: Some("call_sub".into()),
                shell_id: Some("shell_durable".into()),
                child_id: None,
                started_at: None,
                label: None,
            },
        };
        let label_only = DurableEnding {
            class: TaskEndingClass::Wake,
            state: TaskEndingState::Owed,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity {
                label: Some("wake".into()),
                ..TaskRunIdentity::default()
            },
        };
        let facts = EndingFacts::new(vec![TaskRunRecord {
            run: RunKey {
                key: "call_sub".into(),
                call_id: Some("call_sub".into()),
                shell_id: Some("shell_durable".into()),
                child_id: None,
                job_id: Some("job_1".into()),
                wake_id: None,
            },
            endings: vec![ids_only, label_only],
        }]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &facts);
        assert_eq!(plans.len(), 1, "the shell Wake's completion plans");
        assert_eq!(
            plans[0].entry.id.as_deref(),
            Some("shell_durable"),
            "the ID-only ending's shell id survives the later label-only ending"
        );
    }

    /// ADR-0080 (CI gate): an ending that captured ONLY ids must not be dropped —
    /// the identity is a fallback whenever ANY field is set, not only when a
    /// label or a start clock is. A launchless shell Wake that resolves through
    /// a job-id alias and names no shell of its own takes the durable shell id
    /// for its entry instead of the Wake's job-id last resort.
    #[test]
    fn an_id_only_identity_is_not_dropped() {
        let acc = StreamAccumulator::new("test");
        let wake = Wake {
            id: MessageId::new("msg_wake_shell"),
            created_ms: Some(3_000),
            source: WakeSource::Shell,
            shell_id: None,
            job_id: Some("job_1".into()),
            child_id: None,
            state: Some("completed".into()),
            label: None,
        };
        let transcript = SessionTranscript::new(vec![]).with_wakes(vec![wake]);
        let ids_only = DurableEnding {
            class: TaskEndingClass::Cleanup,
            state: TaskEndingState::Shown,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity {
                tool: Some("shell".into()),
                call_id: Some("call_sub".into()),
                shell_id: Some("shell_durable".into()),
                child_id: None,
                started_at: None,
                label: None,
            },
        };
        // The newest ending named no id at all (a launchless Wake's own
        // identity), so the durable ids can come only from the earlier one — and
        // nothing on the record carries a label or a start clock.
        let wake_ending = DurableEnding {
            class: TaskEndingClass::Wake,
            state: TaskEndingState::Owed,
            finished_at: Some(3_000),
            evidence: None,
            identity: TaskRunIdentity {
                tool: Some("shell".into()),
                ..TaskRunIdentity::default()
            },
        };
        let facts = EndingFacts::new(vec![TaskRunRecord {
            run: RunKey {
                key: "call_sub".into(),
                call_id: Some("call_sub".into()),
                shell_id: Some("shell_durable".into()),
                child_id: None,
                job_id: Some("job_1".into()),
                wake_id: None,
            },
            endings: vec![ids_only, wake_ending],
        }]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &facts);
        assert_eq!(plans.len(), 1, "the shell Wake's completion plans");
        assert_eq!(
            plans[0].entry.id.as_deref(),
            Some("shell_durable"),
            "an id-only identity is still a fallback for the entry's id"
        );
    }

    /// AC3 (spec #1220): a job completion Wake plans one entry of the job's own
    /// kind, with the job id as its identity and the label and start it joins
    /// from the launching `execute` part — the notice itself names no label.
    /// The durable Wake ending is recorded under the job id, and the announce's
    /// identity names the job kind, so a compacted later read still names both.
    #[test]
    fn a_job_completion_wake_joins_its_launching_part() {
        let acc = StreamAccumulator::new("test");
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![codemode_launch_part(
                "call_exec",
                "job_cc",
                2_000,
                "\n\n  const answer = 42\nawait ship(answer)",
            )],
        )])
        .with_wakes(vec![job_wake("codemode", "job_cc", 3_000)]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1, "the job notice plans one entry");
        let entry = &plans[0].entry;
        assert_eq!(entry.kind, TaskKind::CodeMode);
        assert_eq!(entry.id.as_deref(), Some("job_cc"));
        assert_eq!(
            entry.label.as_deref(),
            Some("const answer = 42"),
            "the script's first non-empty line is the label"
        );
        assert_eq!(entry.started_at, Some(2_000), "the launch's own start");
        assert_eq!(entry.finished_at, Some(3_000));
        assert_eq!(
            entry.ending,
            TaskEnding::Wake {
                state: Some("completed".into())
            }
        );
        // #1223 asserts this half: the Wake's durable ending is keyed by the job
        // id (its call identity), so the existing ending store resolves it.
        let (run, class) = plans[0].ending.as_ref().expect("the Wake records an ending");
        assert_eq!(run.key, "job_cc");
        assert_eq!(*class, TaskEndingClass::Wake);
        match &plans[0].announce {
            PlannedAnnounce::Wake { identity, .. } => {
                assert_eq!(identity.tool.as_deref(), Some("codemode"));
                assert_eq!(identity.label.as_deref(), Some("const answer = 42"));
                assert_eq!(identity.started_at, Some(2_000));
            }
            _ => panic!("a Wake announces its own entry"),
        }
    }

    /// AC3 (spec #1220): a `generate_image` Wake's entry takes the launching
    /// part's path as its label and the launch's start clock. The same-read half
    /// — the job row leaves the live list on the read its Wake arrives — is the
    /// job merge's, pinned in `opencode::v2::wire`
    /// (`a_wake_naming_the_job_retires_it_in_the_same_read`).
    #[test]
    fn an_image_completion_wake_takes_the_launching_path() {
        let acc = StreamAccumulator::new("test");
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![image_launch_part("call_img", "job_img", 2_000, "/work/out/apple")],
        )])
        .with_wakes(vec![job_wake("generate_image", "job_img", 5_000)]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1);
        let entry = &plans[0].entry;
        assert_eq!(entry.kind, TaskKind::Image);
        assert_eq!(entry.id.as_deref(), Some("job_img"));
        assert_eq!(entry.label.as_deref(), Some("/work/out/apple"));
        assert_eq!(entry.started_at, Some(2_000));
    }

    /// A job notice is `Other`, so it is not a genuine resumption: its entry
    /// still renders in place, and a read that no longer carries the launch and
    /// whose notice names no label invents none. (The non-resumption predicate
    /// is pinned in `bridge::tasks::model`.)
    #[test]
    fn a_job_notice_without_its_launch_invents_no_label() {
        let acc = StreamAccumulator::new("test");
        let transcript =
            SessionTranscript::new(vec![]).with_wakes(vec![job_wake("generate_video", "job_vid", 5_000)]);
        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1, "its entry still renders");
        assert_eq!(plans[0].entry.kind, TaskKind::Video);
        assert_eq!(plans[0].entry.id.as_deref(), Some("job_vid"));
        assert_eq!(
            plans[0].entry.label, None,
            "a launch and a notice that both name nothing invent no label"
        );
    }

    /// A job's completion notice names its own saved path (ADR-0118): a job
    /// started inside Code Mode has no top-level launch part, so the notice's
    /// facts are the entry's only label — the path the file was really saved to.
    #[test]
    fn a_job_notice_names_its_saved_path_without_its_launch() {
        let acc = StreamAccumulator::new("test");
        let mut wake = job_wake("generate_video", "job_vid", 5_000);
        wake.label = Some("/tmp/out/live.mp4".into());
        let transcript = SessionTranscript::new(vec![]).with_wakes(vec![wake]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1);
        let entry = &plans[0].entry;
        assert_eq!(entry.kind, TaskKind::Video);
        assert_eq!(entry.id.as_deref(), Some("job_vid"));
        assert_eq!(
            entry.label.as_deref(),
            Some("/tmp/out/live.mp4"),
            "the notice's saved path is the entry's label"
        );
        assert_eq!(entry.started_at, None, "a launchless notice names no start");
    }

    /// The label precedence is notice → launch → durable identity: an
    /// image/video's notice names the exact saved path the launch only knows as
    /// a stem, and a Code Mode notice names none, so its launch's script line
    /// stands in. The durable identity covers a later card.
    #[test]
    fn a_job_entry_prefers_the_notice_then_the_launch() {
        let acc = StreamAccumulator::new("test");
        let mut image_wake = job_wake("generate_image", "job_img", 5_000);
        image_wake.label = Some("/work/out/apple.png".into());
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![image_launch_part("call_img", "job_img", 2_000, "/work/out/apple")],
        )])
        .with_wakes(vec![image_wake]);
        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(
            plans[0].entry.label.as_deref(),
            Some("/work/out/apple.png"),
            "the notice's exact path wins over the launch's stem"
        );

        // A Code Mode notice names no label, so the launch's script line stands in.
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![codemode_launch_part(
                "call_exec",
                "job_cc",
                2_000,
                "const answer = 42",
            )],
        )])
        .with_wakes(vec![job_wake("codemode", "job_cc", 3_000)]);
        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(
            plans[0].entry.label.as_deref(),
            Some("const answer = 42"),
            "the launch's own label stands in for a notice that names none"
        );
    }

    /// ADR-0080: the run a Wake names folds the read's launch (its call id is
    /// the key every writer of that read agrees on) with the Wake's own ids —
    /// its child id and its Wake id — so a later writer naming the run another
    /// way resolves the same record instead of minting a second one.
    #[test]
    fn a_wakes_run_folds_the_launch_and_the_wakes_own_ids() {
        let acc = StreamAccumulator::new("test");
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![subagent_launch_part("call_sub", "ses_child", 2_000)],
        )])
        .with_wakes(vec![subagent_wake("ses_child", 3_000)]);

        let plans = plan_wake_entries(&acc, &transcript, &turn_anchor(0), &EndingFacts::default());
        assert_eq!(plans.len(), 1, "the Wake's completion plans");
        let (run, class) = plans[0].ending.clone().expect("the Wake's ending");
        assert_eq!(class, TaskEndingClass::Wake);
        assert_eq!(run.key, "call_sub", "the launch's call id is the run's key");
        assert!(
            run.names("ses_child"),
            "the Wake's own child id rides as an alias"
        );
        assert_eq!(
            run.wake_id.as_deref(),
            Some("msg_wake_sub_3000"),
            "the Wake's own id rides too, so a re-encounter is exact"
        );
    }

    /// ADR-0080 (#659 across a restart): a Wake whose launch left the read names
    /// the run by the child id it reports alone, and the run's durable EVIDENCE
    /// ending still suppresses the Wake's completion entry — the alias order
    /// resolves the one record, so the same run never renders a second entry.
    #[test]
    fn a_launchless_wake_is_suppressed_by_the_runs_evidence_ending() {
        let acc = StreamAccumulator::new("test");
        let transcript =
            SessionTranscript::new(vec![]).with_wakes(vec![subagent_wake("ses_call_sub", 3_000)]);

        // The durable record is keyed by the launch's call id; the Wake names
        // only the child session.
        assert!(
            plan_wake_entries(
                &acc,
                &transcript,
                &turn_anchor(0),
                &facts_with("call_sub", TaskEndingClass::Evidence, TaskEndingState::Owed),
            )
            .is_empty(),
            "the alias resolves the Wake's run to the recorded evidence ending"
        );

        // Without that ending the very same Wake renders its completion — and a
        // CLEANUP record for the run suppresses nothing (#590).
        for facts in [
            EndingFacts::default(),
            facts_with("call_sub", TaskEndingClass::Cleanup, TaskEndingState::Shown),
        ] {
            assert_eq!(
                plan_wake_entries(&acc, &transcript, &turn_anchor(0), &facts).len(),
                1,
                "a run with no evidence ending still renders its Wake's completion"
            );
        }
    }

    /// ADR-0080: the Wake's own ending's SHOWN bit — not the Wake Watermark — is
    /// what keeps a delivered completion entry single across a restart. The
    /// confirmed write flips the bit and the Watermark is persisted in a LATER
    /// write, so a crash or cancellation between them leaves a fresh chain with
    /// the ending shown and the Watermark stale; without this gate the Wake is
    /// planned again and its entry duplicates.
    #[test]
    fn a_shown_wake_ending_suppresses_the_completion_across_a_restart() {
        let acc = StreamAccumulator::new("test");
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![subagent_launch_part("call_sub", "ses_child", 2_000)],
        )])
        .with_wakes(vec![subagent_wake("ses_child", 3_000)]);

        // A fresh accumulator (the restart): the Wake's arrival is NOT covered
        // by a Watermark floor, so only the durable shown bit can suppress it.
        assert!(
            acc.wake_floor().is_none(),
            "the restart carries a stale (absent) Watermark"
        );
        let plans = plan_wake_entries(
            &acc,
            &transcript,
            &turn_anchor(0),
            &facts_with("call_sub", TaskEndingClass::Wake, TaskEndingState::Shown),
        );
        assert!(
            plans.is_empty(),
            "the run's shown Wake ending suppresses the replayed completion"
        );

        // An OWED Wake ending is not spoken for: the entry is exactly what the
        // next card that can place it owes.
        assert_eq!(
            plan_wake_entries(
                &acc,
                &transcript,
                &turn_anchor(0),
                &facts_with("call_sub", TaskEndingClass::Wake, TaskEndingState::Owed),
            )
            .len(),
            1,
            "an owed Wake ending still plans its entry"
        );
    }

    /// ADR-0080 / spec #699: "only an OWED ending is ever rendered, so a
    /// surrendered one is never re-offered." A Wake ending the saturation cap
    /// marked SURRENDERED is spoken for even while its Wake is still in the read:
    /// the plan declines it and the commit-time re-check declines a plan made
    /// before the surrender, staging nothing. Its record is ordinary eviction
    /// material. The control: an OWED Wake ending is exactly what the next card
    /// that can place it owes, so the plan and the commit both place it.
    #[tokio::test]
    async fn a_surrendered_wake_ending_is_never_re_offered() {
        use crate::backend::runs::{TaskEnding as ChainEnding, TaskRunIdentity};
        use crate::bridge::chain::ChainRecords;

        let dir = tempfile::tempdir().unwrap();
        let chains = ChainRecords::load(dir.path().join("chain_records.json"));
        let run = planned_run("call_sub");
        chains.record_ending(
            "ses_test",
            &run,
            ChainEnding {
                class: TaskEndingClass::Wake,
                state: TaskEndingState::Surrendered,
                finished_at: Some(2_000),
                evidence: None,
                identity: TaskRunIdentity::default(),
            },
        );
        let records = chains.endings("ses_test");
        assert!(
            !records[0].owes(),
            "a surrendered Wake record owes nothing, so it is evictable: {records:?}"
        );
        let surrendered = EndingFacts::new(records);

        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![subagent_launch_part("call_sub", "ses_child", 2_000)],
        )])
        .with_wakes(vec![subagent_wake("ses_child", 3_000)]);

        // The plan declines: the Wake is still in the read, but its ending was
        // surrendered, so no entry is offered.
        assert!(
            plan_wake_entries(
                &StreamAccumulator::new("test"),
                &transcript,
                &turn_anchor(0),
                &surrendered,
            )
            .is_empty(),
            "a surrendered Wake ending is never re-offered to a render"
        );

        // The commit-time re-check declines too — a plan made BEFORE the
        // surrender — through the SAME predicate, and stages nothing.
        let mut acc = StreamAccumulator::new("test");
        assert!(
            !commit_planned_entries(
                &mut acc,
                vec![planned_entry("call_sub", TaskEndingClass::Wake)],
                Endings::with_facts(surrendered),
            ),
            "the commit declines the surrendered Wake entry"
        );
        assert!(
            !acc.wake_announced("msg_wake_call_sub"),
            "a declined Wake entry stages nothing — its Watermark stays where it was"
        );

        // The control: an OWED Wake ending still renders — the next card that can
        // place it owes the entry.
        let owed = facts_with("call_sub", TaskEndingClass::Wake, TaskEndingState::Owed);
        assert_eq!(
            plan_wake_entries(&acc, &transcript, &turn_anchor(0), &owed).len(),
            1,
            "an owed Wake ending still plans its entry"
        );
        assert!(
            commit_planned_entries(
                &mut acc,
                vec![planned_entry("call_sub", TaskEndingClass::Wake)],
                Endings::with_facts(owed),
            ),
            "an owed Wake ending still commits its entry"
        );
    }

    /// Spec #860, ticket #880: a client that declares no Background Task
    /// surface renders **no ledger** — not an empty one — and never a
    /// `⚠️ 状态待确认` row, even when a read carries task facts. The control on
    /// the same read proves the gate is the capability, not an empty read.
    #[test]
    fn a_client_without_a_task_surface_renders_no_ledger_or_marker() {
        let mut transcript = SessionTranscript::new(vec![typed_message(
            "msg_user",
            MessageRole::User,
            Some(1_000),
            vec![text_part("跑一下构建")],
        )])
        .with_background_tasks(vec![live_subagent_task("call_sub")]);
        transcript.unconfirmed_tasks.insert("call_sub".to_string());

        let mut without = StreamAccumulator::new("test");
        without.capture_turn_anchor(&transcript);
        render_turn_parts(&mut without, &transcript, &CompactionDelivery::default());
        assert!(
            !refresh_ledger(
                &mut without,
                &transcript,
                &std::collections::HashMap::new(),
                &std::collections::HashSet::new(),
                false
            )
            .owes(),
            "no surface means no ledger debt"
        );
        let card = card_text(&without.build_card());
        assert!(!card.contains("后台任务"), "no ledger section: {card}");
        assert!(!card.contains("状态待确认"), "no unconfirmed row: {card}");

        // The control: the same read on a client WITH the surface renders both.
        let mut with = StreamAccumulator::new("test");
        with.adopt_turn_anchor(&transcript.anchor_of_user("msg_user").expect("the turn anchor"));
        render_turn_parts(&mut with, &transcript, &CompactionDelivery::default());
        assert!(
            refresh_ledger(
                &mut with,
                &transcript,
                &std::collections::HashMap::new(),
                &std::collections::HashSet::new(),
                true,
            )
            .owes(),
            "the surface owes its ledger"
        );
        let card = card_text(&with.build_card());
        assert!(card.contains("后台任务"), "the control has a ledger: {card}");
        assert!(
            card.contains("状态待确认"),
            "the control renders the unconfirmed marker: {card}"
        );

        // A reattach can remove the surface mid-chain (ADR-0106): the SAME
        // accumulator must drop the stored ledger, and owe the flush that takes
        // the section off.
        let removed = refresh_ledger(
            &mut with,
            &transcript,
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            false,
        );
        assert!(removed.rows, "the capability loss is content the card owes");
        assert!(
            !refresh_ledger(
                &mut with,
                &transcript,
                &std::collections::HashMap::new(),
                &std::collections::HashSet::new(),
                false,
            )
            .owes(),
            "an already-cleared ledger owes nothing"
        );
        let card = card_text(&with.build_card());
        assert!(!card.contains("后台任务"), "the lost section is gone: {card}");
        assert!(
            !card.contains("状态待确认"),
            "the lost surface leaves no marker: {card}"
        );
    }

    /// The live Background Task one child's backgrounded `subagent` run left.
    fn live_subagent_task(call_id: &str) -> BackgroundTask {
        BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            shell_id: None,
            child_id: Some("ses_child".into()),
            started_at: Some(1_000),
            ..Default::default()
        }
    }

    /// A settled background `subagent` launch part whose metadata names its child
    /// session, exactly as the V2 wire records it (`sessionID`): the identity a
    /// retiring Wake joins its launch back by.
    fn subagent_launch_part(call_id: &str, child_id: &str, started: i64) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(started),
            input: Some(serde_json::json!({ "description": "review the diff" })),
            metadata: Some(serde_json::json!({ "status": "running", "sessionID": child_id })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })
    }

    /// The completion Wake one child's run leaves.
    fn subagent_wake(child_id: &str, created_ms: i64) -> Wake {
        Wake {
            id: MessageId::new(format!("msg_wake_sub_{created_ms}")),
            created_ms: Some(created_ms),
            source: WakeSource::Subagent,
            shell_id: None,
            job_id: None,
            child_id: Some(child_id.into()),
            state: Some("completed".into()),
            label: Some("review the diff".into()),
        }
    }

    /// A settled `execute` part that moved its Code Mode script to `job_id`:
    /// the launch a job completion Wake joins by `metadata.jobID` (ADR-0118).
    fn codemode_launch_part(call_id: &str, job_id: &str, created: i64, code: &str) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "execute".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({ "code": code })),
            metadata: Some(serde_json::json!({ "jobID": job_id })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })
    }

    /// A settled `generate_image` part: the job id and the path it saves to ride
    /// its metadata, exactly as the generator's launch records them.
    fn image_launch_part(call_id: &str, job_id: &str, created: i64, path: &str) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "generate_image".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(created),
            input: Some(serde_json::json!({ "prompt": "a red apple" })),
            metadata: Some(serde_json::json!({ "path": path, "jobID": job_id })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })
    }

    /// The completion notice one job's run leaves: the kind's own marker naming
    /// the job id, and no label of its own (ADR-0118).
    fn job_wake(marker: &str, job_id: &str, created_ms: i64) -> Wake {
        Wake {
            id: MessageId::new(format!("msg_wake_job_{created_ms}")),
            created_ms: Some(created_ms),
            source: WakeSource::Other(marker.into()),
            shell_id: None,
            job_id: Some(job_id.into()),
            child_id: None,
            state: Some("completed".into()),
            label: None,
        }
    }

    /// Issue #659: a Wake correlates to the run the READ's live list keeps — a
    /// resumed child's later launch supersedes the earlier one (#552), whose
    /// interrupted run reports no completion — so the join must pick the NEWEST
    /// matching launch, not the first the read happens to carry. The
    /// suppression keys on this very task, so this is what keeps "the
    /// retirement's key" and "the Wake's run" one fact.
    #[test]
    fn a_wakes_run_is_the_resumed_childs_newest_launch() {
        let transcript = SessionTranscript::new(vec![
            message(
                "msg_launch_1",
                2_000,
                vec![subagent_launch_part("call_sub_1", "ses_child", 2_000)],
            ),
            message(
                "msg_launch_2",
                2_600,
                vec![subagent_launch_part("call_sub_2", "ses_child", 2_600)],
            ),
        ]);

        let retired = wake_retired_task(&subagent_wake("ses_child", 3_000), &transcript)
            .expect("the child's Wake correlates");
        assert_eq!(
            retired.tool.call_id, "call_sub_2",
            "the resumed child's newest launch is the run the Wake completed"
        );
    }

    /// Issue #659's upgrade rule (ADR-0080): the LEGACY class a pre-#659
    /// `runtime:<call_id>` mark translates into still covers a RE-DERIVED
    /// evidence retirement, so the upgrade re-shows no 结束 entry (#671's rule,
    /// kept). The legacy class is the only reader the translated mark has.
    #[test]
    fn a_legacy_ending_still_covers_a_rederived_retirement() {
        let acc = StreamAccumulator::new("test");
        let mut transcript =
            SessionTranscript::new(vec![]).with_background_tasks(vec![live_subagent_task("call_sub")]);
        let _ = RunLifecycle::new().retire(
            "",
            RetireRead::Observed(&mut transcript),
            "call_sub",
            RetireCause::ChildEvidence(crate::backend::ChildEvidence::Terminal {
                completed_at: 2_000,
                started_at: None,
            }),
        );
        let facts = facts_with("call_sub", TaskEndingClass::Legacy, TaskEndingState::Shown);

        assert!(
            plan_runtime_entries(&acc, &transcript, &facts).is_empty(),
            "the translated pre-#659 mark still covers the re-derived retirement"
        );

        // The same transcript with an OWED ending still plans its entry: an owed
        // ending is exactly what the plan owes.
        let acc = StreamAccumulator::new("test");
        assert_eq!(
            plan_runtime_entries(
                &acc,
                &transcript,
                &facts_with("call_sub", TaskEndingClass::Evidence, TaskEndingState::Owed),
            )
            .len(),
            1,
            "an owed ending still renders its entry"
        );
    }

    /// Issue #659 / ADR-0080: the retirement's own dedup stays "exactly once per
    /// RUN", as the ledger's rule reads — the class split is the Wake gate's
    /// business alone. A run a card has already shown an ending for is not shown
    /// again by a DIFFERENT class (a cleanup after an evidence ending, an
    /// evidence ending after a cleanup).
    #[test]
    fn a_shown_ending_covers_its_run_whatever_class_wrote_it() {
        for class in [
            TaskEndingClass::Evidence,
            TaskEndingClass::Cleanup,
            TaskEndingClass::Legacy,
        ] {
            let acc = StreamAccumulator::new("test");
            let mut transcript =
                SessionTranscript::new(vec![]).with_background_tasks(vec![live_subagent_task("call_sub")]);
            RunLifecycle::new().cleanup("", &mut transcript, &["call_sub".to_string()], 2_000);

            assert!(
                plan_runtime_entries(
                    &acc,
                    &transcript,
                    &facts_with("call_sub", class, TaskEndingState::Shown),
                )
                .is_empty(),
                "a run whose ending is shown is not shown again ({class:?})"
            );
        }
    }

    /// The gate's race, at the render seam (ADR-0080, CI gate): after a shown
    /// Cleanup, a stale reconciliation records an Evidence ending — which the
    /// fix records SURRENDERED, never owed. The class-agnostic gate still renders
    /// no second retirement entry for the run.
    #[test]
    fn a_gate_surrendered_evidence_ending_renders_no_second_entry() {
        let acc = StreamAccumulator::new("test");
        let mut transcript =
            SessionTranscript::new(vec![]).with_background_tasks(vec![live_subagent_task("call_sub")]);
        RunLifecycle::new().cleanup("", &mut transcript, &["call_sub".to_string()], 2_000);
        let ending = |class: TaskEndingClass, state: TaskEndingState| DurableEnding {
            class,
            state,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity::default(),
        };
        let facts = EndingFacts::new(vec![TaskRunRecord {
            run: planned_run("call_sub"),
            endings: vec![
                ending(TaskEndingClass::Cleanup, TaskEndingState::Shown),
                ending(TaskEndingClass::Evidence, TaskEndingState::Surrendered),
            ],
        }]);

        assert!(
            plan_runtime_entries(&acc, &transcript, &facts).is_empty(),
            "a run whose entry is already shown renders no second retirement entry"
        );
    }

    /// Issue #659's upgrade rule, the other half (ADR-0080): the LEGACY class
    /// must NEVER gate a Wake — the pre-#659 spelling cannot say whether a
    /// cleanup wrote it, and a cleanup suppresses nothing (spec #590). The run's
    /// completion renders once more instead, the duplicate-over-loss side.
    #[test]
    fn a_legacy_ending_never_gates_a_wake() {
        let acc = StreamAccumulator::new("test");
        let transcript = SessionTranscript::new(vec![message(
            "msg_launch",
            2_000,
            vec![subagent_launch_part("call_sub", "ses_child", 2_000)],
        )])
        .with_wakes(vec![subagent_wake("ses_child", 3_000)]);

        let plans = plan_wake_entries(
            &acc,
            &transcript,
            &turn_anchor(0),
            &facts_with("call_sub", TaskEndingClass::Legacy, TaskEndingState::Shown),
        );
        assert_eq!(
            plans.len(),
            1,
            "a pre-#659 mark's class is unknowable, so it never suppresses the Wake's entry"
        );
    }

    /// A typed assistant message: identity, role, server time and parts, with
    /// no backend field name in the fixture (spec #332).
    fn message(id: &str, created: i64, parts: Vec<Part>) -> TranscriptMessage {
        typed_message(id, MessageRole::Assistant, Some(created), parts)
    }

    /// A typed assistant message with an explicit completion stamp (`None`
    /// models a message still in flight).
    fn message_in_flight(
        id: &str,
        created: i64,
        completed: Option<i64>,
        parts: Vec<Part>,
    ) -> TranscriptMessage {
        TranscriptMessage {
            id: MessageId::new(id),
            role: MessageRole::Assistant,
            time: Some(MessageTime { created, completed }),
            model: None,
            tokens: None,
            error: None,
            parts,
        }
    }

    fn reasoning_part(text: &str) -> Part {
        Part::Reasoning(ReasoningPart {
            text: text.to_string(),
            started_at: None,
        })
    }

    fn reasoning_at(text: &str, started_at: i64) -> Part {
        Part::Reasoning(ReasoningPart {
            text: text.to_string(),
            started_at: Some(started_at),
        })
    }

    /// A typed tool call with the given typed output blocks.
    fn tool_call(
        name: &str,
        call_id: &str,
        status: ToolStatus,
        started_at: Option<i64>,
        input: Option<serde_json::Value>,
        output: Vec<crate::backend::ContentBlock>,
    ) -> ToolCall {
        ToolCall {
            identity: ToolIdentity {
                name: name.to_string(),
                call_id: call_id.to_string(),
            },
            status,
            started_at,
            input,
            metadata: None,
            output: ToolOutput {
                raw: None,
                blocks: output,
                error: None,
            },
            ..ToolCall::default()
        }
    }

    /// A tool call whose decoded output is one text block.
    fn tool(
        name: &str,
        call_id: &str,
        status: ToolStatus,
        started_at: Option<i64>,
        input: Option<serde_json::Value>,
        output: Option<&str>,
    ) -> Part {
        Part::Tool(tool_call(
            name,
            call_id,
            status,
            started_at,
            input,
            output
                .map(|text| vec![crate::backend::ContentBlock::Text(text.to_string())])
                .unwrap_or_default(),
        ))
    }

    /// A typed `todowrite` call: the list as input, JSON-encoded as the text
    /// output, exactly the shapes the model re-sends whole on every update.
    fn todowrite(call_id: &str, at_ms: i64, todos: serde_json::Value) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "todowrite".into(),
                call_id: call_id.into(),
            },
            kind: ToolKind::Other,
            detail: ToolDetail::Plan,
            status: ToolStatus::Completed,
            started_at: Some(at_ms),
            input: Some(serde_json::json!({ "todos": todos.clone() })),
            metadata: None,
            output: ToolOutput {
                raw: None,
                blocks: vec![crate::backend::ContentBlock::Text(todos.to_string())],
                error: None,
            },
            ..ToolCall::default()
        })
    }

    #[test]
    fn render_part_marks_content_and_tracks_header_phase() {
        use crate::bridge::turn::state::HeaderPhase;

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        assert_eq!(acc.current_phase(), Some(&HeaderPhase::Loading));

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            100,
            vec![reasoning_part("Let me think"), text_part("Answer")],
        )]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(acc.current_phase(), Some(&HeaderPhase::Streaming));
    }

    /// Every step is its own assistant message, and an in-flight step carries
    /// all-zero usage until it finishes. The zero must not wipe the last
    /// completed step's figure: doing so hid the footer's 📊 segment for the
    /// whole streaming phase and showed it only at turn end (reported bug).
    #[test]
    fn inflight_zero_usage_keeps_the_last_completed_steps_figure() {
        use crate::backend::{ModelIdentity, TokenUsage};

        let message = |id: &str, created: i64, tokens: TokenUsage| TranscriptMessage {
            id: MessageId::new(id),
            role: MessageRole::Assistant,
            time: Some(MessageTime {
                created,
                completed: Some(created),
            }),
            model: Some(ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                variant: None,
            }),
            tokens: Some(tokens),
            error: None,
            parts: Vec::new(),
        };
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let transcript = SessionTranscript::new(vec![
            message(
                "a1",
                100,
                TokenUsage {
                    total: 210_239,
                    ..Default::default()
                },
            ),
            // The step now streaming: its message exists, usage still zeros.
            message("a2", 200, TokenUsage::default()),
        ]);
        render_new_turn_parts(&mut acc, &transcript);
        assert_eq!(acc.context_tokens(), 210_239);

        // The next completed step updates the figure as usual.
        let transcript = SessionTranscript::new(vec![
            message("a2", 200, TokenUsage::default()),
            message(
                "a3",
                300,
                TokenUsage {
                    total: 216_860,
                    ..Default::default()
                },
            ),
        ]);
        render_new_turn_parts(&mut acc, &transcript);
        assert_eq!(acc.context_tokens(), 216_860);
    }

    /// A compaction the card has not shown yet is NEW CONTENT (ADR-0082): the
    /// same-snapshot ending rule (#604) may not decide a Turn's terminal on the
    /// very read that delivered the row, or the row would be decided away before
    /// a card ever showed it. Once the card carries it, that read owes nothing.
    #[test]
    fn a_newly_delivered_compaction_is_new_content() {
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            typed_message(
                "msg_comp",
                MessageRole::Other("compaction".into()),
                Some(2_000),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Completed,
                    reason: CompactionReason::Auto,
                    summary: "保留了结论。".into(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
        ]);
        let anchor = transcript.messages[0]
            .anchor()
            .expect("the submitted message anchors the Turn");
        let mut acc = StreamAccumulator::new("test");

        assert!(
            renders_new_content(&acc, &transcript, &anchor, &CompactionDelivery::default()),
            "the read that delivered the row reports new part content"
        );
        render_new_turn_parts(&mut acc, &transcript);
        assert!(
            acc.build_card().to_string().contains("已压缩上下文（自动）"),
            "the row reached the card"
        );
        assert!(
            !renders_new_content(&acc, &transcript, &anchor, &CompactionDelivery::default()),
            "the card carries the row now: the same read owes nothing"
        );
    }

    /// Issue #1089: the Fresh probe (a restart's empty accumulator, scoped at
    /// the Wake) judges the Session's durable delivered frontier too. The
    /// absorbed completion's work was surfaced by the terminal card before the
    /// process died, so the message at or below the frontier is not content a
    /// Fresh post owes — even though the empty accumulator dedupes nothing. Work
    /// past the frontier still renders, so a genuine restart is unchanged.
    #[test]
    fn a_fresh_probe_skips_the_delivered_frontier_but_not_the_work_past_it() {
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "跑一下 CI"),
            typed_message(
                "msg_a_2000",
                MessageRole::Assistant,
                Some(2_000),
                vec![text_part("已经交给后台了。")],
            ),
            typed_message(
                "msg_a_3100",
                MessageRole::Assistant,
                Some(3_100),
                vec![text_part("CI 通过了。")],
            ),
        ]);
        let anchor = TurnAnchor {
            message_id: MessageId::new("msg_wake_2900"),
            created_ms: 2_900,
        };
        let positions = read_position_map(&transcript);
        let acc = StreamAccumulator::new("test");

        // The terminal card's confirmed write delivered `msg_a_3100` (read
        // position 2): a restart owes none of it.
        assert!(
            !fresh_renders_new_content(
                &acc,
                &transcript,
                &positions,
                &anchor,
                &delivery(Some(2), Vec::new())
            ),
            "the delivered frontier covers the absorbed work"
        );
        // A frontier before that message leaves the work to render.
        assert!(
            fresh_renders_new_content(
                &acc,
                &transcript,
                &positions,
                &anchor,
                &delivery(Some(1), Vec::new())
            ),
            "work past the frontier is still new content"
        );
        assert!(
            fresh_renders_new_content(
                &acc,
                &transcript,
                &positions,
                &anchor,
                &CompactionDelivery::default()
            ),
            "no delivered frontier: a genuine restart still opens the continuation"
        );
    }

    /// The delivery facts a test render consults (issue #1049).
    fn delivery(bound: Option<usize>, delivered: Vec<DeliveredCompaction>) -> CompactionDelivery {
        CompactionDelivery {
            bound,
            delivered,
            pending: Vec::new(),
        }
    }

    /// The revision record of `fact` at `message`'s part `index`, as a
    /// confirmed write would persist it.
    fn delivered_revision(message: &str, index: usize, fact: &Compaction) -> DeliveredCompaction {
        DeliveredCompaction {
            message_id: MessageId::new(message),
            part_index: index,
            status: fact.status.clone(),
            digest: revision_digest(fact),
        }
    }

    /// The session-scoped compaction walk (ADR-0082 §3, issue #1049): the
    /// positional bound still suppresses a position nothing confirmed, while a
    /// delivered revision distinguishes an in-place update from a replay.
    #[test]
    fn the_compaction_walk_uses_the_delivered_revision_before_the_bound() {
        let compaction_typed = |summary: &str| {
            typed_message(
                "msg_comp",
                MessageRole::Other("compaction".into()),
                Some(2_000),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Completed,
                    reason: CompactionReason::Auto,
                    summary: summary.into(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            )
        };
        // Message order: the anchor (0), the compaction (1), the reply (2).
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            compaction_typed("保留了结论。"),
            crate::bridge::tests::drain::assistant(3_000, "回答。"),
        ]);
        let acc = StreamAccumulator::new("test");
        let terminal = Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let running = Compaction {
            status: CompactionStatus::Running,
            ..terminal.clone()
        };

        assert_eq!(
            owed_compactions(&acc, &transcript, &delivery(None, Vec::new())).len(),
            1,
            "nothing surfaced bounds nothing: the row is owed"
        );
        assert_eq!(
            owed_compactions(&acc, &transcript, &delivery(Some(0), Vec::new())).len(),
            1,
            "a bound before the row does not reach it"
        );
        assert!(
            owed_compactions(&acc, &transcript, &delivery(Some(1), Vec::new())).is_empty(),
            "the row's own position is surfaced: not owed again"
        );
        assert!(
            owed_compactions(&acc, &transcript, &delivery(Some(2), Vec::new())).is_empty(),
            "a bound past the row (the reply a confirmed card delivered) covers it"
        );

        // The card already carries a RUNNING row at that position and the fact
        // ended: the terminal revision is an UPDATE, never suppressed by the
        // bound — the row the card shows must resolve in place.
        let mut carried = StreamAccumulator::new("test");
        let source = PartSource::at(MessageId::new("msg_comp"), 0);
        carried.push_compaction_at(Some(2_000), source, &running);
        let ended = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            compaction_typed("保留了结论。"),
            crate::bridge::tests::drain::assistant(3_000, "回答。"),
        ]);
        assert_eq!(
            owed_compactions(&carried, &ended, &delivery(Some(2), Vec::new())).len(),
            1,
            "a carried row's terminal revision is owed however far the bound went"
        );

        // The RESTART case (issue #1049): a fresh accumulator carries no row,
        // but the Session's durable set records the confirmed running
        // revision — so the terminal revision is owed even though the bound
        // has passed the position.
        let restarted = StreamAccumulator::new("test");
        let recorded_running = delivered_revision("msg_comp", 0, &running);
        assert_eq!(
            owed_compactions(&restarted, &ended, &delivery(Some(2), vec![recorded_running])).len(),
            1,
            "a confirmed running revision makes its terminal revision owed after a restart"
        );
        // The same terminal revision already delivered is a replay, never owed
        // twice.
        let recorded_terminal = delivered_revision("msg_comp", 0, &terminal);
        assert!(
            owed_compactions(
                &restarted,
                &ended,
                &delivery(Some(2), vec![recorded_terminal.clone()])
            )
            .is_empty(),
            "a delivered terminal revision is not owed again"
        );
        // A DIFFERENT terminal revision at the same position is not suppressed.
        let revised = compaction_typed("另一版摘要。");
        let revised_transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            revised,
            crate::bridge::tests::drain::assistant(3_000, "回答。"),
        ]);
        assert_eq!(
            owed_compactions(
                &restarted,
                &revised_transcript,
                &delivery(Some(2), vec![recorded_terminal])
            )
            .len(),
            1,
            "a different terminal revision at the same position is owed"
        );
    }

    /// Issue #1049's stale-read guard: a positional-updated terminal row read
    /// back as `running` must not regress the card to an in-progress state.
    #[test]
    fn a_delivered_terminal_compaction_is_not_regressed_by_a_running_read() {
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            typed_message(
                "msg_comp",
                MessageRole::Other("compaction".into()),
                Some(2_000),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Running,
                    reason: CompactionReason::Auto,
                    summary: String::new(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
        ]);
        let terminal = Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let acc = StreamAccumulator::new("test");
        assert!(
            owed_compactions(
                &acc,
                &transcript,
                &delivery(Some(1), vec![delivered_revision("msg_comp", 0, &terminal)]),
            )
            .is_empty(),
            "a stale running read does not overwrite a delivered terminal row"
        );

        // The same guard for a row this card's live slice already shows: the
        // terminal row stays terminal even without a delivery record.
        let mut carried = StreamAccumulator::new("test");
        let source = PartSource::at(MessageId::new("msg_comp"), 0);
        carried.push_compaction_at(Some(2_000), source.clone(), &terminal);
        assert!(
            !compaction_owed(
                &carried,
                &source,
                1,
                &Compaction {
                    status: CompactionStatus::Running,
                    ..terminal
                },
                &delivery(None, Vec::new())
            ),
            "a live terminal row is not regressed by a stale running read"
        );
    }

    /// Issue #1049, Codex gate: a recoverably-failed finalized prefix can be
    /// carrying the terminal revision while the durable record still says
    /// `running`. The successor must not seat that terminal again while the
    /// payload is owed; once the payload never lands, the mirror clears and the
    /// next read re-owes it.
    #[test]
    fn an_owed_terminal_payload_is_not_reseated_on_the_successor() {
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            typed_message(
                "msg_comp",
                MessageRole::Other("compaction".into()),
                Some(2_000),
                vec![Part::Compaction(Compaction {
                    status: CompactionStatus::Completed,
                    reason: CompactionReason::Auto,
                    summary: "保留了结论。".into(),
                    usage: None,
                    error: None,
                    recent: String::new(),
                })],
            ),
        ]);
        let terminal = Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let running = Compaction {
            status: CompactionStatus::Running,
            ..terminal.clone()
        };
        let recorded_running = delivered_revision("msg_comp", 0, &running);
        let acc = StreamAccumulator::new("test");

        // The terminal is queued on a finalized prefix: not owed here.
        let pending_terminal = CompactionDelivery {
            bound: Some(1),
            delivered: vec![recorded_running.clone()],
            pending: vec![delivered_revision("msg_comp", 0, &terminal)],
        };
        assert!(
            owed_compactions(&acc, &transcript, &pending_terminal).is_empty(),
            "a terminal payload already on its way is not seated on the successor"
        );

        // A queued RUNNING prefix does not suppress the terminal: that is the
        // parked-prefix case, where the successor must show the end.
        let pending_running = CompactionDelivery {
            bound: Some(1),
            delivered: vec![recorded_running.clone()],
            pending: vec![recorded_running.clone()],
        };
        assert_eq!(
            owed_compactions(&acc, &transcript, &pending_running).len(),
            1,
            "a queued running body leaves the terminal owed on the successor"
        );

        // The payload's fate settled without delivering: the mirror is gone and
        // the terminal is owed again.
        assert_eq!(
            owed_compactions(&acc, &transcript, &delivery(Some(1), vec![recorded_running])).len(),
            1,
            "a cleared mirror re-owes the terminal"
        );
    }

    /// Issue #1049's split case: the `running` row was confirmed on the
    /// finalized card; the terminal revision must render on the successor as a
    /// NEW row (the finalized slice is not part of the body), never update the
    /// entry the earlier card already shows.
    #[test]
    fn a_split_renders_the_terminal_revision_on_the_successor() {
        let running = Compaction {
            status: CompactionStatus::Running,
            reason: CompactionReason::Auto,
            summary: String::new(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let terminal = Compaction {
            status: CompactionStatus::Completed,
            summary: "保留了结论。".into(),
            ..running.clone()
        };
        let transcript = SessionTranscript::new(vec![
            crate::bridge::tests::drain::user("msg_cola_anchor", 1_000, "问题"),
            typed_message(
                "msg_comp",
                MessageRole::Other("compaction".into()),
                Some(2_000),
                vec![Part::Compaction(terminal.clone())],
            ),
        ]);
        let mut acc = StreamAccumulator::new("test");
        let source = PartSource::at(MessageId::new("msg_comp"), 0);
        acc.push_compaction_at(Some(2_000), source, &running);
        // The split finalized the running row: the successor body starts after
        // it, exactly as `build_card_with_info` leaves `render_from`.
        acc.test_set_render_from(acc.timeline().len());
        let delivery = delivery(Some(1), vec![delivered_revision("msg_comp", 0, &running)]);
        assert_eq!(
            owed_compactions(&acc, &transcript, &delivery).len(),
            1,
            "the terminal revision is owed on the successor"
        );
        render_compactions(&mut acc, &transcript, &delivery);
        assert_eq!(
            acc.timeline()
                .entries()
                .iter()
                .filter(|item| matches!(item.kind(), TimelineKind::Compaction(_)))
                .count(),
            2,
            "a fresh row is placed on the live slice, not an in-place update of the finalized one"
        );
        let built = acc.build_card_with_info();
        assert!(
            built.card.to_string().contains("已压缩上下文（自动）"),
            "the successor card shows the terminal revision"
        );
    }

    #[test]
    fn render_parts_shows_reasoning_and_tool_output() {
        // A real turn's typed parts: reasoning text, a settled bash call with
        // its output block, and the final answer text.
        let parts = vec![
            Part::StepStart(StepStart),
            reasoning_part("The user is asking in Chinese."),
            tool(
                "bash",
                "call_1",
                ToolStatus::Completed,
                None,
                Some(serde_json::json!({"command": "pwd && ls -la"})),
                Some("/root/workspace/dev/cola\n..."),
            ),
            Part::StepFinish(StepFinish {
                reason: crate::backend::FinishReason::ToolCalls,
            }),
            Part::StepStart(StepStart),
            text_part("我是 opencode。"),
            Part::StepFinish(StepFinish {
                reason: crate::backend::FinishReason::Stop,
            }),
        ];

        let mut acc = StreamAccumulator::new("test");
        render_parts(&mut acc, &parts);
        acc.set_card_state(CardState::Done);

        assert!(acc.reasoning().contains("The user is asking in Chinese."));
        assert_eq!(acc.tools().len(), 1);
        let tool = &acc.tools()["call_1"];
        assert_eq!(tool.name(), "bash");
        assert_eq!(tool.status(), &ToolStatus::Completed);
        assert!(
            tool.output()
                .as_deref()
                .unwrap()
                .contains("/root/workspace/dev/cola")
        );
        assert!(
            tool.input()
                .map(|i| i.to_string())
                .unwrap_or_default()
                .contains("pwd")
        );

        let card = acc.build_card().to_string();
        assert!(card.contains("推理过程"));
        assert!(card.contains("bash"));
    }

    #[test]
    fn render_parts_falls_back_to_metadata_output() {
        // The decoder's text block already carries the `metadata.output`
        // fallback; the renderer just shows it.
        let parts = vec![tool(
            "read",
            "call_2",
            ToolStatus::Completed,
            None,
            Some(serde_json::json!({"path": "src/main.rs"})),
            Some("fn main() {}"),
        )];
        let mut acc = StreamAccumulator::new("test");
        render_parts(&mut acc, &parts);
        assert_eq!(acc.tools()["call_2"].output().as_deref(), Some("fn main() {}"));
    }

    /// A tool part's `running` status marks the card Streaming; a completed one
    /// leaves the state alone. The mutation audit (render.rs:291) found the
    /// status comparison surviving the suite.
    #[test]
    fn a_running_tool_marks_the_card_streaming() {
        let running = vec![tool(
            "bash",
            "call_running",
            ToolStatus::Running,
            None,
            Some(serde_json::json!({"command": "sleep 1"})),
            None,
        )];
        let mut acc = StreamAccumulator::new("test");
        acc.set_card_state(CardState::Done);
        render_parts(&mut acc, &running);
        assert_eq!(
            acc.card_state(),
            &CardState::Streaming,
            "a running tool must keep the card Streaming"
        );

        let completed = vec![tool(
            "bash",
            "call_done",
            ToolStatus::Completed,
            None,
            None,
            Some("ok"),
        )];
        let mut acc = StreamAccumulator::new("test");
        acc.set_card_state(CardState::Done);
        render_parts(&mut acc, &completed);
        assert_eq!(
            acc.card_state(),
            &CardState::Done,
            "a completed tool must not flip the card state"
        );
    }

    /// #202: an `apply_patch` records its real change in its raw metadata (like
    /// `edit`), while the text output is only the success summary. The panel
    /// must show the diff, keep an LSP note as its tail, and drop the summary.
    #[test]
    fn apply_patch_uses_metadata_diff_and_keeps_the_lsp_tail() {
        let diff = "\
Index: /x/src/main.rs
===================================================================
--- /x/src/main.rs
+++ /x/src/main.rs
@@ -1,3 +1,3 @@
 let a = 1;
-let b = 2;
+let b = 3;
 let c = 4;";
        let output = "Success. Updated the following files:\nM src/main.rs\n\n\
                      LSP errors detected in src/main.rs, please fix:\nboom";
        let mut call = tool_call(
            "apply_patch",
            "call_patch",
            ToolStatus::Completed,
            None,
            Some(serde_json::json!({"patchText": "*** Begin Patch"})),
            vec![crate::backend::ContentBlock::Text(output.to_string())],
        );
        call.metadata = Some(serde_json::json!({"diff": diff}));
        call.kind = crate::backend::ToolKind::Edit;
        call.detail = crate::backend::ToolDetail::FileEdits(vec![
            crate::backend::file_edit_from_diff(Some("src/main.rs"), diff).expect("a unified diff"),
        ]);
        let parts = vec![Part::Tool(call)];
        let mut acc = StreamAccumulator::new("test");
        render_parts(&mut acc, &parts);
        let card = acc.build_card().to_string();
        assert!(card.contains("+let b = 3;"), "hunk shown: {card}");
        assert!(
            card.contains("LSP errors detected in src/main.rs"),
            "LSP tail kept: {card}"
        );
        assert!(
            !card.contains("Success. Updated"),
            "success summary dropped: {card}"
        );
    }

    #[test]
    fn render_new_turn_parts_filters_turn_and_dedups() {
        // The user message's server time is the turn anchor; the old COMPLETED
        // assistant (created 100, finished 150) sits before it, the current one
        // (3000) after.
        let anchor = 2000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));

        let transcript = SessionTranscript::new(vec![
            // Old turn assistant message (completed before the anchor) — skipped.
            message_in_flight("old", 100, Some(150), vec![reasoning_part("old reasoning")]),
            // User message — skipped (not assistant).
            typed_message("user", MessageRole::User, Some(2000), vec![text_part("question")]),
            // Current turn assistant message.
            message(
                "a1",
                3000,
                vec![
                    reasoning_part("Let me think"),
                    tool(
                        "bash",
                        "call_1",
                        ToolStatus::Completed,
                        None,
                        Some(serde_json::json!({"command": "ls"})),
                        Some("src"),
                    ),
                ],
            ),
        ]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert!(acc.reasoning().contains("Let me think"));
        assert_eq!(acc.tools().len(), 1);
        assert_eq!(acc.rendered_part_count(), 1);
        assert!(!acc.text().contains("question"));
        assert!(!acc.reasoning().contains("old reasoning"));

        assert!(!render_new_turn_parts(&mut acc, &transcript));
    }

    /// A V2 text part carries no server time (its schema has none; only tools
    /// and reasoning do), so the card must order it by the transcript's own part
    /// order: here it precedes the tool call that follows it (issue #1022).
    #[test]
    fn a_v2_text_part_renders_before_the_tool_call_that_follows_it() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![
                    text_part("先解释背景。"),
                    tool(
                        "bash",
                        "call_1",
                        ToolStatus::Completed,
                        Some(anchor + 100),
                        Some(serde_json::json!({"command": "ls"})),
                        Some("tool-output"),
                    ),
                ],
            ),
        ]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("先解释背景。").unwrap() < text.find("tool-output").unwrap(),
            "the text precedes the tool call in the transcript: {text}"
        );
    }

    /// The same read order survives a LIVE panel's settlement (issue #1022): the
    /// question panel rides the card tail while it runs, then joins the timeline
    /// at its server start time — which is later than the text before it, so the
    /// text must stay above it.
    #[test]
    fn a_settled_tool_panel_stays_below_the_v2_text_that_precedes_it() {
        let anchor = 2_000;
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
                message(
                    "a1",
                    anchor,
                    vec![
                        text_part("先解释背景。"),
                        tool(
                            "bash",
                            "call_1",
                            status,
                            Some(anchor + 100),
                            Some(serde_json::json!({"command": "ls"})),
                            output,
                        ),
                    ],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, None)
        ));
        assert!(acc.tools()["call_1"].is_live());
        let live = card_text(&acc.build_card_with_info().card);
        assert!(
            live.find("先解释背景。").unwrap() < live.find("⏳ bash").unwrap(),
            "the text is above the panel while it is live too: {live}"
        );

        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some("tool-output"))
        ));
        assert!(!acc.tools()["call_1"].is_live());
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("先解释背景。").unwrap() < text.find("tool-output").unwrap(),
            "the settled panel keeps the transcript's position: {text}"
        );
    }

    /// Spec #1040: the window pass keeps one walk and mints one message scope
    /// per message — a two-part assistant message costs one scope, not one per
    /// part.
    #[test]
    fn a_multi_part_message_opens_one_walk_scope() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(1_000), vec![text_part("问题")]),
            message("a1", 1_000, vec![text_part("第一段"), text_part("第二段")]),
        ]);
        acc.reset_scopes_minted();
        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(
            acc.scopes_minted(),
            1,
            "the two-part assistant message opens one scope, not one per part"
        );
    }

    /// Spec #1040: two completed untimed tools in one message keep their
    /// encounter order. Their keys are captured when each is encountered, so
    /// deferring the entries to the end of the message cannot reorder them.
    #[test]
    fn two_completed_untimed_tools_keep_encounter_order() {
        let anchor = 2_000;
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Completed,
                        None,
                        Some(serde_json::json!({"command": "a"})),
                        None,
                    ),
                    tool(
                        "shell",
                        "call_b",
                        ToolStatus::Completed,
                        None,
                        Some(serde_json::json!({"command": "b"})),
                        None,
                    ),
                ],
            ),
        ]);
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let tools: Vec<(&str, i64)> = acc
            .timeline()
            .iter()
            .filter_map(|item| match item.kind() {
                TimelineKind::Tool(id) => Some((id.as_str(), item.key())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec!["call_a", "call_b"],
            "the tools render in encounter order: {tools:?}"
        );
        assert!(
            tools[0].1 < tools[1].1,
            "the first tool keeps the earlier encounter key: {tools:?}"
        );
        let card = acc.build_card().to_string();
        assert!(
            card.find("call_a").unwrap() < card.find("call_b").unwrap(),
            "the card lists them in encounter order: {card}"
        );
    }

    /// Spec #1040: one completed untimed tool followed by untimed V2 text
    /// keeps the tool above the text — the tool captures its render-order key
    /// at encounter time, before the text mints a later one.
    #[test]
    fn an_untimed_tool_stays_above_untimed_v2_text() {
        let anchor = 2_000;
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Completed,
                        None,
                        Some(serde_json::json!({"command": "a"})),
                        None,
                    ),
                    Part::Text(crate::backend::TextPart {
                        text: "回答".into(),
                        started_at: None,
                    }),
                ],
            ),
        ]);
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let entries = acc.timeline();
        let tool = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Tool(_)))
            .expect("the tool landed");
        let text = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(t) if t == "回答"))
            .expect("the text landed");
        assert!(tool < text, "the tool stays above the untimed text: {entries:?}");
        assert!(
            entries.entries()[tool].key() < entries.entries()[text].key(),
            "the tool's encounter key precedes the text's render-order key"
        );
    }

    /// Spec #1040: a settled first-sighting tool with a late start is capped
    /// below a same-message part the loop places after it.
    #[test]
    fn a_settled_first_sighting_tool_is_capped_below_a_later_same_message_part() {
        let anchor = 2_000;
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Completed,
                        Some(9_000),
                        Some(serde_json::json!({"command": "a"})),
                        None,
                    ),
                    text_at("回答", 6_000),
                ],
            ),
        ]);
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let entries = acc.timeline();
        let tool = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Tool(_)))
            .expect("the tool landed");
        let text = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(t) if t == "回答"))
            .expect("the text landed");
        assert!(
            tool < text,
            "the tool is capped below the later same-message text: {entries:?}"
        );
        assert_eq!(
            entries.entries()[tool].key(),
            6_000,
            "the deferred insert takes the following part's key"
        );
    }

    /// Spec #1040: two live tails completing in one message settle in reverse
    /// part order, so the earlier tool's late 9000 is capped by the later
    /// tool's 5000 and both keep transcript order at the tied key.
    #[test]
    fn two_completed_live_tails_settle_in_reverse_part_order() {
        let anchor = 2_000;
        let transcript = |a: ToolStatus, a_start: Option<i64>, b: ToolStatus, b_start: Option<i64>| {
            SessionTranscript::new(vec![
                typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
                message(
                    "a1",
                    anchor,
                    vec![
                        tool(
                            "shell",
                            "call_a",
                            a,
                            a_start,
                            Some(serde_json::json!({"command": "a"})),
                            None,
                        ),
                        tool(
                            "shell",
                            "call_b",
                            b,
                            b_start,
                            Some(serde_json::json!({"command": "b"})),
                            None,
                        ),
                    ],
                ),
            ])
        };
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        // First read: both calls are live tails with no start time.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, None, ToolStatus::Running, None)
        ));
        // Second read: both complete; the earlier one reports a late 9000.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(
                ToolStatus::Completed,
                Some(9_000),
                ToolStatus::Completed,
                Some(5_000)
            )
        ));

        let tools: Vec<(&str, i64)> = acc
            .timeline()
            .iter()
            .filter_map(|item| match item.kind() {
                TimelineKind::Tool(id) => Some((id.as_str(), item.key())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec!["call_a", "call_b"],
            "the panels keep transcript order: {tools:?}"
        );
        assert_eq!(
            tools[0].1, 5_000,
            "the earlier tool is capped by the later tool's key: {tools:?}"
        );
        assert_eq!(tools[1].1, 5_000, "the later tool keeps its key");
    }

    /// Spec #1040: a running tool first seen without a start time, completed
    /// at a late 9000 in a read whose same message also carries new text at
    /// 1000, settles at the capped key below that text. The settle cap must
    /// see the message's later parts, so settled tools are applied after them.
    #[test]
    fn a_completed_late_start_tool_settles_below_a_later_same_message_part() {
        let anchor = 2_000;
        let transcript = |status: ToolStatus, started: Option<i64>, with_text: bool| {
            let mut parts = vec![tool(
                "bash",
                "call_1",
                status,
                started,
                Some(serde_json::json!({"command": "ls"})),
                None,
            )];
            if with_text {
                parts.push(text_at("回答", 1_000));
            }
            SessionTranscript::new(vec![
                typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
                message("a1", anchor, parts),
            ])
        };

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        // First read: running, no start time — a tail-only pin.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, None, false)
        ));
        // Second read: completed at 9000, followed by new text at 1000.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some(9_000), true)
        ));

        let entries = acc.timeline();
        let tool = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Tool(_)))
            .expect("the panel settled");
        let text = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(t) if t == "回答"))
            .expect("the later text landed");
        assert!(
            tool < text,
            "the tool sorts before the later same-message text: {entries:?}"
        );
        assert_eq!(
            entries.entries()[tool].key(),
            1_000,
            "the settle is capped at the text's key"
        );
    }

    /// A TIMED text sharing a still-running panel's server start key keeps the
    /// transcript's part order once the panel settles (the panel is part 0 and
    /// the text part 1). The equal-key allocation rule itself is pinned by
    /// `equal_keys_order_by_read_position_then_class`; this test keeps the
    /// end-to-end ordering (issue #1022).
    #[test]
    fn a_settled_panel_inserts_before_equal_key_text_that_followed_it() {
        let anchor = 2_000;
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
                message(
                    "a1",
                    anchor,
                    vec![
                        tool(
                            "bash",
                            "call_1",
                            status,
                            Some(anchor + 100),
                            Some(serde_json::json!({"command": "ls"})),
                            output,
                        ),
                        Part::Text(crate::backend::TextPart {
                            text: "回答".to_string(),
                            started_at: Some(anchor + 100),
                        }),
                    ],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, None)
        ));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some("tool-output"))
        ));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("tool-output").unwrap() < text.find("回答").unwrap(),
            "the settled panel sorts at its allocation position: {text}"
        );
    }

    /// The order key each part of a message gets (`part_order_times`): before
    /// the message's first tool, a part's own server time or the read's floor
    /// (issue #1022); the first tool and everything after take the pre-#1022
    /// order — their own time, or `None` (the render-order fallback).
    #[test]
    fn part_order_times_borrows_the_previous_timed_part() {
        let ordered = message(
            "a1",
            1_000,
            vec![
                text_part("首段"),
                reasoning_at("想想", 1_100),
                text_part("中段"),
                tool("bash", "call_1", ToolStatus::Running, None, None, None),
                text_part("尾段"),
            ],
        );
        assert_eq!(
            part_order_times(&ordered),
            vec![Some(1_000), Some(1_100), Some(1_100), None, None]
        );

        // The first tool owns its server time, and a part after it keeps its
        // own time too — no borrow crosses the tool boundary.
        let after_tool = message(
            "a3",
            1_000,
            vec![
                tool("bash", "call_1", ToolStatus::Running, Some(2_100), None, None),
                text_part("回答"),
                tool("bash", "call_2", ToolStatus::Completed, Some(2_050), None, None),
            ],
        );
        assert_eq!(
            part_order_times(&after_tool),
            vec![Some(2_100), None, Some(2_050)]
        );

        // Inside the prefix a timed part behind the floor still takes it.
        let behind = message(
            "a4",
            1_000,
            vec![
                text_part("前置"),
                reasoning_at("想想", 900),
                tool("bash", "call_1", ToolStatus::Running, Some(2_100), None, None),
            ],
        );
        assert_eq!(
            part_order_times(&behind),
            vec![Some(1_000), Some(1_000), Some(2_100)]
        );

        let timeless = typed_message("a2", MessageRole::Assistant, None, vec![text_part("?")]);
        assert_eq!(part_order_times(&timeless), vec![None]);
    }

    /// A text that follows a COMPLETED tool is placed after everything the card
    /// already shows — including an interaction receipt written at the click —
    /// not at the tool's borrowed key (issue #1022, ADR-0038 rule 4).
    #[test]
    fn a_text_after_a_completed_tool_stays_below_an_earlier_receipt() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        // A synthetic line stands in for a receipt keyed at the click (cola's
        // clock, after the tool's server time).
        acc.push_text("先前的回执");

        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![
                    tool(
                        "bash",
                        "call_1",
                        ToolStatus::Completed,
                        Some(anchor + 100),
                        Some(serde_json::json!({"command": "ls"})),
                        Some("tool-output"),
                    ),
                    text_part("回答"),
                ],
            ),
        ]);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert!(
            text.find("先前的回执").unwrap() < text.find("回答").unwrap(),
            "the post-tool text stays below the receipt: {text}"
        );
        // The render-order fallback key is not the Rendered Cursor's start:
        // V2's text reports no server time, so the frontier records none.
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("a1"),
                part_index: 1,
                kind: CursorPartKind::Text,
                started_at: None,
                delivered_chars: "回答".chars().count(),
                prefix_digest: Some(cursor_prefix_digest("回答")),
            }),
            "a fallback key is not a server start"
        );
    }

    /// #1024's old Known limit is closed by the reply's server-time cut: a
    /// continuation message delivered AFTER the receipt stays below it, even
    /// though V2 text carries no server time and the message's `time.created`
    /// is behind cola's clock (and even when the card showed no timed part
    /// before the click, so there was no server high-water mark to compare
    /// with).
    #[test]
    fn a_continuation_message_stays_below_the_receipt_under_clock_skew() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "q_skew".into(),
            session_id: "ses_skew".into(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "继续？".into(),
                header: "下一步".into(),
                kind: crate::backend::types::FormFieldKind::String,
                options: Vec::new(),
                custom: None,
                ..Default::default()
            }],
            uncollectable: None,
            directory: "/work".into(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            option_pages: vec![],
            drafts: vec![String::new()],
            asked_at: Some(2_100),
        })));
        // The Host answers: the receipt is keyed at cola's now, far ahead of
        // the server's clock.
        assert!(acc.resolve_interaction("q_skew", |_| "✅ 已回答".to_string(), true));

        // A pre-click message and the post-answer continuation. V2 text has no
        // server time; the continuation's message.created (2_200) is below the
        // receipt's cola-clock key.
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                2_050,
                vec![tool(
                    "bash",
                    "call_1",
                    ToolStatus::Completed,
                    Some(2_050),
                    Some(serde_json::json!({"command": "ls"})),
                    Some("tool-output"),
                )],
            ),
            // A continuation with a pre-tool text (its untimed V2 text borrows
            // the message's `created`) and the tool call that follows it.
            message(
                "a2",
                2_200,
                vec![
                    text_part("作答后的继续"),
                    tool(
                        "bash",
                        "call_2",
                        ToolStatus::Completed,
                        Some(2_300),
                        Some(serde_json::json!({"command": "pwd"})),
                        Some("/work"),
                    ),
                ],
            ),
        ]);
        render_new_turn_parts(&mut acc, &transcript);
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("✅ 已回答").unwrap() < text.find("作答后的继续").unwrap(),
            "the continuation follows the receipt under skew: {text}"
        );
    }

    /// Read order carries across messages: a post-tool text in A1 takes the
    /// render-order fallback (cola's now), so A2's pre-tool text must not take
    /// its older `time.created` and sort ABOVE A1's answer (issue #1022).
    #[test]
    fn a_later_messages_text_never_sorts_above_an_earlier_messages_answer() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        let a1 = message(
            "a1",
            2_100,
            vec![
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Completed,
                    Some(2_200),
                    Some(serde_json::json!({"command": "ls"})),
                    Some("tool-output"),
                ),
                text_part("先答"),
            ],
        );
        let a2 = message(
            "a2",
            2_300,
            vec![
                text_part("后答"),
                tool(
                    "bash",
                    "call_2",
                    ToolStatus::Completed,
                    Some(2_400),
                    Some(serde_json::json!({"command": "pwd"})),
                    Some("late-tool-output"),
                ),
            ],
        );
        let user = || typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]);
        // Pass 1 renders A1; pass 2 adds A2 — the real polling sequence, where
        // A1 is deduped and only its PLACED key can floor A2.
        render_new_turn_parts(&mut acc, &SessionTranscript::new(vec![user(), a1.clone()]));
        render_new_turn_parts(&mut acc, &SessionTranscript::new(vec![user(), a1, a2]));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("先答").unwrap() < text.find("后答").unwrap(),
            "the later message's text stays below the earlier answer: {text}"
        );
        assert!(
            text.find("后答").unwrap() < text.find("late-tool-output").unwrap(),
            "the later message's tool stays below its own text: {text}"
        );
    }

    /// The advisory-live opening line heads the card even though the run's V2
    /// text carries no server time: it is keyed at the head, not at cola's
    /// clock, so a part ordered by its own (older) server position can never
    /// sort above it (issue #1022; ADR-0062).
    #[test]
    fn a_head_receipt_stays_above_an_untimed_v2_text() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        // The merge opening is pushed before any part can render.
        acc.push_receipt_at(Some(0), "📨 已收到，将并入当前运行");

        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message("a1", anchor, vec![text_part("回答")]),
        ]);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("已收到").unwrap() < text.find("回答").unwrap(),
            "the opening heads the card: {text}"
        );
    }

    /// An untimed reasoning part sorts by the same floor and keeps showing no
    /// clock: its order key is borrowed, its `shown_at` is not (issue #1022).
    #[test]
    fn an_untimed_reasoning_part_keeps_its_position() {
        let anchor = 2_000;
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        let transcript = SessionTranscript::new(vec![
            typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
            message(
                "a1",
                anchor,
                vec![text_part("先解释"), reasoning_part("想想"), text_part("再回答")],
            ),
        ]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("先解释").unwrap() < text.find("想想").unwrap()
                && text.find("想想").unwrap() < text.find("再回答").unwrap(),
            "the untimed reasoning keeps its transcript position: {text}"
        );
    }

    /// A pending call that first appears without a server time is keyed by the
    /// render-order fallback; a later read that reports the time re-keys it to
    /// the call's real start, which still precedes the text the read placed
    /// after it (issue #1022). The panel's displayed clock picks the time up.
    #[test]
    fn a_late_start_time_still_settles_before_the_text_that_followed_it() {
        let anchor = 2_000;
        let transcript = |started: Option<i64>, status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message("user", MessageRole::User, Some(anchor), vec![text_part("问题")]),
                message(
                    "a1",
                    anchor,
                    vec![
                        tool(
                            "bash",
                            "call_1",
                            status,
                            started,
                            Some(serde_json::json!({"command": "ls"})),
                            output,
                        ),
                        text_part("回答"),
                    ],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(None, ToolStatus::Running, None)
        ));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(Some(anchor + 100), ToolStatus::Running, None)
        ));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(Some(anchor + 100), ToolStatus::Completed, Some("tool-output"))
        ));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.find("tool-output").unwrap() < text.find("回答").unwrap(),
            "the pinned panel stays before the text the read placed after it: {text}"
        );
    }

    /// A skill dispatch renders its loaded-skill fold at the head of the live
    /// Turn card (#1272), with the clipped body under the fold title.
    #[test]
    fn a_skill_turn_renders_its_loaded_skill_fold() {
        let mut acc = StreamAccumulator::new("test");
        acc.set_cola_message_id("msg_cola_1");
        acc.set_skills(&[crate::backend::PromptSkill {
            id: "implement-spec".into(),
            name: "Implement Spec".into(),
        }]);
        acc.set_skill_display(&crate::feishu::card::skill::SkillDisplay {
            notices: Vec::new(),
            folds: vec![crate::feishu::card::skill::LoadedSkillFold {
                element_id: "loaded_skill_0".into(),
                title: "🧩 已加载技能：Implement Spec".into(),
                body: "Drive it.".into(),
            }],
        });
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_1",
                MessageRole::User,
                Some(2000),
                vec![text_part("/skill implement-spec 644")],
            ),
            message("a1", 3000, vec![text_part("done")]),
        ]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let card = acc.build_card();
        let text = card.to_string();
        assert!(text.contains("🧩 已加载技能：Implement Spec"), "{text}");
        assert!(
            text.contains("Drive it."),
            "the fold carries the skill body: {text}"
        );
        assert!(text.contains("collapsible_panel"), "the fold is a panel: {card}");
    }

    /// A user message's File Content never reaches the live card (ADR-0076):
    /// the part kind is a renderer no-op (`renders_part`), so a turn whose user
    /// message carries an attachment renders only its assistant reply — no
    /// `img` element, no name/mime/payload line. The record line and the
    /// delivery are the Snapshot/Platform surfaces' (tickets #647/#649); this
    /// pins that neither leaks onto the live card.
    #[test]
    fn a_user_file_part_renders_nothing_on_the_live_card() {
        let content = FileContent::decode("data:image/png;base64,QUJD", Some("image/png"), Some("shot.png"))
            .expect("an inline payload is a File Content");

        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        // The turn: the user message that anchors it — its text beside the
        // attachment — and the assistant reply, the only part that renders.
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "u1",
                MessageRole::User,
                Some(0),
                vec![text_part("看看这个"), Part::File(content.clone())],
            ),
            message("a1", 100, vec![text_part("看到了")]),
        ]);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        // The render loop's own arm, walked directly for the File part: the
        // part adds nothing, exactly as it does from the transcript read.
        assert!(!render_parts(&mut acc, &[Part::File(content)]));

        let rendered = acc.build_card().to_string();
        assert!(rendered.contains("看到了"), "the turn's reply still renders");
        assert!(
            !rendered.contains(r#""img""#),
            "a user attachment must add no image element"
        );
        assert!(
            !rendered.contains("shot.png"),
            "the file's name must stay off the live card"
        );
        assert!(
            !rendered.contains("image/png"),
            "the file's mime must stay off the live card"
        );
        assert!(
            !rendered.contains("QUJD"),
            "the inline payload must stay off the live card"
        );
    }

    /// #310: a still-running assistant message created BEFORE the turn anchor is
    /// live content, not a previous turn's. The server was mid-step when this
    /// turn's user message landed (typically a long `task` from the previous
    /// Turn, whose guard was released while the session stayed busy — #284).
    /// Filtering it by `created >= anchor` dropped every part it produced and
    /// left the new card blank until finalization.
    #[test]
    fn an_in_flight_message_created_before_the_anchor_renders() {
        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_1");
        let transcript = SessionTranscript::new(vec![
            // The new turn's own user message: the anchor.
            TranscriptMessage {
                id: MessageId::new("msg_cola_1"),
                role: MessageRole::User,
                time: Some(MessageTime {
                    created: 2000,
                    completed: None,
                }),
                model: None,
                tokens: None,
                error: None,
                parts: vec![text_part("我的问题你回答了吗")],
            },
            // The previous run's step, still in flight (no completion stamp),
            // created BEFORE the anchor.
            message_in_flight(
                "a_inflight",
                500,
                None,
                vec![
                    reasoning_part("还在研究"),
                    tool(
                        "task",
                        "call_task",
                        ToolStatus::Running,
                        None,
                        Some(serde_json::json!({"description": "research"})),
                        None,
                    ),
                ],
            ),
        ]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(
            acc.turn_anchor(),
            Some(&TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: 2000,
            }),
            "the anchor is the message's identity together with its server time"
        );
        assert!(
            acc.reasoning().contains("还在研究"),
            "the in-flight message's reasoning must render live: {:?}",
            acc.reasoning()
        );
        assert_eq!(
            acc.tools()["call_task"].status(),
            &ToolStatus::Running,
            "the running panel must render live, not only at finalization"
        );

        // Dedup still holds on the next poll.
        assert!(!render_new_turn_parts(&mut acc, &transcript));
    }

    /// #310: once that pre-anchor message completes — the server stamps
    /// `time.completed` at/after the anchor — it is still this turn's live
    /// content, so its final parts (here a settled tool panel) must keep
    /// rendering. Dropping it on completion would hide the outcome until
    /// finalization.
    #[test]
    fn a_message_completed_after_the_anchor_keeps_rendering() {
        let anchor = 2000;
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(anchor));
        let transcript = |completed: Option<i64>, status: ToolStatus, output: &str| {
            SessionTranscript::new(vec![message_in_flight(
                "a_prev",
                500,
                completed,
                vec![tool(
                    "task",
                    "call_task",
                    status,
                    None,
                    Some(serde_json::json!({"description": "research"})),
                    Some(output),
                )],
            )])
        };

        // In flight when the anchor lands: rendered (no completion stamp).
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(None, ToolStatus::Running, "")
        ));
        assert_eq!(acc.tools()["call_task"].status(), &ToolStatus::Running);

        // Completed AFTER the anchor: the settled panel still renders.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(Some(2_500), ToolStatus::Completed, "research done")
        ));
        assert_eq!(acc.tools()["call_task"].status(), &ToolStatus::Completed);
        assert_eq!(
            acc.tools()["call_task"].output().as_deref(),
            Some("research done")
        );

        // Re-fetching the same settled state must not duplicate.
        assert!(!render_new_turn_parts(
            &mut acc,
            &transcript(Some(2_500), ToolStatus::Completed, "research done")
        ));
    }

    // --- The takeover seed's live set (spec #561; ADR-0068's successor) -----
    //
    // A tool that settled while cola was down is deliberately out of scope
    // here: the faithful no-duplicate/no-omission restore of missed content is
    // the cursor's projection (tickets #563/#564), not a live-set fallback's.

    /// Regression for the in-flight window: a running call inside it already
    /// renders onto the successor through the ordinary transcript render — no
    /// seed needed — and its completion settles it into the timeline exactly
    /// once. The probe that pinned this behavior becomes the regression the
    /// live set must not break.
    #[test]
    fn a_recent_inflight_tool_already_renders_on_the_successor() {
        let anchor = 2_000_000;
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight(
                    "a_inflight",
                    anchor - 60_000,
                    None,
                    vec![tool(
                        "shell",
                        "call_sleep",
                        status,
                        Some(anchor - 30_000),
                        Some(serde_json::json!({"command": "sleep 600"})),
                        output,
                    )],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, None)
        ));
        assert_eq!(acc.tools()["call_sleep"].status(), &ToolStatus::Running);
        let (card, full) = acc.build_card_with_split();
        assert!(!full, "a live card with only a tail panel must not split");
        assert!(
            card_text(&card).contains("⏳ shell"),
            "the running panel must ride the successor's live tail: {card}"
        );

        // The tool completes while its message is still inside the window: the
        // settled panel joins the successor's timeline, exactly once.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some("slept"))
        ));
        assert_eq!(acc.tools()["call_sleep"].status(), &ToolStatus::Completed);
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "settled once: {text}");
        assert!(!render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some("slept"))
        ));
    }

    /// Spec #561's live-set fallback (ADR-0068's carry, retired into it): a
    /// call older than the in-flight window is dropped by the successor's own
    /// render, so the takeover seeds the orphan Turn's running call — the
    /// successor's live tail shows `⏳`, and its completion renders exactly
    /// once, joining the timeline at its server start key. A later transcript
    /// render of the same call does not duplicate it.
    #[test]
    fn a_stale_inflight_tool_is_seeded_and_settles_once_into_the_timeline() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let stale_tool = |status: ToolStatus, output: Option<&str>| {
            vec![tool(
                "shell",
                "call_sleep",
                status,
                Some(anchor - 11 * 60_000),
                Some(serde_json::json!({"command": "sleep 3600"})),
                output,
            )]
        };
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight("a_stale", anchor - 30 * 60_000, None, stale_tool(status, output)),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        // The takeover seeds the orphan Turn's running calls before the prompt.
        assert_eq!(
            seed_live_calls(&mut acc, &transcript(ToolStatus::Running, None), &orphan),
            1,
            "the orphan's running call is the seed's live set"
        );
        render_new_turn_parts(&mut acc, &transcript(ToolStatus::Running, None));
        assert_eq!(acc.tools()["call_sleep"].status(), &ToolStatus::Running);
        let (card, full) = acc.build_card_with_split();
        assert!(!full, "a live card with only a tail panel must not split");
        assert!(
            card_text(&card).contains("⏳ shell"),
            "the seeded call rides the successor's live tail: {card}"
        );

        // The tool completes while its message stays stale: the seeded
        // identity reconciles it past the Turn window, so the panel leaves the
        // tail and joins the timeline at its server start key — exactly once.
        let settled = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(anchor),
                vec![text_part("新的问题")],
            ),
            message_in_flight(
                "a_stale",
                anchor - 30 * 60_000,
                None,
                stale_tool(ToolStatus::Completed, Some("slept")),
            ),
            message("a_new", anchor + 1_000, vec![text_part("新回答")]),
        ]);
        assert!(render_new_turn_parts(&mut acc, &settled));
        assert!(!acc.tools()["call_sleep"].is_live());
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "settled once: {text}");
        assert!(
            text.find("slept") < text.find("新回答"),
            "the settled call joins at its server start key, before later content: {text}"
        );
        assert!(!render_new_turn_parts(&mut acc, &settled));
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches("slept").count(),
            1,
            "a later transcript render does not duplicate the call: {text}"
        );
    }

    /// Spec #561's live set is every LIVE call — `pending` as well as
    /// `running` (`ToolStatus::is_live`) — so a pending orphan is seeded into
    /// the successor's live tail exactly like a running one, and its
    /// settlement reconciles exactly once at its server start key.
    #[test]
    fn a_pending_orphan_call_is_seeded_and_settles_once() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let stale_tool = |status: ToolStatus, output: Option<&str>| {
            vec![tool(
                "shell",
                "call_sleep",
                status,
                Some(anchor - 11 * 60_000),
                Some(serde_json::json!({"command": "sleep 3600"})),
                output,
            )]
        };
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight("a_stale", anchor - 30 * 60_000, None, stale_tool(status, output)),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        // The takeover seeds the orphan Turn's pending call: `pending` is live,
        // so it is part of spec #561's live set.
        assert_eq!(
            seed_live_calls(&mut acc, &transcript(ToolStatus::Pending, None), &orphan),
            1,
            "a pending orphan call is seeded like a running one"
        );
        // The first render resolves the seeded identity into the live tail.
        render_new_turn_parts(&mut acc, &transcript(ToolStatus::Pending, None));
        assert_eq!(acc.tools()["call_sleep"].status(), &ToolStatus::Pending);
        let (card, full) = acc.build_card_with_split();
        assert!(!full, "a live card with only a tail panel must not split");
        assert!(
            card_text(&card).contains("⏳ shell"),
            "the seeded pending call rides the successor's live tail: {card}"
        );

        // The call completes while its message stays stale: the seeded
        // identity reconciles it past the Turn window, exactly once.
        let settled = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(anchor),
                vec![text_part("新的问题")],
            ),
            message_in_flight(
                "a_stale",
                anchor - 30 * 60_000,
                None,
                stale_tool(ToolStatus::Completed, Some("slept")),
            ),
        ]);
        assert!(render_new_turn_parts(&mut acc, &settled));
        assert!(!acc.tools()["call_sleep"].is_live());
        assert!(
            acc.seeded_calls().is_empty(),
            "a settled seeded call leaves the display-only live set"
        );
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "settled once: {text}");
        assert!(!render_new_turn_parts(&mut acc, &settled));
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches("slept").count(),
            1,
            "a later transcript render does not duplicate the call: {text}"
        );
    }

    /// The live set is scoped to the orphan Turn's projection: an older,
    /// unrelated turn's stale `running` part is never resurrected on the
    /// successor.
    #[test]
    fn only_the_orphan_turns_running_calls_enter_the_live_set() {
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: 1_000_000,
        };
        let transcript = SessionTranscript::new(vec![
            // An unrelated older turn's stale running part: created before the
            // orphan's anchor, its newest activity long past the window.
            message_in_flight(
                "a_older",
                1_000_000 - 30 * 60_000,
                None,
                vec![tool(
                    "shell",
                    "call_ghost",
                    ToolStatus::Running,
                    Some(1_000_000 - 29 * 60_000),
                    Some(serde_json::json!({"command": "sleep 9999"})),
                    None,
                )],
            ),
            // The orphan Turn's own still-running call.
            message_in_flight(
                "a_orphan",
                1_000_000 + 5_000,
                None,
                vec![tool(
                    "shell",
                    "call_sleep",
                    ToolStatus::Running,
                    Some(1_000_000 + 5_000),
                    Some(serde_json::json!({"command": "sleep 3600"})),
                    None,
                )],
            ),
        ]);

        let seeded: Vec<String> = transcript
            .turn_running_tools(&orphan)
            .iter()
            .map(|call| call.identity.call_id.clone())
            .collect();
        assert_eq!(
            seeded,
            ["call_sleep"],
            "only the orphan Turn's running call enters the live set"
        );
    }

    /// A killed run's seeded call reconciles to the transcript's final status
    /// on every render read — beyond the Turn window — and never outlives the
    /// Turn: the panel invents no ending while the transcript says `running`,
    /// and the successor's own settle decision is untouched by it. When the
    /// transcript finally records a status, the panel takes it and settles.
    #[test]
    fn a_seeded_call_beyond_the_window_reconciles_on_every_render_read() {
        let anchor = 2_000_000;
        let new_anchor = TurnAnchor {
            message_id: MessageId::new("msg_cola_new"),
            created_ms: anchor,
        };
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight(
                    "a_stale",
                    anchor - 30 * 60_000,
                    None,
                    vec![tool(
                        "shell",
                        "call_sleep",
                        status,
                        Some(anchor - 11 * 60_000),
                        Some(serde_json::json!({"command": "sleep 3600"})),
                        output,
                    )],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        seed_live_calls(&mut acc, &transcript(ToolStatus::Running, None), &orphan);
        // Repeated reads while the transcript says running: the seeded panel
        // stays truthfully live and never invents an ending.
        for _ in 0..3 {
            render_new_turn_parts(&mut acc, &transcript(ToolStatus::Running, None));
            assert!(
                acc.tools()["call_sleep"].is_live(),
                "a killed run's seeded call keeps the transcript's running status"
            );
        }
        assert_eq!(
            transcript(ToolStatus::Running, None).settle(Some(&new_anchor)),
            TurnSettle::Complete,
            "the seeded panel is display-only: the Turn's settle decision is unchanged"
        );

        // The transcript finally records the failed run: the panel reconciles.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Error, Some("killed"))
        ));
        assert!(!acc.tools()["call_sleep"].is_live());
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("killed").count(), 1, "reconciled once: {text}");
    }

    /// The canonical restart window (spec #561): the fresh Turn's message is
    /// queued behind the still-running orphan run, so the transcript carries no
    /// anchor for as long as that run lasts. A seeded call is resolved by call
    /// identity against the whole read, so its completion reconciles into the
    /// timeline anyway — while the anchor is unobserved — exactly once; the
    /// later anchor capture neither duplicates nor re-orders it.
    #[test]
    fn a_seeded_call_reconciles_before_the_turn_anchor_is_observed() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let stale_tool = |status: ToolStatus, output: Option<&str>| {
            vec![tool(
                "shell",
                "call_sleep",
                status,
                Some(anchor - 11 * 60_000),
                Some(serde_json::json!({"command": "sleep 3600"})),
                output,
            )]
        };
        // The orphan's own message only: the fresh Turn's user message is NOT
        // in the transcript yet (queued behind the orphan run), so
        // `capture_turn_anchor` cannot find an anchor.
        let anchorless = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![message_in_flight(
                "a_stale",
                anchor - 30 * 60_000,
                None,
                stale_tool(status, output),
            )])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        assert_eq!(
            seed_live_calls(&mut acc, &anchorless(ToolStatus::Running, None), &orphan),
            1
        );
        assert_eq!(acc.turn_anchor(), None);

        // The call completes while the fresh message is still absent: the
        // seeded identity reconciles anyway, joining the timeline at its
        // server start key.
        assert!(render_new_turn_parts(
            &mut acc,
            &anchorless(ToolStatus::Completed, Some("slept"))
        ));
        assert_eq!(acc.turn_anchor(), None, "still no anchor to gate on");
        assert!(!acc.tools()["call_sleep"].is_live());
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "reconciled once: {text}");

        // Repeated anchorless reads must not duplicate it.
        assert!(!render_new_turn_parts(
            &mut acc,
            &anchorless(ToolStatus::Completed, Some("slept"))
        ));
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "no duplicate: {text}");

        // The fresh message finally lands (the orphan run released the queue):
        // the anchor is captured, the window renders, and the settled call
        // neither duplicates nor loses its server start order.
        let with_anchor = SessionTranscript::new(vec![
            message_in_flight(
                "a_stale",
                anchor - 30 * 60_000,
                None,
                stale_tool(ToolStatus::Completed, Some("slept")),
            ),
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(anchor),
                vec![text_part("新的问题")],
            ),
            message("a_new", anchor + 1_000, vec![text_part("新回答")]),
        ]);
        assert!(render_new_turn_parts(&mut acc, &with_anchor));
        assert_eq!(
            acc.turn_anchor(),
            Some(&TurnAnchor {
                message_id: MessageId::new("msg_cola_new"),
                created_ms: anchor,
            })
        );
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches("slept").count(), 1, "still settled once: {text}");
        assert!(
            text.find("slept") < text.find("新回答"),
            "the settled call keeps its server start order: {text}"
        );
    }

    /// A seeded call the Turn's own window renders is the Turn's own live
    /// panel again: it leaves the display-only live set, so the ordinary
    /// live-panel rules (#284's guard included) apply exactly as before the
    /// seed existed.
    #[test]
    fn an_in_window_render_readopts_a_seeded_call() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 60_000,
        };
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight(
                    "a_inflight",
                    anchor - 60_000,
                    None,
                    vec![tool(
                        "shell",
                        "call_sleep",
                        status,
                        Some(anchor - 30_000),
                        Some(serde_json::json!({"command": "sleep 600"})),
                        output,
                    )],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        assert_eq!(
            seed_live_calls(&mut acc, &transcript(ToolStatus::Running, None), &orphan),
            1
        );
        assert!(acc.seeded_calls().contains("call_sleep"));

        render_new_turn_parts(&mut acc, &transcript(ToolStatus::Running, None));
        assert!(
            acc.seeded_calls().is_empty(),
            "the Turn's own window render owns the call now, not the seed"
        );
    }

    /// The successor's own reads rebuild the todo list, so a running
    /// `todowrite` never enters the seed's live set (spec #561's fallback: the
    /// todo list, the ledger and the interaction blocks stay out).
    #[test]
    fn a_running_todowrite_never_enters_the_live_set() {
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: 1_000_000,
        };
        let transcript = SessionTranscript::new(vec![message_in_flight(
            "a_todo",
            1_000_000 + 5_000,
            None,
            vec![Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "todowrite".into(),
                    call_id: "call_todo".into(),
                },
                kind: ToolKind::Other,
                detail: ToolDetail::Plan,
                status: ToolStatus::Running,
                started_at: Some(1_000_000 + 5_000),
                input: Some(serde_json::json!({"todos": []})),
                metadata: None,
                output: ToolOutput::default(),
                ..ToolCall::default()
            })],
        )]);

        let seed = CursorSeed::live_calls_only(&transcript, &orphan);
        assert!(
            seed.live_calls.is_empty(),
            "the successor's own reads rebuild the todo list"
        );
        let mut acc = StreamAccumulator::new("proj");
        acc.seed_projection(&RenderedCursor::default(), seed);
        assert!(acc.tools().is_empty() && acc.seeded_calls().is_empty());
    }

    /// A killed run's seeded call does not outlive the Turn (spec #561): while
    /// a live renderer owns the card the panel rides the tail and reconciles,
    /// but once the card settles no renderer will ever update it again, so a
    /// still-running seeded panel is not built — no permanent `⏳` on the
    /// final card. A seeded call that settled before the end is a timeline
    /// entry and still renders exactly once.
    #[test]
    fn a_still_running_seeded_call_is_not_built_once_the_card_is_settled() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let transcript = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight(
                    "a_stale",
                    anchor - 30 * 60_000,
                    None,
                    vec![tool(
                        "shell",
                        "call_sleep",
                        status,
                        Some(anchor - 11 * 60_000),
                        Some(serde_json::json!({"command": "sleep 3600"})),
                        output,
                    )],
                ),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        seed_live_calls(&mut acc, &transcript(ToolStatus::Running, None), &orphan);
        render_new_turn_parts(&mut acc, &transcript(ToolStatus::Running, None));
        assert!(
            card_text(&acc.build_card_with_split().0).contains("⏳ shell"),
            "a live renderer owns the card, so the seeded panel rides the tail"
        );

        // The Turn ends with the call still running (the killed-run case): the
        // settled card omits the panel — the `⏳` never outlives the Turn.
        acc.set_card_state(CardState::Done);
        let text = card_text(&acc.build_card_with_split().0);
        assert!(
            !text.contains("⏳ shell"),
            "the settled card must not keep a permanent running panel: {text}"
        );
        // A yielded card has no renderer either: same rule.
        acc.set_card_state(CardState::Waiting);
        assert!(
            !card_text(&acc.build_card_with_split().0).contains("⏳ shell"),
            "a card no renderer owns never shows a still-running seeded panel"
        );

        // A completion that landed before the end is a timeline record and
        // still renders on the settled card, exactly once.
        acc.set_card_state(CardState::Streaming);
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, Some("slept"))
        ));
        acc.set_card_state(CardState::Done);
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches("slept").count(),
            1,
            "a settled seeded call still renders on the final card: {text}"
        );
    }

    /// Spec #1043: the gap walk's floors are the guard's. The orphan's cut part
    /// belongs to a message created after a receipt's ask (so it must clear the
    /// receipt's key) while an earlier message still holds a live panel at a
    /// HIGHER crossing key — the gap's tail lands above both, never at its own
    /// server time and never below the pin. Reverting the walk to hand-set
    /// floors drops the pinned tail and lands the tail at the receipt's key.
    #[test]
    fn a_gap_tail_takes_the_receipt_cut_and_the_earlier_live_panel_floor() {
        let orphan_anchor = 1_000_000;
        let delivered = "已写一半。";
        let missed = "停机前没写的尾巴。";
        let full = format!("{delivered}{missed}");
        let transcript = SessionTranscript::new(vec![
            // An earlier Turn's message: where the live panel was pinned.
            message("msg_a_early", 900_000, Vec::new()),
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(orphan_anchor),
                vec![text_part("跑个长命令")],
            ),
            // The orphan Turn's in-flight message, cut at the delivered prefix.
            message_in_flight(
                "msg_a_orphan",
                orphan_anchor + 500,
                None,
                vec![
                    Part::Text(crate::backend::TextPart {
                        text: full.clone(),
                        started_at: Some(orphan_anchor + 500),
                    }),
                    // A second part proves the pass reuses one scope for the
                    // whole message.
                    Part::Text(crate::backend::TextPart {
                        text: "第二部分。".into(),
                        started_at: Some(orphan_anchor + 600),
                    }),
                ],
            ),
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(2_000_000),
                vec![text_part("新问题")],
            ),
        ]);
        let positions = read_position_map(&transcript);

        let mut acc = StreamAccumulator::new("test");
        // The click precedes the orphan message: its parts earn the cut.
        acc.record_receipt_cut(orphan_anchor, 1_200_000);
        // An earlier message's live panel sits ABOVE the receipt's key.
        let early = &transcript.messages[0];
        let mut walk = Timeline::walk(&positions);
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            early.time.map(|time| time.created),
            &early.id,
            &pinned,
        );
        let facts = PartFacts {
            form: PartForm::Tool,
            key_at: Some(1_500_000),
            shown_at: Some(1_500_000),
            source: Some(PartSource::at(early.id.clone(), 0)),
        };
        acc.push_tool_scoped(
            &mut scope,
            facts,
            "call_early",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Running,
                Some(serde_json::json!({"command": "sleep 30"})),
                None,
            ),
        )
        .expect("the earlier message's panel pins");

        let gap = PendingGap {
            cursor: RenderedCursor {
                frontier: Some(CursorFrontier {
                    message_id: MessageId::new("msg_a_orphan"),
                    part_index: 0,
                    kind: CursorPartKind::Text,
                    started_at: Some(orphan_anchor + 500),
                    delivered_chars: delivered.chars().count(),
                    prefix_digest: Some(cursor_prefix_digest(delivered)),
                }),
                live_calls: Default::default(),
            },
            anchor: TurnAnchor {
                message_id: MessageId::new("msg_cola_anchor"),
                created_ms: orphan_anchor,
            },
            bound: Some(MessageId::new("msg_cola_new")),
        };
        acc.reset_scopes_minted();
        assert!(
            render_pending_gap(&mut acc, &transcript, &gap),
            "the gap's tail renders"
        );
        assert_eq!(
            acc.scopes_minted(),
            1,
            "the gap pass opens one scope for its one message, not one per part"
        );
        let tail = acc
            .timeline()
            .iter()
            .find(|item| matches!(item.kind(), TimelineKind::Text(text) if text.contains(missed)))
            .expect("the gap's tail landed");
        assert_eq!(
            tail.key(),
            1_500_000,
            "the guard's read floor (the earlier live panel) outranks the receipt cut and the part's own time"
        );
    }

    /// Spec #1043: the seeded-call walk settles through the guard, so an
    /// earlier message's live panel floors the call it renders. Without the
    /// pinned-tail read floor the call would land at its own server key.
    #[test]
    fn a_seeded_call_settles_above_an_earlier_live_panel() {
        let transcript = SessionTranscript::new(vec![
            message("msg_a_early", 900_000, Vec::new()),
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000_000),
                vec![text_part("提问")],
            ),
            message(
                "msg_a_seeded",
                2_000_000,
                vec![tool(
                    "bash",
                    "call_seed",
                    ToolStatus::Completed,
                    Some(1_000),
                    Some(serde_json::json!({"command": "ls"})),
                    Some("src"),
                )],
            ),
        ]);
        let positions = read_position_map(&transcript);

        let mut acc = StreamAccumulator::new("test");
        let early = &transcript.messages[0];
        let mut walk = Timeline::walk(&positions);
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(
            acc.timeline(),
            early.time.map(|time| time.created),
            &early.id,
            &pinned,
        );
        let facts = PartFacts {
            form: PartForm::Tool,
            key_at: Some(9_000),
            shown_at: Some(9_000),
            source: Some(PartSource::at(early.id.clone(), 0)),
        };
        acc.push_tool_scoped(
            &mut scope,
            facts,
            "call_early",
            ToolPanel::for_test(
                "bash",
                ToolStatus::Running,
                Some(serde_json::json!({"command": "sleep 30"})),
                None,
            ),
        )
        .expect("the earlier message's panel pins");
        acc.seed_projection(
            &RenderedCursor::default(),
            CursorSeed {
                frontier: None,
                live_calls: ["call_seed".to_string()].into(),
                resolved_live_calls: ["call_seed".to_string()].into(),
                scope: None,
            },
        );
        assert!(resolve_seeded_calls(&mut acc, &transcript));
        let seeded = acc
            .timeline()
            .iter()
            .find(|item| matches!(item.kind(), TimelineKind::Tool(id) if id == "call_seed"))
            .expect("the seeded call settled into the timeline");
        assert_eq!(
            seeded.key(),
            9_000,
            "the earlier message's live panel floors the settlement, not the call's own server key"
        );
    }

    /// Spec #1040: a seeded settle runs before the window/seed walks, so its
    /// cap must also consult the transcript's later part keys. `call_a`
    /// completes at 9000 in a message whose later text part is at 1000: the
    /// settle lands at 1000 and the text stays below it.
    #[test]
    fn a_seeded_settle_is_capped_by_an_unplaced_transcript_follower() {
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000_000),
                vec![text_part("提问")],
            ),
            message(
                "msg_a_seeded",
                2_000_000,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Completed,
                        Some(9_000),
                        Some(serde_json::json!({"command": "a"})),
                        None,
                    ),
                    text_at("回答", 1_000),
                ],
            ),
        ]);
        let mut acc = StreamAccumulator::new("test");
        acc.set_cola_message_id("msg_cola_anchor");
        acc.seed_projection(
            &RenderedCursor::default(),
            CursorSeed {
                frontier: None,
                live_calls: ["call_a".to_string()].into(),
                resolved_live_calls: ["call_a".to_string()].into(),
                scope: None,
            },
        );
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let entries = acc.timeline();
        let tool = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Tool(_)))
            .expect("the seeded call settled");
        let text = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(t) if t == "回答"))
            .expect("the text landed");
        assert!(
            tool < text,
            "the seeded tool stays above the later text: {entries:?}"
        );
        assert_eq!(
            entries.entries()[tool].key(),
            1_000,
            "the seeded settle is capped by the transcript follower"
        );
    }

    /// Spec #1040: an unplaced follower below the floor still caps the settle
    /// at its EFFECTIVE key. m0 places a part at 7000; m1 has a completed tool
    /// at 8000 and a later text part at 6000, so the settle's floor is 7000
    /// and the follower's effective key is max(6000, 7000) = 7000.
    #[test]
    fn a_seeded_settle_caps_at_a_below_floor_follower() {
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000_000),
                vec![text_part("提问")],
            ),
            message("m0", 900_000, vec![text_at("之前", 7_000)]),
            message(
                "m1",
                2_000_000,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Completed,
                        Some(8_000),
                        Some(serde_json::json!({"command": "a"})),
                        None,
                    ),
                    text_at("回答", 6_000),
                ],
            ),
        ]);
        let positions = read_position_map(&transcript);
        let mut acc = StreamAccumulator::new("test");
        acc.set_cola_message_id("msg_cola_anchor");
        // Place m0's part before the seeded settle runs.
        let m0 = &transcript.messages[1];
        let mut walk = Timeline::walk(&positions);
        let pinned = acc.pinned_tail_facts();
        let mut scope = walk.message(acc.timeline(), m0.time.map(|time| time.created), &m0.id, &pinned);
        let facts = PartFacts {
            form: PartForm::Text,
            key_at: Some(7_000),
            shown_at: Some(7_000),
            source: Some(PartSource::at(m0.id.clone(), 0)),
        };
        acc.push_text_scoped(&mut scope, facts, "之前".into(), None)
            .expect("m0's part places");
        scope.finish(acc.timeline_mut(), &[]);
        acc.seed_projection(
            &RenderedCursor::default(),
            CursorSeed {
                frontier: None,
                live_calls: ["call_a".to_string()].into(),
                resolved_live_calls: ["call_a".to_string()].into(),
                scope: None,
            },
        );
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let entries = acc.timeline();
        let tool = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Tool(_)))
            .expect("the seeded call settled");
        let text = entries
            .iter()
            .position(|item| matches!(item.kind(), TimelineKind::Text(t) if t == "回答"))
            .expect("the text landed");
        assert_eq!(
            entries.entries()[tool].key(),
            7_000,
            "the follower floors to 7000, so it caps the panel there"
        );
        assert!(tool < text, "the tool stays above the floored text: {entries:?}");
    }

    /// Spec #1043: one message scope serves every compaction row of a message,
    /// however many parts carry one.
    #[test]
    fn two_compaction_parts_in_one_message_mint_one_scope() {
        let compaction = |summary: &str| crate::backend::Compaction {
            status: crate::backend::CompactionStatus::Completed,
            reason: crate::backend::CompactionReason::Auto,
            summary: summary.into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let m1 = MessageId::new("m1");
        let positions = std::collections::HashMap::from([("m1", 1usize)]);
        let rows = vec![
            crate::bridge::turn::state::CompactionRow {
                source: PartSource::at(m1.clone(), 0),
                at: Some(2_000),
                fact: compaction("一"),
            },
            crate::bridge::turn::state::CompactionRow {
                source: PartSource::at(m1.clone(), 1),
                at: Some(2_000),
                fact: compaction("二"),
            },
        ];
        let mut acc = StreamAccumulator::new("test");
        acc.reset_scopes_minted();
        acc.place_compactions(&positions, rows);
        assert_eq!(
            acc.scopes_minted(),
            1,
            "both compaction rows of one message share one scope"
        );
        let rows = acc
            .timeline()
            .iter()
            .filter(|item| matches!(item.kind(), TimelineKind::Compaction(_)))
            .count();
        assert_eq!(rows, 2, "both rows landed");
    }

    /// The cursorless record's fallback seed (spec #561, ticket #565): the
    /// orphaned Turn's still-live calls enter the seed's live set and the
    /// accumulator, exactly as ADR-0068's carry once did. Returns how many
    /// calls were seeded.
    fn seed_live_calls(
        acc: &mut StreamAccumulator,
        transcript: &SessionTranscript,
        orphan: &TurnAnchor,
    ) -> usize {
        let seed = CursorSeed::live_calls_only(transcript, orphan);
        let count = seed.live_calls.len();
        acc.seed_projection(&RenderedCursor::default(), seed);
        count
    }

    /// The message-first race (spec #561, ticket #565): the takeover seeds the
    /// accumulator with the ORPHANED Turn's own anchor as the seed's scope, so
    /// the render walks the orphan's window — its undelivered tail, cut at the
    /// confirmed frontier — before the new Turn's content, even while the new
    /// message is still queued and the accumulator has no anchor.
    #[test]
    fn a_message_first_seed_renders_the_orphans_tail_then_the_new_answer() {
        let new_anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: new_anchor - 31 * 60_000,
        };
        let prefix = "第一段回答。";
        let tail = "没送达的尾巴。";
        let full = format!("{prefix}{tail}");
        // The canonical window: the new message is queued behind the orphan
        // run, so the read carries no anchor for the new Turn.
        let queued = |text: &str| {
            SessionTranscript::new(vec![message_in_flight(
                "a_orphan",
                new_anchor - 30 * 60_000,
                None,
                vec![text_at(text, new_anchor - 30 * 60_000)],
            )])
        };
        let answered = |text: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_new",
                    MessageRole::User,
                    Some(new_anchor),
                    vec![text_part("新的问题")],
                ),
                message_in_flight(
                    "a_orphan",
                    new_anchor - 30 * 60_000,
                    None,
                    vec![text_at(text, new_anchor - 30 * 60_000)],
                ),
                message("a_new", new_anchor + 1_000, vec![text_part("新回答")]),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        // The takeover's seed: the frontier inside the orphan's answer, the
        // orphan's own Turn as the scope, no live calls.
        let cursor = projection_cursor_at(
            "a_orphan",
            0,
            CursorPartKind::Text,
            Some(new_anchor - 30 * 60_000),
            prefix,
            &[],
        );
        let seed =
            CursorSeed::for_orphan_resolving(&queued(&full), &cursor, &orphan).expect("the cursor resolves");
        acc.seed_projection(&cursor, seed);

        // Queued: the seed's own scope renders the tail with no anchor
        // observed.
        assert!(render_new_turn_parts(&mut acc, &queued(&full)));
        assert_eq!(acc.turn_anchor(), None, "the new message is still queued");
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches(tail).count(),
            1,
            "the orphan's tail renders exactly once: {text}"
        );
        assert!(
            !text.contains(prefix),
            "the delivered prefix is never repeated: {text}"
        );

        // The message lands and the new run answers: no duplication, and the
        // orphan's continuation reads before the new Turn's content.
        assert!(render_new_turn_parts(&mut acc, &answered(&full)));
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(text.matches(tail).count(), 1, "the tail stays once: {text}");
        assert!(text.contains("新回答"), "{text}");
        assert!(
            text.find(tail).unwrap() < text.find("新回答").unwrap(),
            "the orphan's continuation reads before the new answer: {text}"
        );
        assert!(!render_new_turn_parts(&mut acc, &answered(&full)));
    }

    /// Spec #1040: the seed-scope pass keeps one walk and opens one message
    /// scope for a two-part orphan message.
    #[test]
    fn the_seed_pass_opens_one_scope_per_message() {
        let new_anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: new_anchor - 31 * 60_000,
        };
        let prefix = "第一段回答。";
        let full = format!("{prefix}没送达的尾巴。");
        let queued = SessionTranscript::new(vec![message_in_flight(
            "a_orphan",
            new_anchor - 30 * 60_000,
            None,
            vec![
                text_at(&full, new_anchor - 30 * 60_000),
                text_at("第二部分。", new_anchor - 30 * 60_000 + 1),
            ],
        )]);
        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        let cursor = projection_cursor_at(
            "a_orphan",
            0,
            CursorPartKind::Text,
            Some(new_anchor - 30 * 60_000),
            prefix,
            &[],
        );
        let seed = CursorSeed::for_orphan_resolving(&queued, &cursor, &orphan).expect("the cursor resolves");
        acc.seed_projection(&cursor, seed);
        acc.reset_scopes_minted();
        assert!(render_new_turn_parts(&mut acc, &queued));
        assert_eq!(
            acc.scopes_minted(),
            1,
            "the seed pass opens one scope for its one message, not one per part"
        );
    }

    /// Spec #1040: the seeded-call pass opens one scope per message — two
    /// seeded calls in one message share it.
    #[test]
    fn the_seeded_call_pass_opens_one_scope_per_message() {
        let anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: anchor - 31 * 60_000,
        };
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(anchor),
                vec![text_part("新的问题")],
            ),
            message_in_flight(
                "a_stale",
                anchor - 30 * 60_000,
                None,
                vec![
                    tool(
                        "shell",
                        "call_a",
                        ToolStatus::Running,
                        Some(anchor - 11 * 60_000),
                        Some(serde_json::json!({"command": "sleep 1"})),
                        None,
                    ),
                    tool(
                        "shell",
                        "call_b",
                        ToolStatus::Running,
                        Some(anchor - 10 * 60_000),
                        Some(serde_json::json!({"command": "sleep 2"})),
                        None,
                    ),
                ],
            ),
        ]);
        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        assert_eq!(
            seed_live_calls(&mut acc, &transcript, &orphan),
            2,
            "both running calls are seeded"
        );
        acc.reset_scopes_minted();
        assert!(resolve_seeded_calls(&mut acc, &transcript));
        assert_eq!(
            acc.scopes_minted(),
            1,
            "the two seeded calls of one message share one scope"
        );
    }

    /// A NEW Turn's answer identical to the orphan's delivered text still
    /// renders (spec #561, review #569): the seeded delivery suppresses the
    /// ORPHAN's own parts, never the new Turn's — the race requires the
    /// orphan's tail to read before the new content, and the new content must
    /// never be swallowed by the orphan's delivery.
    #[test]
    fn an_identical_new_answer_is_not_swallowed_by_the_seeds_delivery() {
        let new_anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: new_anchor - 60_000,
        };
        let answer = "同一个答案。";
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(new_anchor),
                vec![text_part("新的问题")],
            ),
            // The orphan's answer, delivered in full by the cursor.
            message_in_flight(
                "a_orphan",
                new_anchor - 50_000,
                None,
                vec![text_at(answer, new_anchor - 50_000)],
            ),
            // The NEW Turn's own answer: the same text.
            message(
                "a_new",
                new_anchor + 1_000,
                vec![text_at(answer, new_anchor + 1_000)],
            ),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        let cursor = projection_cursor_at(
            "a_orphan",
            0,
            CursorPartKind::Text,
            Some(new_anchor - 50_000),
            answer,
            &[],
        );
        let seed =
            CursorSeed::for_orphan_resolving(&transcript, &cursor, &orphan).expect("the cursor resolves");
        acc.seed_projection(&cursor, seed);

        let rendered = render_new_turn_parts(&mut acc, &transcript);
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches(answer).count(),
            1,
            "the new Turn's identical answer renders exactly once for the new turn: {text}"
        );
        assert!(rendered, "the new Turn's own answer is a render");
    }

    /// A frontier message inside the new Turn's in-flight window belongs to
    /// BOTH the seed's scope and the accumulator's own window: the scope walk
    /// renders its suffix and the window skips it, so one pass renders the tail
    /// exactly once (spec #561, ticket #565).
    #[test]
    fn a_message_first_seed_never_double_renders_a_straddling_message() {
        let new_anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: new_anchor - 60_000,
        };
        let prefix = "第一段。";
        let tail = "第二段。";
        let full = format!("{prefix}{tail}");
        // In flight, created before the new anchor but still recent: it
        // belongs to the orphan's Turn AND the new Turn's in-flight window.
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(new_anchor),
                vec![text_part("新的问题")],
            ),
            message_in_flight(
                "a_orphan",
                new_anchor - 50_000,
                None,
                vec![text_at(&full, new_anchor - 50_000)],
            ),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        let cursor = projection_cursor_at(
            "a_orphan",
            0,
            CursorPartKind::Text,
            Some(new_anchor - 50_000),
            prefix,
            &[],
        );
        let seed =
            CursorSeed::for_orphan_resolving(&transcript, &cursor, &orphan).expect("the cursor resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_split().0);
        assert_eq!(
            text.matches(tail).count(),
            1,
            "the suffix renders exactly once across both windows: {text}"
        );
        assert!(
            !text.contains(prefix),
            "the delivered prefix is never repeated: {text}"
        );
        assert!(!render_new_turn_parts(&mut acc, &transcript));
    }

    /// The Rendered Cursor fixture of the projection tests (spec #561): a
    /// text/reasoning frontier at `(message, part)` with `delivered_chars`
    /// confirmed and the given live calls. The part carries no server clock,
    /// like the `text_part` fixtures — a cursor whose frontier names a part
    /// WITH a clock uses [`projection_cursor_at`].
    fn projection_cursor(
        message: &str,
        part_index: usize,
        kind: CursorPartKind,
        delivered: &str,
        live: &[&str],
    ) -> RenderedCursor {
        projection_cursor_at(message, part_index, kind, None, delivered, live)
    }

    /// [`projection_cursor`] with the part's server start time (ADR-0071's
    /// frontier identity, review #569).
    fn projection_cursor_at(
        message: &str,
        part_index: usize,
        kind: CursorPartKind,
        started_at: Option<i64>,
        delivered: &str,
        live: &[&str],
    ) -> RenderedCursor {
        RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new(message),
                part_index,
                kind,
                started_at,
                delivered_chars: delivered.chars().count(),
                prefix_digest: Some(cursor_prefix_digest(delivered)),
            }),
            live_calls: live.iter().map(|id| id.to_string()).collect(),
        }
    }

    /// The ended-while-down projection's seed (spec #561, ticket #563):
    /// everything at or before the frontier counts as delivered — it is not
    /// rendered again — and the newest part renders only its undelivered
    /// suffix.
    #[test]
    fn a_seeded_render_continues_a_cut_text_part_at_the_cursor() {
        let prefix = "第一段回答。";
        let suffix = "第二段回答。";
        let full = format!("{prefix}{suffix}");
        let transcript = |text: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![text_part(text)]),
            ])
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, prefix, &[]);
        let seed = CursorSeed::resolve(&transcript(&full), &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &transcript(&full)));
        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert!(
            !text.contains(prefix),
            "the delivered prefix is not rendered again: {text}"
        );
        assert!(text.contains(suffix), "the undelivered suffix renders: {text}");
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Text,
                // The fixture's part carries no server clock; the cursor
                // keeps the part's position either way.
                started_at: None,
                delivered_chars: full.chars().count(),
                prefix_digest: Some(cursor_prefix_digest(&full)),
            }),
            "the body's cursor continues from the cut, not from zero"
        );

        // An unchanged read renders nothing new (the Wake content-diff must
        // not replay the delivered prefix); growth renders only the new tail.
        assert!(!render_new_turn_parts(&mut acc, &transcript(&full)));
        let grown = format!("{full}第三段回答。");
        assert!(render_new_turn_parts(&mut acc, &transcript(&grown)));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(text.contains("第三段回答。"), "{text}");
        assert_eq!(
            text.matches(suffix).count(),
            1,
            "growth never duplicates the delivered suffix: {text}"
        );
    }

    /// The ordinary render's cursor arithmetic (spec #561, Codex review on PR
    /// #569): the server grows an in-flight part by re-sending it whole, so
    /// the render must push only the undelivered delta — the same part's
    /// entries stay disjoint chunks and the frontier's extent is the part's
    /// own length, never a sum over overlapping snapshots. Before the fix the
    /// "AB" read re-pushed the whole snapshot ("AAB") and the frontier read 3.
    #[test]
    fn a_grown_part_renders_only_its_new_tail_and_counts_the_part_once() {
        let transcript = |text: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![text_at(text, 2_000)]),
            ])
        };
        let mut acc = StreamAccumulator::new("t");
        acc.repoint_turn_anchor(&turn_anchor(1_000));

        assert!(render_new_turn_parts(&mut acc, &transcript("A")));
        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert_eq!(
            text.matches('A').count(),
            1,
            "the first snapshot renders once: {text}"
        );
        assert_eq!(
            built.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(1),
            "the frontier counts the delivered part"
        );

        // The server grew the same part: only the new tail is appended.
        assert!(render_new_turn_parts(&mut acc, &transcript("AB")));
        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert!(
            !text.contains("AAB") && text.matches('A').count() == 1,
            "the grown snapshot never repeats the delivered prefix: {text}"
        );
        assert_eq!(
            built.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(2),
            "the frontier is the part's character extent, not a sum over its snapshots"
        );

        // And again: the delta rule holds for every growth.
        assert!(render_new_turn_parts(&mut acc, &transcript("ABC")));
        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert!(
            !text.contains("AAB") && text.matches('A').count() == 1,
            "the further growth never repeats the prefix: {text}"
        );
        assert_eq!(
            built.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(3),
            "the frontier keeps counting the whole part exactly once"
        );
        // An unchanged read renders nothing new.
        assert!(!render_new_turn_parts(&mut acc, &transcript("ABC")));
    }

    /// The delta rule at the card-size boundary (spec #561, Codex review on PR
    /// #569): a part whose chunk already fills its timeline entry grows into a
    /// new entry, and the frontier still counts the part exactly once — the
    /// growth must not re-push the chunk the earlier entry delivered.
    #[test]
    fn a_grown_split_part_keeps_the_cursor_extent_exact() {
        let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
        let first: String = "长".repeat(max);
        let transcript = |text: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![text_at(text, 2_000)]),
            ])
        };
        let mut acc = StreamAccumulator::new("t");
        acc.repoint_turn_anchor(&turn_anchor(1_000));

        assert!(render_new_turn_parts(&mut acc, &transcript(&first)));
        let delivered = acc.build_card_with_info();
        assert!(!delivered.full, "the part exactly fills one card");
        assert_eq!(
            delivered.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(max),
            "the single chunk is delivered whole"
        );

        // The part grows past the entry's chunk: the tail opens a new entry.
        let tail = "尾巴。";
        let grown = format!("{first}{tail}");
        assert!(render_new_turn_parts(&mut acc, &transcript(&grown)));
        let finalized = acc.build_card_with_info();
        assert!(finalized.full, "the over-budget part finalizes the first card");
        assert_eq!(
            finalized.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(max),
            "the finalized slice delivered the first chunk"
        );
        let continuation = acc.build_card_with_info();
        assert_eq!(
            continuation.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(max + tail.chars().count()),
            "the continuation counts the part once across both entries"
        );
        let text = card_text(&continuation.card);
        assert_eq!(text.matches(tail).count(), 1, "the grown tail lands once: {text}");
    }

    /// A tail cut inside a code fence (spec #561, ticket #563): the seeded
    /// suffix renders intact — the fence reopens, so the code stays code and
    /// the text after the original closer is not swallowed.
    #[test]
    fn a_seeded_tail_cut_inside_a_fence_renders_intact() {
        let prefix = "说明\n```python\nprint(1)\n";
        let full = format!("{prefix}print(2)\n```\n后的文字");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![text_part(&full)]),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, prefix, &[]);
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("```\nprint(2)\n```\n后的文字"),
            "the cut tail reopens the fence and keeps the after-text intact: {text}"
        );
        assert!(
            !text.contains(prefix),
            "the delivered fence prefix is not repeated: {text}"
        );
    }

    /// A reasoning frontier renders only its undelivered suffix too; a part
    /// after the frontier renders in full (spec #561, ticket #563).
    #[test]
    fn a_seeded_reasoning_part_renders_its_tail_and_later_parts_in_full() {
        let full_reasoning = "先想第一步。再想第二步。";
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message(
                "msg_a_2000",
                2_000,
                vec![reasoning_at(full_reasoning, 2_000), text_part("表后的答案。")],
            ),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        // The reasoning part delivered up to its first sentence.
        let cursor = projection_cursor_at(
            "msg_a_2000",
            0,
            CursorPartKind::Reasoning,
            Some(2_000),
            "先想第一步。",
            &[],
        );
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("再想第二步。"),
            "the reasoning suffix renders: {text}"
        );
        assert!(
            !text.contains("先想第一步。"),
            "the delivered reasoning is not repeated: {text}"
        );
        assert!(
            text.contains("表后的答案。"),
            "a part after the frontier renders in full: {text}"
        );
    }

    /// A reasoning part longer than the card's reasoning cap (spec #561,
    /// review #569): the card shows only the first 800 characters, so the
    /// frontier must record only those — the undisclosed suffix is NOT
    /// delivered. Before the fix the frontier counted the whole part, the
    /// read-side resolution verified it, and the undisclosed content never
    /// rendered.
    #[test]
    fn a_long_reasoning_part_confirms_only_what_the_card_shows() {
        let shown = "【已显示的前缀】";
        let hidden = "【未显示的后缀】";
        let full = format!("{shown}{}{hidden}", "隐".repeat(800));
        assert!(full.chars().count() > 800);
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![reasoning_at(&full, 2_000)]),
        ]);

        // The live render: the whole part is pushed, the card truncates it.
        let mut acc = StreamAccumulator::new("live");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let built = acc.build_card_with_info();
        let card = card_text(&built.card);
        assert!(
            card.contains(shown) && card.contains('…'),
            "the card shows the capped reasoning with its ellipsis: {card}"
        );
        let delivered = built
            .cursor
            .frontier
            .as_ref()
            .expect("the reasoning frontier")
            .delivered_chars;
        assert_eq!(
            delivered,
            crate::feishu::card::budget::REASONING_ELEMENT.max,
            "the frontier counts only the characters the card displayed"
        );

        // The restart: the same read, a fresh accumulator, the seed from that
        // frontier. The undisclosed suffix renders as a continuation.
        let mut restarted = StreamAccumulator::new("proj");
        restarted.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&transcript, &built.cursor).expect("the frontier resolves");
        restarted.seed_projection(&built.cursor, seed);
        assert!(render_new_turn_parts(&mut restarted, &transcript));
        let recovered = card_text(&restarted.build_card_with_info().card);
        assert!(
            recovered.contains(hidden),
            "the content beyond the cap renders on recovery: {recovered}"
        );
        assert!(
            !recovered.contains(shown),
            "the delivered prefix is not repeated: {recovered}"
        );
    }

    /// A reasoning part that grows from BELOW the cap to above it (spec #561,
    /// review #569): the incremental push merges into the part's own entry, so
    /// its digest must fingerprint exactly the delivered prefix the card shows
    /// — `min(part length, cap)` — never `delivered + cap`. Before the fix the
    /// digest covered the whole grown part, the clamped extent could not verify
    /// it, and the recovery re-rendered the part from zero.
    #[test]
    fn a_reasoning_part_growing_across_the_cap_keeps_its_digest_in_step() {
        let shown = "【已显示的】";
        let beyond = "【跨过上限后才有的】";
        let first = format!("{shown}{}", "隐".repeat(700));
        // The growth crosses the cap: the marker sits past it, where only the
        // recovery may show it.
        let grown = format!("{first}{}{beyond}", "跨".repeat(200));
        assert!(first.chars().count() <= crate::feishu::card::budget::REASONING_ELEMENT.max);
        assert!(grown.chars().count() > crate::feishu::card::budget::REASONING_ELEMENT.max);
        let build = |reasoning: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![reasoning_at(reasoning, 2_000)]),
            ])
        };

        // The live render: the first push is below the cap, the growth merges
        // into the same entry and crosses it.
        let mut acc = StreamAccumulator::new("live");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        assert!(render_new_turn_parts(&mut acc, &build(&first)));
        assert!(render_new_turn_parts(&mut acc, &build(&grown)));
        let built = acc.build_card_with_info();
        let delivered = built
            .cursor
            .frontier
            .as_ref()
            .expect("the reasoning frontier")
            .delivered_chars;
        assert_eq!(
            delivered,
            crate::feishu::card::budget::REASONING_ELEMENT.max,
            "the grown frontier is the cap, not the part's full length"
        );

        // The restart: the frontier RESOLVES (its digest must hash the read's
        // capped prefix) and renders only what is beyond it.
        let restarted_read = build(&grown);
        let mut recovered = StreamAccumulator::new("proj");
        recovered.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&restarted_read, &built.cursor).expect("the grown frontier resolves");
        recovered.seed_projection(&built.cursor, seed);
        assert!(render_new_turn_parts(&mut recovered, &restarted_read));
        let text = card_text(&recovered.build_card_with_info().card);
        assert!(
            text.contains(beyond),
            "the content beyond the cap renders on recovery: {text}"
        );
        assert!(
            !text.contains(shown),
            "nothing the card displayed repeats: {text}"
        );
    }

    /// A long reasoning part that grew while cola was down (spec #561, review
    /// #569): the recovery renders everything beyond the delivered extent —
    /// the undisclosed middle AND the growth — never repeating what a card
    /// showed.
    #[test]
    fn a_grown_long_reasoning_part_renders_only_what_is_beyond_the_extent() {
        let shown = "【已显示的】";
        let middle = "【未显示的中间】";
        let growth = "【停机期间的追加】";
        let before = format!("{shown}{}{middle}", "隐".repeat(800));
        let after = format!("{before}{growth}");

        let build = |reasoning: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![reasoning_at(reasoning, 2_000)]),
            ])
        };
        let mut acc = StreamAccumulator::new("live");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        assert!(render_new_turn_parts(&mut acc, &build(&before)));
        let cursor = acc.build_card_with_info().cursor;

        let restarted = build(&after);
        let mut recovered = StreamAccumulator::new("proj");
        recovered.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&restarted, &cursor).expect("the frontier resolves");
        recovered.seed_projection(&cursor, seed);
        assert!(render_new_turn_parts(&mut recovered, &restarted));
        let text = card_text(&recovered.build_card_with_info().card);
        assert!(
            text.contains(middle) && text.contains(growth),
            "the undisclosed middle and the growth render: {text}"
        );
        assert!(
            !text.contains(shown),
            "nothing at or before the delivered extent repeats: {text}"
        );
    }

    /// Issue #1025: a reasoning part longer than the card's cap whose frontier
    /// resolves CUT AT 0 renders its whole body on the first pass — and every
    /// later pass must not re-push it. Before the fix the recorded digest and
    /// the clamped extent could never agree, so each pass took the "rewritten
    /// part" branch and appended the whole part to the accumulator again.
    #[test]
    fn a_long_reasoning_frontier_renders_once_and_never_replays() {
        let full = "隐".repeat(938);
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![reasoning_at(&full, 2_000)]),
        ]);
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Reasoning,
                started_at: Some(2_000),
                delivered_chars: 0,
                prefix_digest: Some(cursor_prefix_digest("")),
            }),
            live_calls: Default::default(),
        };

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);
        let mut lens = Vec::new();
        for _ in 0..5 {
            render_new_turn_parts(&mut acc, &transcript);
            lens.push(acc.reasoning().chars().count());
        }
        assert_eq!(lens, vec![full.chars().count(); 5], "no pass may replay the part");
        // The header's own number is what the reporter saw growing; it reads
        // this same text, so it must stay put too.
        assert_eq!(
            acc.header_progress().reasoning_chars,
            full.chars().count(),
            "the header count does not grow with the passes"
        );
        // The confirmed cursor's extent and its digest name the SAME prefix
        // (the issue's acceptance): the card shows at most its cap, so that is
        // all a restart may treat as delivered.
        let confirmed = acc.build_card_with_info().cursor;
        let frontier = confirmed.frontier.as_ref().expect("the reasoning frontier");
        assert_eq!(
            frontier.delivered_chars,
            crate::feishu::card::budget::REASONING_ELEMENT.max,
            "the cursor counts only what the card displays"
        );
        assert_eq!(
            frontier.prefix_digest,
            Some(cursor_prefix_digest(
                &full.chars().take(frontier.delivered_chars).collect::<String>()
            )),
            "the digest covers exactly the extent the cursor records"
        );
        assert!(
            CursorSeed::resolve(&transcript, &confirmed).is_some(),
            "the confirmed cursor resolves on the same read"
        );
    }

    /// The issue's own shape (issue #1025): a >cap reasoning frontier the
    /// card already delivered up to its cap renders only the undisclosed
    /// suffix on the first pass — and never again.
    #[test]
    fn a_capped_reasoning_frontier_renders_its_suffix_once() {
        let full = format!("{}{}", "隐".repeat(900), "尾巴");
        let delivered = crate::feishu::card::budget::REASONING_ELEMENT.max;
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![reasoning_at(&full, 2_000)]),
        ]);
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Reasoning,
                started_at: Some(2_000),
                delivered_chars: delivered,
                prefix_digest: Some(cursor_prefix_digest(
                    &full.chars().take(delivered).collect::<String>(),
                )),
            }),
            live_calls: Default::default(),
        };
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);
        let mut lens = Vec::new();
        for _ in 0..5 {
            render_new_turn_parts(&mut acc, &transcript);
            lens.push(acc.reasoning().chars().count());
        }
        assert_eq!(
            lens,
            vec![full.chars().count() - delivered; 5],
            "only the undisclosed suffix renders, once"
        );
    }

    /// A >cap reasoning part the server REWRITES (issue #1025): the
    /// replacement's digest must fingerprint the same capped prefix the extent
    /// counts, or the cursor can never resolve and every pass replaces the
    /// run — the permanent replay loop. Before the fix the digest covered the
    /// whole part while the extent stopped at the cap.
    #[test]
    fn a_seeded_reasoning_rewrite_fingerprints_only_what_the_card_shows() {
        let first = "隐".repeat(938);
        let rewritten = format!("{}{}", "改".repeat(900), "尾巴");
        let read = |reasoning: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![reasoning_at(reasoning, 2_000)]),
            ])
        };
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Reasoning,
                started_at: Some(2_000),
                delivered_chars: 0,
                prefix_digest: Some(cursor_prefix_digest("")),
            }),
            live_calls: Default::default(),
        };
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let seed = CursorSeed::resolve(&read(&first), &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);
        assert!(render_new_turn_parts(&mut acc, &read(&first)));
        // The read rewrites the part: the seeded walk REPLACES its run.
        assert!(render_new_turn_parts(&mut acc, &read(&rewritten)));
        let rewritten_len = acc.reasoning().chars().count();
        for _ in 0..4 {
            render_new_turn_parts(&mut acc, &read(&rewritten));
        }
        assert_eq!(
            acc.reasoning().chars().count(),
            rewritten_len,
            "the rewrite renders once, not once per pass"
        );
        let confirmed = acc.build_card_with_info().cursor;
        let frontier = confirmed.frontier.as_ref().expect("the reasoning frontier");
        assert_eq!(
            frontier.delivered_chars,
            crate::feishu::card::budget::REASONING_ELEMENT.max,
            "the rewrite's cursor counts only what the card displays"
        );
        assert_eq!(
            frontier.prefix_digest,
            Some(cursor_prefix_digest(
                &rewritten
                    .chars()
                    .take(frontier.delivered_chars)
                    .collect::<String>()
            )),
            "the replacement's digest covers exactly the extent it records"
        );
    }

    /// A running `task` call outranks reasoning in the header (issue #1025):
    /// the card is waiting on the subagent, so it must not read 「💭 reasoning」
    /// however much reasoning sits before the call.
    #[test]
    fn a_running_tool_outranks_reasoning_in_the_header() {
        use crate::bridge::turn::state::HeaderPhase;

        let read = |reasoning: &str, status: ToolStatus| {
            SessionTranscript::new(vec![message(
                "a1",
                100,
                vec![
                    reasoning_part(reasoning),
                    tool("task", "call_task", status, Some(100), None, None),
                ],
            )])
        };
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        assert!(render_new_turn_parts(
            &mut acc,
            &read("先等子 agent。", ToolStatus::Running)
        ));
        assert_eq!(acc.card_state(), &CardState::Streaming);
        assert_eq!(acc.current_phase(), Some(&HeaderPhase::Tool));
        let (title, template) = acc.header_title_and_template();
        assert_eq!(
            template, "orange",
            "the header turns to the working tool: {title}"
        );
        assert!(
            title.contains("task"),
            "the header names the running call: {title}"
        );

        // More reasoning arrives while the call still runs: the reasoning mark
        // takes the STATE back to Reasoning, while the phase and the label
        // still defer to the tool — and no reasoning count rides along.
        assert!(render_new_turn_parts(
            &mut acc,
            &read("先等子 agent，再继续。", ToolStatus::Running)
        ));
        assert_eq!(acc.card_state(), &CardState::Reasoning);
        assert_eq!(acc.current_phase(), Some(&HeaderPhase::Tool));
        let (title, template) = acc.header_title_and_template();
        assert_eq!(template, "orange", "the running tool keeps the header: {title}");
        assert!(
            title.contains("task"),
            "the header still names the running call: {title}"
        );
        assert!(
            !title.contains(crate::feishu::card::vocab::PHASE_REASONING) && !title.contains('字'),
            "no reasoning label or count while the tool runs: {title}"
        );

        // The call settles and only reasoning remains: the card falls back to
        // the reasoning header — never to a reply it is not writing.
        assert!(render_new_turn_parts(
            &mut acc,
            &read("先等子 agent，再继续。", ToolStatus::Completed)
        ));
        assert_eq!(acc.current_phase(), Some(&HeaderPhase::Reasoning));
        assert!(
            acc.header_title_and_template()
                .0
                .contains(crate::feishu::card::vocab::PHASE_REASONING),
            "a settled tool restores the reasoning header: {}",
            acc.header_title_and_template().0
        );
    }

    /// A tail cut inside a markdown table repeats the table's header and
    /// delimiter, so the remaining rows parse as the table they continue
    /// (spec #561, ticket #563).
    #[test]
    fn a_seeded_tail_cut_inside_a_table_repeats_its_header() {
        let prefix = "| 名称 | 值 |\n|---|---|\n| 一 | 1 |\n";
        let full = format!("{prefix}| 二 | 2 |\n\n尾注");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![text_part(&full)]),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, prefix, &[]);
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("| 名称 | 值 |\n|---|---|\n| 二 | 2 |"),
            "the table cut repeats its header: {text}"
        );
        assert!(
            !text.contains("| 一 | 1 |"),
            "the delivered rows are not repeated: {text}"
        );
        assert!(text.contains("尾注"), "{text}");
    }

    /// A tool the delivered body showed running (the cursor's live set) and
    /// which settled while cola was down renders its result on the successor
    /// exactly once (spec #561, ticket #563).
    #[test]
    fn a_seeded_render_settles_a_live_set_call_exactly_once() {
        let text = "第一段回答。";
        let timeline = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![text_part(text)]),
                message(
                    "msg_tool_3000",
                    3_000,
                    vec![tool(
                        "bash",
                        "call_1",
                        status,
                        Some(3_000),
                        Some(serde_json::json!({ "command": "sleep 300" })),
                        output,
                    )],
                ),
            ])
        };
        let running = timeline(ToolStatus::Running, None);
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, text, &["call_1"]);
        let seed = CursorSeed::resolve(&running, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        // The delivered body's newest state for the call was `running`.
        assert!(render_new_turn_parts(&mut acc, &running));
        assert!(
            card_text(&acc.build_card_with_info().card).contains("⏳ bash"),
            "the delivered running panel is still live on the successor"
        );

        // Settled while cola was down: the result joins the timeline exactly
        // once and the `⏳` is gone.
        let settled = timeline(ToolStatus::Completed, Some("done"));
        assert!(render_new_turn_parts(&mut acc, &settled));
        assert!(
            acc.seeded_calls().is_empty(),
            "a settled live-set call leaves the display-only carry"
        );
        let text_after = card_text(&acc.build_card_with_info().card);
        assert!(text_after.contains("done"), "{text_after}");
        assert_eq!(
            text_after.matches("done").count(),
            1,
            "settled once: {text_after}"
        );
        assert!(
            !text_after.contains("⏳"),
            "no frozen running marker: {text_after}"
        );
        assert!(!render_new_turn_parts(&mut acc, &settled));
        let text_after = card_text(&acc.build_card_with_info().card);
        assert_eq!(
            text_after.matches("done").count(),
            1,
            "no duplication: {text_after}"
        );
    }

    /// A live-set call delivered running at or before the frontier stays in
    /// the identity carry after the seeded render, so its later settlement
    /// still joins the timeline exactly once (spec #561, ticket #563).
    #[test]
    fn a_seeded_live_set_call_before_the_frontier_still_settles_once() {
        let text = "第一段回答。";
        let timeline = |status: ToolStatus, output: Option<&str>| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message(
                    "msg_tool_1500",
                    1_500,
                    vec![tool(
                        "bash",
                        "call_1",
                        status,
                        Some(1_500),
                        Some(serde_json::json!({ "command": "sleep 300" })),
                        output,
                    )],
                ),
                message("msg_a_2000", 2_000, vec![text_part(text)]),
            ])
        };
        let running = timeline(ToolStatus::Running, None);
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, text, &["call_1"]);
        let seed = CursorSeed::resolve(&running, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        assert!(render_new_turn_parts(&mut acc, &running));
        assert!(
            acc.seeded_calls().contains("call_1"),
            "the delivered running call stays in the identity carry even before the frontier"
        );

        // The call settles: the carry still resolves it, exactly once.
        let settled = timeline(ToolStatus::Completed, Some("done"));
        assert!(render_new_turn_parts(&mut acc, &settled));
        assert!(acc.seeded_calls().is_empty(), "the settled call leaves the carry");
        let text = card_text(&acc.build_card_with_info().card);
        assert_eq!(text.matches("done").count(), 1, "settled once: {text}");
        assert!(!render_new_turn_parts(&mut acc, &settled));
        let text = card_text(&acc.build_card_with_info().card);
        assert_eq!(text.matches("done").count(), 1, "no duplication: {text}");
    }

    /// A tool frontier whose recorded start time no longer matches the read is
    /// a REPLACEMENT (spec #561, review #569): with no text before it, nothing
    /// may be skipped past it — the new tool renders its result instead of
    /// being marked delivered.
    #[test]
    fn a_replaced_settled_tool_frontier_renders_its_result() {
        let transcript = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![tool(
                "bash",
                "call_new",
                ToolStatus::Completed,
                Some(200),
                Some(serde_json::json!({ "command": "echo new" })),
                Some("new-result"),
            )],
        )]);
        let mut acc = StreamAccumulator::new("t");
        acc.repoint_turn_anchor(&turn_anchor(50));
        // The cursor named a settled tool in this slot, with no text before it.
        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 0,
                kind: CursorPartKind::Tool,
                started_at: Some(150),
                delivered_chars: 0,
                prefix_digest: Some(cursor_prefix_digest("")),
            }),
            live_calls: Default::default(),
        };
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the slot resolves");
        acc.seed_projection(&cursor, seed);

        render_new_turn_parts(&mut acc, &transcript);
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("new-result"),
            "the replacement tool's result renders: {text}"
        );
    }

    /// Everything at or before the frontier is delivered — including a tool
    /// whose result the old card already showed — so the successor never
    /// renders it again (spec #561, ticket #563).
    #[test]
    fn a_seeded_render_skips_a_settled_tool_before_the_frontier() {
        let prefix = "第一段回答。";
        let full = format!("{prefix}第二段回答。");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message(
                "msg_tool_1500",
                1_500,
                vec![tool(
                    "bash",
                    "call_old",
                    ToolStatus::Completed,
                    Some(1_500),
                    Some(serde_json::json!({ "command": "echo old" })),
                    Some("old-result"),
                )],
            ),
            message("msg_a_2000", 2_000, vec![text_part(&full)]),
        ]);

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, prefix, &[]);
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the frontier resolves");
        acc.seed_projection(&cursor, seed);

        render_new_turn_parts(&mut acc, &transcript);
        let text = card_text(&acc.build_card_with_info().card);
        assert!(text.contains("第二段回答。"), "{text}");
        assert!(
            !text.contains("old-result"),
            "a delivered settled tool is never rendered again: {text}"
        );
    }

    /// The header date reads the SERVER's time for the turn's user message
    /// (#183 follow-up): captured on the first poll that sees it, so cola's
    /// own clock never reaches the card. The same captured anchor is #190's
    /// turn filter, so this test also pins the capture source.
    #[test]
    fn turn_anchor_captures_the_user_message_identity_and_server_time() {
        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_1");
        let transcript = SessionTranscript::new(vec![typed_message(
            "msg_cola_1",
            MessageRole::User,
            Some(1234),
            vec![text_part("你好")],
        )]);

        assert!(!render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(
            acc.turn_anchor(),
            Some(&TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: 1234,
            })
        );
    }

    /// Until the server's own user message is observed there is no anchor, and
    /// nothing renders: cola's clock is no substitute — with skewed clocks any
    /// threshold it provides either drops the new turn or admits the old one.
    #[test]
    fn nothing_renders_before_the_server_anchor_is_observed() {
        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_1");
        let transcript = SessionTranscript::new(vec![message("a1", 100, vec![text_part("回答")])]);

        assert!(!render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(acc.turn_anchor(), None);
        assert!(acc.text().is_empty());
    }

    /// #190: a server clock BEHIND cola's must not drop the new turn — every
    /// part is "in the past" for cola, so the retired cola-clock filter
    /// skipped them and the card stayed empty. The filter anchors on the
    /// server's own user-message time instead.
    #[test]
    fn a_server_clock_behind_cola_does_not_drop_the_turns_parts() {
        let cola_now = jiff::Timestamp::now().as_millisecond();
        let server_user = cola_now - 3_600_000; // the server is an hour behind
        let assistant = server_user + 250;

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_1");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_1",
                MessageRole::User,
                Some(server_user),
                vec![text_part("你好")],
            ),
            message("a1", assistant, vec![text_part("回答")]),
        ]);
        assert!(
            assistant < cola_now,
            "fixture: the whole turn predates cola's clock"
        );

        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(
            acc.turn_anchor(),
            Some(&TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: server_user,
            })
        );
        assert!(
            acc.text().contains("回答"),
            "the turn's parts must render: {:?}",
            acc.text()
        );
    }

    /// #190: a server clock AHEAD of cola's must not bleed the previous turn
    /// into the new card. The previous assistant message is after cola's
    /// submit clock but before this turn's user message, so only the server
    /// anchor separates the two turns.
    #[test]
    fn a_server_clock_ahead_of_cola_does_not_bleed_the_previous_turn() {
        let cola_now = jiff::Timestamp::now().as_millisecond();
        let previous_assistant = cola_now + 30_000; // still future to cola
        let server_user = cola_now + 60_000; // this turn's user message
        let assistant = server_user + 250;

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_1");
        let transcript = SessionTranscript::new(vec![
            message("a_old", previous_assistant, vec![text_part("旧回答")]),
            typed_message(
                "msg_cola_1",
                MessageRole::User,
                Some(server_user),
                vec![text_part("你好")],
            ),
            message("a1", assistant, vec![text_part("新回答")]),
        ]);
        assert!(
            previous_assistant > cola_now,
            "fixture: the previous turn is still ahead of cola's clock"
        );

        assert!(render_new_turn_parts(&mut acc, &transcript));
        assert_eq!(
            acc.turn_anchor(),
            Some(&TurnAnchor {
                message_id: MessageId::new("msg_cola_1"),
                created_ms: server_user,
            })
        );
        assert!(
            acc.text().contains("新回答"),
            "the turn must render: {:?}",
            acc.text()
        );
        assert!(
            !acc.text().contains("旧回答"),
            "the previous turn must not bleed in: {:?}",
            acc.text()
        );
    }

    /// #183 follow-up: only parts with a server time show one. A part whose
    /// payload carries no `time` (a pending tool) is placed by a fallback key
    /// and shows no clock — rendering cola's moment there would put cola's
    /// clock in the same costume as the server's. When the running state later
    /// arrives with the server's start time, the panel gains it without moving.
    #[test]
    fn part_without_server_time_shows_no_clock_until_the_server_stamps_it() {
        let at = crate::feishu::card::test_local_ms(2026, 9, 17, 0, 5);
        let mut acc = StreamAccumulator::new("proj");
        render_parts(
            &mut acc,
            &[
                reasoning_at("thinking", at),
                tool("bash", "call_1", ToolStatus::Pending, None, None, None),
            ],
        );
        let card = acc.build_card().to_string();
        assert!(card.contains("💭 推理过程 · 00:05"), "{card}");
        assert!(
            card.contains("⏳ bash") && !card.contains("⏳ bash ·"),
            "a pending tool must show no clock: {card}"
        );

        // The server stamps the call as it starts running: the same panel
        // shows the start time from now on.
        render_parts(
            &mut acc,
            &[tool(
                "bash",
                "call_1",
                ToolStatus::Running,
                Some(at),
                Some(serde_json::json!({"command": "sleep 2"})),
                None,
            )],
        );
        let card = acc.build_card().to_string();
        assert!(card.contains("⏳ bash · 00:05"), "{card}");
    }

    #[test]
    fn tool_part_update_re_renders_panel() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let transcript = |status: ToolStatus, output: &str| {
            SessionTranscript::new(vec![message(
                "a1",
                100,
                vec![tool(
                    "bash",
                    "call_1",
                    status,
                    None,
                    Some(serde_json::json!({"command": "ls"})),
                    Some(output),
                )],
            )])
        };

        // First render: tool running.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Running, "")
        ));
        assert_eq!(acc.tools()["call_1"].status(), &ToolStatus::Running);

        // Same call, updated to completed — must re-render (upsert).
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, "src\n")
        ));
        assert_eq!(acc.tools()["call_1"].status(), &ToolStatus::Completed);

        // No change → nothing new.
        assert!(!render_new_turn_parts(
            &mut acc,
            &transcript(ToolStatus::Completed, "src\n")
        ));
    }

    /// The model re-sends the whole todo list on every update, each as a NEW
    /// `todowrite` call (a new correlation id). The panel is a card-TAIL status
    /// section:
    /// no timeline row, the latest call replaces it in place, and its header
    /// carries the latest list's counts (visible while folded) and clock.
    #[test]
    fn todowrite_calls_share_one_panel_refreshed_in_place() {
        let at_a = crate::feishu::card::test_local_ms(2026, 9, 17, 10, 0);
        let at_b = crate::feishu::card::test_local_ms(2026, 9, 17, 10, 7);
        let mut acc = StreamAccumulator::new("test");
        render_parts(
            &mut acc,
            &[
                todowrite(
                    "call_a",
                    at_a,
                    serde_json::json!([
                        { "content": "第一步", "status": "in_progress", "priority": "high" }
                    ]),
                ),
                todowrite(
                    "call_b",
                    at_b,
                    serde_json::json!([
                        { "content": "第一步", "status": "completed", "priority": "high" },
                        { "content": "第二步", "status": "pending", "priority": "medium" }
                    ]),
                ),
            ],
        );

        assert!(
            acc.tools().is_empty(),
            "todowrite must not take a timeline row: {:?}",
            acc.tools().keys().collect::<Vec<_>>()
        );
        let card = acc.build_card().to_string();
        assert_eq!(
            card.matches("plan").count(),
            1,
            "exactly one todo panel must render: {card}"
        );
        // The latest call's list, not the first one's.
        assert!(card.contains("- ✅ ~~第一步~~"), "latest status: {card}");
        assert!(card.contains("- ⬜ 第二步"), "latest item: {card}");
        assert!(
            !card.contains("**第一步**"),
            "the first call's in-progress row must be gone: {card}"
        );
        // The header shows the latest update's clock, size and counts.
        assert!(
            card.contains("📋 plan · 10:07 · 共 2 项"),
            "latest clock and size: {card}"
        );
        assert!(card.contains("· ⬜ 1 · ✅ 1"), "header counts: {card}");
        assert!(!card.contains("10:00"), "the first clock must be gone: {card}");
    }

    /// The tail is what makes the live list survive a split: a timeline row
    /// would freeze on whichever card the call landed on, and later updates
    /// (which re-render the live continuation) could never reach it.
    #[test]
    fn todowrite_panel_rides_the_live_continuation_after_a_split() {
        let mut acc = StreamAccumulator::new("test");
        render_parts(
            &mut acc,
            &[todowrite(
                "call_a",
                0,
                serde_json::json!([
                    { "content": "第一步", "status": "in_progress" }
                ]),
            )],
        );
        // Enough text to push the timeline past one card's budget.
        acc.push_text(&"很长的回答。".repeat(2000));

        let (full_card, full) = acc.build_card_with_split();
        assert!(full, "long text must split");
        assert!(
            !full_card.to_string().contains("todowrite"),
            "a finalized card carries no tail: {}",
            full_card
        );

        // The continuation is the live card; the todo panel rides it, so a
        // later list update is visible there.
        render_parts(
            &mut acc,
            &[todowrite(
                "call_b",
                0,
                serde_json::json!([
                    { "content": "第一步", "status": "completed" },
                    { "content": "第二步", "status": "pending" }
                ]),
            )],
        );
        let (rest, full2) = acc.build_card_with_split();
        assert!(!full2, "the tail should fit on the continuation");
        let rest_text = rest.to_string();
        assert!(
            rest_text.contains("- ✅ ~~第一步~~") && rest_text.contains("- ⬜ 第二步"),
            "the continuation must show the latest list: {rest_text}"
        );
    }

    /// Issue #961: Codex's neutral plan enters through the same tail seam, so a
    /// split never strands the old list on the finalized card.
    #[test]
    fn a_plan_panel_rides_the_live_continuation_after_a_split() {
        let mut acc = StreamAccumulator::new("test");
        assert!(acc.set_todo_list(
            &TodoList {
                explanation: None,
                steps: vec![TodoStep {
                    text: "Patch decoder".to_string(),
                    status: TodoStatus::InProgress,
                }],
            },
            None,
            false,
        ));
        acc.push_text(&"很长的回答。".repeat(2000));

        let (full_card, full) = acc.build_card_with_split();
        assert!(full, "long text must split");
        assert!(
            !full_card.to_string().contains("Patch decoder"),
            "a finalized card carries no tail: {full_card}"
        );

        let (rest, full2) = acc.build_card_with_split();
        assert!(!full2, "the tail should fit on the continuation");
        let rest_text = rest.to_string();
        assert!(
            rest_text.contains("- 🔄 **Patch decoder**"),
            "the continuation carries the current plan: {rest_text}"
        );
    }

    /// Issue #917's repaint freeze applies to the new plan source too: a plan
    /// notification arriving while a free-text answer is open remains owed and
    /// appears on the first render after that form closes.
    #[test]
    fn a_plan_update_waits_for_an_open_typed_answer() {
        let mut acc = StreamAccumulator::new("test");
        let anchor = TurnAnchor {
            message_id: MessageId::new("msg_user_plan"),
            created_ms: 1_000,
        };
        acc.repoint_turn_anchor(&anchor);
        assert!(acc.add_interaction(InteractionBlock::Question(PendingQuestion {
            request_id: "q_plan".to_string(),
            session_id: "ses_plan".to_string(),
            title: String::new(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "补充说明".to_string(),
                header: "说明".to_string(),
                kind: crate::backend::types::FormFieldKind::String,
                options: Vec::new(),
                custom: None,
                ..Default::default()
            }],
            uncollectable: None,
            directory: String::new(),
            answers: vec![None],
            done: vec![false],
            open: 0,
            option_pages: vec![],
            drafts: vec![String::new()],
            asked_at: None,
        })));
        let transcript = SessionTranscript::new(vec![typed_message(
            "msg_user_plan",
            MessageRole::User,
            Some(1_000),
            Vec::new(),
        )])
        .with_todo_list(
            MessageId::new("msg_user_plan"),
            TodoList {
                explanation: None,
                steps: vec![TodoStep {
                    text: "Wait for the answer".to_string(),
                    status: TodoStatus::Pending,
                }],
            },
        );

        assert!(acc.awaits_typed_answer());
        assert!(!render_turn_parts(
            &mut acc,
            &transcript,
            &CompactionDelivery::default()
        ));
        assert!(
            acc.todo_panel().is_none(),
            "the frozen pass must not consume the plan update"
        );
        assert!(acc.dismiss_interaction("q_plan"));
        assert!(!acc.awaits_typed_answer());
        assert!(render_turn_parts(
            &mut acc,
            &transcript,
            &CompactionDelivery::default()
        ));
        assert!(
            acc.todo_panel().is_some(),
            "the next unfrozen pass renders the owed plan"
        );
    }

    /// The todo tail's reserve must never wedge the card chain: when the first
    /// remaining item plus the panel's reserve exceeds the budget, that item is
    /// finalized WITHOUT the tail (never an empty slice, which would freeze
    /// `render_from` and re-send blank "部分完成" cards forever) and the panel
    /// rides a later card.
    #[test]
    fn todo_reserve_never_wedges_the_card_chain() {
        let mut acc = StreamAccumulator::new("test");
        acc.set_card_state(CardState::Done);
        // A near-maximal todo panel: one item whose CJK content fills the
        // reserve's 3000-char output window (~9KB).
        let todos = serde_json::json!([{
            "content": "很长的任务描述".repeat(500),
            "status": "pending",
        }]);
        // The adapter's real plan shape: `Other` + `None` + `todowrite`, which
        // is what makes this the plan reserve rather than an ordinary panel.
        let Part::Tool(call) = todowrite("call_todo", 0, todos) else {
            unreachable!("the helper builds a tool part")
        };
        assert!(
            crate::feishu::card::tool_render::is_plan_call(&call),
            "the fixture must exercise the plan surface"
        );
        acc.set_todo_panel(crate::feishu::card::tool_render::ToolPanel::new(call), None);
        // Two max-size CJK text chunks (~18KB each): the first alone plus the
        // reserve is over the budget, so only the progress guarantee keeps the
        // chain moving.
        acc.push_text(&"很长的回答。".repeat(1000));
        acc.push_text(&"另一段回答。".repeat(1000));

        let mut cards = 0;
        loop {
            let before = acc.render_from();
            let (card, full) = acc.build_card_with_split();
            let text = card.to_string();
            assert!(
                text.contains("回答。")
                    || text.contains(&format!("📋 {}", crate::feishu::card::vocab::TOOL_PLAN)),
                "an empty card was built at render_from={before}: {text}"
            );
            cards += 1;
            assert!(cards < 10, "the card chain did not terminate");
            if !full {
                break;
            }
            assert!(acc.render_from() > before, "a full card must advance render_from");
        }
        let last = acc.build_card();
        assert!(
            last.to_string()
                .contains(&format!("📋 {}", crate::feishu::card::vocab::TOOL_PLAN)),
            "the plan panel must ride the final card: {last}"
        );
    }

    /// A todowrite update whose content has the same byte length as the
    /// previous one (任务 A → 任务 B) must still refresh the panel: length alone
    /// is not a change signal for a re-written list. The same-call case is the
    /// in-place update the accumulator must never skip — the mutation audit
    /// (render.rs:372) found the todowrite branch surviving a different-call
    /// test alone.
    #[test]
    fn todowrite_same_length_update_still_refreshes() {
        let mut acc = StreamAccumulator::new("test");
        render_parts(
            &mut acc,
            &[todowrite(
                "call_a",
                0,
                serde_json::json!([{ "content": "任务 A", "status": "pending" }]),
            )],
        );
        render_parts(
            &mut acc,
            &[todowrite(
                "call_b",
                0,
                serde_json::json!([{ "content": "任务 B", "status": "pending" }]),
            )],
        );

        let card = acc.build_card().to_string();
        assert!(card.contains("任务 B"), "latest content must render: {card}");
        assert!(
            !card.contains("任务 A"),
            "the stale list must be replaced: {card}"
        );
        assert!(acc.todo_panel().is_some(), "the tail holds the panel");

        // The SAME call re-streams with new, equal-length content: the panel
        // must follow it, not dedupe on a length-only signature.
        let mut acc = StreamAccumulator::new("test");
        render_parts(
            &mut acc,
            &[todowrite(
                "call_same",
                0,
                serde_json::json!([{ "content": "任务 C", "status": "pending" }]),
            )],
        );
        render_parts(
            &mut acc,
            &[todowrite(
                "call_same",
                0,
                serde_json::json!([{ "content": "任务 D", "status": "pending" }]),
            )],
        );
        let card = acc.build_card().to_string();
        assert!(
            card.contains("任务 D"),
            "an in-place equal-length update must refresh: {card}"
        );
        assert!(
            !card.contains("任务 C"),
            "the stale in-place list must be replaced: {card}"
        );
    }

    /// An empty `todowrite` clears the tail, but it is still one immutable tool
    /// revision. Re-reading the same call must not report new content forever,
    /// or the drain can never settle.
    #[test]
    fn an_empty_todowrite_is_rendered_once() {
        let mut acc = StreamAccumulator::new("test");
        let empty = todowrite("call_empty", 1_000, serde_json::json!([]));
        assert!(render_parts(&mut acc, std::slice::from_ref(&empty)));
        assert!(acc.todo_panel().is_none(), "the empty list removes the panel");
        assert!(
            !render_parts(&mut acc, &[empty]),
            "the same empty revision must be deduplicated"
        );
    }

    /// Every collapsible panel carries a stable `element_id`, derived from the
    /// thing it renders — a reasoning panel from its timeline item, a tool
    /// panel from its call (`tool_{call_id}`) — never from its position. The
    /// card is re-rendered whole on every flush while the client holds each
    /// panel's open/closed state locally; an id that moved would hand that
    /// state to a different panel, which is how the todo panel used to lose its
    /// expansion.
    #[test]
    fn panel_element_ids_stay_with_their_timeline_item() {
        let panel_ids = |card: &serde_json::Value| -> Vec<String> {
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| element::is(e, ElementTag::Panel))
                .map(|e| {
                    format!(
                        "{}({})",
                        e["element_id"].as_str().expect("panel element_id"),
                        e["header"]["title"]["content"].as_str().unwrap()
                    )
                })
                .collect()
        };

        let mut acc = StreamAccumulator::new("test");
        render_parts(
            &mut acc,
            &[
                reasoning_part("想一想"),
                tool("bash", "call_1", ToolStatus::Completed, None, None, Some("ok")),
                todowrite(
                    "call_todo",
                    0,
                    serde_json::json!([{ "content": "第一步", "status": "pending" }]),
                ),
            ],
        );
        let before = panel_ids(&acc.build_card());
        assert_eq!(before.len(), 3, "reasoning, tool, todo: {before:?}");
        assert!(before[0].starts_with("reason_"), "{before:?}");
        assert!(
            before[1].starts_with("tool_call_1("),
            "a tool panel's id names its call: {before:?}"
        );
        assert!(
            before[2].starts_with("todo("),
            "the tail panel is the todo: {before:?}"
        );

        // A part that arrives late but sorts first must not steal the ids of
        // the entries it was inserted before.
        acc.push_reasoning_at(Some(0), "迟到的推理");
        let after = panel_ids(&acc.build_card());
        assert_eq!(after.len(), 4, "{after:?}");
        assert!(
            after[0].starts_with("reason_") && !before.contains(&after[0]),
            "the late part gets its own fresh id: {after:?}"
        );
        assert_eq!(&after[1..], &before[..], "existing panels keep their ids");
    }

    #[test]
    fn empty_then_updated_part_renders_once_with_content() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let transcript = |reasoning: &str, text: &str| {
            SessionTranscript::new(vec![message(
                "a1",
                100,
                vec![reasoning_part(reasoning), text_part(text)],
            )])
        };

        // Parts are written empty first, then updated with content. The empty
        // version must NOT be rendered (it would freeze the placeholder).
        assert!(!render_new_turn_parts(&mut acc, &transcript("", "")));
        assert_eq!(acc.reasoning(), "");
        assert_eq!(acc.text(), "");

        // Once content lands (same message/parts), render it once.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript("Let me think", "Answer here")
        ));
        assert!(acc.reasoning().contains("Let me think"));
        assert!(acc.text().contains("Answer here"));

        // Re-fetching the same content must not duplicate.
        assert!(!render_new_turn_parts(
            &mut acc,
            &transcript("Let me think", "Answer here")
        ));
        assert_eq!(acc.reasoning(), "Let me think");
        assert_eq!(acc.text(), "Answer here");
    }

    /// Regression: real OpenCode part payloads carry NO `id` field (the DB id
    /// is not serialised into the part JSON). Dedup must fall back to content,
    /// otherwise the poll loop + final render append the same text twice
    /// (observed: card text 81 → 162 chars).
    #[test]
    fn text_without_id_is_not_rendered_twice() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        // Realistic: no part id, just typed text and reasoning.
        let transcript = || {
            SessionTranscript::new(vec![message(
                "a1",
                100,
                vec![text_part("你好！很高兴认识你。"), reasoning_part("thinking")],
            )])
        };

        // Poll loop renders the parts.
        assert!(render_new_turn_parts(&mut acc, &transcript()));
        assert_eq!(acc.text(), "你好！很高兴认识你。");

        // Final render re-fetches the same messages — must NOT append again.
        assert!(!render_new_turn_parts(&mut acc, &transcript()));
        assert_eq!(acc.text(), "你好！很高兴认识你。");
        assert_eq!(acc.reasoning(), "thinking");
    }

    /// Real OpenCode failed-tool calls use status `error` with the reason in
    /// the output's error side and no output text — the panel must show the
    /// error and mark the card failed, not stay stuck "running".
    #[test]
    fn failed_tool_error_part_renders_output_and_error_state() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let mut call = tool_call(
            "edit",
            "call_edit",
            ToolStatus::Error,
            None,
            Some(serde_json::json!({"filePath": "src/main.rs", "oldString": "a", "newString": "b"})),
            vec![crate::backend::ContentBlock::Text("something went wrong".into())],
        );
        call.output.error = Some("no such file".into());
        let transcript = SessionTranscript::new(vec![message("a1", 100, vec![Part::Tool(call)])]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let tool = acc.tools().get("call_edit").expect("tool rendered");
        assert_eq!(tool.status(), &ToolStatus::Error);
        let out = tool.output().unwrap_or_default();
        assert!(
            out.contains("no such file"),
            "error message must be shown: {}",
            out
        );

        // The Done card header stays green — the failure is on the tool's own
        // panel, not the whole turn.
        acc.set_card_state(crate::feishu::card::CardState::Done);
        let card = acc.build_card();
        let header = card["header"]["title"]["content"].as_str().unwrap();
        assert!(
            header.contains("完成"),
            "failed tool alone must not fail the card: {}",
            header
        );
    }

    /// Some tools (e.g. `edit` with a stale `oldString`) put the reason in a
    /// PLAIN STRING error (the decoder normalizes it to the output's error
    /// side) — it must still show up on the panel, not vanish.
    #[test]
    fn failed_tool_string_error_renders_on_panel() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let mut call = tool_call(
            "edit",
            "call_edit",
            ToolStatus::Error,
            None,
            Some(serde_json::json!({"filePath": "src/main.rs", "oldString": "a", "newString": "b"})),
            Vec::new(),
        );
        call.output.error = Some("Could not find oldString in the file. It must match exactly.".into());
        let transcript = SessionTranscript::new(vec![message("a1", 100, vec![Part::Tool(call)])]);

        assert!(render_new_turn_parts(&mut acc, &transcript));
        let tool = acc.tools().get("call_edit").expect("tool rendered");
        assert_eq!(tool.status(), &ToolStatus::Error);
        let out = tool.output().unwrap_or_default();
        assert!(
            out.contains("Could not find oldString"),
            "string error message must be shown: {:?}",
            out
        );
        assert!(!out.is_empty(), "output must not be empty for a string error");
    }
    /// A completed `edit` records its real unified diff in its raw metadata
    /// (the text output only says "Edit applied successfully."). The panel
    /// output must carry the diff so the card shows what actually changed
    /// instead of the file name + the tool's success sentence. Failures keep
    /// their extracted error text.
    #[test]
    fn edit_part_uses_metadata_diff_as_output() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let diff = "Index: src/main.rs\n======\n--- src/main.rs\n+++ src/main.rs\n@@ -1 +1 @@\n-a\n+b\n";
        let edit = |status: ToolStatus, output: Option<&str>, with_diff: bool, error: Option<&str>| {
            let mut call = tool_call(
                "edit",
                "call_edit",
                status,
                None,
                Some(serde_json::json!({"filePath": "src/main.rs", "oldString": "a", "newString": "b"})),
                output
                    .map(|text| vec![crate::backend::ContentBlock::Text(text.to_string())])
                    .unwrap_or_default(),
            );
            call.output.error = error.map(str::to_string);
            if with_diff {
                call.metadata = Some(serde_json::json!({
                    "diagnostics": {},
                    "diff": diff,
                    "filediff": { "file": "src/main.rs", "additions": 1, "deletions": 1 }
                }));
                call.kind = crate::backend::ToolKind::Edit;
                call.detail = crate::backend::ToolDetail::FileEdits(vec![
                    crate::backend::file_edit_from_diff(Some("src/main.rs"), diff).expect("a unified diff"),
                ]);
            }
            Part::Tool(call)
        };
        let transcript = |part: Part| SessionTranscript::new(vec![message("a1", 100, vec![part])]);

        // Completed: the diff replaces the generic success sentence.
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(edit(
                ToolStatus::Completed,
                Some("Edit applied successfully."),
                true,
                None
            ))
        ));
        let card = acc.build_card().to_string();
        assert!(card.contains("@@ -1 +1 @@"), "diff must be shown: {card}");
        assert!(
            !card.contains("Edit applied successfully."),
            "noise dropped: {card}"
        );

        // Re-rendering the same completed part is deduped (output unchanged).
        assert!(!render_new_turn_parts(
            &mut acc,
            &transcript(edit(
                ToolStatus::Completed,
                Some("Edit applied successfully."),
                true,
                None
            ))
        ));

        // A failure keeps its error text, not a diff.
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        assert!(render_new_turn_parts(
            &mut acc,
            &transcript(edit(ToolStatus::Error, None, true, Some("no such file")))
        ));
        let out = acc.tools()["call_edit"].output().unwrap_or_default();
        assert!(out.contains("no such file"), "error text must be shown: {}", out);
        assert!(!out.contains("@@"), "no diff on a failed edit: {}", out);
    }

    /// Regression: the final reconcile falls back to `render_parts(resp.parts)`
    /// when the incremental poll already rendered everything (`render_new_turn_parts`
    /// returns false). `render_parts` used to append unconditionally, doubling the
    /// card text on long turns (the poll renders the answer while the card is still
    /// "streaming", then the final card repeats it).
    #[test]
    fn render_parts_fallback_does_not_double_already_rendered_text() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));

        let parts = vec![
            reasoning_part("Let me check"),
            text_part("The answer."),
            tool(
                "bash",
                "call_1",
                ToolStatus::Completed,
                None,
                Some(serde_json::json!({"command": "ls"})),
                Some("src"),
            ),
        ];
        let transcript = SessionTranscript::new(vec![message("a1", 100, parts.clone())]);

        // Long turn: the poll loop already rendered the parts.
        assert!(render_new_turn_parts(&mut acc, &transcript));

        // Final reconcile: nothing new from the transcript → falls back to the
        // response parts (identical content). Must NOT append again.
        assert!(!render_parts(&mut acc, &parts));
        assert_eq!(acc.text(), "The answer.");
        assert_eq!(acc.reasoning(), "Let me check");
        assert_eq!(acc.tools()["call_1"].output().as_deref(), Some("src"));
    }

    /// A header change alone must re-flush the card: the progress timer keeps
    /// ticking, so an idle turn still proves it is alive (ADR-0014). The
    /// mutation audit (render.rs:508) found the inverted header comparison
    /// surviving the suite.
    #[tokio::test]
    async fn render_and_flush_flushes_on_a_header_change_alone() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let sid = "ses_header";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_header")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // No parts at all: only the header signature can trigger a flush.
        let transcript = SessionTranscript::default();
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;
        assert_eq!(
            platform.updated_cards().await.len(),
            1,
            "the seeded header must flush once"
        );

        // The header signature moves (the state label flips) with no new parts.
        Turn::set_card_state(&cards, sid, CardState::Reasoning).await;
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;
        let updates = platform.updated_cards().await;
        assert_eq!(
            updates.len(),
            2,
            "a header change alone must re-flush the card: {updates:?}"
        );
        assert!(
            updates
                .last()
                .unwrap()
                .to_string()
                .contains(crate::feishu::card::vocab::PHASE_REASONING),
            "the re-flush carries the new header: {}",
            updates.last().unwrap()
        );
    }

    /// New content must flush immediately, without waiting for the header's
    /// whole-second tick: the mutation audit (render.rs:540) found the content
    /// disjunct surviving because most tests' content changes also move the
    /// header signature.
    #[tokio::test]
    async fn render_and_flush_flushes_on_new_parts_without_a_header_tick() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let sid = "ses_content";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_content")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript =
            |text: &str| SessionTranscript::new(vec![message("a1", 1_000, vec![text_part(text)])]);

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript("第一段"),
        )
        .await;
        assert_eq!(platform.updated_cards().await.len(), 1);

        // Same second, same state, no usage: only the new text differs.
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript("第二段"),
        )
        .await;
        let updates = platform.updated_cards().await;
        assert_eq!(
            updates.len(),
            2,
            "new content must flush without waiting for the header tick: {updates:?}"
        );
        assert!(
            updates.last().unwrap().to_string().contains("第二段"),
            "the flushed card carries the new text: {}",
            updates.last().unwrap()
        );
    }

    /// A `read` tool call whose decoded output carries the text header plus one
    /// File Content (ADR-0076), the shape `read` returns for an image.
    fn read_file_part(call_id: &str, name: &str, mime: &str, bytes: &[u8]) -> Part {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let content = crate::backend::FileContent::decode(
            &format!("data:{mime};base64,{encoded}"),
            Some(mime),
            Some(name),
        )
        .expect("an inline payload is a File Content");
        Part::Tool(tool_call(
            "read",
            call_id,
            ToolStatus::Completed,
            Some(1_000),
            None,
            vec![
                crate::backend::ContentBlock::Text("Image read successfully".into()),
                crate::backend::ContentBlock::File(content),
            ],
        ))
    }

    /// [`read_file_part`] with the File Content's decoded `size` overridden — the
    /// shape of a payload past Feishu's caps, which a test cannot build as real
    /// bytes without allocating 30MB.
    fn read_file_part_sized(call_id: &str, name: &str, mime: &str, bytes: &[u8], size: u64) -> Part {
        let Part::Tool(mut call) = read_file_part(call_id, name, mime, bytes) else {
            unreachable!("read_file_part builds a tool part");
        };
        for block in &mut call.output.blocks {
            if let crate::backend::ContentBlock::File(content) = block {
                content.size = size;
            }
        }
        Part::Tool(call)
    }

    /// One `read` tool call carrying several File Contents (ADR-0076): a panel
    /// whose file list mixes images and non-images, so a test can exercise the
    /// per-content embed verdict (mime/size/dimensions), independent of the raw
    /// file index.
    fn read_files_part(call_id: &str, files: Vec<crate::backend::FileContent>) -> Part {
        let blocks: Vec<crate::backend::ContentBlock> = files
            .into_iter()
            .map(crate::backend::ContentBlock::File)
            .collect();
        Part::Tool(tool_call(
            "read",
            call_id,
            ToolStatus::Completed,
            Some(1_000),
            None,
            blocks,
        ))
    }

    /// One inline File Content for [`read_files_part`].
    fn inline_file(name: &str, mime: &str, bytes: &[u8]) -> crate::backend::FileContent {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        crate::backend::FileContent::decode(&format!("data:{mime};base64,{encoded}"), Some(mime), Some(name))
            .expect("an inline payload is a File Content")
    }

    /// Drive one render pass for `sid` with `transcript` and return it.
    async fn render(
        app: &Arc<App>,
        cards: &CardsHandle,
        sid: &str,
        transcript: &SessionTranscript,
    ) -> Option<RenderPass> {
        render_and_flush(
            cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            transcript,
        )
        .await
    }

    /// The `(mime, size)` of every image upload the mock recorded, in order.
    async fn uploaded_images(platform: &RecordingPlatform) -> Vec<(String, u64)> {
        platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::UploadImage { mime, size } => Some((mime.clone(), *size)),
                _ => None,
            })
            .collect()
    }

    /// The `(name, size)` of every file upload the mock recorded, in order.
    async fn uploaded_files(platform: &RecordingPlatform) -> Vec<(String, u64)> {
        platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::UploadFile { name, size, .. } => Some((name.clone(), *size)),
                _ => None,
            })
            .collect()
    }

    /// Every File Message the mock recorded, in order:
    /// `(target message id, msg_type, content)`.
    async fn sent_messages(platform: &RecordingPlatform) -> Vec<(String, String, serde_json::Value)> {
        platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|call| match call {
                PlatformCall::SendMessageReply {
                    message_id,
                    msg_type,
                    content,
                } => Some((message_id.clone(), msg_type.clone(), content.clone())),
                _ => None,
            })
            .collect()
    }

    /// A tool-read image renders on the card (ADR-0076): uploaded once, embedded
    /// as an `img` immediately after its panel with `title` `📎 <name>` and
    /// `preview` on, and the panel carries the `· 已内嵌` tracking line.
    #[tokio::test]
    async fn a_tool_read_image_is_uploaded_and_embedded_after_its_panel() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_shot");
        let sid = "ses_embed_image";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_embed")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let pass = render(
            &app,
            &cards,
            sid,
            &SessionTranscript::new(vec![message(
                "a1",
                1_000,
                vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
            )]),
        )
        .await;
        assert!(pass.is_some(), "the render pass must not vanish");

        assert_eq!(
            uploaded_images(&platform).await,
            vec![("image/png".to_string(), 3)],
            "exactly one upload, with the decoded size"
        );
        let card = final_card(&platform).await;
        let elements = card["body"]["elements"].as_array().unwrap();
        let panel_at = elements
            .iter()
            .position(|e| element::is(e, ElementTag::Panel))
            .expect("the read panel is on the card");
        let image = &elements[panel_at + 1];
        assert_eq!(
            element::tag(image),
            Some(ElementTag::Image),
            "the image follows the panel: {card}"
        );
        assert_eq!(image["img_key"], "img_v2_shot");
        assert_eq!(image["title"]["content"], "📎 shot.png");
        assert_eq!(image["preview"], true);
        let body = elements[panel_at]["elements"][0]["content"].as_str().unwrap();
        assert!(body.contains("已内嵌"), "the panel marks the embed: {body}");
        assert!(body.contains("📎 shot.png · image/png · 3 B"), "{body}");
    }

    /// The same bytes read twice in one Session upload once: the second render
    /// resolves the content from the process-local cache and every later PATCH
    /// reuses the key (ADR-0076).
    #[tokio::test]
    async fn reading_the_same_image_twice_uploads_once_and_reuses_the_key() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_same");
        let sid = "ses_embed_dedup";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_dedup")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let first = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
        )]);
        render(&app, &cards, sid, &first).await;

        // A second call reads the SAME bytes into the same Session.
        let second = SessionTranscript::new(vec![
            message(
                "a1",
                1_000,
                vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
            ),
            message(
                "a2",
                2_000,
                vec![read_file_part("call_read_2", "shot.png", "image/png", b"ABC")],
            ),
        ]);
        render(&app, &cards, sid, &second).await;

        assert_eq!(
            uploaded_images(&platform).await.len(),
            1,
            "identical bytes upload once"
        );
        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second read is a cache hit, not a second platform call"
        );
        let card = final_card(&platform).await;
        let images: Vec<_> = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Image))
            .collect();
        assert_eq!(images.len(), 2, "both reads show their image: {card}");
        assert!(images.iter().all(|img| img["img_key"] == "img_v2_same"));
    }

    /// The content-hash upload cache is SHARED across surfaces (#739, finding):
    /// the same image the transcript path renders from a tool's `read` output
    /// and `/cat` reopens from disk uploads ONCE. The reopen test above only
    /// proves viewer-to-viewer reuse; this pins the cross-path key space, so a
    /// re-open never re-uploads bytes a render already embedded.
    #[tokio::test]
    async fn an_image_delivered_by_a_tool_and_reopened_in_the_viewer_uploads_once() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let proj = tempfile::tempdir().unwrap();
        // A structurally real PNG: `infer` names it image/png, its IHDR is a
        // real 4×4, and BOTH paths carry exactly these bytes with the name
        // `shot.png`, so the identity (bytes, mime, name) matches exactly.
        let png = {
            let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
            bytes.extend_from_slice(&13u32.to_be_bytes());
            bytes.extend_from_slice(b"IHDR");
            bytes.extend_from_slice(&4u32.to_be_bytes());
            bytes.extend_from_slice(&4u32.to_be_bytes());
            bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
            bytes
        };
        std::fs::write(proj.path().join("shot.png"), &png).unwrap();

        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_cross_path");
        let sid = "ses_cross_path";
        let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
        seed_entry(
            &app,
            crate::config::SessionEntry {
                requester_open_id: None,
                is_group: false,
                client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                thread_key: key.clone(),
                session_id: sid.into(),
                directory: proj.path().to_string_lossy().to_string(),
                agent: None,
                model: None,
                auto_accept: false,
                topic_anchor: None,
                topic_root: None,
                variant: None,

                origin: crate::config::ThreadOrigin::Unknown,
            },
        )
        .await;
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_cross")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // Path 1: a tool's `read` output carrying the very same image content.
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", &png)],
        )]);
        render(&app, &cards, sid, &transcript).await;
        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the transcript path embeds the image"
        );

        // Path 2: `/cat` reopens the same file — same bytes, mime and name.
        send_command_in(
            &app,
            "/cat shot.png",
            key.clone(),
            "m_cat",
            crate::config::ConversationKind::P2p,
        )
        .await;

        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the same content resolved via both paths uploads exactly once"
        );
        assert_eq!(uploaded_images(&platform).await.len(), 1);
        // Both surfaces embedded it, from the one cached key: the render's card
        // and the /cat viewer card.
        let render_card = final_card(&platform).await;
        assert!(
            card_text(&render_card).contains("已内嵌"),
            "the render card: {render_card}"
        );
        let viewer_card = platform
            .replied_cards()
            .await
            .into_iter()
            .last()
            .expect("the /cat viewer card");
        assert!(
            card_text(&viewer_card).contains("已内嵌"),
            "the viewer card: {viewer_card}"
        );
        assert!(
            viewer_card.to_string().contains("img_v2_cross_path"),
            "the viewer reuses the cached image key: {viewer_card}"
        );
    }

    /// Two resolves of the SAME bytes racing on one content hash await ONE
    /// upload (ADR-0076): the cache's in-flight guard is single-flight, so a
    /// resolver that arrives while the first is still uploading blocks on the
    /// shared cell instead of missing the cache and uploading the bytes again.
    #[tokio::test]
    async fn concurrent_resolves_of_the_same_bytes_upload_once() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_single_flight");
        let sid = "ses_embed_single_flight";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_single_flight")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
        )]);

        // Park the first upload so the render's resolve is still in flight when
        // a second resolve of the same bytes arrives.
        let (entered, release) = platform.pause("upload_image", "");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The second resolver races the parked upload for the SAME content hash.
        let second = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                resolve_file_deliveries(&cards, &sid).await
            })
        };
        // Let the second task run: single-flight leaves it blocked on the
        // in-flight cell (not finished), having made no second upload call.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !second.is_finished(),
            "the second resolver must await the in-flight upload, not finish"
        );
        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second resolver must not start a second upload"
        );

        release.notify_one();
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one upload for two concurrent resolves of identical bytes"
        );
        assert_eq!(
            uploaded_images(&platform).await.len(),
            1,
            "exactly one UploadImage platform call"
        );
    }

    /// A File Content that is not an embeddable image (a PDF) is uploaded once
    /// and posted as exactly ONE File Message under the live card (#649), even
    /// for a **lobby** Session (`thread_id == chat_id`) — the reply omits
    /// `reply_in_thread`, so Feishu keeps it in the card's own container and
    /// creates no topic (ADR-0076's amendment); the panel line reads
    /// `已发送为文件消息` and no `img` is emitted. A later poll re-renders the line
    /// but never repeats the send.
    #[tokio::test]
    async fn a_non_image_file_content_is_sent_as_one_file_message() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_pdf");
        let sid = "ses_file_lobby";
        // A lobby Session: its ThreadKey's thread_id falls back to the chat_id.
        // The reply mode is Feishu's (the card's own container), never a
        // Session-mapping lookup, so the send must land here without creating a
        // topic that would fork the conversation (ADR-0076's amendment).
        seed_entry(
            &app,
            crate::config::SessionEntry {
                requester_open_id: None,
                is_group: false,
                client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
                session_id: sid.into(),
                directory: "/tmp/x".into(),
                agent: None,
                model: None,
                auto_accept: false,
                topic_anchor: None,
                topic_root: None,
                variant: None,

                origin: crate::config::ThreadOrigin::Unknown,
            },
        )
        .await;
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_lobby")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert!(
            uploaded_images(&platform).await.is_empty(),
            "a PDF is not an embeddable image"
        );
        assert_eq!(
            uploaded_files(&platform).await,
            vec![("doc.pdf".to_string(), 4)],
            "the file is uploaded once, with its decoded size"
        );
        assert_eq!(
            sent_messages(&platform).await,
            vec![(
                "om_lobby".to_string(),
                "file".to_string(),
                serde_json::json!({ "file_key": "file_v2_pdf" }),
            )],
            "exactly one File Message under the live card"
        );
        let card = final_card(&platform).await;
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| !element::is(e, ElementTag::Image)),
            "no image element: {card}"
        );
        let body = card["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            body.contains("📎 doc.pdf · application/pdf · 4 B · 已发送为文件消息"),
            "{body}"
        );

        // A later poll renders new content (forcing its PATCH) but never repeats
        // the File Message: the send is once, on the first poll the block
        // appeared, while the tracking line keeps saying it was sent.
        let second = SessionTranscript::new(vec![
            message(
                "a1",
                1_000,
                vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
            ),
            message("a2", 2_000, vec![text_part("done")]),
        ]);
        render(&app, &cards, sid, &second).await;
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "the File Message is sent on the first poll only"
        );
        assert_eq!(
            uploaded_files(&platform).await.len(),
            1,
            "the bytes are uploaded once"
        );
        let body = final_card(&platform).await["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            body.contains("已发送为文件消息"),
            "the later render keeps the line: {body}"
        );
    }

    /// A File Content past Feishu's 30MB message cap is never uploaded and never
    /// sent: it renders only `未发送` (#649).
    #[tokio::test]
    async fn an_oversize_file_content_is_never_uploaded_and_reads_undelivered() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let sid = "ses_file_oversize";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_big")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let over = crate::feishu::file::MAX_FILE_BYTES + 1;
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part_sized(
                "call_read",
                "huge.bin",
                "application/octet-stream",
                b"%PDF",
                over,
            )],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert!(
            uploaded_files(&platform).await.is_empty(),
            "an over-cap file is never uploaded"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "an over-cap file is never sent"
        );
        let body = final_card(&platform).await["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(body.contains("· 未发送"), "{body}");
    }

    /// The ladder's first rung (#649): an embed upload that fails degrades to a
    /// File Message, so the image is still delivered — as a file — and the Turn
    /// is never failed.
    #[tokio::test]
    async fn an_embed_upload_failure_degrades_to_a_file_message() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_degraded");
        platform
            .fail_upload_image_count
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let sid = "ses_embed_degrade";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_degrade")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
        )]);

        let pass = render(&app, &cards, sid, &transcript).await;
        assert!(pass.is_some(), "a failed embed upload never fails the Turn");
        assert!(
            uploaded_images(&platform).await.is_empty(),
            "the failed embed upload records nothing"
        );
        assert_eq!(
            uploaded_files(&platform).await,
            vec![("shot.png".to_string(), 3)],
            "the image's bytes are uploaded as a file instead"
        );
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "exactly one File Message"
        );
        let card = final_card(&platform).await;
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| !element::is(e, ElementTag::Image)),
            "no embed without a key: {card}"
        );
        let body = card["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(
            body.contains("📎 shot.png · image/png · 3 B · 已发送为文件消息"),
            "{body}"
        );
    }

    /// A failed embed upload SETTLES the cell as "not embeddable" (ADR-0076
    /// review, B1): a concurrent resolver that lost the single-flight race must
    /// read the same verdict instead of re-running the upload and succeeding —
    /// otherwise the same bytes would be both embedded and sent as a File
    /// Message. The failed attempt is parked so the waiter is provably blocked
    /// on it when it fails.
    #[tokio::test]
    async fn a_failed_embed_upload_settles_the_cell_for_every_waiter() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_race");
        platform.given_file_key("file_v2_race");
        platform
            .fail_upload_image_count
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let sid = "ses_embed_fail_race";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_race")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
        )]);

        // Park the failing embed upload so a second resolver is provably waiting
        // on the shared cell when the first attempt fails.
        let (entered, release) = platform.pause("upload_image", "");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        let second = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                resolve_file_deliveries(&cards, &sid).await
            })
        };
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !second.is_finished(),
            "the waiter must await the in-flight embed upload, not finish"
        );

        release.notify_one();
        first.await.unwrap();
        second.await.unwrap();

        // ONE verdict: the failure settled the cell, so the waiter never re-ran
        // the upload — the bytes are not both embedded and sent.
        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the failed embed upload is attempted exactly once"
        );
        assert!(
            uploaded_images(&platform).await.is_empty(),
            "a failed embed never embeds"
        );
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "exactly one File Message, never one per resolver"
        );
        let card = final_card(&platform).await;
        assert!(
            card["body"]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| !element::is(e, ElementTag::Image)),
            "no image is embedded: {card}"
        );
        let body = card["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(body.contains("已发送为文件消息"), "{body}");
    }

    /// The ladder's last rung (#649): a File Message whose send fails degrades
    /// to `未发送`, best-effort — the card is built intact and the Turn is not
    /// failed.
    #[tokio::test]
    async fn a_file_message_send_failure_degrades_to_undelivered() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform
            .fail_send_message_count
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let sid = "ses_file_send_fail";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_send_fail")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        let pass = render(&app, &cards, sid, &transcript).await;
        assert!(pass.is_some(), "a failed send never fails the Turn");
        assert_eq!(
            uploaded_files(&platform).await.len(),
            1,
            "the file still uploads before the send is attempted"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "the failed send records nothing"
        );
        let body = final_card(&platform).await["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(body.contains("· 未发送"), "{body}");
    }

    /// Identical bytes read by two calls upload once and post exactly ONE File
    /// Message (ADR-0076/#649): the content hash dedups both, so a turn reading
    /// the same file twice does not spam the thread.
    #[tokio::test]
    async fn identical_file_bytes_upload_and_send_once() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_same");
        let sid = "ses_file_dedup";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_file_dedup")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![
                read_file_part("call_read_1", "doc.pdf", "application/pdf", b"%PDF"),
                read_file_part("call_read_2", "doc.pdf", "application/pdf", b"%PDF"),
            ],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert_eq!(
            uploaded_files(&platform).await.len(),
            1,
            "identical bytes upload once"
        );
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "identical bytes post exactly one File Message"
        );
        let card = final_card(&platform).await;
        let lines = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Panel))
            .filter(|e| {
                e["elements"][0]["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("已发送为文件消息"))
            })
            .count();
        assert_eq!(lines, 2, "both panels show the sent line: {card}");
    }

    /// A user message's File Content is never delivered as a File Message
    /// (ADR-0076, #648): it is record-only, so the render path uploads and sends
    /// nothing for it.
    #[tokio::test]
    async fn a_user_file_part_is_never_sent_as_a_file_message() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        let sid = "ses_user_file";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_user_file")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let content = crate::backend::FileContent::decode(
            "data:application/pdf;base64,JVBERi0=",
            Some("application/pdf"),
            Some("secret.pdf"),
        )
        .expect("an inline payload is a File Content");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "u1",
                MessageRole::User,
                Some(0),
                vec![text_part("看看这个"), Part::File(content)],
            ),
            message("a1", 100, vec![text_part("看到了")]),
        ]);
        render(&app, &cards, sid, &transcript).await;

        assert!(
            uploaded_files(&platform).await.is_empty(),
            "a user message's file is never uploaded"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "a user message's file is never sent as a File Message"
        );
        let card = final_card(&platform).await.to_string();
        assert!(
            !card.contains("已发送为文件消息"),
            "the live card records no delivery for a user file: {card}"
        );
    }

    /// Two concurrent resolves of one non-image content make exactly ONE File
    /// Message send (#649, ADR-0076): the once-guard is single-flight, so a
    /// resolver arriving while the first's send is in flight awaits the shared
    /// cell instead of missing the guard and posting a duplicate.
    #[tokio::test]
    async fn concurrent_resolves_send_one_file_message() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_single_flight");
        let sid = "ses_file_single_flight";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_file_single")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        // Park the first File Message send so the second resolve races the
        // once-guard while the first is still in flight.
        let (entered, release) = platform.pause("send_message", "om_file_single");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The second resolver races the parked send for the SAME key.
        let second = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                resolve_file_deliveries(&cards, &sid).await
            })
        };
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(
            !second.is_finished(),
            "the second resolver must await the in-flight send, not finish"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "no File Message is recorded while the first send is in flight"
        );

        release.notify_one();
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "one File Message for two concurrent resolves of the same content"
        );
        assert_eq!(
            uploaded_files(&platform).await.len(),
            1,
            "one upload for two concurrent resolves of the same content"
        );
    }

    /// A panel replaced while the File Message upload is in flight must not
    /// deliver the OLD file (#649): the resolver re-validates the live panel's
    /// content hash BEFORE sending — exactly the check the later setter applies
    /// — so the stale send is skipped.
    #[tokio::test]
    async fn a_panel_replaced_mid_upload_never_sends_the_stale_file() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_stale");
        let sid = "ses_file_stale";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_stale")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        // Park the upload so the panel can be replaced while it is in flight.
        let (entered, release) = platform.pause("upload_file", "");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The transcript re-read replaced the panel's file (same call, same
        // index, different bytes) while the upload was in flight.
        {
            let mut card = cards.card(sid).await.expect("the live card exists");
            card.acc.push_tool(
                "call_read",
                ToolPanel::for_test_with_files("read", &[("other.bin", b"OTHER")]),
            );
        }

        release.notify_one();
        first.await.unwrap();

        assert_eq!(
            uploaded_files(&platform).await.len(),
            1,
            "the stale file still uploads (the upload was already in flight)"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "the replaced panel's old file is never sent as a File Message"
        );
    }

    /// A panel replaced while the File Message send is PARKED must not attach
    /// the delivery or force a flush (#649, review N7): the send itself already
    /// went out — the residual check→send window the check site documents and
    /// accepts — but the status is attached only if the panel still matches when
    /// the send returns, so the replaced panel keeps its bare line and the pass
    /// reports no change (so it owes no PATCH for a file the card no longer
    /// shows). The resolve is driven directly so its `changed` verdict is the
    /// observable — the very bit that would force a flush.
    #[tokio::test]
    async fn a_panel_replaced_mid_send_never_attaches_the_delivery() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_mid_send");
        let sid = "ses_file_mid_send";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_mid_send")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // The card already carries a read panel with an unresolved PDF, so the
        // resolve below is the ONLY thing a pass would act on.
        let Part::Tool(call) = read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF") else {
            unreachable!("read_file_part builds a tool part");
        };
        {
            let mut card = cards.card(sid).await.expect("the live card exists");
            card.acc.push_tool("call_read", ToolPanel::new(call));
        }

        // Park the File Message SEND so the panel can be replaced after the
        // send left but before it returns.
        let (entered, release) = platform.pause("send_message", "om_mid_send");
        let resolving = {
            let cards = cards.clone();
            let sid = sid.to_string();
            tokio::spawn(async move { resolve_file_deliveries(&cards, &sid).await })
        };
        entered.notified().await;

        // The transcript re-read replaced the panel's file (same call, same
        // index, different bytes) while the send was parked.
        {
            let mut card = cards.card(sid).await.expect("the live card exists");
            card.acc.push_tool(
                "call_read",
                ToolPanel::for_test_with_files("read", &[("other.bin", b"OTHER")]),
            );
        }

        release.notify_one();
        let changed = resolving.await.unwrap();

        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "the parked send went out (the accepted residual window)"
        );
        assert!(
            !changed,
            "the replaced panel's delivery is not attached, so the pass owes no flush"
        );
        let card = cards.card(sid).await.unwrap();
        let panel = card.acc.tools().get("call_read").unwrap();
        assert_eq!(
            panel.files()[0].delivery,
            FileDelivery::Unresolved,
            "the replaced panel is never marked delivered"
        );
    }

    /// The File Message once-guard is bounded (#649): past the cap the oldest
    /// `(session_id, hash)` entry is evicted, so a long-running bot does not
    /// accumulate one entry per file it ever sent. An evicted entry may resend,
    /// which ADR-0076 accepts.
    #[tokio::test]
    async fn file_message_guard_evicts_the_oldest_past_the_cap() {
        let sends: FileMessageSends = Arc::new(tokio::sync::Mutex::new(indexmap::IndexMap::new()));
        for i in 0..FILE_MESSAGE_SENDS_CAP {
            file_message_cell(&sends, (format!("ses_{i}"), i as u64)).await;
        }
        assert_eq!(
            sends.lock().await.len(),
            FILE_MESSAGE_SENDS_CAP,
            "the guard holds the cap"
        );
        assert!(sends.lock().await.contains_key(&("ses_0".to_string(), 0)));

        // One more distinct key evicts the oldest and keeps the size bounded.
        file_message_cell(&sends, ("ses_new".to_string(), 9_999)).await;
        let sends = sends.lock().await;
        assert_eq!(sends.len(), FILE_MESSAGE_SENDS_CAP, "the guard stays bounded");
        assert!(
            !sends.contains_key(&("ses_0".to_string(), 0)),
            "the oldest entry is evicted first"
        );
        assert!(sends.contains_key(&("ses_1".to_string(), 1)), "the rest stay");
        assert!(sends.contains_key(&("ses_new".to_string(), 9_999)));
    }

    /// The per-content-key upload caches are bounded (ADR-0076 review, N4):
    /// past the cap the oldest IDLE key is evicted, so a long-running bot does
    /// not accumulate one entry per file it ever rendered. A re-upload after
    /// eviction is harmless (the ADR accepts it), so plain oldest-first eviction
    /// of idle entries is enough — but an entry a resolver still HOLDS is never
    /// dropped, mirroring the once-guard's idle rule (a re-created in-flight cell
    /// could re-open B1's embedded-and-sent split).
    #[tokio::test]
    async fn the_content_cache_evicts_the_oldest_idle_past_the_cap() {
        let cache: ContentCellCache<Option<String>> =
            Arc::new(tokio::sync::Mutex::new(indexmap::IndexMap::new()));
        // The OLDEST entry is one a resolver is still holding (its hold is kept
        // alive by `_held`); the rest are settled and idle.
        let _held = content_cell(&cache, u64::MAX).await;
        for i in 0..(CONTENT_CACHE_CAP - 1) {
            let cell = content_cell(&cache, i as u64).await;
            cell.cell().set(Some(format!("k{i}"))).unwrap();
        }
        assert_eq!(
            cache.lock().await.len(),
            CONTENT_CACHE_CAP,
            "the cache holds the cap"
        );

        content_cell(&cache, 9_999).await;
        let cache = cache.lock().await;
        assert_eq!(cache.len(), CONTENT_CACHE_CAP, "the cache stays bounded");
        assert!(!cache.contains_key(&0), "the oldest idle entry is evicted first");
        assert!(cache.contains_key(&1), "the rest stay");
        assert!(
            cache.contains_key(&u64::MAX),
            "the oldest held entry survives eviction"
        );
        assert!(cache.contains_key(&9_999));
    }

    /// The content cache trims back to its cap on insertion (ADR-0076 review
    /// round 2): a batch of distinct insertions while none are settled can grow
    /// it past [`CONTENT_CACHE_CAP`], and evicting only one per later insertion
    /// would leave it permanently oversized. The next insertion after the batch's
    /// holds drop evicts idle entries until the map is back at the cap.
    #[tokio::test]
    async fn the_content_cache_trims_back_to_the_cap_after_a_batch() {
        let cache: ContentCellCache<Option<String>> =
            Arc::new(tokio::sync::Mutex::new(indexmap::IndexMap::new()));
        // A batch of insertions, every cell still held (none settled): each
        // insertion is allowed to push the map past the cap rather than drop a
        // held cell.
        let mut holds = Vec::new();
        for i in 0..(CONTENT_CACHE_CAP + 5) {
            holds.push(content_cell(&cache, i as u64).await);
        }
        assert_eq!(
            cache.lock().await.len(),
            CONTENT_CACHE_CAP + 5,
            "held entries push the map past the cap temporarily"
        );

        // Holds drop; the next insertion trims idle entries until at/under the
        // cap (not just one).
        drop(holds);
        content_cell(&cache, 9_999).await;
        let cache = cache.lock().await;
        assert_eq!(
            cache.len(),
            CONTENT_CACHE_CAP,
            "the map comes back down to the cap"
        );
        assert!(cache.contains_key(&9_999), "the new key is kept");
        assert!(!cache.contains_key(&0), "the oldest idle entries are trimmed");
    }

    /// The resolve path trims both content caches on EVERY exit — a cancelled
    /// resolve included (ADR-0076 review round 4). A batch of held insertions
    /// can push a cache past [`CONTENT_CACHE_CAP`], and [`content_cell`]'s own
    /// insertion trim only reclaims idle entries on the NEXT insert; the resolve
    /// path's drop-guard trims when it leaves the scope, so cancelling a resolve
    /// mid-batch can no longer leave the cache oversized. This drives the
    /// production call site ([`resolve_file_deliveries`], through a render)
    /// rather than the trim helper.
    ///
    /// It covers both caches (the image embed cache AND the File-upload cache,
    /// reached by a non-embeddable PDF in the same batch) on the uncontended
    /// synchronous trim path — and then a contended lock, where the synchronous
    /// trim cannot run and the guard must fall back to the spawned async trim.
    #[tokio::test]
    async fn a_cancelled_resolve_trims_the_content_caches() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_cancel");
        platform.given_file_key("file_v2_cancel");
        let sid = "ses_cancel_trim";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_cancel")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // Hold BOTH caches at their cap with cells the TEST owns, so the
        // resolve's own insertions cannot evict them and each map must grow past
        // the cap while the resolve is in flight. Distinct hash ranges keep the
        // two caches' filler keys from colliding with a real content hash.
        let mut held = Vec::new();
        for i in 0..CONTENT_CACHE_CAP {
            held.push(content_cell(&cards.file_images, i as u64).await);
            held.push(content_cell(&cards.file_uploads, (1u64 << 63) + i as u64).await);
        }
        assert_eq!(
            cards.file_images.lock().await.len(),
            CONTENT_CACHE_CAP,
            "the image cache is at its cap"
        );
        assert_eq!(
            cards.file_uploads.lock().await.len(),
            CONTENT_CACHE_CAP,
            "the file-upload cache is at its cap"
        );

        // One embeddable image (the image cache) and one non-embeddable PDF (the
        // File-upload cache) in the same batch: the image parks on its upload, so
        // the batch is still in flight when it is cancelled, with BOTH caches
        // pushed past the cap.
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![
                read_file_part("call_read", "shot.png", "image/png", b"ABC"),
                read_file_part("call_pdf", "doc.pdf", "application/pdf", b"%PDF"),
            ],
        )]);
        // Park the resolve on its image upload, so it is in flight holding its
        // own cache cell.
        let (entered, _release) = platform.pause("upload_image", "");
        let resolve = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await
            })
        };
        entered.notified().await;
        assert!(
            cards.file_images.lock().await.len() > CONTENT_CACHE_CAP,
            "the in-flight resolve pushed the image cache past the cap"
        );
        assert!(
            cards.file_uploads.lock().await.len() > CONTENT_CACHE_CAP,
            "the in-flight resolve pushed the file-upload cache past the cap"
        );

        // Cancel the resolve mid-batch; its drop-guard trims BOTH caches on the
        // way out, uncontended.
        resolve.abort();
        let _ = resolve.await;
        assert_eq!(
            cards.file_images.lock().await.len(),
            CONTENT_CACHE_CAP,
            "the cancelled resolve trimmed the image cache back to the cap"
        );
        assert_eq!(
            cards.file_uploads.lock().await.len(),
            CONTENT_CACHE_CAP,
            "the cancelled resolve trimmed the file-upload cache back to the cap"
        );

        // A second pass with the image cache lock CONTENDED when the guard drops
        // (another resolver inside `content_cell`'s brief await-free window): the
        // synchronous `try_lock` cannot run, so the guard must fall back to the
        // spawned async trim rather than skip the trim. The panel's deliveries
        // were never attached (the resolve was cancelled), so a re-render
        // re-resolves the same batch.
        let (entered, _release) = platform.pause("upload_image", "");
        let resolve = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await
            })
        };
        entered.notified().await;
        assert!(
            cards.file_images.lock().await.len() > CONTENT_CACHE_CAP,
            "the re-resolve pushed the image cache past the cap again"
        );

        // Hold the image cache lock across the guard drop. The resolve is parked
        // on its upload (past its own `content_cell`), so this lock is free.
        let contended = cards.file_images.lock().await;
        resolve.abort();
        let _ = resolve.await;
        // The synchronous trim could not take the contended lock, so the cache
        // is still oversized and the trim was handed to the spawned fallback.
        assert!(
            contended.len() > CONTENT_CACHE_CAP,
            "a contended lock must not skip the trim — it is deferred, not dropped"
        );
        drop(contended);

        // Release the lock: the spawned async trim now runs and brings the cache
        // back to the cap.
        let mut trimmed = false;
        for _ in 0..1_000 {
            if cards.file_images.lock().await.len() == CONTENT_CACHE_CAP {
                trimmed = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            trimmed,
            "the spawned async trim brought the image cache back to the cap"
        );

        // The test's own held cells survive — idle-only eviction never drops a
        // held cell.
        drop(held);
    }

    /// The content identity covers the mime and the name, not just the bytes
    /// (ADR-0076 review, N1): identical bytes first seen as `image/png` must not
    /// share a cache verdict with the same bytes as `image/jpeg`, and a reused
    /// file key must not carry another name's. Removing the mime/name from the
    /// hash would silently merge two distinct contents.
    #[test]
    fn identical_bytes_with_a_different_identity_are_separate_cache_keys() {
        let content = |name: &str, mime: &str| {
            crate::backend::FileContent::decode(&format!("data:{mime};base64,QUJD"), Some(mime), Some(name))
                .expect("an inline payload is a File Content")
        };
        let bytes = b"ABC";
        let base = content("a.png", "image/png");
        assert_eq!(
            file_content_hash(&base, bytes),
            file_content_hash(&content("a.png", "image/png"), bytes),
            "the same bytes, mime and name are one identity"
        );
        assert_ne!(
            file_content_hash(&base, bytes),
            file_content_hash(&content("b.png", "image/png"), bytes),
            "the name is part of the identity"
        );
        assert_ne!(
            file_content_hash(&base, bytes),
            file_content_hash(&content("a.png", "image/jpeg"), bytes),
            "the mime is part of the identity"
        );
    }

    /// The identity's mime/name coverage reaches the resolver (ADR-0076 review,
    /// N1): identical bytes with a different name or mime are distinct cache
    /// entries, so each uploads on its own instead of one cache hit serving both.
    #[tokio::test]
    async fn identical_bytes_with_a_different_identity_upload_separately() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_identity");
        let sid = "ses_identity";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_identity")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // Identical bytes: one with a different name, one with a different mime.
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![
                read_file_part("call_name", "a.png", "image/png", b"ABC"),
                read_file_part("call_name_2", "b.png", "image/png", b"ABC"),
                read_file_part("call_mime", "a.png", "image/jpeg", b"ABC"),
            ],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            3,
            "a different mime/name is a different identity, never a cache hit"
        );
        assert_eq!(uploaded_images(&platform).await.len(), 3);
    }

    /// Distinct contents resolve CONCURRENTLY (ADR-0076 review, N2): the resolver
    /// runs every file's upload as independent async work (`join_all`), so a slow
    /// first file does not serialize the second. Parking the first upload and
    /// observing the second start proves the two are not sequential — a
    /// reverted, sequential resolver would leave the second upload unstarted
    /// until the first was released.
    #[tokio::test]
    async fn distinct_contents_resolve_concurrently() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_concurrent");
        let sid = "ses_concurrent";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_concurrent")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![
                read_file_part("call_a", "a.png", "image/png", b"AAA"),
                read_file_part("call_b", "b.png", "image/png", b"BBB"),
            ],
        )]);

        // Park the FIRST upload; the second distinct content must start its own
        // upload without awaiting the first.
        let (entered, release) = platform.pause("upload_image", "");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await
            })
        };
        entered.notified().await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            platform
                .upload_image_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the second content's upload starts while the first is parked"
        );

        release.notify_one();
        first.await.unwrap();
        assert_eq!(uploaded_images(&platform).await.len(), 2);
    }

    /// A panel with more supported images than the old 20-image bound embeds
    /// EVERY one of them (ADR-0076 review round 4): each is uploaded and
    /// embedded, none is degraded to a File Message, and every tracking line
    /// reads `已内嵌`. The per-panel image cap is gone, so the render is exactly
    /// what the content's intrinsic embeddability resolves to.
    #[tokio::test]
    async fn a_panel_embeds_every_image_past_the_old_bound() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_many");
        let sid = "ses_many_images";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_many")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // 25 distinct images — past the old 20-image panel bound.
        let total: usize = 25;
        let files: Vec<_> = (0..total)
            .map(|i| {
                inline_file(
                    &format!("shot_{i}.png"),
                    "image/png",
                    format!("IMG{i}").as_bytes(),
                )
            })
            .collect();
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_files_part("call_read", files)],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert_eq!(
            uploaded_images(&platform).await.len(),
            total,
            "every supported image is uploaded as an image"
        );
        assert!(
            uploaded_files(&platform).await.is_empty(),
            "no supported image is uploaded as a file"
        );
        assert!(
            sent_messages(&platform).await.is_empty(),
            "no File Message for a supported image"
        );
        let card = final_card(&platform).await;
        let images = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Image))
            .count();
        assert_eq!(images, total, "every image renders an img: {card}");
        let body = card["body"]["elements"][0]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            body.matches("已内嵌").count(),
            total,
            "every image claims 已内嵌: {body}"
        );
        assert!(
            !body.contains("已发送为文件消息"),
            "nothing is sent as a file: {body}"
        );
    }

    /// The embed verdict is the content's INTRINSIC embeddability (ADR-0076
    /// review round 4): the same content read by two different panels is
    /// embedded in BOTH — one upload, and every occurrence renders its own `img`
    /// with the shared key — and is never sent as a File Message. It holds within
    /// one render and across successive polls (a later poll adding a third panel
    /// showing the same content still embeds it, reusing the cached key), so the
    /// split the old per-panel image bound allowed cannot happen.
    #[tokio::test]
    async fn the_same_content_in_two_panels_is_embedded_in_both() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_shared");
        let sid = "ses_shared_embed";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_shared")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // The shared content: one image read by several panels.
        let shared = inline_file("shared.png", "image/png", b"SHARED");
        let alone = read_files_part("call_alone", vec![shared.clone()]);
        // A panel with many distinct images ahead of the shared one — past the
        // old 20-image bound — so the old ranking would have degraded it.
        let mut many: Vec<_> = (0..25)
            .map(|i| {
                inline_file(
                    &format!("fill_{i}.png"),
                    "image/png",
                    format!("FILL{i}").as_bytes(),
                )
            })
            .collect();
        many.push(shared.clone());
        let crowd = read_files_part("call_crowd", many);
        let transcript =
            SessionTranscript::new(vec![message("a1", 1_000, vec![alone.clone(), crowd.clone()])]);
        render(&app, &cards, sid, &transcript).await;

        // 25 fillers + the shared content = 26 distinct images, each uploaded
        // once; nothing goes to the File Message path.
        assert_eq!(
            uploaded_images(&platform).await.len(),
            26,
            "every supported image is uploaded as an image"
        );
        assert!(
            uploaded_files(&platform).await.is_empty(),
            "no supported image is uploaded as a file"
        );
        assert!(sent_messages(&platform).await.is_empty(), "no File Message");
        let card = final_card(&platform).await;
        let imgs = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Image))
            .count();
        assert_eq!(
            imgs, 27,
            "both occurrences of the shared content render an img: {card}"
        );
        let rendered = card.to_string();
        assert_eq!(
            rendered.matches("已内嵌").count(),
            27,
            "every occurrence claims 已内嵌: {rendered}"
        );
        assert!(
            !rendered.contains("已发送为文件消息"),
            "nothing was sent as a file: {rendered}"
        );

        // A later poll adds a third panel showing the same content: it embeds
        // again (reusing the cached key), still with no File Message.
        let second = SessionTranscript::new(vec![
            message("a1", 1_000, vec![alone, crowd]),
            message("a2", 2_000, vec![read_files_part("call_later", vec![shared])]),
        ]);
        render(&app, &cards, sid, &second).await;
        assert_eq!(
            uploaded_images(&platform).await.len(),
            26,
            "the shared image is not re-uploaded"
        );
        assert!(sent_messages(&platform).await.is_empty(), "still no File Message");
        let card = final_card(&platform).await;
        let imgs = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Image))
            .count();
        assert_eq!(imgs, 28, "the later panel embeds the shared content too: {card}");
    }

    /// A non-image among many images takes the File Message path without
    /// affecting any image (ADR-0076 review round 4): the embed verdict is the
    /// content's own mime/size/dimensions, so a PDF in the middle of a panel
    /// neither consumes an image slot nor pushes an image to a File Message —
    /// every image around it is embedded.
    #[tokio::test]
    async fn a_non_image_among_many_images_still_goes_to_a_file_message() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_image_key("img_v2_around_pdf");
        platform.given_file_key("file_v2_around_pdf");
        let sid = "ses_non_image_among_images";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_among")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        // 25 images, a PDF in the middle, then one more image: the images all
        // embed, the PDF is the only File Message.
        let mut files: Vec<_> = (0..25)
            .map(|i| {
                inline_file(
                    &format!("shot_{i}.png"),
                    "image/png",
                    format!("IMG{i}").as_bytes(),
                )
            })
            .collect();
        files.push(inline_file("doc.pdf", "application/pdf", b"%PDF"));
        files.push(inline_file("late.png", "image/png", b"LATE"));
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_files_part("call_read", files)],
        )]);
        render(&app, &cards, sid, &transcript).await;

        assert_eq!(
            uploaded_images(&platform).await.len(),
            26,
            "every image is embed-resolved"
        );
        assert_eq!(
            uploaded_files(&platform).await,
            vec![("doc.pdf".to_string(), 4)],
            "the non-image is the only file uploaded"
        );
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "the non-image is the only File Message"
        );
        let card = final_card(&platform).await;
        let imgs = card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| element::is(e, ElementTag::Image))
            .count();
        assert_eq!(imgs, 26, "every image renders: {card}");
        let rendered = card.to_string();
        assert_eq!(rendered.matches("已内嵌").count(), 26, "{rendered}");
        assert_eq!(
            rendered.matches("已发送为文件消息").count(),
            1,
            "only the non-image is tracked as a file: {rendered}"
        );
    }

    /// Content-cache eviction skips a cell a resolver still holds (ADR-0076
    /// review round 2): a resolver proceeding from a cached `None` (here an
    /// embeddable image whose embed upload failed) into the File Message send
    /// holds its image cell, so under cache pressure a second resolver of the
    /// same content cannot create a fresh cell, retry the cleared embed upload,
    /// and embed while the first sends — the embedded-and-sent split B1 closed.
    #[tokio::test]
    async fn content_cache_eviction_skips_a_cell_a_resolver_still_holds() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_held");
        // The embeddable image's embed upload fails, so the resolver caches a
        // `None` verdict and proceeds into the File Message path.
        platform
            .fail_upload_image_count
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let sid = "ses_cache_held";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_held")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "shot.png", "image/png", b"ABC")],
        )]);

        // Park the File Message send: the resolver's image-cell hold is alive
        // while it proceeds from the cached `None` into the send.
        let (entered, release) = platform.pause("send_message", "om_held");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await
            })
        };
        entered.notified().await;

        let held_hash = {
            let content = crate::backend::FileContent::decode(
                "data:image/png;base64,QUJD",
                Some("image/png"),
                Some("shot.png"),
            )
            .expect("an inline payload is a File Content");
            file_content_hash(&content, b"ABC")
        };
        assert!(
            cards.file_images.lock().await.contains_key(&held_hash),
            "the resolver's image cell is in the cache while it is held"
        );

        // Fill the cache to its cap with idle entries, then insert one more: the
        // held cell (the oldest) must survive, the oldest idle one is evicted.
        for i in 0..(CONTENT_CACHE_CAP - 1) {
            let cell = content_cell(&cards.file_images, 1_000_000 + i as u64).await;
            cell.cell().set(Some(format!("k{i}"))).unwrap();
        }
        assert_eq!(cards.file_images.lock().await.len(), CONTENT_CACHE_CAP);
        content_cell(&cards.file_images, 9_999_999).await;

        {
            let cache = cards.file_images.lock().await;
            assert_eq!(cache.len(), CONTENT_CACHE_CAP, "the cache stays bounded");
            assert!(cache.contains_key(&held_hash), "the held cell survives eviction");
            assert!(
                !cache.contains_key(&1_000_000),
                "the oldest idle cell is evicted instead"
            );
        }

        release.notify_one();
        first.await.unwrap();
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "the held resolver still sends exactly one File Message"
        );
    }

    /// Eviction never drops a key whose File Message send is in flight (#649):
    /// with the guard at its cap and the oldest key's send parked in the
    /// platform, inserting a new key evicts the next-oldest IDLE entry instead
    /// of the in-flight one. Were the in-flight key dropped, a concurrent
    /// resolver of that key would create a NEW cell and post a duplicate File
    /// Message, breaking "exactly one File Message per (session, hash)".
    #[tokio::test]
    async fn file_message_guard_eviction_skips_an_in_flight_send() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_in_flight");
        let sid = "ses_file_in_flight";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_in_flight")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        // Park the File Message send: the key's entry is now held (in flight).
        let (entered, release) = platform.pause("send_message", "om_in_flight");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The parked key is the OLDEST guard entry. Fill the guard to its cap
        // with idle entries, then insert one more: the eviction must skip the
        // in-flight key and take the next-oldest idle one.
        let in_flight_key = (sid.to_string(), {
            let content = crate::backend::FileContent::decode(
                "data:application/pdf;base64,JVBERg==",
                Some("application/pdf"),
                Some("doc.pdf"),
            )
            .expect("an inline payload is a File Content");
            file_content_hash(&content, b"%PDF")
        });
        let sends = &cards.file_messages_sent;
        assert!(
            sends.lock().await.contains_key(&in_flight_key),
            "the parked send's key is in the guard"
        );
        for i in 0..(FILE_MESSAGE_SENDS_CAP - 1) {
            file_message_cell(sends, (format!("ses_fill_{i}"), i as u64)).await;
        }
        assert_eq!(
            sends.lock().await.len(),
            FILE_MESSAGE_SENDS_CAP,
            "the guard is at its cap"
        );
        file_message_cell(sends, ("ses_overflow".to_string(), 7)).await;

        {
            let sends = sends.lock().await;
            assert!(
                sends.contains_key(&in_flight_key),
                "the in-flight key survives eviction"
            );
            assert!(
                !sends.contains_key(&("ses_fill_0".to_string(), 0)),
                "the oldest IDLE entry is evicted instead"
            );
            assert!(sends.contains_key(&("ses_overflow".to_string(), 7)));
        }

        release.notify_one();
        first.await.unwrap();
        assert_eq!(
            sent_messages(&platform).await.len(),
            1,
            "the in-flight key still sends exactly one File Message"
        );
    }

    /// The File Message's reply target is captured from the SAME cards-lock
    /// critical section as the live-panel revalidation (#649): a card re-pointed
    /// to a new message id while the upload is in flight gets the File Message
    /// replied under its NEW id, not the stale one the resolve started with.
    #[tokio::test]
    async fn a_file_message_replies_under_the_live_cards_current_id() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_v2_repoint");
        let sid = "ses_file_repoint";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_before")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        // Park the upload so the live card can be re-pointed while it is in
        // flight (the resolve captured the target BEFORE the upload only in the
        // old, un-tightened code).
        let (entered, release) = platform.pause("upload_file", "");
        let first = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The live card is re-pointed (a split / re-adopt) mid-upload; its panel
        // still holds the file, so the send proceeds.
        {
            let mut card = cards.card(sid).await.expect("the live card exists");
            card.repoint("om_after");
        }

        release.notify_one();
        first.await.unwrap();

        assert_eq!(
            sent_messages(&platform).await,
            vec![(
                "om_after".to_string(),
                "file".to_string(),
                serde_json::json!({ "file_key": "file_v2_repoint" }),
            )],
            "the File Message replies under the live card's CURRENT id"
        );
    }

    /// Criterion 3 (spec #501, ticket #504): on the LIVE render path one typed
    /// liveness change owes exactly one card PATCH — the seeded card's header
    /// is frozen, so the count is the ledger's own — while the activity age's
    /// seconds inside a rendered minute owe none. The fragment's clock sits
    /// half a minute back, far from a minute boundary, so the window cannot
    /// cross one.
    #[tokio::test]
    async fn render_and_flush_flushes_once_on_a_typed_liveness_change_and_never_on_age_seconds() {
        let _wd = test_work_dir();
        let now = jiff::Timestamp::now().as_millisecond();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        backend
            .given_transcript_after_build("ses_call_sub", vec![child_running_tool(now - 30_000, "bash")])
            .await;
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_ledger_flush";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_ledger_flush")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        // The phase timer is a live card's per-second header tick; freezing it
        // keeps every PATCH counted below the ledger's own.
        Turn::clear_phase(&cards, sid).await;

        let transcript = SessionTranscript::default().with_background_tasks(vec![BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_call_sub".into()),
            started_at: Some(now - 30_000),
            ..Default::default()
        }]);
        let render = async || {
            let _ = render_and_flush(
                &cards,
                &app.sessions_handle(),
                &app.client,
                &app.requests_handle(),
                sid,
                &transcript,
            )
            .await;
        };

        // The row arrives with its child's fragment: one PATCH.
        render().await;
        assert_eq!(
            platform.updated_cards().await.len(),
            1,
            "the row's arrival flushes once"
        );
        // The same read again: the fragment's age ticked a second inside its
        // rendered minute — the ledger owes nothing, and nothing else moved.
        render().await;
        assert_eq!(
            platform.updated_cards().await.len(),
            1,
            "same-minute age seconds owe no PATCH"
        );

        // The child switches tools: one typed change, exactly one PATCH.
        backend
            .given_transcript_after_build("ses_call_sub", vec![child_running_tool(now - 30_000, "edit")])
            .await;
        render().await;
        let updates = platform.updated_cards().await;
        assert_eq!(
            updates.len(),
            2,
            "one typed liveness change owes exactly one PATCH: {updates:?}"
        );
        assert!(
            card_text(updates.last().unwrap()).contains("· edit "),
            "the PATCH carries the new fragment: {}",
            updates.last().unwrap()
        );

        // The new fragment's seconds tick on inside its minute: no PATCH.
        render().await;
        assert_eq!(
            platform.updated_cards().await.len(),
            2,
            "the typed change's own age seconds owe none"
        );
    }

    /// Issue #917 (live path): a card rendering an unanswered free-text answer
    /// field is not repainted by the render poll's ticks. The only per-second
    /// cause on a live card is the header's phase timer, and a live block
    /// awaiting the Host replaces that header with a static title — so
    /// nothing owes a PATCH while the Host types. The first half measures
    /// the tick WITHOUT the block (the aliveness contract, ADR-0014), which is
    /// what proves the tick was live when the block arrived.
    #[tokio::test]
    async fn a_card_awaiting_a_typed_answer_is_not_repainted_by_render_ticks() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_typed";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_typed")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("继续")],
            ),
            message("msg_a", 2_000, vec![text_part("在做。")]),
        ]);
        let render = async || {
            let _ = render_and_flush(
                &cards,
                &app.sessions_handle(),
                &app.client,
                &app.requests_handle(),
                sid,
                &transcript,
            )
            .await;
        };

        render().await;
        let after_content = platform.updated_cards().await.len();
        assert!(after_content > 0, "the first render sends the card");
        // The phase timer ticks: a live card proves it is alive once a second.
        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        render().await;
        assert_eq!(
            platform.updated_cards().await.len(),
            after_content + 1,
            "the header's phase second owes its PATCH on a card with no input"
        );

        // The Host is typing a custom answer: the awaiting header is a
        // static title, and neither tick below may repaint the card. (The flush
        // that surfaced the block also advanced the gate's signature cache —
        // without that, the very next tick re-sent the identical body, which is
        // the #917 repaint.)
        let request = crate::backend::types::QuestionRequest {
            id: "que_typed".into(),
            session_id: sid.into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注一下".into(),
                header: "备注".into(),
                options: Vec::new(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        Turn::add_question(
            &cards,
            sid,
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            None,
        )
        .await;
        Turn::flush_card(&cards, sid).await;
        let with_block = platform.updated_cards().await.len();

        tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
        render().await;
        render().await;
        let updates = platform.updated_cards().await;
        let headers: Vec<&str> = updates
            .iter()
            .map(|card| card["header"]["title"]["content"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            updates.len(),
            with_block,
            "a card with an unanswered typed answer is never repainted by a tick: {headers:?}"
        );
    }

    /// Issue #917 (the ack path): a click that resolves one block restamps the
    /// header on the clicked card itself (the callback ack, ADR-0038 rule 3).
    /// The render gate's cache must follow that write too — a stale cache made
    /// the next tick re-PATCH the identical body, wiping the answer being typed
    /// in another field's form. The permission below is resolved while a typed
    /// question stays live, so the header narrows from both to the question.
    #[tokio::test]
    async fn a_click_that_resolves_one_block_leaves_no_repaint_behind() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_typed";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_typed")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::add_permission(
            &cards,
            sid,
            &crate::backend::types::PermissionRequest {
                request_id: "per_1".into(),
                session_id: Some(sid.into()),
                permission: Some("bash".into()),
                patterns: vec!["ls -la".into()],
                metadata: None,
                always: Vec::new(),
                options: crate::backend::types::default_permission_options(true),
                decision: Default::default(),
                tool: None,
            },
            "/work",
        )
        .await;
        let request = crate::backend::types::QuestionRequest {
            id: "que_typed".into(),
            session_id: sid.into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注一下".into(),
                header: "备注".into(),
                options: Vec::new(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        Turn::add_question(
            &cards,
            sid,
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            None,
        )
        .await;
        Turn::flush_card(&cards, sid).await;
        let before = platform.updated_cards().await.len();

        // The click's own write is the ack, not a PATCH.
        app.host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": sid,
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": "om_typed",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");

        // The ack carried the narrowed header; the tick must find nothing new.
        let transcript = SessionTranscript::default();
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;
        let updates = platform.updated_cards().await;
        let headers: Vec<&str> = updates
            .iter()
            .map(|card| card["header"]["title"]["content"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            updates.len(),
            before,
            "the click's ack is the card's body: no tick may re-send it: {headers:?}"
        );
    }

    /// Issue #917: the render pass holds the session's card-write lock across
    /// its apply and its build — that is what makes "the card renders no
    /// unanswered typed answer" a fact the pass can act on, against an
    /// insertion that takes the same lock. Pinned directly: while the pass is
    /// parked in its PATCH, a second acquisition cannot take the lock.
    #[tokio::test]
    async fn a_parked_pass_holds_the_card_write_lock_through_its_patch() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_lock_hold";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_lock_hold")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("继续")],
            ),
            message("msg_a", 2_000, vec![text_part("在做。")]),
        ]);
        let (entered, release) = platform.pause("update", "om_lock_hold");
        let parked = {
            let app = Arc::clone(&app);
            let cards = cards.clone();
            let transcript = transcript.clone();
            let sid = sid.to_string();
            tokio::spawn(async move {
                let _ = render_and_flush(
                    &cards,
                    &app.sessions_handle(),
                    &app.client,
                    &app.requests_handle(),
                    &sid,
                    &transcript,
                )
                .await;
            })
        };
        entered.notified().await;

        let lock = cards.write_lock(sid).await;
        assert!(
            lock.try_lock().is_err(),
            "the pass holds the write lock while its PATCH is in flight"
        );
        release.notify_one();
        parked.await.unwrap();
        assert!(
            lock.try_lock().is_ok(),
            "the lock is released once the pass is done"
        );
    }

    /// Issue #917, the mid-pass arrival: a form can land while a render pass is
    /// parked in one of its reads. The pass must then write NOTHING — even
    /// though it already found rendered content of its own — because the Host
    /// may have started typing. The upload below is the pass's own await (the
    /// File Content delivery), so the form's insert-and-flush happens strictly
    /// inside the pass, between its content decision and its write.
    #[tokio::test]
    async fn a_form_that_lands_mid_pass_leaves_the_parked_pass_without_a_write() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        platform.given_file_key("file_mid_pass");
        let sid = "ses_mid_pass";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_mid_pass")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;

        let transcript = SessionTranscript::new(vec![message(
            "a1",
            1_000,
            vec![read_file_part("call_read", "doc.pdf", "application/pdf", b"%PDF")],
        )]);

        let (entered, release) = platform.pause("upload_file", "");
        let parked = {
            let app = Arc::clone(&app);
            let sid = sid.to_string();
            let transcript = transcript.clone();
            tokio::spawn(async move {
                let cards = app.core.cards_handle();
                render(&app, &cards, &sid, &transcript).await;
            })
        };
        entered.notified().await;

        // The Host is typing a custom answer: the block lands and its own flush
        // writes the form, all while the pass is parked.
        let request = crate::backend::types::QuestionRequest {
            id: "que_mid_pass".into(),
            session_id: sid.into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注一下".into(),
                header: "备注".into(),
                options: Vec::new(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        Turn::add_question(
            &cards,
            sid,
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            None,
        )
        .await;
        Turn::flush_card(&cards, sid).await;
        let with_form = platform.updated_cards().await.len();

        release.notify_one();
        parked.await.unwrap();

        let updates = platform.updated_cards().await;
        let headers: Vec<&str> = updates
            .iter()
            .map(|card| card["header"]["title"]["content"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            updates.len(),
            with_form,
            "a pass that parked before the form landed writes nothing at all: {headers:?}"
        );
    }

    /// Issue #917 (the cache, isolated): a click's ack is a card write of its
    /// own, so the render gate's header cache must follow it on ANY card — the
    /// typed-answer freeze above would mask a missing advance (it suppresses
    /// the very repaint this test watches for), so this card carries a
    /// permission only.
    #[tokio::test]
    async fn a_click_ack_leaves_no_repaint_on_a_card_without_a_form() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_ack";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_ack")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::add_permission(
            &cards,
            sid,
            &crate::backend::types::PermissionRequest {
                request_id: "per_1".into(),
                session_id: Some(sid.into()),
                permission: Some("bash".into()),
                patterns: vec!["ls -la".into()],
                metadata: None,
                always: Vec::new(),
                options: crate::backend::types::default_permission_options(true),
                decision: Default::default(),
                tool: None,
            },
            "/work",
        )
        .await;
        Turn::flush_card(&cards, sid).await;
        assert!(!cards_live_question(&app, sid).await, "no typed answer here");
        let before = platform.updated_cards().await.len();

        app.host_action(serde_json::json!({
            "action": "perm",
            "reply": "once",
            "session_id": sid,
            "directory": "/work",
            "request_id": "per_1",
            "open_message_id": "om_ack",
            "perm_label": "✅ 已允许一次",
            "perm_color": "green",
        }))
        .await
        .expect("a card-action result");

        // The ack carried the lifted header; the next tick must find nothing.
        let transcript = SessionTranscript::default();
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;
        let updates = platform.updated_cards().await;
        let headers: Vec<&str> = updates
            .iter()
            .map(|card| card["header"]["title"]["content"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            updates.len(),
            before,
            "the ack is the card's body: no tick may re-send it: {headers:?}"
        );
    }

    /// Whether `session_id`'s card renders an unanswered typed answer.
    async fn cards_live_question(app: &Arc<App>, session_id: &str) -> bool {
        app.core
            .cards_handle()
            .card(session_id)
            .await
            .is_some_and(|card| card.acc.awaits_typed_answer())
    }

    /// A child-session transcript whose newest part is a running tool — the
    /// activity a ledger row renders as `<name> <age>`.
    fn child_running_tool(started_at: i64, name: &str) -> SessionTranscript {
        SessionTranscript::new(vec![message(
            "a_child",
            started_at,
            vec![tool(
                name,
                "call_child",
                ToolStatus::Running,
                Some(started_at),
                None,
                None,
            )],
        )])
    }

    /// Spec #501: the render's child gather is SHARED by the ledger's rows and
    /// the live task panels, so a child named by both surfaces is read — and
    /// its wait queried — at most once per render. The card carries a live
    /// `task` panel whose child is the same `ses_shared` its ledger row names;
    /// one render must spend one read and one wait for it, and both surfaces
    /// must render the fragment.
    #[tokio::test]
    async fn one_render_reads_a_child_shared_by_a_panel_and_a_ledger_row_once() {
        let _wd = test_work_dir();
        let now = jiff::Timestamp::now().as_millisecond();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        backend
            .given_transcript_after_build("ses_shared", vec![child_running_tool(now - 20_000, "bash")])
            .await;
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_shared_gather";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_shared_gather")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::clear_phase(&cards, sid).await;

        // A live `task` panel on the card names the same child as the ledger.
        {
            let mut card = cards.card(sid).await.expect("the seeded card");
            let acc = &mut card.acc;
            acc.push_tool_at(
                Some(now - 20_000),
                "call_panel",
                ToolPanel::new(ToolCall {
                    identity: ToolIdentity {
                        name: "task".into(),
                        call_id: "call_panel".into(),
                    },
                    status: ToolStatus::Running,
                    started_at: Some(now - 20_000),
                    input: Some(serde_json::json!({ "description": "review the shared child" })),
                    metadata: Some(serde_json::json!({ "sessionID": "ses_shared" })),
                    output: ToolOutput::default(),
                    detail: ToolDetail::Delegation {
                        runs: vec![crate::backend::AgentRunRef {
                            run_id: "ses_shared".into(),
                            status: None,
                        }],
                        effect: crate::backend::DelegationEffect::Launch,
                    },
                    ..ToolCall::default()
                }),
            );
        }
        let transcript = SessionTranscript::default().with_background_tasks(vec![BackgroundTask {
            tool: ToolIdentity {
                name: "subagent".into(),
                call_id: "call_sub".into(),
            },
            shell_id: None,
            child_id: Some("ses_shared".into()),
            started_at: Some(now - 30_000),
            ..Default::default()
        }]);

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;

        // One transcript read and one wait query for the shared child, however
        // many surfaces name it (`wait_for` checks both flows per query).
        let reads = backend
            .transcript_calls
            .lock()
            .await
            .iter()
            .filter(|id| id.as_str() == "ses_shared")
            .count();
        assert_eq!(reads, 1, "the shared child is read once per render");
        let requests = app.requests_handle();
        for flow in [&requests.permission, &requests.question] {
            let checks = flow
                .wait_checks
                .lock()
                .await
                .iter()
                .filter(|id| id.as_str() == "ses_shared")
                .count();
            assert_eq!(checks, 1, "the shared child's wait is queried once per render");
        }

        // Both surfaces render the fragment from that one gather, on one PATCH.
        assert_eq!(platform.updated_cards().await.len(), 1, "one render, one PATCH");
        let card = platform.updated_cards().await.last().cloned().unwrap();
        let text = card_text(&card);
        assert!(
            text.lines()
                .any(|line| line.starts_with("· subagent") && line.contains("bash ")),
            "the ledger row carries the fragment: {text}"
        );
        assert!(
            text.lines()
                .any(|line| line.contains("⏳ subagent") && line.contains("bash ")),
            "the live panel carries the same fragment: {text}"
        );
    }

    /// ADR-0106: the panel liveness gather gates on `child_agents`, not on the
    /// live-run predicate. OpenCode V1 declares child sessions but no
    /// child-evidence read, so `reports_live_runs()` is false; its readable
    /// child transcript must still supply the panel's liveness line.
    #[tokio::test]
    async fn a_child_session_client_without_live_runs_still_reads_panel_liveness() {
        let _wd = test_work_dir();
        let now = jiff::Timestamp::now().as_millisecond();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.capabilities = crate::backend::AgentCapabilities {
            background_runs: false,
            child_agents: crate::backend::ChildAgentMode::ChildSessions,
            child_evidence: false,
            ..crate::backend::AgentCapabilities::full()
        };
        assert!(
            !backend.capabilities.reports_live_runs(),
            "V1 is the child-session-without-evidence shape"
        );
        let backend = Arc::new(backend);
        let child = SessionTranscript::new(vec![message(
            "a_child",
            now - 5_000,
            vec![Part::Tool(ToolCall {
                identity: ToolIdentity {
                    name: "codex/command_execution".into(),
                    call_id: "call_child".into(),
                },
                kind: ToolKind::Execute,
                detail: ToolDetail::Command {
                    command: "cargo test".into(),
                    cwd: None,
                    description: None,
                    exit: None,
                    timeout: false,
                },
                status: ToolStatus::Running,
                started_at: Some(now - 5_000),
                output: ToolOutput::default(),
                ..ToolCall::default()
            })],
        )]);
        backend
            .given_transcript_after_build("ses_v1_child", vec![child])
            .await;
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_panel_liveness";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_panel_liveness")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::clear_phase(&cards, sid).await;
        {
            let mut card = cards.card(sid).await.expect("the seeded card");
            let acc = &mut card.acc;
            acc.push_tool_at(
                Some(now - 5_000),
                "call_panel",
                ToolPanel::new(ToolCall {
                    identity: ToolIdentity {
                        name: "task".into(),
                        call_id: "call_panel".into(),
                    },
                    status: ToolStatus::Running,
                    started_at: Some(now - 5_000),
                    input: Some(serde_json::json!({"description": "review the diff"})),
                    output: ToolOutput::default(),
                    detail: ToolDetail::Delegation {
                        runs: vec![crate::backend::AgentRunRef {
                            run_id: "ses_v1_child".into(),
                            status: None,
                        }],
                        effect: crate::backend::DelegationEffect::Launch,
                    },
                    ..ToolCall::default()
                }),
            );
        }

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &SessionTranscript::default(),
        )
        .await;

        let reads = backend
            .transcript_calls
            .lock()
            .await
            .iter()
            .filter(|id| id.as_str() == "ses_v1_child")
            .count();
        assert_eq!(reads, 1, "the child session is read for its panel's liveness");
        let card = platform.updated_cards().await.last().cloned().unwrap();
        let text = card_text(&card);
        assert!(
            text.lines()
                .any(|line| line.contains("⏳ subagent") && line.contains("shell ")),
            "the panel carries the child's liveness line: {text}"
        );
    }

    /// A lost child-agent surface clears the panel's stored liveness line: the
    /// gather has no fallback read in that mode, so the line must not stay
    /// stale (ADR-0106).
    #[test]
    fn a_lost_child_agent_surface_clears_a_panels_liveness() {
        let mut acc = StreamAccumulator::new("test");
        let panel = ToolPanel::new(ToolCall {
            identity: ToolIdentity {
                name: "task".into(),
                call_id: "call_panel".into(),
            },
            kind: ToolKind::Other,
            status: ToolStatus::Running,
            started_at: Some(1_000),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "thread_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..ToolCall::default()
        });
        acc.push_tool("call_panel", panel);
        acc.set_tool_liveness(
            "call_panel",
            Some(TaskLiveness {
                activity: ChildActivity::Tool {
                    name: "shell".into(),
                    started_at: Some(1_000),
                },
                last_activity_ms: Some(1_000),
                wait: None,
            }),
        );
        assert!(acc.tools()["call_panel"].liveness().is_some());
        let panels = [("call_panel".to_string(), "thread_child".to_string())];
        assert!(apply_task_liveness(
            &mut acc,
            &panels,
            &std::collections::HashMap::new(),
            &std::collections::HashSet::new(),
            true
        ));
        assert!(
            acc.tools()["call_panel"].liveness().is_none(),
            "the lost surface clears the line instead of keeping it"
        );
    }

    /// A child transcript that reported a terminal finish is an authoritative
    /// absence: the line leaves even while the run still reads live, and even on
    /// a mode whose failed reads keep the last fragment.
    #[test]
    fn a_finished_child_clears_a_panels_liveness() {
        let mut acc = StreamAccumulator::new("test");
        acc.push_tool(
            "call_panel",
            ToolPanel::new(ToolCall {
                identity: ToolIdentity {
                    name: "task".into(),
                    call_id: "call_panel".into(),
                },
                kind: ToolKind::Other,
                status: ToolStatus::Running,
                started_at: Some(1_000),
                detail: ToolDetail::Delegation {
                    runs: vec![crate::backend::AgentRunRef {
                        run_id: "thread_child".into(),
                        status: None,
                    }],
                    effect: crate::backend::DelegationEffect::Launch,
                },
                ..ToolCall::default()
            }),
        );
        acc.set_tool_liveness(
            "call_panel",
            Some(TaskLiveness {
                activity: ChildActivity::Tool {
                    name: "shell".into(),
                    started_at: Some(1_000),
                },
                last_activity_ms: Some(1_000),
                wait: None,
            }),
        );
        let panels = [("call_panel".to_string(), "thread_child".to_string())];
        let finished = std::collections::HashSet::from(["call_panel".to_string()]);
        assert!(apply_task_liveness(
            &mut acc,
            &panels,
            &std::collections::HashMap::new(),
            &finished,
            false,
        ));
        assert!(
            acc.tools()["call_panel"].liveness().is_none(),
            "a finished child's line leaves even with clear_missing off"
        );
    }

    /// A lost question surface must drop an unanswered typed-answer block
    /// before the render's freeze check, or the form would keep the card
    /// unwritable forever. The next pass writes a card without it.
    #[tokio::test]
    async fn a_lost_question_surface_drops_an_unanswered_form_and_writes() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.capabilities = crate::backend::AgentCapabilities {
            questions: crate::backend::QuestionMode::None,
            ..crate::backend::AgentCapabilities::full()
        };
        let backend = Arc::new(backend);
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
        let sid = "ses_lost_form";
        let cards = app.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_lost_form")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        {
            let mut card = cards.card(sid).await.expect("the seeded card");
            let acc = &mut card.acc;
            assert!(acc.add_interaction(InteractionBlock::Question(PendingQuestion {
                request_id: "q_form".into(),
                session_id: "s".into(),
                title: String::new(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "UNIQUE_LOST_FORM_TEXT".into(),
                    header: "h".into(),
                    custom: Some(true),
                    ..Default::default()
                }],
                uncollectable: None,
                directory: "/w".into(),
                answers: vec![None],
                done: vec![false],
                open: 0,
                option_pages: vec![],
                drafts: vec![String::new()],
                asked_at: None,
            })));
            assert!(acc.awaits_typed_answer(), "the form would freeze the render");
        }
        let transcript = SessionTranscript::new(vec![typed_message(
            "msg_user",
            MessageRole::User,
            Some(1_000),
            vec![text_part("hello")],
        )]);
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;

        let card = platform
            .updated_cards()
            .await
            .last()
            .cloned()
            .expect("the capability loss writes a card");
        assert!(
            !card_text(&card).contains("UNIQUE_LOST_FORM_TEXT"),
            "the unanswerable form is gone: {card}"
        );
    }

    /// An `ActivityReports` client (Codex) merges the run's reported activity
    /// with the child transcript; with an empty child read the report's
    /// `waiting` phase still renders, and a terminal report clears the line.
    /// panel's liveness comes from the run's reported activity, with no child
    /// read, and a terminal report clears the line rather than leaving the last
    /// one stale.
    #[tokio::test]
    async fn an_activity_report_client_renders_panel_liveness_from_the_run() {
        let _wd = test_work_dir();
        let now = jiff::Timestamp::now().as_millisecond();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.capabilities = crate::backend::AgentCapabilities {
            background_runs: false,
            child_agents: crate::backend::ChildAgentMode::ActivityReports,
            child_evidence: true,
            ..crate::backend::AgentCapabilities::full()
        };
        let backend = Arc::new(backend);
        backend
            .given_transcript_after_build("thread_child", vec![SessionTranscript::new(vec![])])
            .await;
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_activity_panel";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_activity_panel")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::clear_phase(&cards, sid).await;

        let launch = || crate::backend::ToolCall {
            identity: ToolIdentity {
                name: "codex/collab_agent".into(),
                call_id: "call_launch".into(),
            },
            kind: ToolKind::Other,
            status: ToolStatus::Running,
            started_at: Some(now - 10_000),
            input: Some(serde_json::json!({
                "tool": "spawnAgent",
                "status": "completed",
                "senderThreadId": "thread-root",
                "receiverThreadIds": ["thread_child"],
                "prompt": null,
                "model": null,
                "reasoningEffort": null,
                "agents": [{"threadId": "thread_child", "status": "running", "message": null}]
            })),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "thread_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..crate::backend::ToolCall::default()
        };
        let report = |status: ToolStatus, at: i64| crate::backend::ToolCall {
            identity: ToolIdentity {
                name: "codex/sub_agent_activity".into(),
                call_id: "call_activity".into(),
            },
            kind: ToolKind::Other,
            status,
            started_at: Some(at),
            input: Some(serde_json::json!({"kind": "started", "agentThreadId": "thread_child"})),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "thread_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Report,
            },
            ..crate::backend::ToolCall::default()
        };
        let transcript = |status: ToolStatus| {
            SessionTranscript::new(vec![message(
                "a1",
                now - 10_000,
                vec![Part::Tool(launch()), Part::Tool(report(status, now - 5_000))],
            )])
        };
        {
            let mut card = cards.card(sid).await.expect("the seeded card");
            let acc = &mut card.acc;
            acc.push_tool_at(Some(now - 10_000), "call_launch", ToolPanel::new(launch()));
        }

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript(ToolStatus::Running),
        )
        .await;

        let reads = backend
            .transcript_calls
            .lock()
            .await
            .iter()
            .filter(|id| id.as_str() == "thread_child")
            .count();
        assert_eq!(
            reads, 1,
            "the child is read for its live CallView and pending wait"
        );
        let card = platform.updated_cards().await.last().cloned().unwrap();
        let text = card_text(&card);
        assert!(
            text.lines()
                .any(|line| line.contains("⏳ subagent") && line.contains("waiting ")),
            "the launch panel carries the reported activity: {text}"
        );

        // A terminal report ends the run: the line leaves with it.
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript(ToolStatus::Completed),
        )
        .await;
        let card = platform.updated_cards().await.last().cloned().unwrap();
        let text = card_text(&card);
        let panel = text
            .lines()
            .find(|line| line.contains("subagent"))
            .expect("the launch panel");
        assert!(
            !panel.contains("⏳") && !panel.contains("waiting "),
            "a terminal report settles the launch panel and clears its liveness: {panel:?}"
        );
    }

    /// The `ActivityReports` merge: the child transcript supplies the live
    /// `CallView` (a Codex `commandExecution` reads `shell`) and the pending
    /// wait, while the run report supplies the phase; the child is read.
    #[tokio::test]
    async fn an_activity_report_panel_merges_the_child_call_and_wait() {
        let _wd = test_work_dir();
        let now = jiff::Timestamp::now().as_millisecond();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut backend = MockBackend::new(realistic_parts());
        backend.capabilities = crate::backend::AgentCapabilities {
            background_runs: false,
            child_agents: crate::backend::ChildAgentMode::ActivityReports,
            child_evidence: true,
            ..crate::backend::AgentCapabilities::full()
        };
        backend.ask_permission(perm_request("per_1", "ses_child", "rm -rf /"));
        let backend = Arc::new(backend);
        backend
            .given_transcript_after_build(
                "ses_child",
                vec![SessionTranscript::new(vec![message(
                    "a_child",
                    now - 5_000,
                    vec![Part::Tool(ToolCall {
                        identity: ToolIdentity {
                            name: "codex/command_execution".into(),
                            call_id: "call_child".into(),
                        },
                        kind: ToolKind::Execute,
                        detail: ToolDetail::Command {
                            command: "cargo test".into(),
                            cwd: None,
                            description: None,
                            exit: None,
                            timeout: false,
                        },
                        status: ToolStatus::Running,
                        started_at: Some(now - 5_000),
                        output: ToolOutput::default(),
                        ..ToolCall::default()
                    })],
                )])],
            )
            .await;
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        seed_session(&app, "ses_1", "/work").await;
        let mut seen = std::collections::HashSet::new();
        app.permission.sweep(&app.flow_handles(), &mut seen).await;
        assert_eq!(
            app.requests_handle().wait_for("ses_child").await,
            Some(crate::feishu::card::AwaitingAction::Permission),
            "the child's pending permission is recorded"
        );

        let sid = "ses_activity_merge";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_activity_merge")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        Turn::clear_phase(&cards, sid).await;
        let launch = crate::backend::ToolCall {
            identity: ToolIdentity {
                name: "codex/collab_agent".into(),
                call_id: "call_launch".into(),
            },
            kind: ToolKind::Other,
            status: ToolStatus::Running,
            started_at: Some(now - 10_000),
            input: Some(serde_json::json!({
                "tool": "spawnAgent",
                "status": "completed",
                "senderThreadId": "thread-root",
                "receiverThreadIds": ["ses_child"],
                "prompt": null,
                "model": null,
                "reasoningEffort": null,
                "agents": [{"threadId": "ses_child", "status": "running", "message": null}]
            })),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "ses_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..crate::backend::ToolCall::default()
        };
        let report = crate::backend::ToolCall {
            identity: ToolIdentity {
                name: "codex/sub_agent_activity".into(),
                call_id: "call_activity".into(),
            },
            kind: ToolKind::Other,
            status: ToolStatus::Running,
            started_at: Some(now - 6_000),
            input: Some(serde_json::json!({"kind": "started", "agentThreadId": "ses_child"})),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: "ses_child".into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Report,
            },
            ..crate::backend::ToolCall::default()
        };
        {
            let mut card = cards.card(sid).await.expect("the seeded card");
            let acc = &mut card.acc;
            acc.push_tool_at(Some(now - 10_000), "call_launch", ToolPanel::new(launch.clone()));
        }
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            now - 10_000,
            vec![Part::Tool(launch), Part::Tool(report)],
        )]);
        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
        )
        .await;

        assert!(
            backend
                .transcript_calls
                .lock()
                .await
                .iter()
                .any(|id| id == "ses_child"),
            "the child is read for its CallView and wait"
        );
        let card = platform.updated_cards().await.last().cloned().unwrap();
        let text = card_text(&card);
        assert!(
            text.lines().any(|line| {
                line.contains("⏳ subagent") && line.contains("shell ") && line.contains("等待你的授权")
            }),
            "the panel reads the child's tool and its pending wait: {text}"
        );
    }

    /// ADR-0054: the child session's liveness is the age of its newest activity
    /// (message completion or part start) and its newest still-running tool.
    #[test]
    fn child_liveness_reads_age_and_current_tool() {
        let transcript = SessionTranscript::new(vec![
            typed_message("u", MessageRole::User, Some(1_000), vec![]),
            message(
                "a1",
                5_000,
                vec![
                    reasoning_at("thinking", 4_000),
                    tool("read", "c1", ToolStatus::Completed, Some(6_000), None, None),
                    tool("bash", "c2", ToolStatus::Running, Some(9_000), None, None),
                ],
            ),
        ]);
        assert_eq!(
            child_liveness(&transcript),
            Some(TaskLiveness {
                activity: ChildActivity::Tool {
                    name: "bash".into(),
                    started_at: Some(9_000),
                },
                last_activity_ms: Some(9_000),
                wait: None,
            })
        );
    }

    /// A child with no timestamp at all renders no line — a made-up age would
    /// be a lie, and an empty transcript is normal for a just-started child.
    #[test]
    fn child_liveness_without_any_timestamp_is_none() {
        let transcript = SessionTranscript::new(vec![typed_message("u", MessageRole::User, None, vec![])]);
        assert_eq!(child_liveness(&transcript), None);
    }

    /// While the child thinks (no live tool), only the age is shown.
    #[test]
    fn child_liveness_reports_no_tool_while_thinking() {
        let transcript = SessionTranscript::new(vec![message(
            "a1",
            5_000,
            vec![
                tool("bash", "c1", ToolStatus::Completed, Some(6_000), None, None),
                reasoning_at("thinking", 8_000),
            ],
        )]);
        assert_eq!(
            child_liveness(&transcript),
            Some(TaskLiveness {
                activity: ChildActivity::Phase(crate::backend::Phase::Reasoning),
                last_activity_ms: Some(8_000),
                wait: None,
            })
        );
    }

    /// The phase follows the newest part: streamed reply text reads responding, and
    /// a completed tool with nothing newer reads waiting (the model is working
    /// through the result).
    #[test]
    fn child_liveness_derives_the_phase_from_the_newest_part() {
        let replying = SessionTranscript::new(vec![message("a1", 5_000, vec![text_part("hi")])]);
        assert_eq!(
            child_liveness(&replying),
            Some(TaskLiveness {
                activity: ChildActivity::Phase(crate::backend::Phase::Responding),
                last_activity_ms: Some(5_000),
                wait: None,
            })
        );

        let thinking = SessionTranscript::new(vec![message(
            "a1",
            5_000,
            vec![tool("bash", "c1", ToolStatus::Completed, Some(6_000), None, None)],
        )]);
        assert_eq!(
            child_liveness(&thinking),
            Some(TaskLiveness {
                activity: ChildActivity::Phase(crate::backend::Phase::Waiting),
                last_activity_ms: Some(6_000),
                wait: None,
            })
        );
    }

    /// A terminal step finish ends the child even when the client's status
    /// word is `Unknown`: Codex's `interrupted` and OpenCode's spelled-out
    /// `unknown` both decode to `Other(..)`, which maps to `RunStatus::Unknown`
    /// (the honest client statement) but is a **terminal** reason. The
    /// liveness line must disappear rather than render `waiting <age>` until
    /// the run retires. A tool-calls pause and a missing reason are not
    /// finishes, so the line stays.
    #[test]
    fn child_liveness_ends_on_any_terminal_step_finish() {
        let finished = |reason: FinishReason| {
            SessionTranscript::new(vec![message(
                "a1",
                5_000,
                vec![
                    tool("bash", "c1", ToolStatus::Running, Some(9_000), None, None),
                    Part::StepFinish(StepFinish { reason }),
                ],
            )])
        };

        for reason in [
            FinishReason::Error,
            FinishReason::Stop,
            FinishReason::Length,
            FinishReason::ContentFilter,
            FinishReason::Other("interrupted".into()),
            FinishReason::Other("unknown".into()),
        ] {
            assert_eq!(
                child_liveness(&finished(reason.clone())),
                None,
                "{reason:?} is a terminal finish: no live line"
            );
        }
        for reason in [FinishReason::ToolCalls, FinishReason::Unknown] {
            assert!(
                child_liveness(&finished(reason.clone())).is_some(),
                "{reason:?} is not a finish: the line stays live"
            );
        }
    }

    /// A typed `task` call: running, with the child session id in its metadata
    /// as the event contract records it (`state.metadata.sessionId`).
    fn task_part(call_id: &str, started_at: i64, child: &str) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "task".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Running,
            started_at: Some(started_at),
            input: Some(serde_json::json!({"description": "review"})),
            metadata: Some(serde_json::json!({"sessionId": child, "parentSessionId": "ses_parent"})),
            output: ToolOutput::default(),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: child.into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..ToolCall::default()
        })
    }

    /// A typed V2 `subagent` call: running, with the child session id in its
    /// metadata as the current generation records it (`state.metadata.sessionID`).
    fn subagent_part(call_id: &str, started_at: i64, child: &str) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "subagent".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Running,
            started_at: Some(started_at),
            input: Some(serde_json::json!({"agent": "general", "description": "review"})),
            metadata: Some(serde_json::json!({"sessionID": child, "status": "running"})),
            output: ToolOutput::default(),
            detail: ToolDetail::Delegation {
                runs: vec![crate::backend::AgentRunRef {
                    run_id: child.into(),
                    status: None,
                }],
                effect: crate::backend::DelegationEffect::Launch,
            },
            ..ToolCall::default()
        })
    }

    /// ADR-0054: a live task panel's title carries the child's liveness, and a
    /// later poll refreshes it from the child's new state.
    #[tokio::test]
    async fn live_task_panel_shows_the_childs_liveness() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let now = jiff::Timestamp::now().as_millisecond();
        let mut backend = MockBackend::new(realistic_parts());
        let child = |started: i64, name: &str| {
            // The child's call declares its neutral semantics, exactly as an
            // adapter does: the liveness token derives from `(kind, detail)`,
            // so a fixture that left them opaque would only test the fallback.
            let Part::Tool(mut call) = tool(
                name,
                "call_child",
                ToolStatus::Running,
                Some(started),
                Some(serde_json::json!({"command": "sleep 60"})),
                None,
            ) else {
                unreachable!("a tool part");
            };
            if name == "read" {
                call.kind = ToolKind::Read;
                call.detail = ToolDetail::Read {
                    path: Some("src/lib.rs".into()),
                    preview: None,
                    directory: false,
                    image: false,
                };
            } else {
                call.kind = ToolKind::Execute;
                call.detail = ToolDetail::Command {
                    command: "sleep 60".into(),
                    cwd: None,
                    description: None,
                    exit: None,
                    timeout: false,
                };
            }
            SessionTranscript::new(vec![message("a_child", started, vec![Part::Tool(call)])])
        };
        backend.given_transcript(
            "ses_child",
            vec![child(now - 5_000, "bash"), child(now - 1_000, "read")],
        );
        let parent = SessionTranscript::new(vec![message(
            "a1",
            now - 19_000,
            vec![task_part("call_task", now - 19_000, "ses_child")],
        )]);
        let (app, platform) = build_app(cfg, backend).await;
        let cards = app.cards_handle();
        let sid = "ses_parent";
        Turn::seed_card(&cards, sid, Some("om_parent")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(now - 20_000)).await;

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &parent,
        )
        .await;
        let updates = platform.updated_cards().await;
        let first = updates.last().expect("a live flush").to_string();
        assert!(
            first.contains("shell 5s") || first.contains("shell 6s"),
            "the first poll shows the child's running tool and its elapsed time: {first}"
        );

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &parent,
        )
        .await;
        let updates = platform.updated_cards().await;
        let second = updates.last().expect("a refresh flush").to_string();
        assert!(
            second.contains("read 1s") || second.contains("read 2s"),
            "the next poll refreshes the child's liveness: {second}"
        );
    }

    /// ADR-0054 on OpenCode 2: a live `subagent` panel carries its child
    /// session's liveness exactly as V1's `task` does, even though both the
    /// tool id (`subagent`) and the metadata's child key (`sessionID`) differ.
    #[tokio::test]
    async fn live_subagent_panel_shows_the_childs_liveness() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let now = jiff::Timestamp::now().as_millisecond();
        let mut backend = MockBackend::new(realistic_parts());
        backend.given_transcript(
            "ses_v2_child",
            vec![SessionTranscript::new(vec![message(
                "a_child",
                now - 3_000,
                vec![tool(
                    "shell",
                    "call_child",
                    ToolStatus::Running,
                    Some(now - 3_000),
                    Some(serde_json::json!({"command": "cargo test"})),
                    None,
                )],
            )])],
        );
        let parent = SessionTranscript::new(vec![message(
            "a1",
            now - 9_000,
            vec![subagent_part("call_subagent", now - 9_000, "ses_v2_child")],
        )]);
        let (app, platform) = build_app(cfg, backend).await;
        let cards = app.cards_handle();
        let sid = "ses_parent";
        Turn::seed_card(&cards, sid, Some("om_parent")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(now - 10_000)).await;

        let _ = render_and_flush(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &parent,
        )
        .await;
        let updates = platform.updated_cards().await;
        let card = updates.last().expect("a live flush").to_string();
        assert!(
            card.contains("shell 3s") || card.contains("shell 4s"),
            "the subagent panel carries its child's running tool: {card}"
        );
        assert!(
            card.contains("review"),
            "the subagent panel keeps its own input line: {card}"
        );
    }

    /// A Codex collaboration call, as the adapter declares it: the verb is its
    /// `tool`, the receivers the runs it names, and `effect` says whether it is
    /// a launch or a receipt.
    fn collab_part(
        call_id: &str,
        started_at: i64,
        tool: &str,
        receivers: &[&str],
        effect: crate::backend::DelegationEffect,
    ) -> Part {
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "codex/collab_agent".into(),
                call_id: call_id.into(),
            },
            status: ToolStatus::Completed,
            started_at: Some(started_at),
            input: Some(serde_json::json!({ "tool": tool, "receiverThreadIds": receivers })),
            output: ToolOutput::default(),
            detail: ToolDetail::Delegation {
                runs: receivers
                    .iter()
                    .map(|id| crate::backend::AgentRunRef {
                        run_id: id.to_string(),
                        status: None,
                    })
                    .collect(),
                effect,
            },
            ..ToolCall::default()
        })
    }

    /// Spec #1057's P4 / ADR-0106 §4: an addressing call is a one-line receipt
    /// on its run, never a timeline panel. A `wait` that names no receiver
    /// addresses the Turn's runs as a set and renders a TURN-LEVEL receipt; the
    /// raw call stays in the transcript. The receipt dedupes by call, so a
    /// second poll of the same call does not append another line.
    #[tokio::test]
    async fn an_addressing_call_renders_a_receipt_and_never_a_panel() {
        use crate::backend::DelegationEffect;

        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let now = jiff::Timestamp::now().as_millisecond();
        let backend = MockBackend::new(realistic_parts());
        let parent = SessionTranscript::new(vec![message(
            "a1",
            now - 10_000,
            vec![
                collab_part(
                    "call_input",
                    now - 6_000,
                    "sendInput",
                    &["thread_1"],
                    DelegationEffect::Address,
                ),
                collab_part("call_wait", now - 5_000, "wait", &[], DelegationEffect::Address),
                collab_part(
                    "call_launch",
                    now - 7_000,
                    "spawnAgent",
                    &["thread_1"],
                    DelegationEffect::Launch,
                ),
            ],
        )]);
        let (app, platform) = build_app(cfg, backend).await;
        let cards = app.cards_handle();
        let sid = "ses_parent";
        Turn::seed_card(&cards, sid, Some("om_parent")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(now - 11_000)).await;

        for _ in 0..2 {
            let _ = render_and_flush(
                &cards,
                &app.sessions_handle(),
                &app.client,
                &app.requests_handle(),
                sid,
                &parent,
            )
            .await;
        }

        let card = platform.updated_cards().await.last().cloned().expect("a flush");
        let text = card_text(&card);
        assert!(
            text.contains("↪ sendInput · thread_1"),
            "an addressed call is a receipt on its run: {text}"
        );
        assert!(
            text.contains("↪ wait · 本回合的运行"),
            "a receiverless wait is a turn-level receipt: {text}"
        );
        assert_eq!(
            text.matches("↪ wait").count(),
            1,
            "the same call renders one receipt however many polls see it: {text}"
        );
        assert!(
            !text.contains("发送输入") && !text.contains("等待子 Agent"),
            "no addressing call becomes a timeline panel: {text}"
        );
        assert!(
            text.contains("✅ subagent") && !text.contains("↪ spawnAgent"),
            "the launch keeps its panel (the record of the request): {text}"
        );
        assert!(
            parent.tool_call("call_wait").is_some() && parent.tool_call("call_input").is_some(),
            "the raw calls stay in the transcript"
        );
    }

    /// Spec #1057: a report updates its run; it is not a receipt and not a
    /// panel. The wire reuses one activity item id between `started` and
    /// `completed`, so the run moves and the card shows no timeline line.
    #[tokio::test]
    async fn a_report_updates_its_run_without_a_timeline_line() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let now = jiff::Timestamp::now().as_millisecond();
        let backend = MockBackend::new(realistic_parts());
        let read = |status: ToolStatus| {
            SessionTranscript::new(vec![message(
                "a1",
                now - 10_000,
                vec![Part::Tool(ToolCall {
                    identity: ToolIdentity {
                        name: "codex/sub_agent_activity".into(),
                        call_id: "call_activity".into(),
                    },
                    status,
                    started_at: Some(now - 6_000),
                    input: Some(serde_json::json!({"kind": "started", "agentThreadId": "thread_1"})),
                    detail: ToolDetail::Delegation {
                        runs: vec![crate::backend::AgentRunRef {
                            run_id: "thread_1".into(),
                            status: None,
                        }],
                        effect: crate::backend::DelegationEffect::Report,
                    },
                    ..ToolCall::default()
                })],
            )])
        };
        assert_eq!(
            read(ToolStatus::Running).runs[0].status,
            crate::backend::RunStatus::Running
        );
        assert_eq!(
            read(ToolStatus::Completed).runs[0].status,
            crate::backend::RunStatus::Completed,
            "the completion observation updates the run"
        );

        let (app, platform) = build_app(cfg, backend).await;
        let cards = app.cards_handle();
        let sid = "ses_parent";
        Turn::seed_card(&cards, sid, Some("om_parent")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(now - 11_000)).await;

        for transcript in [read(ToolStatus::Running), read(ToolStatus::Completed)] {
            let _ = render_and_flush(
                &cards,
                &app.sessions_handle(),
                &app.client,
                &app.requests_handle(),
                sid,
                &transcript,
            )
            .await;
        }

        let card = platform.updated_cards().await.last().cloned().expect("a flush");
        let text = card_text(&card);
        assert!(!text.contains("↪"), "a report renders no receipt line: {text}");
        assert!(
            !text.contains("codex/sub_agent_activity"),
            "a report renders no panel: {text}"
        );
    }

    /// Review finding 19: both waits reach the run as a set, and the card's
    /// wait vocabulary renders the combined words.
    #[test]
    fn both_waits_reach_the_run_as_a_set() {
        use crate::feishu::card::AwaitingAction;

        assert_eq!(run_waits(None), None);
        assert_eq!(
            run_waits(Some(AwaitingAction::Both)),
            Some(crate::backend::RunWaits {
                permission: true,
                question: true
            })
        );
        assert_eq!(
            run_waits(Some(AwaitingAction::Permission)),
            Some(crate::backend::RunWaits {
                permission: true,
                question: false
            })
        );
        assert_eq!(
            run_waits(Some(AwaitingAction::Question)),
            Some(crate::backend::RunWaits {
                permission: false,
                question: true
            })
        );
    }

    /// The card subtitle follows the server's live session title during a turn:
    /// OpenCode auto-renames a session after streaming, and `refresh_session_title`
    /// (called from the render poll loop) must update the card instead of leaving
    /// it on the "new session" default until restart.
    #[tokio::test]
    async fn refresh_session_title_updates_live_card_on_server_rename() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut mock = MockBackend::new(realistic_parts());
        // The server already has a final auto-generated title.
        mock.with_session_title("ses_test", "修复登录鉴权问题");
        let backend = Arc::new(mock);
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());

        seed_entry(
            &app,
            crate::config::SessionEntry {
                requester_open_id: None,
                is_group: false,
                client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                thread_key: key.clone(),
                session_id: "ses_test".into(),
                directory: "/tmp/x".into(),
                agent: None,
                model: None,
                auto_accept: false,
                topic_anchor: None,
                topic_root: None,
                variant: None,

                origin: crate::config::ThreadOrigin::Unknown,
            },
        )
        .await;

        // Simulate an in-flight turn whose card was captured with the OLD
        // default subtitle before the server auto-titled the session.
        let mut acc = crate::bridge::turn::state::StreamAccumulator::new("test");
        acc.set_reply_target(Some("msg_1".into()));
        acc.set_session("ses_test");
        {
            app.cards
                .insert(
                    "ses_test",
                    crate::bridge::turn::state::CardSession::new(acc, None),
                )
                .await;
        }

        // The server's live title differs → refresh must update the card subtitle.
        let refreshed = refresh_session_title(
            &app.cards_handle(),
            &app.sessions_handle(),
            &app.client,
            "ses_test",
        )
        .await;
        assert!(refreshed, "a server rename must refresh the card title");
        let title = app.cards.card("ses_test").await.unwrap().acc.title().to_string();
        assert_eq!(title, "修复登录鉴权问题 · test");
        // A second refresh with no further change must be a no-op (no churn).
        assert!(
            !refresh_session_title(
                &app.cards_handle(),
                &app.sessions_handle(),
                &app.client,
                "ses_test"
            )
            .await,
            "no change when the title already matches"
        );
        // No accumulator (a finished turn) → refresh is a no-op.
        app.cards.remove("ses_test").await;
        assert!(
            !refresh_session_title(
                &app.cards_handle(),
                &app.sessions_handle(),
                &app.client,
                "ses_test"
            )
            .await
        );
    }

    /// ADR-0023: when the server auto-titles a session MID-TURN, the render
    /// tick that refreshes the live card's title must ALSO patch the topic
    /// cover card — the chat-list entry updates as early as the title agent
    /// finishes, not only when the turn completes.
    #[tokio::test]
    async fn refresh_session_title_syncs_cover_card_mid_turn() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let mut mock = MockBackend::new(realistic_parts());
        mock.with_session_title("ses_test", "修复登录鉴权问题");
        let (app, platform) = build_app(cfg, mock).await;
        let key = crate::config::ThreadKey::new("chat_1".into(), "omt_t_1".into());

        seed_entry(
            &app,
            crate::config::SessionEntry {
                requester_open_id: None,
                is_group: false,
                client_id: crate::config::DEFAULT_CLIENT_ID.into(),
                thread_key: key.clone(),
                session_id: "ses_test".into(),
                directory: "/tmp/x".into(),
                agent: None,
                model: None,
                auto_accept: false,
                topic_anchor: Some("om_seed".into()),
                topic_root: Some("om_cover".into()),
                variant: None,

                origin: crate::config::ThreadOrigin::Unknown,
            },
        )
        .await;
        seed_cover_title(&app, "ses_test", "cola").await;
        // An in-flight turn whose card was captured with the OLD subtitle
        // (before the server auto-titled the session).
        let mut acc = crate::bridge::turn::state::StreamAccumulator::new("test");
        acc.set_reply_target(Some("msg_1".into()));
        acc.set_session("ses_test");
        {
            app.cards
                .insert(
                    "ses_test",
                    crate::bridge::turn::state::CardSession::new(acc, None),
                )
                .await;
        }

        let refreshed = refresh_session_title(
            &app.cards_handle(),
            &app.sessions_handle(),
            &app.client,
            "ses_test",
        )
        .await;
        assert!(refreshed, "the mid-turn title change must refresh the card");

        let calls = platform.calls.lock().await.clone();
        let patched = calls
            .iter()
            .filter_map(|c| match c {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "om_cover" => {
                    Some(card.to_string())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            !patched.is_empty(),
            "the cover card must be patched on the same tick, got {calls:?}"
        );
        assert!(
            patched.last().unwrap().contains("修复登录鉴权问题"),
            "cover card must show the auto-title: {:?}",
            patched.last()
        );
        assert_eq!(
            app.core
                .cover_titles
                .lock()
                .await
                .get("ses_test")
                .map(|c| c.title.clone()),
            Some("修复登录鉴权问题".to_string())
        );
    }

    /// #183: every panel is stamped with its part's own server start time (local
    /// `HH:MM`) and the card header carries the turn's date (`MM-DD`). The epochs
    /// are constructed from local wall times, so the expected strings hold in any
    /// test-machine timezone — and the turn crossing midnight proves the header
    /// date is the turn's, not the render moment's. The header date reads the
    /// SERVER anchor (the Turn anchor's time), the accumulator's only clock (#190).
    #[test]
    fn panel_times_and_header_date_come_from_part_epochs() {
        use crate::bridge::turn::state::StreamAccumulator;
        use crate::feishu::card::CardState;
        use crate::feishu::card::test_local_ms;

        let turn_started = test_local_ms(2026, 9, 16, 23, 58);
        let reasoning_start = test_local_ms(2026, 9, 17, 0, 3);
        let tool_start = test_local_ms(2026, 9, 17, 0, 5);

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(turn_started));
        render_parts(
            &mut acc,
            &[
                reasoning_at("thinking", reasoning_start),
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Running,
                    Some(tool_start),
                    Some(serde_json::json!({"command": "sleep 2"})),
                    None,
                ),
            ],
        );
        let running = acc.build_card().to_string();
        assert!(
            running.contains("💭 推理过程 · 00:03"),
            "reasoning time missing: {running}"
        );
        assert!(
            running.contains("⏳ bash · 00:05"),
            "running tool time missing: {running}"
        );

        // Completing the tool re-renders the panel in place: its start time must
        // stay, not slide to the completion moment.
        render_parts(
            &mut acc,
            &[tool(
                "bash",
                "call_1",
                ToolStatus::Completed,
                Some(tool_start),
                Some(serde_json::json!({"command": "sleep 2"})),
                Some("done"),
            )],
        );
        acc.set_card_state(CardState::Done);
        let done = acc.build_card();
        let text = done.to_string();
        assert!(
            text.contains("✅ bash · 00:05"),
            "start time lost on completion: {text}"
        );
        assert!(
            !text.contains("00:07"),
            "completion time leaked into the panel: {text}"
        );
        assert_eq!(
            done["header"]["subtitle"]["content"].as_str().unwrap(),
            "proj · 09-16",
            "the header must carry the turn's date, not the parts'"
        );
    }

    /// A text part with its server start time — the timeline key the cursor
    /// frontier records.
    fn text_at(text: &str, started_at: i64) -> Part {
        Part::Text(crate::backend::TextPart {
            text: text.to_string(),
            started_at: Some(started_at),
        })
    }

    /// Spec #561: building a card captures the Rendered Cursor frontier of the
    /// body-about-to-be-written — the newest text/reasoning part included,
    /// with its message identity, part position, kind, start time and
    /// delivered character extent. Staging it (and persisting on a confirmed
    /// write) is the flush's; this seam pins the capture.
    #[test]
    fn the_built_card_carries_the_delivered_frontier() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        let text = "第一段回答。";
        let transcript = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![reasoning_at("先想一下", 90), text_at(text, 100)],
        )]);
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let built = acc.build_card_with_info();
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 1,
                kind: CursorPartKind::Text,
                started_at: Some(100),
                delivered_chars: text.chars().count(),
                prefix_digest: Some(cursor_prefix_digest(text)),
            }),
            "the frontier names the newest delivered text part and its extent"
        );
        assert!(built.cursor.live_calls.is_empty());
    }

    /// Spec #561, review #569: a settled tool delivered after the newest text
    /// part becomes the frontier itself — by position, with the text part's
    /// delivered extent carried along — so a restart never re-renders the
    /// panel. A still-running tool stays in the live set and never becomes the
    /// frontier.
    #[test]
    fn a_settled_tool_after_text_becomes_the_frontier() {
        let text = "回答";
        let running = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![
                text_at(text, 100),
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Running,
                    Some(150),
                    Some(serde_json::json!({ "command": "sleep 30" })),
                    None,
                ),
            ],
        )]);
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        assert!(render_new_turn_parts(&mut acc, &running));

        // The running call stays display-only: the frontier is the text, the
        // call is in the live set.
        let built = acc.build_card_with_info();
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 0,
                kind: CursorPartKind::Text,
                started_at: Some(100),
                delivered_chars: text.chars().count(),
                prefix_digest: Some(cursor_prefix_digest(text)),
            }),
            "a running tool never becomes the frontier"
        );
        assert_eq!(
            built.cursor.live_calls,
            ["call_1".to_string()].into_iter().collect()
        );

        // The call settles: the delivered panel is the newest item, so the
        // frontier names it — and still carries the text's delivered extent.
        let settled = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![
                text_at(text, 100),
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Completed,
                    Some(150),
                    Some(serde_json::json!({ "command": "sleep 30" })),
                    Some("done"),
                ),
            ],
        )]);
        assert!(render_new_turn_parts(&mut acc, &settled));
        let built = acc.build_card_with_info();
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("msg_a_1"),
                part_index: 1,
                kind: CursorPartKind::Tool,
                started_at: Some(150),
                delivered_chars: text.chars().count(),
                prefix_digest: Some(cursor_prefix_digest(text)),
            }),
            "the settled panel is the frontier, with the text extent carried"
        );
        assert!(built.cursor.live_calls.is_empty());
    }

    /// Spec #561: a part that spans more than one card records the delivered
    /// prefix on the finalized body and the cumulative extent on the
    /// continuation — the character position a later recovery resumes from.
    #[test]
    fn a_split_part_records_its_delivered_prefix_then_the_full_extent() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
        let text: String = "长".repeat(max + 500);
        let transcript = SessionTranscript::new(vec![message("msg_a_1", 100, vec![text_at(&text, 100)])]);
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let first = acc.build_card_with_info();
        assert!(first.full, "the part overflows one card");
        assert_eq!(
            first.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(max),
            "the finalized body delivered only the first chunk"
        );
        let second = acc.build_card_with_info();
        assert!(!second.full);
        assert_eq!(
            second.cursor.frontier.as_ref().map(|f| f.delivered_chars),
            Some(text.chars().count()),
            "the continuation delivers the rest, cumulatively"
        );
        assert_eq!(
            second.cursor.frontier.as_ref().map(|f| f.part_index),
            Some(0),
            "both bodies name the same part"
        );
    }

    /// Spec #561: the live set follows the delivered body — a running call is
    /// in it, and a call settled into the timeline leaves it on the next
    /// delivered body.
    #[test]
    fn the_built_card_carries_running_tool_ids_and_drops_settled_ones() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        let running = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![
                text_at("回答", 100),
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Running,
                    Some(150),
                    Some(serde_json::json!({ "command": "sleep 30" })),
                    None,
                ),
            ],
        )]);
        assert!(render_new_turn_parts(&mut acc, &running));

        let built = acc.build_card_with_info();
        assert_eq!(
            built.cursor.live_calls,
            ["call_1".to_string()].into_iter().collect(),
            "a running panel is in the delivered live set"
        );
        assert_eq!(
            built.cursor.frontier.as_ref().map(|f| f.message_id.as_str()),
            Some("msg_a_1"),
            "the text frontier is captured alongside"
        );

        // The call settles: the next body renders it as a timeline panel, so
        // the delivered live set drops it.
        let settled = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![
                text_at("回答", 100),
                tool(
                    "bash",
                    "call_1",
                    ToolStatus::Completed,
                    Some(150),
                    Some(serde_json::json!({ "command": "sleep 30" })),
                    Some("done"),
                ),
            ],
        )]);
        assert!(render_new_turn_parts(&mut acc, &settled));

        let built = acc.build_card_with_info();
        assert!(
            built.cursor.live_calls.is_empty(),
            "a settled call leaves the live set: {:?}",
            built.cursor.live_calls
        );
    }

    /// Spec #561: a body with no text/reasoning of its own keeps the chain's
    /// confirmed frontier — it must never regress to "nothing delivered".
    #[test]
    fn a_body_without_content_keeps_the_chains_frontier() {
        let mut acc = StreamAccumulator::new("test");
        acc.repoint_turn_anchor(&turn_anchor(0));
        let transcript =
            SessionTranscript::new(vec![message("msg_a_1", 100, vec![text_at("第一段。", 100)])]);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let built = acc.build_card_with_info();
        let frontier = built.cursor.frontier.expect("the text frontier");

        // The flush confirmed this frontier: mirror it into the base (a
        // confirmed write) and deliver a tool-only body afterwards.
        acc.set_cursor(RenderedCursor {
            frontier: Some(frontier.clone()),
            live_calls: Default::default(),
        });
        let tool_only = SessionTranscript::new(vec![message(
            "msg_a_2",
            200,
            vec![tool(
                "bash",
                "call_2",
                ToolStatus::Running,
                Some(250),
                Some(serde_json::json!({ "command": "sleep 30" })),
                None,
            )],
        )]);
        assert!(render_new_turn_parts(&mut acc, &tool_only));

        let built = acc.build_card_with_info();
        assert_eq!(
            built.cursor.frontier,
            Some(frontier),
            "the frontier does not regress on a text-free body"
        );
        assert_eq!(
            built.cursor.live_calls,
            ["call_2".to_string()].into_iter().collect()
        );
    }
    /// ADR-0071's frontier identity includes the part's server start time
    /// (spec #561, review #569): a replacement part in the same message slot
    /// with the same kind is a DIFFERENT part. The seed does not fail on it —
    /// the frontier is cut at 0, so the replacement renders in FULL while
    /// everything before it stays delivered — because dropping the seed would
    /// lose its tail entirely.
    #[test]
    fn a_replaced_part_in_the_frontier_slot_resolves_as_cut_zero() {
        let cursor = projection_cursor_at("msg_a_2000", 0, CursorPartKind::Text, Some(2_000), "答复", &[]);
        let replaced = SessionTranscript::new(vec![message(
            "msg_a_2000",
            2_000,
            // Same slot, same kind, longer than the delivered extent — only
            // the server start time differs.
            vec![text_at("另外的答复", 3_000)],
        )]);
        let seed = CursorSeed::resolve(&replaced, &cursor).expect("the slot resolves as cut zero");
        assert_eq!(
            seed.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(0),
            "a replaced part is cut at 0, never skipped"
        );
        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        acc.seed_projection(&cursor, seed);
        assert!(render_new_turn_parts(&mut acc, &replaced));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("另外的答复"),
            "the replacement renders in full: {text}"
        );

        let same = SessionTranscript::new(vec![message("msg_a_2000", 2_000, vec![text_at("答复", 2_000)])]);
        let seed = CursorSeed::resolve(&same, &cursor).expect("the recorded part still resolves");
        assert_eq!(
            seed.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(2),
            "the recorded part keeps its delivered extent"
        );
    }

    /// Only a live-set call the resolving read carries can be handed over
    /// (spec #561, review #569): a V2 read truncated at its page cap leaves a
    /// still-running call outside it, and the successor cannot render a panel
    /// it cannot see — the old card must keep that marker rather than strip
    /// it into nothing.
    #[test]
    fn a_live_set_call_outside_the_read_is_never_handed_over() {
        let transcript = SessionTranscript::new(vec![message(
            "msg_a_1",
            100,
            vec![
                text_at("回答", 100),
                tool(
                    "bash",
                    "call_seen",
                    ToolStatus::Running,
                    Some(150),
                    Some(serde_json::json!({ "command": "sleep 30" })),
                    None,
                ),
            ],
        )]);
        let cursor = RenderedCursor {
            frontier: None,
            live_calls: ["call_seen".to_string(), "call_gone".to_string()]
                .into_iter()
                .collect(),
        };
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("the cursor resolves");
        assert_eq!(
            seed.resolved_calls(),
            vec!["call_seen".to_string()],
            "a named call outside the read is never handed over"
        );

        // Every named call present: the successor renders them, so the old
        // card's running markers may go.
        let all_present = RenderedCursor {
            live_calls: ["call_seen".to_string()].into_iter().collect(),
            ..cursor.clone()
        };
        let seed = CursorSeed::resolve(&transcript, &all_present).expect("the cursor resolves");
        assert_eq!(
            seed.resolved_calls(),
            vec!["call_seen".to_string()],
            "every named call present resolves"
        );
    }

    /// Spec #561, review #569: V2 decodes text parts without `time.start`, so
    /// two parts in the same slot are indistinguishable by identity alone. The
    /// frontier's prefix digest tells growth from replacement: a part grown in
    /// place keeps its delivered prefix, so the seed resolves and renders only
    /// the tail.
    #[test]
    fn a_timestampless_part_grown_in_place_still_resolves() {
        let prefix = "第一段回答。";
        let full = format!("{prefix}第二段回答。");
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_anchor",
                MessageRole::User,
                Some(1_000),
                vec![text_part("问题")],
            ),
            message("msg_a_2000", 2_000, vec![text_part(&full)]),
        ]);
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, prefix, &[]);
        let seed = CursorSeed::resolve(&transcript, &cursor).expect("growth keeps the prefix");

        let mut acc = StreamAccumulator::new("proj");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        acc.seed_projection(&cursor, seed);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_info().card);
        assert!(
            text.contains("第二段回答。"),
            "the undelivered tail renders: {text}"
        );
        assert!(
            !text.contains(prefix),
            "the delivered prefix is not repeated: {text}"
        );
    }

    /// A timestampless REPLACEMENT with different content resolves as CUT 0
    /// (spec #561, review #569): the digest mismatches, so the slot is not the
    /// recorded part — but failing the seed would lose its tail, so the
    /// frontier renders it in full instead. The same content in the same slot
    /// is growth, not a replacement, and keeps its delivered extent.
    #[test]
    fn a_timestampless_replacement_resolves_as_cut_zero() {
        let cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, "答复", &[]);
        let replaced =
            SessionTranscript::new(vec![message("msg_a_2000", 2_000, vec![text_part("另外的答复")])]);
        let seed = CursorSeed::resolve(&replaced, &cursor).expect("the slot resolves as cut zero");
        assert_eq!(
            seed.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(0),
            "a digest mismatch cuts the part at 0 rather than skipping it"
        );
        let same = SessionTranscript::new(vec![message("msg_a_2000", 2_000, vec![text_part("答复")])]);
        let seed = CursorSeed::resolve(&same, &cursor).expect("the same content resolves");
        assert_eq!(
            seed.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(2),
            "the recorded content keeps its delivered extent"
        );
    }

    /// A cursor written by an older release carries no prefix digest: the seed
    /// falls back (no projection) rather than guess — the one-release
    /// migration seam (spec #561, review #569).
    #[test]
    fn a_cursor_without_a_prefix_digest_falls_back() {
        let mut cursor = projection_cursor("msg_a_2000", 0, CursorPartKind::Text, "答复", &[]);
        cursor.frontier.as_mut().expect("a frontier").prefix_digest = None;
        let transcript =
            SessionTranscript::new(vec![message("msg_a_2000", 2_000, vec![text_part("答复。")])]);
        assert!(
            CursorSeed::resolve(&transcript, &cursor).is_none(),
            "no digest, no projection"
        );
    }

    /// The message-first race's seed (spec #561, ticket #565, review #569): a
    /// frontier whose recorded prefix digest no longer matches the read — the
    /// orphan's part was rewritten in place — still delivers the rewritten
    /// part IN FULL before the new Turn's content, instead of falling back to
    /// the live set alone and losing the tail.
    #[test]
    fn a_message_first_seed_renders_a_rewritten_orphan_part_in_full() {
        let new_anchor = 2_000_000;
        let orphan = TurnAnchor {
            message_id: MessageId::new("msg_cola_old"),
            created_ms: new_anchor - 60_000,
        };
        let rewritten = "改写后的完整回答。";
        let transcript = SessionTranscript::new(vec![
            typed_message(
                "msg_cola_new",
                MessageRole::User,
                Some(new_anchor),
                vec![text_part("新的问题")],
            ),
            message_in_flight("a_orphan", new_anchor - 50_000, None, vec![text_part(rewritten)]),
        ]);
        // The cursor recorded a prefix that no longer exists in the read.
        let cursor = projection_cursor_at("a_orphan", 0, CursorPartKind::Text, None, "改写前的前缀", &[]);
        let seed =
            CursorSeed::for_orphan_resolving(&transcript, &cursor, &orphan).expect("the cursor resolves");
        assert!(
            seed.frontier.is_some(),
            "a digest mismatch resolves as cut zero, not a fallback"
        );

        let mut acc = StreamAccumulator::new("proj");
        acc.set_cola_message_id("msg_cola_new");
        acc.seed_projection(&cursor, seed);
        assert!(render_new_turn_parts(&mut acc, &transcript));
        let text = card_text(&acc.build_card_with_split().0);
        assert!(
            text.contains(rewritten),
            "the rewritten orphan answer renders in full: {text}"
        );
    }

    /// Spec #561, review #569: a part the server REWRITES (a new snapshot that
    /// does not extend the tracked content) replaces its timeline entry run
    /// instead of accumulating the old one — the card shows the replacement
    /// exactly once and the cursor records its digest at the new full length,
    /// so a restart resolves it instead of falling back as the legacy case.
    #[test]
    fn a_rewritten_part_replaces_its_entry_run_and_stamps_the_cursor() {
        let transcript = |text: &str| {
            SessionTranscript::new(vec![
                typed_message(
                    "msg_cola_anchor",
                    MessageRole::User,
                    Some(1_000),
                    vec![text_part("问题")],
                ),
                message("msg_a_2000", 2_000, vec![text_at(text, 2_000)]),
            ])
        };
        let mut acc = StreamAccumulator::new("t");
        acc.repoint_turn_anchor(&turn_anchor(1_000));
        assert!(render_new_turn_parts(&mut acc, &transcript("ABC")));
        // The server rewrote the part in place.
        assert!(render_new_turn_parts(&mut acc, &transcript("XYZ")));

        let built = acc.build_card_with_info();
        let text = card_text(&built.card);
        assert_eq!(
            text.matches("XYZ").count(),
            1,
            "the replacement renders once: {text}"
        );
        assert!(
            !text.contains("ABC"),
            "the rewritten-away content is not accumulated: {text}"
        );
        assert_eq!(
            built.cursor.frontier,
            Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Text,
                started_at: Some(2_000),
                delivered_chars: 3,
                prefix_digest: Some(cursor_prefix_digest("XYZ")),
            }),
            "the cursor records the replacement's full extent and digest"
        );

        // The persisted cursor resolves against the rewritten read (nothing
        // undelivered) and against a grown one (only the tail).
        let seed = CursorSeed::resolve(&transcript("XYZ"), &built.cursor).expect("the cursor resolves");
        assert_eq!(
            seed.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(3)
        );
        let grown = CursorSeed::resolve(&transcript("XYZ更多"), &built.cursor).expect("the cursor resolves");
        assert_eq!(
            grown.frontier.as_ref().map(|frontier| frontier.delivered_chars),
            Some(3),
            "growth still renders only the tail"
        );
    }

    // --- The Turn's change index (spec #797, ticket #477) -------------------

    /// One completed `edit` call carrying a recorded patch — the shape a Tool
    /// Panel renders. Both generations' settled shapes end here, so the
    /// fixture speaks only the neutral one.
    fn edit_part(call_id: &str, at_ms: i64, path: &str, plus: &str) -> Part {
        let patch = format!(
            "Index: {path}\n===================================================================\n--- {path}\n+++ {path}\n@@ -1 +1,2 @@\n-old {path}\n+{plus}\n+more {path}\n"
        );
        Part::Tool(ToolCall {
            identity: ToolIdentity {
                name: "edit".to_string(),
                call_id: call_id.to_string(),
            },
            status: ToolStatus::Completed,
            started_at: Some(at_ms),
            input: None,
            metadata: Some(serde_json::json!({ "diff": patch })),
            output: ToolOutput::default(),
            ..ToolCall::default()
        })
    }

    /// The Turn anchored at `msg_user_9`, with the given assistant parts.
    fn anchored_transcript(parts: Vec<Part>) -> SessionTranscript {
        SessionTranscript::new(vec![
            typed_message(
                "msg_user_9",
                MessageRole::User,
                Some(1_000),
                vec![text_part("改一下这两个文件")],
            ),
            message("msg_assistant", 1_100, parts),
        ])
    }

    /// A live accumulator carrying the session routing the button payload
    /// needs, anchored on the fixture user message.
    fn anchored_accumulator() -> StreamAccumulator {
        let mut acc = StreamAccumulator::new("proj");
        acc.set_session("ses_test");
        acc.apply_work_context(crate::bridge::turn::state::WorkContext {
            directory: "/tmp/cola-demo".to_string(),
            project_name: Some("cola-demo".to_string()),
            git: Default::default(),
        });
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_user_9"),
            created_ms: 1_000,
        });
        acc
    }

    fn turn_diff_button(card: &serde_json::Value) -> Option<&serde_json::Value> {
        card["body"]["elements"]
            .as_array()?
            .iter()
            .find(|element| element::is(element, ElementTag::Button) && element["value"]["op"] == "turn_diff")
    }

    /// Acceptance: a terminal card renders the settled index — line and button
    /// together — with the footer still last. The button names the Turn by its
    /// anchor (`from`) and carries the exact `op`/`session_id`/`directory`
    /// routing the click needs.
    #[test]
    fn a_terminal_card_renders_the_settled_index_and_button() {
        let mut acc = anchored_accumulator();
        acc.set_card_state(CardState::Done);
        acc.set_turn_diff_stats(crate::backend::TurnDiffStats {
            files: 2,
            additions: 4,
            deletions: 2,
        });

        let (card, full) = acc.build_card_with_split();
        assert!(!full, "the index fits one card");

        let text = card_text(&card);
        assert!(
            text.contains("📝 本轮期间工作区变化 · 2 files · +4 −2"),
            "the index line names the settled files and counts: {text}"
        );

        let button = turn_diff_button(&card).expect("the complete-diff button renders");
        assert_eq!(button["text"]["content"], "🔍 查看完整变化");
        assert_eq!(
            button["value"],
            serde_json::json!({
                "op": "turn_diff",
                "session_id": "ses_test",
                "from": "msg_user_9",
                "directory": "/tmp/cola-demo",
            })
        );

        // The footer keeps its place: hr + footer, both after the button.
        let elements = card["body"]["elements"].as_array().unwrap();
        let button_pos = elements
            .iter()
            .position(|element| element == button)
            .expect("the button is a body element");
        let footer_pos = elements.len() - 1;
        assert_eq!(element::tag(&elements[footer_pos - 1]), Some(ElementTag::Hr));
        assert!(
            elements[footer_pos]["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("📁 cola-demo")),
            "the footer stays last: {:?}",
            elements[footer_pos]
        );
        assert!(button_pos < footer_pos, "the index precedes the footer");
    }

    /// Rendering a Turn NEVER writes the change index: even with recorded
    /// edits, the running card and a terminal card no settle read has reached
    /// carry nothing. The settle read is the only writer (ADR-0087, #830).
    #[test]
    fn rendering_a_turn_never_writes_a_change_index() {
        let transcript = anchored_transcript(vec![
            edit_part("call_edit_a", 1_100, "src/a.rs", "A"),
            edit_part("call_edit_b", 1_200, "src/b.rs", "B"),
        ]);
        let mut acc = anchored_accumulator();
        acc.set_card_state(CardState::Streaming);
        assert!(render_new_turn_parts(&mut acc, &transcript));

        let running = acc.build_card_with_split().0;
        assert!(
            !card_text(&running).contains("📝 本轮期间工作区变化"),
            "{running}"
        );
        assert!(turn_diff_button(&running).is_none(), "{running}");

        acc.set_card_state(CardState::Done);
        let unsettled = acc.build_card_with_split().0;
        assert!(
            !card_text(&unsettled).contains("📝 本轮期间工作区变化"),
            "the render must not invent counts for a terminal card: {unsettled}"
        );
        assert!(turn_diff_button(&unsettled).is_none(), "{unsettled}");
    }

    /// A running Turn carries no index even when settled counts are present:
    /// the whole index is a terminal-card fact (ADR-0087). The terminal state
    /// is what reveals it.
    #[test]
    fn a_running_card_carries_no_index_even_with_settled_counts() {
        let mut acc = anchored_accumulator();
        acc.set_card_state(CardState::Streaming);
        acc.set_turn_diff_stats(crate::backend::TurnDiffStats {
            files: 1,
            additions: 2,
            deletions: 1,
        });

        let running = acc.build_card_with_split().0;
        assert!(
            !card_text(&running).contains("📝 本轮期间工作区变化"),
            "{running}"
        );
        assert!(turn_diff_button(&running).is_none(), "{running}");

        acc.set_card_state(CardState::Done);
        let settled = acc.build_card_with_split().0;
        assert!(
            card_text(&settled).contains("📝 本轮期间工作区变化 · 1 files · +2 −1"),
            "{settled}"
        );
        assert!(turn_diff_button(&settled).is_some(), "{settled}");
    }

    /// Acceptance: when the Turn splits, only the last card carries the index
    /// line and the button; a finalized prefix must not offer an entry.
    #[test]
    fn only_the_last_split_card_carries_the_index_and_button() {
        let parts: Vec<Part> = (0..60)
            .map(|i| {
                tool(
                    "read",
                    &format!("call_read_{i}"),
                    ToolStatus::Completed,
                    Some(1_100 + i),
                    Some(serde_json::json!({ "filePath": format!("src/{i}.rs") })),
                    Some("content"),
                )
            })
            .collect();

        let mut acc = anchored_accumulator();
        acc.set_card_state(CardState::Done);
        acc.set_turn_diff_stats(crate::backend::TurnDiffStats {
            files: 2,
            additions: 4,
            deletions: 2,
        });
        assert!(render_new_turn_parts(&mut acc, &anchored_transcript(parts)));

        let mut cards = Vec::new();
        loop {
            let (card, full) = acc.build_card_with_split();
            cards.push(card);
            if !full {
                break;
            }
            assert!(cards.len() < 10, "the fixture must terminate");
        }
        assert!(cards.len() > 1, "the fixture must split");

        for (i, card) in cards[..cards.len() - 1].iter().enumerate() {
            assert!(
                turn_diff_button(card).is_none(),
                "finalized card {i} must not offer the button: {card}"
            );
            assert!(
                !card_text(card).contains("📝 本轮期间工作区变化"),
                "finalized card {i} must not offer the index line: {card}"
            );
        }

        let last = cards.last().unwrap();
        assert!(
            card_text(last).contains("📝 本轮期间工作区变化 · 2 files · +4 −2"),
            "the live chunk carries the index line: {last}"
        );
        let button = turn_diff_button(last).expect("the live chunk carries the button");
        assert_eq!(button["value"]["from"], "msg_user_9");
    }

    /// Acceptance: an anchorless card renders no button even when counts were
    /// captured — an entry that cannot name its Turn would open another
    /// Turn's diff.
    #[test]
    fn an_anchorless_card_renders_no_index_and_no_button() {
        // Counts present, anchor absent: a card that never captured its user
        // message must not offer an entry it cannot scope to its own Turn.
        let mut acc = StreamAccumulator::new("proj");
        acc.set_session("ses_test");
        acc.apply_work_context(crate::bridge::turn::state::WorkContext {
            directory: "/tmp/cola-demo".to_string(),
            project_name: Some("cola-demo".to_string()),
            git: Default::default(),
        });
        acc.set_turn_diff_stats(crate::backend::TurnDiffStats {
            files: 1,
            additions: 1,
            deletions: 1,
        });
        acc.set_card_state(CardState::Done);

        let card = acc.build_card_with_split().0;
        assert!(!card_text(&card).contains("📝 本轮期间工作区变化"));
        assert!(turn_diff_button(&card).is_none());

        // The same counts WITH the anchor do render: the guard is the anchor,
        // not the stats.
        acc.repoint_turn_anchor(&TurnAnchor {
            message_id: MessageId::new("msg_user_9"),
            created_ms: 1_000,
        });
        let anchored = acc.build_card();
        assert!(card_text(&anchored).contains("📝 本轮期间工作区变化 · 1 files · +1 −1"));
        assert!(turn_diff_button(&anchored).is_some());
    }

    /// ADR-0113: a render pass scoped to a chain writes nothing once a successor
    /// (a new Turn's install) owns the session's accumulator. The check runs
    /// under the same `cards` lock the takeover installs under, so a superseded
    /// renderer can never inject its own transcript's parts into the successor's
    /// card.
    #[tokio::test]
    async fn a_chain_scoped_pass_stops_when_the_chain_moved() {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let backend = Arc::new(MockBackend::new(realistic_parts()));
        let platform = Arc::new(RecordingPlatform::new());
        let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
        let sid = "ses_chain_scope";
        let cards = app.core.cards_handle();
        Turn::seed_card(&cards, sid, Some("om_scope")).await;
        Turn::set_turn_anchor(&cards, sid, &turn_anchor(0)).await;
        let armed = Turn::card_chain_id(&cards, sid).await.expect("the armed chain");
        // A successor owns the session's card now.
        Turn::seed_card(&cards, sid, Some("om_successor")).await;
        assert_ne!(
            Turn::card_chain_id(&cards, sid).await,
            Some(armed),
            "the successor installed a new chain"
        );

        let transcript = SessionTranscript::default();
        let pass = Turn::render_and_flush_in_chain(
            &cards,
            &app.sessions_handle(),
            &app.client,
            &app.requests_handle(),
            sid,
            &transcript,
            armed,
        )
        .await;
        assert!(pass.is_none(), "the superseded pass stops without writing");
        assert!(
            platform.updated_cards().await.is_empty(),
            "no card write came from the superseded chain"
        );
    }
}
