//! The question card's click handlers: answer composition, switching the open
//! question, submit, defer and reject. `kind.rs` keeps the trait surface; the
//! decision path lives here so both stay within the function and file budgets.

use std::sync::Arc;

use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::{CardsHandle, FlowHandles, RequestsHandle};
use crate::bridge::pollers::result_card;
use crate::bridge::question::{MultiOutcome, action_toast, qa_completion_body, question_replay_card};
use crate::bridge::turn::Turn;
use crate::feishu::card::budget::SurfaceBudget;
use crate::feishu::card::clip;

use super::delivery::{
    Origin, RECEIPT_MAX_CHARS, Residue, ack_inline_card, already_handled_result, cancelled_receipt,
    denied_receipt, failed_result_card, handled_elsewhere_receipt, refresh_question_block, resolve_blocks,
    settle_ack,
};
use super::flow::RequestFlow;
use super::kind::{DEFER_PIN_RELEASE_TIMEOUT_MS, question_surface};

/// One question-card callback, parsed once so each arm's handler takes a single
/// context instead of the trait's twelve parameters.
pub(super) struct QuestionClick<'a> {
    pub(super) session_id: &'a str,
    pub(super) req_id: &'a str,
    pub(super) reply: &'a str,
    pub(super) value: &'a serde_json::Value,
    pub(super) directory: Option<&'a str>,
    pub(super) inline: bool,
    pub(super) host: &'a Option<String>,
    pub(super) clicked: Option<&'a str>,
    pub(super) scope: crate::backend::types::RequestScope,
    /// The trait's label for this kind, for the neutral result cards.
    pub(super) kind: &'a str,
    /// A Location Form shares the question kind but settles none of the
    /// session-backed rules (ADR-0103).
    pub(super) location_form: bool,
}

pub(super) async fn answer_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    let index = click
        .value
        .get("question_index")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let answer_value = click.value.get("answer").and_then(|v| v.as_str());
    // "confirm" carries no typed answer (the selection is already recorded).
    // A blank custom-add submission gets an explicit hint; a reply carrying no
    // answer at all (malformed/stale) stays silent. An explicit empty string
    // (`Some("")`) is a present value and proceeds to field validation, where
    // a string without minLength accepts it.
    if click.reply == "custom" && answer_value.is_none_or(str::is_empty) {
        return Some(CardActionResult {
            card: None,
            toast: Some("请输入自定义答案".to_string()),
        });
    }
    let answer = match answer_value {
        Some(answer) => answer.to_string(),
        None if click.reply == "confirm" => String::new(),
        None => return None,
    };
    // A request is submitted ONLY when every question has an answer
    // (`reply_question` expects all of them).
    if flow.is_answered(&handles.requests, click.req_id).await {
        // Finalized before (double-click): re-serve the winning
        // click's result, falling back to the generic ack while it
        // is still in flight.
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    // #130: no state entry means the request is no longer ours —
    // never reply against a request cola can no longer see.
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    // The state must still be live: a gone entry means the card is
    // stale (raced a sweep or a settle). Never a silent no-op.
    let fetched = flow
        .with_question_state(click.req_id, |state| {
            (
                state.len(),
                state.is_multi(index),
                state.request().questions.get(index).cloned(),
            )
        })
        .await;
    let Some((n, multi, field)) = fetched else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    // "custom"/"confirm" only exist on multi-select questions.
    if (click.reply == "custom" || click.reply == "confirm") && !multi {
        return None;
    }
    if let Some(error) = answer_validation_error(index, field.as_ref(), multi, &answer) {
        return Some(CardActionResult {
            card: None,
            toast: Some(error),
        });
    }
    // Multi-select answers compose in the SEPARATE toggles slot;
    // the answers slot holds only FINAL answers (single-select
    // clicks, confirmed multi-selects). The separation is what lets
    // a multi-select stay open while the user keeps toggling, without
    // ever auto-submitting mid-composition.
    let mutated = flow
        .with_question_state(click.req_id, |state| {
            let revision = state.revision();
            let mut outcome = None;
            if multi {
                // Read the selection BEFORE mutating so the toast can
                // tell add from remove, and a deduped custom from a
                // fresh one.
                let selected = state.toggle_selected(index, &answer);
                match click.reply {
                    "custom" => {
                        outcome = Some(if selected {
                            MultiOutcome::Duplicate
                        } else {
                            MultiOutcome::Added
                        });
                        state.record_append(index, &answer);
                    }
                    // A stale card may re-confirm an already-done
                    // question (re-render hasn't removed the button
                    // yet, and other questions remain open); `confirm`
                    // is a no-op then, never overwriting the locked
                    // answer with the (now-empty) toggles slot.
                    "confirm" => state.confirm(index),
                    _ => {
                        outcome = Some(if selected {
                            MultiOutcome::Removed
                        } else {
                            MultiOutcome::Added
                        });
                        state.record_toggle(index, &answer);
                    }
                }
            } else {
                state.record_answer(index, &answer);
            }
            let count = state.merge().0;
            let mutated = state.revision() != revision;
            (count, state.paint(), outcome, mutated)
        })
        .await;
    let Some((answered_count, paint, outcome, mutated)) = mutated else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    // A Location Form's live card is not repainted by a restart
    // (that would wipe typed text), so persist what its controls
    // now show: the restored state must submit exactly the visible
    // selection (ADR-0103).
    if click.location_form && mutated {
        flow.persist_location_form_partial(click.req_id).await;
    }
    if answered_count == n {
        return submit_answered_question(flow, handles, click).await;
    }
    render_question_progress(flow, handles, click, n - answered_count, mutated, &paint, outcome).await
}

fn answer_validation_error(
    index: usize,
    field: Option<&crate::backend::types::QuestionInfo>,
    multi: bool,
    answer: &str,
) -> Option<String> {
    if multi {
        return None;
    }
    let field = field?;
    crate::backend::types::form_answer_field_error(index, field, &[answer.to_string()])
}

pub(super) async fn submit_answered_question(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    // All questions answered → claim the request and submit.
    // The claim is atomic: a click that loses the race re-serves
    // the winning result instead of replying again.
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    // The claim does not pin the state: re-validate so a sweep
    // racing the claim cannot submit an empty snapshot.
    let Some(snapshot) = flow.question_snapshot(click.req_id).await else {
        return Some(
            flow.missing_after_claim(&handles.requests, click.req_id, click.directory, click.inline)
                .await,
        );
    };
    if let Some(error) =
        crate::backend::types::form_answers_validation_error(&snapshot.fields, &snapshot.answers)
    {
        flow.unmark_answered(&handles.requests, click.req_id).await;
        return Some(CardActionResult {
            card: None,
            toast: Some(error),
        });
    }
    let answers = crate::backend::types::build_form_answers(&snapshot.fields, &snapshot.answers);
    // A resolving click reserves its receipt's position BEFORE the
    // backend reply (issue #1023): content a render delivers while the
    // reply is in flight must sort after the receipt, not above it.
    let reservation = Turn::reserve_interaction_cut(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        click.req_id,
    )
    .await;
    if let Some(r) = settle_question_reply(
        flow,
        &handles.cards,
        &handles.requests,
        click.req_id,
        click.kind,
        reply_question_scoped(
            &handles.backend,
            click.session_id,
            click.req_id,
            Some(&answers),
            click.directory,
            click.scope,
        )
        .await,
        reservation,
        click.inline,
        click.host,
        click.session_id,
        click.clicked,
        false,
        click.scope,
    )
    .await
    {
        return Some(r);
    }
    tracing::info!(
        "Question answered: {} session={}",
        click.req_id,
        click
            .value
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    );
    let cached = resolve_blocks(
        flow,
        &handles.cards,
        &handles.requests,
        click.host,
        click.session_id,
        Origin::Click {
            clicked: click.clicked,
        },
        &[click.req_id.to_string()],
        Residue::PerBlock(&|_| question_receipt(&snapshot.fields, &snapshot.answers)),
    )
    .await;
    let mut r = result_card(
        "✅ 已回答",
        "green",
        &qa_completion_body(&snapshot.fields, &snapshot.answers),
    );
    // This click answered the last question: a claimed snapshot
    // must repaint (or, when its liveness check is unknown, must
    // not keep dead buttons).
    r.toast = Some("已回答".to_string());
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    // Re-served verbatim to a losing double-click.
    flow.remember_answered_result(click.req_id, &r).await;
    Some(r)
}

/// The card a click that changed some but not all questions returns:
/// an ack carrying the updated block, or a rebuilt surface.
pub(super) async fn render_question_progress(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
    remaining: usize,
    mutated: bool,
    paint: &crate::bridge::question::QuestionPaint,
    outcome: Option<MultiOutcome>,
) -> Option<CardActionResult> {
    if !mutated {
        // A duplicate or stale click changed nothing, and a rebuild
        // would recreate the open box from the server's draft. It
        // must still answer — but only the settlement above needs
        // to run for a click that DID change the state.
        Some(CardActionResult {
            card: None,
            toast: Some(action_toast(click.reply, remaining, outcome)),
        })
    } else if click.inline {
        // Inline: the ack carries the clicked card with the updated
        // display state (已选/✅ markers) — the mechanism that
        // reliably refreshes the clicked card after a callback; a
        // PATCH around the callback leaves it on its pre-answer
        // state. The clicked card is refreshed through its handle
        // when one is known, so the update lands even on a card
        // that is no longer the accumulator's current card.
        let req = flow.question_request(click.req_id).await;
        let card = match req {
            Some(req) => {
                refresh_question_block(
                    &handles.cards,
                    click.host,
                    click.session_id,
                    click.clicked,
                    click.req_id,
                    &req,
                    click.directory.unwrap_or(""),
                    flow,
                )
                .await
            }
            None => None,
        };
        let r = CardActionResult {
            card: match card {
                Some(card) => Some(card),
                None => ack_inline_card(&handles.cards, click.host, click.session_id).await,
            },
            toast: Some(action_toast(click.reply, remaining, outcome)),
        };
        Some(r)
    } else {
        // Still questions left: return an updated card that shows the
        // answered ones as done and the rest open.
        let req = flow.question_request(click.req_id).await;
        let Some(req) = req else {
            return Some(flow.missing_question_result(click.directory, click.inline).await);
        };
        let card = question_surface(flow, &req, click.directory.unwrap_or(""), paint);
        let mut r = CardActionResult {
            card: Some(card),
            toast: None,
        };
        r.toast = Some(action_toast(click.reply, remaining, outcome));
        Some(r)
    }
}

/// A switch between questions (issue #917 part 3): the folded
/// question's 作答这道题 button is a form SUBMIT, so the text in the
/// open question's box arrives with it. Record every input the
/// submit carried as its question's draft, open the target, and
/// repaint — the new open question's box is seeded from that draft,
/// so switching never loses what the Host typed.
pub(super) async fn open_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    let target = click
        .value
        .get("question_index")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    // #130: same gate as "answer" — a state-less click must not
    // repaint against a request cola can no longer see.
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    let switched = switch_question_state(flow, click, target).await;
    let Some(switched) = switched else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    // The open question (and any draft the submit carried) is part
    // of the card's visible state; persist it for the restart
    // re-adoption, which must not repaint the card (ADR-0103).
    if click.location_form {
        flow.persist_location_form_partial(click.req_id).await;
    }
    let Some(req) = flow.question_request(click.req_id).await else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    // The paint is read AFTER the mutation, never carried across the
    // awaits: a concurrent answer that landed in between must not be
    // overwritten by this click's older view (ADR-0094).
    let paint = flow
        .with_question_state(click.req_id, |state| state.paint())
        .await
        .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(req.questions.len()));
    let toast = switch_toast(target, switched, &paint.done);
    // A dropped switch (stale, already answered, already open)
    // repaints only when nothing can be lost: with no typed box open
    // the repaint is what lets a card whose ack Feishu discarded
    // catch up. While a box IS open it must not — the rebuild would
    // seed it from the server's draft and erase what the client
    // alone holds.
    let typed_box_open =
        crate::feishu::card::question::open_index(req.questions.len(), &paint.done, paint.open)
            .and_then(|open| req.questions.get(open))
            .is_some_and(crate::feishu::card::question::renders_typed_input);
    if matches!(switched, SwitchApplied::Refused | SwitchApplied::Stale) && typed_box_open {
        return Some(CardActionResult {
            // A refused switch may still have recorded its draft.
            card: None,
            toast: Some(toast),
        });
    }
    if click.inline {
        let card = refresh_question_block(
            &handles.cards,
            click.host,
            click.session_id,
            click.clicked,
            click.req_id,
            &req,
            click.directory.unwrap_or(""),
            flow,
        )
        .await;
        return Some(CardActionResult {
            card: match card {
                Some(card) => Some(card),
                None => ack_inline_card(&handles.cards, click.host, click.session_id).await,
            },
            toast: Some(toast),
        });
    }
    let card = question_surface(flow, &req, click.directory.unwrap_or(""), &paint);
    Some(CardActionResult {
        card: Some(card),
        toast: Some(toast),
    })
}

/// Record the drafts a switch rode and open the target question. `None`
/// when the question state is gone.
pub(super) async fn switch_question_state(
    flow: &RequestFlow,
    click: &QuestionClick<'_>,
    target: usize,
) -> Option<SwitchApplied> {
    flow.with_question_state(click.req_id, |state| {
        if record_ride_drafts(state, click) {
            return SwitchApplied::Stale;
        }
        if state.switch_open(target) {
            SwitchApplied::Opened
        } else {
            SwitchApplied::Refused
        }
    })
    .await
}

/// Record the drafts carried by a question-switch or option-page submit, and
/// say whether the box it rode is stale. Shared by both navigation actions so
/// the race guard and the empty-box clear cannot drift.
fn record_ride_drafts(state: &mut crate::bridge::question::QuestionState, click: &QuestionClick<'_>) -> bool {
    let drafts = draft_inputs(click.value);
    // A switch rides the box it was submitted with, so it is honoured only
    // while that box is still the open one: two taps racing on the pre-switch
    // card (both carrying Q0's text) must not let the older one overwrite the
    // newer choice once it lands last. Which box it rode comes from the name,
    // or the payload's input name for a card rendered before that segment.
    let from = click
        .value
        .get("from_index")
        .and_then(|v| v.as_u64())
        .map(|i| i as usize)
        .or_else(|| drafts.first().map(|(index, _)| *index));
    let stale = match from {
        Some(from) => state.open() != Some(from),
        None => state.open().is_some_and(|open| {
            state
                .request()
                .questions
                .get(open)
                .is_some_and(crate::feishu::card::question::renders_typed_input)
        }),
    };
    if stale {
        return true;
    }
    // A submit that carries a form payload WITHOUT the box it rode had that
    // box emptied: record the clear, or the old draft would be seeded back. A
    // callback with no `form_value` at all is a value-only client (ADR-0094),
    // which never carried the text — clearing would erase a draft it did not
    // touch.
    let carries_form = click.value.get("form_value").is_some();
    if let Some(from) = from
        && carries_form
        && !drafts.iter().any(|(index, _)| *index == from)
    {
        state.record_draft(from, "");
    }
    for (index, text) in drafts {
        state.record_draft(index, text);
    }
    false
}

/// One option-list page turn (#1283): a question keeps its own option page,
/// independent of the open question and #1428's question page. A typed draft
/// rides a form submit; a stale ride or an unavailable page is refused without
/// repainting (or answering).
pub(super) async fn option_page_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    let question_index = click
        .value
        .get("question_index")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let target = click
        .value
        .get("option_page")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    let moved = switch_option_page_state(flow, click, question_index, target).await;
    let Some(moved) = moved else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    if click.location_form {
        flow.persist_location_form_partial(click.req_id).await;
    }
    let Some(req) = flow.question_request(click.req_id).await else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    let paint = flow
        .with_question_state(click.req_id, |state| state.paint())
        .await
        .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(req.questions.len()));
    let toast = option_page_toast(target, moved);
    let typed_box_open =
        crate::feishu::card::question::open_index(req.questions.len(), &paint.done, paint.open)
            .and_then(|open| req.questions.get(open))
            .is_some_and(crate::feishu::card::question::renders_typed_input);
    if moved != OptionPageApplied::Opened && typed_box_open {
        return Some(CardActionResult {
            card: None,
            toast: Some(toast),
        });
    }
    if click.inline {
        let card = refresh_question_block(
            &handles.cards,
            click.host,
            click.session_id,
            click.clicked,
            click.req_id,
            &req,
            click.directory.unwrap_or(""),
            flow,
        )
        .await;
        return Some(CardActionResult {
            card: match card {
                Some(card) => Some(card),
                None => ack_inline_card(&handles.cards, click.host, click.session_id).await,
            },
            toast: Some(toast),
        });
    }
    let card = question_surface(flow, &req, click.directory.unwrap_or(""), &paint);
    Some(CardActionResult {
        card: Some(card),
        toast: Some(toast),
    })
}

/// Move `question_index` to option page `target`, carrying any typed draft.
/// `None` when the question state is gone.
async fn switch_option_page_state(
    flow: &RequestFlow,
    click: &QuestionClick<'_>,
    question_index: usize,
    target: usize,
) -> Option<OptionPageApplied> {
    flow.with_question_state(click.req_id, |state| {
        if record_ride_drafts(state, click) {
            return OptionPageApplied::Stale;
        }
        match state.switch_option_page(question_index, target) {
            crate::bridge::question::OptionPageMove::Opened => OptionPageApplied::Opened,
            crate::bridge::question::OptionPageMove::Unchanged => OptionPageApplied::SamePage,
            crate::bridge::question::OptionPageMove::Unavailable => OptionPageApplied::Unavailable,
        }
    })
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OptionPageApplied {
    Opened,
    SamePage,
    Unavailable,
    Stale,
}

fn option_page_toast(target: usize, applied: OptionPageApplied) -> String {
    match applied {
        OptionPageApplied::Opened => format!("已切到第 {} 页选项", target + 1),
        OptionPageApplied::SamePage => "已经是这一页选项".to_string(),
        OptionPageApplied::Unavailable => "该选项页已失效".to_string(),
        OptionPageApplied::Stale => "已按最新的选择更新".to_string(),
    }
}

pub(super) async fn submit_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    // Finalize with whatever was answered (empty for the rest).
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    // #130: same gate as "answer" — a state-less click must not
    // blind-reply. Placed before the claim so a gated click leaves
    // no answered mark behind.
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    // Atomic claim: a click that loses the race re-serves the
    // winning result.
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    if let Err(error) = absorb_submit_edits(flow, click).await {
        flow.unmark_answered(&handles.requests, click.req_id).await;
        return Some(CardActionResult {
            card: None,
            toast: Some(error),
        });
    }
    // The claim does not pin the state: re-validate so a sweep
    // racing the claim cannot turn this into a blind reply.
    let Some(snapshot) = flow.question_snapshot(click.req_id).await else {
        return Some(
            flow.missing_after_claim(&handles.requests, click.req_id, click.directory, click.inline)
                .await,
        );
    };
    if let Some(error) =
        crate::backend::types::form_answers_validation_error(&snapshot.fields, &snapshot.answers)
    {
        flow.unmark_answered(&handles.requests, click.req_id).await;
        return Some(CardActionResult {
            card: None,
            toast: Some(error),
        });
    }
    let answers = crate::backend::types::build_form_answers(&snapshot.fields, &snapshot.answers);
    // A resolving click reserves its receipt's position BEFORE the
    // backend reply (issue #1023): content a render delivers while the
    // reply is in flight must sort after the receipt, not above it.
    let reservation = Turn::reserve_interaction_cut(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        click.req_id,
    )
    .await;
    if let Some(r) = settle_question_reply(
        flow,
        &handles.cards,
        &handles.requests,
        click.req_id,
        click.kind,
        reply_question_scoped(
            &handles.backend,
            click.session_id,
            click.req_id,
            Some(&answers),
            click.directory,
            click.scope,
        )
        .await,
        reservation,
        click.inline,
        click.host,
        click.session_id,
        click.clicked,
        false,
        click.scope,
    )
    .await
    {
        return Some(r);
    }
    Some(finish_question_submission(flow, handles, click, &snapshot).await)
}

/// A bottom-submit click can carry typed text for the open question's input.
/// Absorb it into the snapshot before replying, so a blank submit never
/// silently discards an edit (or a cleared prefilled default) and falls back to
/// the schema default. Invalid typed edits are rejected with a clear error and
/// leave the pending state unchanged so the user can correct them.
async fn absorb_submit_edits(flow: &RequestFlow, click: &QuestionClick<'_>) -> Result<(), String> {
    let inputs = draft_inputs(click.value);
    let from = click
        .value
        .get("from_index")
        .and_then(|v| v.as_u64())
        .map(|index| index as usize);
    let carries_form = click.value.get("form_value").is_some();
    let answer = click.value.get("answer").and_then(|v| v.as_str());
    let outcome = flow
        .with_question_state(click.req_id, |state| {
            let mut edits: Vec<(usize, String)> = Vec::new();
            for (index, text) in inputs {
                if state
                    .request()
                    .questions
                    .get(index)
                    .is_some_and(crate::feishu::card::question::renders_typed_input)
                {
                    edits.push((index, text.to_string()));
                }
            }
            if edits.is_empty() {
                let open = from.or_else(|| state.open());
                if let Some(index) = open.filter(|index| {
                    state
                        .request()
                        .questions
                        .get(*index)
                        .is_some_and(crate::feishu::card::question::renders_typed_input)
                }) {
                    if carries_form {
                        // The form payload omitted the open box: the user
                        // cleared it (a prefilled default included).
                        edits.push((index, String::new()));
                    } else if let Some(answer) = answer {
                        edits.push((index, answer.to_string()));
                    }
                }
            }
            let mut to_record: Vec<(usize, String)> = Vec::with_capacity(edits.len());
            for (index, text) in edits {
                let Some(field) = state.request().questions.get(index) else {
                    continue;
                };
                if text.trim().is_empty()
                    && matches!(
                        field.kind,
                        crate::backend::types::FormFieldKind::Number
                            | crate::backend::types::FormFieldKind::Integer
                            | crate::backend::types::FormFieldKind::String
                    )
                    && !field.required
                    && field.default_value.is_none()
                {
                    // An untouched optional typed field with no default is
                    // omitted (satisfying e.g. an optional string minLength)
                    // rather than validated as an invalid empty value. A
                    // required empty-allowed string and a cleared prefilled
                    // default are recorded explicitly below.
                    continue;
                }
                if let Some(error) =
                    crate::backend::types::form_answer_field_error(index, field, std::slice::from_ref(&text))
                {
                    return Err(error);
                }
                to_record.push((index, text));
            }
            for (index, text) in to_record {
                state.record_answer(index, &text);
            }
            Ok(())
        })
        .await;
    match outcome {
        Some(result) => result,
        None => Ok(()),
    }
}

/// 「稍后」: withdraw the card WITHOUT declining (ADR-0103). The form
/// stays pending; only the explicit 「取消」 reject settles it. No
/// timer ever auto-declines. The dismissal is persisted, so a later
/// sweep or a restart does not push the card again until a reopen
/// clears it.
pub(super) async fn defer_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    if !click.location_form {
        return None;
    }
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| question_replay_card(click.inline)),
        );
    }
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    // Take the SAME atomic claim an answer/cancel takes, so a
    // defer racing a reply cannot withdraw a card that is being
    // settled (and leave it claiming "still pending" forever).
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        // The winner may still be in flight. Do NOT claim it was
        // answered: a defer can abort and leave the form pending,
        // so the truthful answer is "processing, retry".
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| CardActionResult {
                    card: None,
                    toast: Some("正在处理，请稍后重试".to_string()),
                }),
        );
    }
    // The claim does not pin the state: re-validate so a sweep
    // racing the click cannot withdraw a vanished request.
    let Some(req) = flow.question_request(click.req_id).await else {
        return Some(
            flow.missing_after_claim(&handles.requests, click.req_id, click.directory, click.inline)
                .await,
        );
    };
    let card = crate::feishu::card::question::build_location_form_deferred_card(
        req.server.as_deref(),
        req.message.as_deref(),
    );
    // The durable dismissal is written BEFORE the replacement card
    // is PATCHed, so a terminal card can never sit over a record
    // that still says pushed: the record is what a restart and
    // `/mcp` trust (ADR-0103). A failed record write keeps the
    // live card answerable; a failed card write leaves the form
    // reopenable. The dismissal makes 「稍后」 survive a restart.
    // The owning directory is required for the record's prune
    // predicate: fall back to the remembered one rather than
    // persisting an empty directory (which cannot be mapped).
    let owner_dir = match click.directory {
        Some(dir) if !dir.is_empty() => dir.to_string(),
        _ => flow.question_dir(click.req_id).await.unwrap_or_default(),
    };
    let committed = flow
        .defer_standalone_surface(handles, click.req_id, &owner_dir, &card, click.clicked)
        .await;
    // A defer is not an answer: release the claim so a reopened
    // (or still-clickable) card can answer later.
    flow.unmark_answered(&handles.requests, click.req_id).await;
    if committed {
        // The dismissal is committed, so the form is no longer a
        // waiting push even when the card PATCH failed or timed
        // out: release the pin now, bounded so it cannot spend the
        // callback's ack budget; a timed-out release is retried by
        // the next sweep, which no longer sees the sent-card
        // record.
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(DEFER_PIN_RELEASE_TIMEOUT_MS),
            handles
                .waits
                .message_pins
                .release(&handles.platform, click.req_id),
        )
        .await;
    }
    // The ack card is the clicked card's write: a card PATCH issued
    // inside a card-action handler is overwritten when the
    // callback's own ack lands without a card (Feishu restores the
    // pre-click card), which is why every 稍后 PATCH before this
    // change flashed the grey card for ~300 ms and then put the form
    // straight back. `defer_standalone_surface` therefore PATCHes
    // only a tracked card that is not the clicked one. Only a
    // COMMITTED dismissal may be painted: a failed record write
    // leaves the live card fully answerable.
    Some(CardActionResult {
        card: committed.then(|| card.clone()),
        toast: Some(if committed {
            "已稍后处理".to_string()
        } else {
            "稍后处理未完成，请重试".to_string()
        }),
    })
}

/// The completion card after a submitted question: resolve the blocks, paint
/// the answer, and remember the result for a losing double-click.
pub(super) async fn finish_question_submission(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
    snapshot: &super::flow::QuestionSnapshot,
) -> CardActionResult {
    tracing::info!(
        "Question submitted: {} session={}",
        click.req_id,
        click
            .value
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
    );
    let cached = resolve_blocks(
        flow,
        &handles.cards,
        &handles.requests,
        click.host,
        click.session_id,
        Origin::Click {
            clicked: click.clicked,
        },
        &[click.req_id.to_string()],
        Residue::PerBlock(&|_| question_receipt(&snapshot.fields, &snapshot.answers)),
    )
    .await;
    let mut r = result_card(
        "✅ 已回答",
        "green",
        &qa_completion_body(&snapshot.fields, &snapshot.answers),
    );
    r.toast = Some("已提交".to_string());
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    // Re-served verbatim to a losing double-click.
    flow.remember_answered_result(click.req_id, &r).await;
    r
}

pub(super) async fn reject_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    question_reject_or_cancel_click(flow, handles, click, false).await
}

/// Explicit cancel of a form (ACP elicitation `cancel`), distinct from
/// `reject`/`decline`. A URL consent card still goes through its own URL
/// completion path; a form card cancels through the backend cancel seam even
/// when no prompt is active (e.g. a request-scoped `session/set_title` form).
pub(super) async fn cancel_question_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    if let Some(req) = flow.question_request(click.req_id).await
        && req.is_url()
    {
        return url_elicitation_click(flow, handles, click).await;
    }
    question_reject_or_cancel_click(flow, handles, click, true).await
}

fn reject_or_cancel_fallback(inline: bool, cancel: bool) -> CardActionResult {
    let mut r = if cancel {
        result_card("🚫 已取消回答", "grey", "已取消回答 AI 的问题。")
    } else {
        result_card("🚫 已拒绝回答", "red", "已拒绝回答 AI 的问题。")
    };
    if inline {
        r.card = None;
    }
    r
}

fn reject_or_cancel_result(cancel: bool) -> CardActionResult {
    if cancel {
        let mut r = result_card("🚫 已取消回答", "grey", "已取消回答 AI 的问题。");
        r.toast = Some("已取消回答".to_string());
        r
    } else {
        let mut r = result_card("🚫 已拒绝回答", "red", "已拒绝回答 AI 的问题。");
        r.toast = Some("已拒绝回答".to_string());
        r
    }
}

async fn question_reject_or_cancel_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
    cancel: bool,
) -> Option<CardActionResult> {
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| reject_or_cancel_fallback(click.inline, cancel)),
        );
    }
    // #130: same gate as "answer" — a state-less click must not
    // blind-reply. Placed before the claim so a gated click leaves
    // no answered mark behind.
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    // Atomic claim: a click that loses the race re-serves the
    // winning result.
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| reject_or_cancel_fallback(click.inline, cancel)),
        );
    }
    // The claim does not pin the state: re-validate so a sweep
    // racing the claim cannot reject/cancel against a vanished request.
    if !flow.question_state_live(click.req_id).await {
        return Some(
            flow.missing_after_claim(&handles.requests, click.req_id, click.directory, click.inline)
                .await,
        );
    }
    // A resolving click reserves its receipt's position BEFORE the
    // backend reply (issue #1023): content a render delivers while the
    // reply is in flight must sort after the receipt, not above it.
    let reservation = Turn::reserve_interaction_cut(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        click.req_id,
    )
    .await;
    let result = if cancel {
        cancel_question_scoped(&handles.backend, click.session_id, click.req_id, click.directory).await
    } else {
        reply_question_scoped(
            &handles.backend,
            click.session_id,
            click.req_id,
            None,
            click.directory,
            click.scope,
        )
        .await
    };
    if let Some(r) = settle_question_reply(
        flow,
        &handles.cards,
        &handles.requests,
        click.req_id,
        click.kind,
        result,
        reservation,
        click.inline,
        click.host,
        click.session_id,
        click.clicked,
        true,
        click.scope,
    )
    .await
    {
        return Some(r);
    }
    if cancel {
        tracing::info!("Question cancelled: {}", click.req_id);
    } else {
        tracing::info!("Question rejected: {}", click.req_id);
    }
    let cached = resolve_blocks(
        flow,
        &handles.cards,
        &handles.requests,
        click.host,
        click.session_id,
        Origin::Click {
            clicked: click.clicked,
        },
        &[click.req_id.to_string()],
        if cancel {
            Residue::PerBlock(&cancelled_receipt)
        } else {
            Residue::PerBlock(&denied_receipt)
        },
    )
    .await;
    let mut r = reject_or_cancel_result(cancel);
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    // Re-served verbatim to a losing double-click.
    flow.remember_answered_result(click.req_id, &r).await;
    Some(r)
}

/// One click on a URL elicitation consent card: accept, decline or cancel.
/// The three actions stay distinct through the backend seam so ACP replies
/// with the matching `accept` / `decline` / `cancel` action; accept also
/// returns the clickable target link in its completion card.
pub(super) async fn url_elicitation_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> Option<CardActionResult> {
    if !matches!(click.reply, "accept" | "decline" | "cancel") {
        return None;
    }
    if flow.is_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| url_elicitation_fallback(click.inline)),
        );
    }
    if let Some(result) = flow
        .question_gate(click.req_id, click.directory, click.inline)
        .await
    {
        return Some(result);
    }
    let Some(req) = flow.question_request(click.req_id).await else {
        return Some(flow.missing_question_result(click.directory, click.inline).await);
    };
    if !req.is_url() {
        return None;
    }
    if !flow.try_mark_answered(&handles.requests, click.req_id).await {
        return Some(
            flow.answered_result(click.req_id)
                .await
                .unwrap_or_else(|| url_elicitation_fallback(click.inline)),
        );
    }
    if !flow.question_state_live(click.req_id).await {
        return Some(
            flow.missing_after_claim(&handles.requests, click.req_id, click.directory, click.inline)
                .await,
        );
    }
    let url = req.url.clone().unwrap_or_default();
    let reservation = Turn::reserve_interaction_cut(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        click.req_id,
    )
    .await;
    let reply = send_url_elicitation_action(handles, click).await;
    if let Some(result) = settle_question_reply(
        flow,
        &handles.cards,
        &handles.requests,
        click.req_id,
        click.kind,
        reply,
        reservation,
        click.inline,
        click.host,
        click.session_id,
        click.clicked,
        click.reply != "accept",
        click.scope,
    )
    .await
    {
        return Some(result);
    }
    let r = finish_url_elicitation_click(flow, handles, click, &url).await;
    flow.remember_answered_result(click.req_id, &r).await;
    Some(r)
}

fn url_elicitation_fallback(inline: bool) -> CardActionResult {
    let mut r = result_card(
        "⚠️ 链接请求处理失败",
        "red",
        "该链接请求已经处理或已失效，请使用最新卡片。",
    );
    if inline {
        r.card = None;
    }
    r
}

async fn send_url_elicitation_action(
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
) -> crate::error::Result<()> {
    match click.reply {
        "accept" => {
            reply_question_scoped(
                &handles.backend,
                click.session_id,
                click.req_id,
                Some(&[]),
                click.directory,
                click.scope,
            )
            .await
        }
        "decline" => {
            reply_question_scoped(
                &handles.backend,
                click.session_id,
                click.req_id,
                None,
                click.directory,
                click.scope,
            )
            .await
        }
        "cancel" => {
            cancel_question_scoped(&handles.backend, click.session_id, click.req_id, click.directory).await
        }
        _ => Ok(()),
    }
}

async fn finish_url_elicitation_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &QuestionClick<'_>,
    url: &str,
) -> CardActionResult {
    let receipt = match click.reply {
        "accept" => "✅ 已接受链接请求".to_string(),
        "decline" => denied_receipt("链接请求"),
        _ => "🚫 已取消链接请求".to_string(),
    };
    let cached = resolve_blocks(
        flow,
        &handles.cards,
        &handles.requests,
        click.host,
        click.session_id,
        Origin::Click {
            clicked: click.clicked,
        },
        &[click.req_id.to_string()],
        Residue::PerBlock(&|_| receipt.clone()),
    )
    .await;
    let mut r = match click.reply {
        "accept" => CardActionResult {
            card: Some(crate::feishu::card::question::build_url_elicitation_accepted_card(url)),
            toast: None,
        },
        "decline" => result_card("🚫 已拒绝", "red", "已拒绝该外部链接请求。"),
        _ => result_card("🚫 已取消", "grey", "已取消该外部链接请求。"),
    };
    r.toast = Some(match click.reply {
        "accept" => "已接受".to_string(),
        "decline" => "已拒绝".to_string(),
        _ => "已取消".to_string(),
    });
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    r
}

/// Cancel a pending question/elicitation without selecting decline (ACP's
/// `cancel` action). A Location Form has no URL cancel surface here.
pub(super) async fn cancel_question_scoped(
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    req_id: &str,
    directory: Option<&str>,
) -> crate::error::Result<()> {
    let Some(dir) = directory else {
        return Err(crate::error::BridgeError::OpenCode(
            "question card carries no directory".into(),
        ));
    };
    backend
        .clone()
        .for_directory(dir)
        .cancel_question(session_id, req_id)
        .await
}

/// The typed drafts a switch submit carried. The card's one input is named
/// `custom_<question index>`, so the name itself says which question the text
/// belongs to — a stale card that was showing a different question open cannot
/// misfile the draft into the wrong slot.
pub(super) fn draft_inputs(value: &serde_json::Value) -> Vec<(usize, &str)> {
    let Some(form) = value.get("form_value").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    form.iter()
        .filter_map(|(name, text)| {
            let index = name.strip_prefix("custom_")?.parse::<usize>().ok()?;
            Some((index, text.as_str()?))
        })
        .collect()
}

/// What a switch submit did to the request's state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitchApplied {
    /// The target is now the open question.
    Opened,
    /// The target is finalized, out of range, or was already open — only a stale
    /// card or a double tap can ask for those.
    Refused,
    /// The submit came from a box that is no longer the open question: an older
    /// tap landed after a newer one, so it is dropped and the newer choice
    /// stands.
    Stale,
}

/// Toast for a switch click: names the question now open, or says why nothing
/// moved.
pub(super) fn switch_toast(target: usize, applied: SwitchApplied, done: &[bool]) -> String {
    match applied {
        SwitchApplied::Opened => format!("已切到第 {} 题", target + 1),
        SwitchApplied::Stale => "已按最新的选择更新".to_string(),
        // An index past the end can only come from a stale card: it names no
        // question, so it cannot be called answered.
        SwitchApplied::Refused if target >= done.len() => "这张卡片已过期".to_string(),
        SwitchApplied::Refused if done.get(target).copied().unwrap_or(false) => "这道题已经答完".to_string(),
        SwitchApplied::Refused => format!("已经停在第 {} 题", target + 1),
    }
}

/// Apply a question reply's outcome to the guard and the in-flight state:
/// - `Ok`: the reply landed — drop the request's remembered state and return
///   `None` (the caller renders its completion card).
/// - 404: resolved elsewhere — drop the state, remember the neutral card (so a
///   losing click re-serves it) and return it.
/// - other: genuine failure — keep the state, roll the claim back for a retry,
///   and return the failure card.
#[allow(clippy::too_many_arguments)] // the click context is what the helper settles
pub(super) async fn settle_question_reply(
    flow: &RequestFlow,
    cards: &CardsHandle,
    requests: &RequestsHandle,
    req_id: &str,
    kind: &str,
    result: crate::error::Result<()>,
    reservation: Option<u64>,
    inline: bool,
    host: &Option<String>,
    session_id: &str,
    clicked: Option<&str>,
    cancel: bool,
    scope: crate::backend::types::RequestScope,
) -> Option<CardActionResult> {
    let location_form = scope == crate::backend::types::RequestScope::Location;
    match result {
        Ok(()) => {
            flow.remove_question(req_id).await;
            flow.sent_cards.lock().await.remove(req_id);
            flow.surfaces.remove_standalone(req_id);
            // A settled Location Form must not leave a record behind: while a
            // listing lags, that record would suppress a fresh card (or show
            // 已推送 with no card). No-op for a session-backed request.
            flow.surfaces.remove_location_form(req_id);
            None
        }
        Err(e) if e.is_not_found() => {
            tracing::info!("Question already resolved: {}", e);
            flow.remove_question(req_id).await;
            flow.sent_cards.lock().await.remove(req_id);
            flow.surfaces.remove_standalone(req_id);
            flow.surfaces.remove_location_form(req_id);
            // The click found the request gone: leave the neutral "handled
            // elsewhere" receipt on the clicked card, carried in the ack like
            // any other resolution (ADR-0038, rules 3+4).
            let cached = resolve_blocks(
                flow,
                cards,
                requests,
                host,
                session_id,
                Origin::Click { clicked },
                &[req_id.to_string()],
                Residue::PerBlock(&handled_elsewhere_receipt),
            )
            .await;
            let mut r = already_handled_result(kind, inline, "该问题已处理");
            settle_ack(cards, host, session_id, inline, cached, &mut r).await;
            flow.remember_answered_result(req_id, &r).await;
            Some(r)
        }
        Err(e) if location_form => {
            // A Location Form's 404 is ALWAYS retryable (the wire cannot tell
            // a wrong location from a cancelled pooled loser), and every other
            // failure is retryable too: the card, its surface and the
            // pushed/dismissed record survive, and only a complete sweep that
            // no longer lists the form withdraws it. Keep the clicked card
            // (no replacement) and say the answer did not land.
            tracing::warn!("location form reply did not land ({}): {}", req_id, e);
            flow.unmark_answered(requests, req_id).await;
            if let Some(token) = reservation {
                Turn::forget_interaction_reservation(
                    cards,
                    host.as_deref().unwrap_or(session_id),
                    req_id,
                    token,
                )
                .await;
            }
            Some(CardActionResult {
                card: None,
                toast: Some(if cancel {
                    "取消未送达，请稍后重试".to_string()
                } else {
                    "答复未送达，请稍后重试".to_string()
                }),
            })
        }
        Err(e) => {
            tracing::error!("question reply failed: {}", e);
            flow.unmark_answered(requests, req_id).await;
            if let Some(token) = reservation {
                Turn::forget_interaction_reservation(
                    cards,
                    host.as_deref().unwrap_or(session_id),
                    req_id,
                    token,
                )
                .await;
            }
            Some(failed_result_card(
                inline,
                "该问题处理失败，请重试。",
                "处理失败，请重试",
            ))
        }
    }
}

/// Route a question reply/cancel to the instance owning the session. The card
/// carries the owning directory (ADR-0010) and the form's session id (V2's
/// session-scoped reply routes); without the directory the reply can't be
/// routed, so surface the failure instead of guessing at the server cwd
/// instance.
pub(super) async fn reply_question_scoped(
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    req_id: &str,
    answers: Option<&[crate::backend::types::FormAnswer]>,
    directory: Option<&str>,
    scope: crate::backend::types::RequestScope,
) -> crate::error::Result<()> {
    let Some(dir) = directory else {
        return Err(crate::error::BridgeError::OpenCode(
            "question card carries no directory".into(),
        ));
    };
    let backend = backend.clone().for_directory(dir);
    // A Location Form has no Session: its route carries the owning directory
    // and the generation's own location placeholder, so the adapter owns both
    // (ADR-0103). The bridge never reads the wire sentinel.
    if scope == crate::backend::types::RequestScope::Location {
        return match answers {
            Some(answers) => backend.reply_location_form(req_id, answers).await,
            None => backend.reject_location_form(req_id).await,
        };
    }
    match answers {
        Some(answers) => backend.reply_question(session_id, req_id, answers).await,
        None => backend.reject_question(session_id, req_id).await,
    }
}

/// The Interaction Receipt for a resolved question:
/// `✅ 已回答：Which color should I use? Red；Which size? L` — each question's
/// own text (not its short header) with the answers chosen for it; a skipped
/// slot reads 未作答. `answers[i]` is the finalized selection for field `i`
/// (`None` = never answered); option values render as their display labels.
///
/// The text is clipped per question so several fit the one-line residue, but it
/// still says what was asked: a Codex question's header is a 12-character label
/// (`Color`), which alone would leave the reader unable to tell what the card
/// had just answered.
pub(super) fn question_receipt(
    questions: &[crate::backend::types::QuestionInfo],
    answers: &[Option<Vec<String>>],
) -> String {
    let parts: Vec<String> = questions
        .iter()
        .enumerate()
        .map(|(i, qi)| {
            let label = crate::feishu::card::question::question_label(qi, 40);
            match answers
                .get(i)
                .and_then(|slot| slot.as_ref())
                .filter(|a| !a.is_empty())
            {
                Some(values) => format!("{label} {}", qi.display_values(values).join("、")),
                None => format!("{label} （未作答）"),
            }
        })
        .collect();
    if parts.is_empty() {
        return "✅ 已回答".to_string();
    }
    clip::clip(&format!("✅ 已回答：{}", parts.join("；"))).cut(SurfaceBudget::chars(RECEIPT_MAX_CHARS))
}
