//! The permission card's click handlers: the callback parse, the first-step and
//! confirmation controls, the approval proof, the reply, and the result card.
//! `kind.rs` keeps the trait surface (list, prepare, card building); the
//! decision path lives here so both stay within the function and file budgets.

use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::FlowHandles;
use crate::bridge::pollers::result_card;
use crate::bridge::surfaces::CompanionDelivery;
use crate::bridge::turn::Turn;
use crate::feishu::card::budget::SurfaceBudget;
use crate::feishu::card::clip;
use crate::feishu::card::permission::FallbackLoss;

use super::companion::{
    companion_target_digest, describe_permission_for, describe_permission_target_summary,
    patterns_target_digest,
};
use super::delivery::{
    DENIED_PREFIX, Origin, RECEIPT_MAX_CHARS, Residue, ack_inline_card, already_handled_result,
    failed_result_card, handled_elsewhere_receipt, receipt_line, resolve_blocks, settle_ack,
};
use super::flow::RequestFlow;
use super::kind::{
    AUTOACCEPT_RECEIPT, InteractionKind, PendingRequest, name_surface, permission_overflow, set_auto_accept,
};
use crate::backend::types::{
    PermissionOption, PermissionOptionKind, default_permission_options, is_legacy_permission_options,
    permission_options_digest,
};

/// What the click's verification read proved about the request it was
/// approving. One value drives the forced decision, the residue and the result
/// card, so the four states cannot drift.
pub(super) enum ClickProof {
    /// No verification read (a denial, no directory, or a request already gone).
    None,
    /// The server holds the request; `delivery` is its confirmed companion (or
    /// `None` for an in-budget request).
    Confirmed {
        request: crate::backend::types::PermissionRequest,
        delivery: Option<CompanionDelivery>,
    },
    /// The user explicitly risk-confirmed an over-budget approval from the
    /// fallback card: no companion exists, but the button's digest matches the
    /// request the server still holds. This is the ONE deliberate exception to
    /// the delivery proof (ADR-0102 / #1013), and it is narrow: only the
    /// fallback confirmation button carries `risk_confirmed`.
    RiskConfirmed {
        request: crate::backend::types::PermissionRequest,
    },
    /// An over-budget request whose only record is an uncertain marker; the
    /// re-read request carries its offered reject id when one exists.
    Uncertain {
        request: crate::backend::types::PermissionRequest,
    },
    /// An over-budget request with no matching companion record.
    Missing {
        request: crate::backend::types::PermissionRequest,
    },
}

impl ClickProof {
    pub(super) fn is_blocked(&self) -> bool {
        matches!(self, Self::Uncertain { .. } | Self::Missing { .. })
    }

    /// The offered reject option id from the blocked request, if any.
    pub(super) fn offered_reject_option_id(&self) -> Option<&str> {
        match self {
            Self::Uncertain { request } | Self::Missing { request } => request.reject_option_id(),
            _ => None,
        }
    }
}

/// One permission-card callback, parsed once so the click's phase handlers take
/// a single context instead of the trait's eleven parameters.
pub(super) struct PermissionClick<'a> {
    pub(super) session_id: &'a str,
    pub(super) req_id: &'a str,
    pub(super) value: &'a serde_json::Value,
    /// The raw decision the button carried.
    pub(super) reply: &'a str,
    /// The text the clicked button showed, or the raw decision when a
    /// malformed/stale callback omitted it.
    pub(super) label: &'a str,
    pub(super) color: &'a str,
    pub(super) directory: Option<&'a str>,
    /// A fallback click always acks its own standalone card, never a live
    /// streaming card (ADR-0102 / #1013).
    pub(super) inline: bool,
    pub(super) host: &'a Option<String>,
    pub(super) clicked: Option<&'a str>,
    pub(super) always_supported: bool,
    pub(super) loss: FallbackLoss,
    /// Whether the clicked card was a budget summary rather than a fallback.
    pub(super) summary: bool,
    /// The risk path is the fallback confirmation only: `risk_confirmed`
    /// without the fallback marker is a forged/malformed callback and takes the
    /// ordinary proof.
    pub(super) risk_surface: bool,
    /// The target digest as lowercase hex on the callback. `value` is only
    /// guaranteed to be a JSON object, and a u64 above 2^53 does not survive a
    /// double/string round-trip; a missing or malformed digest is a mismatch,
    /// never a panic.
    pub(super) digest: Option<u64>,
    /// Only approvals need the surface proof: deny and Auto-Accept never approve
    /// unseen text, so a changed target must not divert them into a rebuilt
    /// fallback card.
    pub(super) approval: bool,
    /// The selected Permission Option kind (approval vs refusal, immediate vs
    /// persistent), so result copy and toasts follow the option the agent
    /// offered rather than its id spelling.
    pub(super) option_kind: PermissionOptionKind,
    /// The request's reject option id carried on a legacy callback, for a
    /// forced refusal when the surface proof is blocked.
    pub(super) reject_option_id: Option<&'a str>,
    /// The selected option's index in the authoritative request's option list.
    /// New cards always carry it; long option ids are resolved from the
    /// re-read pending request at click time instead of riding the callback.
    pub(super) option_index: Option<usize>,
    /// Fingerprint of the ordered option list this card was rendered from.
    /// New cards always carry it; a click verifies it against the re-read
    /// pending request before resolving or replying. Legacy callbacks omit it.
    pub(super) options_digest: Option<&'a str>,
}

/// A stale-card result: the pending request no longer carries the option list
/// this card was rendered from, so nothing is replied, claimed, or approved.
fn stale_permission_card(click: &PermissionClick<'_>) -> CardActionResult {
    tracing::warn!(
        "permission {}: card option fingerprint no longer matches the pending request; \
         treating the click as a stale card",
        click.req_id
    );
    failed_result_card(
        click.inline,
        "该权限卡片已过期，未发送任何选择；请等待新的权限卡片或重试。",
        "权限卡片已过期，请重试",
    )
}

/// Read the authoritative pending request and verify a new card's option
/// fingerprint. Legacy callbacks without a fingerprint return `Ok(None)` and
/// keep their old behavior; a failed or vanished read returns a retryable
/// result instead of deciding on a guess.
async fn verified_pending_permission(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> Result<Option<crate::backend::types::PermissionRequest>, CardActionResult> {
    let Some(expected) = click.options_digest else {
        return Ok(None);
    };
    let Some(p) = pending_permission_request(flow, handles, click.req_id, click.directory).await else {
        return Err(failed_result_card(
            true,
            "无法读取该权限请求的选项，请重试。",
            "无法读取选项，请重试",
        ));
    };
    if permission_options_digest(&p.options) != expected {
        return Err(stale_permission_card(click));
    }
    Ok(Some(p))
}

/// Whether a pending request still carries the exact option list the callback
/// was rendered from. A legacy callback with no fingerprint always matches.
fn callback_options_match(
    request: &crate::backend::types::PermissionRequest,
    expected: Option<&str>,
) -> bool {
    expected.is_none_or(|expected| permission_options_digest(&request.options) == expected)
}

/// The toast for an ordinary permission decision.
pub(super) fn toast_for(option_kind: PermissionOptionKind) -> String {
    match option_kind {
        PermissionOptionKind::AllowOnce => "已允许本次执行".to_string(),
        PermissionOptionKind::AllowAlways => "已允许，后续将自动放行".to_string(),
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => "已拒绝".to_string(),
    }
}

/// The companion delivery proof for a request whose card showed a summary.
/// ANY overflow — the summed target budget or the rendered-body ceiling — needs
/// the one companion proof; neither is exempt. A stale record is `Missing`, an
/// uncertain marker is `Uncertain`; the caller turns either into a forced
/// refusal.
pub(super) fn companion_proof(
    flow: &RequestFlow,
    req_id: &str,
    p: &crate::backend::types::PermissionRequest,
) -> ClickProof {
    let digest = companion_target_digest(p);
    match flow.surfaces.delivered_companion(req_id, digest) {
        Some(delivery) => ClickProof::Confirmed {
            request: p.clone(),
            delivery: Some(delivery),
        },
        None => {
            if flow.surfaces.matching_companion(req_id, digest).is_some() {
                ClickProof::Uncertain { request: p.clone() }
            } else {
                ClickProof::Missing { request: p.clone() }
            }
        }
    }
}

/// The fallback card's allow buttons are FIRST-STEP only: they show a
/// confirmation card and must not reply, claim, or touch any block.
pub(super) async fn confirm_permission_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> CardActionResult {
    let (decision, kind, surface) = confirm_decision(click.value);
    if let Err(result) = verified_pending_permission(flow, handles, click).await {
        return result;
    }
    // A card from an older build carries a numeric digest (or none): re-read
    // the request and rebuild an actionable fallback card instead of ending on
    // a buttonless ack.
    if click.digest.is_none() {
        return rebuild_fallback_from_server(
            flow,
            handles,
            click.req_id,
            click.directory,
            click.session_id,
            click.host,
            click.loss,
            click.inline,
        )
        .await;
    }
    let confirmation = async {
        let dir = click.directory?;
        let carried = callback_permission_options(click.value);
        let custom_options = click
            .value
            .get("custom_options")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| {
                carried
                    .as_deref()
                    .is_some_and(|options| !is_legacy_permission_options(options, click.always_supported))
            });
        let legacy_options = carried.unwrap_or_else(|| default_permission_options(click.always_supported));
        let name = click
            .value
            .get("option_name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                legacy_options
                    .iter()
                    .find(|option| option.option_id == decision)
                    .map(|option| option.name.clone())
            })
            .unwrap_or_else(|| decision.clone());
        let selected = PermissionOption {
            option_id: decision,
            name,
            kind,
        };
        fallback_confirmation_card(
            flow,
            click.req_id,
            click.session_id,
            dir,
            &selected,
            click.option_index,
            click.options_digest,
            surface,
            click.always_supported,
            custom_options,
            click.digest,
            click.loss,
        )
        .await
    }
    .await;
    let Some(card) = confirmation else {
        return rebuild_fallback_from_server(
            flow,
            handles,
            click.req_id,
            click.directory,
            click.session_id,
            click.host,
            click.loss,
            click.inline,
        )
        .await;
    };
    CardActionResult {
        card: Some(card),
        toast: Some("请再次确认".to_string()),
    }
}

/// 取消 on the confirmation card returns to the fallback card. Like the first
/// step it replies nothing and claims nothing.
pub(super) async fn cancel_permission_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> CardActionResult {
    let verified = match verified_pending_permission(flow, handles, click).await {
        Ok(verified) => verified,
        Err(result) => return result,
    };
    if click.digest.is_none() {
        return rebuild_fallback_from_server(
            flow,
            handles,
            click.req_id,
            click.directory,
            click.session_id,
            click.host,
            click.loss,
            click.inline,
        )
        .await;
    }
    let summary = flow
        .sent_cards
        .lock()
        .await
        .get(click.req_id)
        .map(|c| c.summary.clone());
    let Some(summary) = summary.filter(|s| !s.is_empty()) else {
        return rebuild_fallback_from_server(
            flow,
            handles,
            click.req_id,
            click.directory,
            click.session_id,
            click.host,
            click.loss,
            click.inline,
        )
        .await;
    };
    let custom_options = click
        .value
        .get("custom_options")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let options = if let Some(p) = verified {
        p.options
    } else if let Some(options) = callback_permission_options(click.value) {
        options
    } else {
        match pending_permission_request(flow, handles, click.req_id, click.directory).await {
            Some(p) => p.options,
            None if custom_options => {
                return failed_result_card(
                    true,
                    "无法读取该权限请求的选项，请重试。",
                    "无法读取选项，请重试",
                );
            }
            None => default_permission_options(click.always_supported),
        }
    };
    let mut card = fallback_card_from_callback(
        click.value,
        click.session_id,
        click.req_id,
        click.directory,
        &summary,
        &options,
        click.digest.unwrap_or_default(),
        click.loss,
    );
    name_surface(
        flow,
        &mut card,
        click.req_id,
        click.session_id,
        click.directory.unwrap_or(""),
    );
    CardActionResult {
        card: Some(card),
        toast: Some("已取消".to_string()),
    }
}

/// "开启自动授权": turn on the session's Auto-Accept and approve the current
/// (plus any other) pending permission in one interaction — no new message,
/// unlike typing `/autoaccept on`. The backend never sees a control verb as a
/// reply; `set_auto_accept` approves each pending request through its own
/// allow-once option id and flips the cola-side flag.
pub(super) async fn enable_auto_accept_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> CardActionResult {
    if let Err(result) = verified_pending_permission(flow, handles, click).await {
        return result;
    }
    let dir = action_directory(click.directory, handles, click.session_id).await;
    let mut cached = None;
    if flow.try_mark_answered(&handles.requests, click.req_id).await {
        // The reply below unblocks the turn; reserve the mode receipt's
        // position first so a message rendered while it is in flight follows
        // the receipt (issue #1023).
        let reservation = Turn::reserve_interaction_cut_for_session(
            &handles.cards,
            click.host.as_deref().unwrap_or(click.session_id),
            click.req_id,
        )
        .await;
        let Some(approved) = set_auto_accept(
            &handles.sessions,
            &handles.requests,
            &handles.backend,
            click.session_id,
            &dir,
            true,
        )
        .await
        else {
            // The flag did not persist, so nothing was approved and the mode
            // did not change. Release the click's claim and leave the CARD
            // ALONE: replacing a standalone permission card with a buttonless
            // result would strand a still-pending request (the sweep's `seen`
            // set will not re-surface it), and the user must be able to retry
            // either decision.
            release_autoaccept_click(flow, handles, click, reservation).await;
            return CardActionResult {
                card: None,
                toast: Some("自动授权状态保存失败，请重试。".to_string()),
            };
        };
        // The toggle only approves requests with an allow-once option. If the
        // clicked request was not approved (no allow-once option, or the list
        // raced past it), leave its card actionable instead of synthesizing a
        // receipt for a request still pending on the backend.
        if !approved.iter().any(|id| id == click.req_id) {
            release_autoaccept_click(flow, handles, click, reservation).await;
            if !approved.is_empty() {
                let _ = settle_autoaccept_blocks(flow, handles, click, &approved).await;
            }
            return CardActionResult {
                card: None,
                toast: Some("已开启自动授权".to_string()),
            };
        }
        cached = settle_autoaccept_blocks(flow, handles, click, &approved).await;
        tracing::info!(
            "Auto-Accept enabled via permission card on session {} (approved {})",
            click.session_id,
            approved.len()
        );
    }
    let mut r = result_card(
        "✅ 已开启自动授权",
        "blue",
        "该会话后续权限请求将自动批准；卡片无法完整显示的目标也会批准（见日志）。",
    );
    r.toast = Some("已开启自动授权".to_string());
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

/// Release an Auto-Accept click's claim and receipt reservation when the
/// clicked request did not resolve: the card must remain actionable.
async fn release_autoaccept_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    reservation: Option<u64>,
) {
    flow.unmark_answered(&handles.requests, click.req_id).await;
    if let Some(token) = reservation {
        Turn::forget_interaction_reservation(
            &handles.cards,
            click.host.as_deref().unwrap_or(click.session_id),
            click.req_id,
            token,
        )
        .await;
    }
}

/// Resolve every block the toggle approved into its one shared mode receipt.
/// The clicked block's own reservation is inherited by the shared receipt; the
/// others' reservations are dropped first (issue #1023).
async fn settle_autoaccept_blocks(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    approved: &[String],
) -> Option<serde_json::Value> {
    let others: Vec<String> = approved
        .iter()
        .filter(|id| *id != click.req_id)
        .cloned()
        .collect();
    Turn::drop_interaction_reservations(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        &others,
    )
    .await;
    resolve_blocks(
        flow,
        &handles.cards,
        &handles.requests,
        click.host,
        click.session_id,
        Origin::Click {
            clicked: click.clicked,
        },
        approved,
        Residue::Single(AUTOACCEPT_RECEIPT),
    )
    .await
}

/// Verify an approval against the server's pending list: the list is the
/// authority on what the request still is, and the payload only describes what
/// the card displayed. A failed read is not a decision — the request stays
/// `seen`, so the click is refused and left retryable rather than turned into a
/// buttonless result nothing would resurface.
pub(super) async fn permission_click_proof(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> Result<ClickProof, CardActionResult> {
    if !click.approval {
        return Ok(ClickProof::None);
    }
    let Some(dir) = click.directory else {
        return Ok(ClickProof::None);
    };
    let listed = crate::bridge::bounded_call(
        "permission click: list pending",
        flow.list_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
        handles.backend.clone().for_directory(dir).list_permissions(),
    )
    .await;
    match listed {
        Some(Ok(perms)) => match perms.iter().find(|p| p.request_id == click.req_id) {
            Some(p) => {
                if !callback_options_match(p, click.options_digest) {
                    return Err(stale_permission_card(click));
                }
                proof_for_pending(flow, handles, click, dir, p).await
            }
            None => Ok(ClickProof::None),
        },
        // The target is unknown, so the approval is not verifiable: refuse to
        // decide this time and let the click be retried.
        Some(Err(e)) => {
            tracing::warn!("permission {}: could not verify its target: {e}", click.req_id);
            Err(failed_result_card(
                true,
                "无法校验该权限请求的目标，未批准；请重试。",
                "无法校验目标，未批准",
            ))
        }
        None => {
            tracing::warn!(
                "permission {}: verifying its target timed out; not approved",
                click.req_id
            );
            Err(failed_result_card(
                true,
                "无法校验该权限请求的目标，未批准；请重试。",
                "无法校验目标，未批准",
            ))
        }
    }
}

/// The proof for the request the server still lists: a surface that carried a
/// digest must match it; a summary card's companion must prove delivery; and a
/// stale one offers the fallback card rather than approving unseen text.
pub(super) async fn proof_for_pending(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    dir: &str,
    p: &crate::backend::types::PermissionRequest,
) -> Result<ClickProof, CardActionResult> {
    let expected = patterns_target_digest(p);
    if click.risk_surface || click.summary {
        // A surface that carried a digest must still match the re-read request
        // — regardless of whether the request is over budget NOW. Otherwise a
        // shrunk target would borrow the surface's approval.
        if click.digest != Some(expected) {
            let loss = if click.risk_surface {
                click.loss
            } else {
                // A summary card's companion was confirmed for the previous
                // target; do not claim its send was unknown.
                FallbackLoss::PreviousDelivered
            };
            return Err(recover_from_risk_mismatch(
                flow,
                handles,
                p,
                dir,
                click.session_id,
                click.host,
                click.req_id,
                loss,
                click.digest.is_some(),
                click.inline,
            )
            .await);
        }
        return Ok(if click.risk_surface {
            ClickProof::RiskConfirmed { request: p.clone() }
        } else {
            // A summary card's plain allow still needs the companion delivery
            // proof for this text.
            companion_proof(flow, click.req_id, p)
        });
    }
    if permission_overflow(p).is_none() {
        // A legacy summary card (no button digest) whose request now fits: a
        // companion record still proves the card was a summary, so its delivery
        // must match. A stale one offers the fallback card rather than
        // approving unseen text.
        if flow.surfaces.companion(click.req_id).is_some() {
            return match flow
                .surfaces
                .delivered_companion(click.req_id, companion_target_digest(p))
            {
                Some(delivery) => Ok(ClickProof::Confirmed {
                    request: p.clone(),
                    delivery: Some(delivery),
                }),
                None => Err(recover_from_risk_mismatch(
                    flow,
                    handles,
                    p,
                    dir,
                    click.session_id,
                    click.host,
                    click.req_id,
                    FallbackLoss::PreviousDelivered,
                    true,
                    click.inline,
                )
                .await),
            };
        }
        return Ok(ClickProof::Confirmed {
            request: p.clone(),
            delivery: None,
        });
    }
    Ok(companion_proof(flow, click.req_id, p))
}

/// The result body of a click with no verified request: the standalone card's
/// own summary when the click landed on it, else the inline block's one-line
/// target. Read before `resolve_blocks` forgets either, and only for a click
/// that has no verified request to describe — an allow never needs them.
pub(super) async fn clicked_permission_body(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    proof: &ClickProof,
) -> Option<String> {
    if !matches!(proof, ClickProof::None) {
        return None;
    }
    let block_target = handles
        .cards
        .card_handles
        .lock()
        .await
        .target_of(click.req_id)
        .map(str::to_string);
    let standalone = flow.sent_cards.lock().await.get(click.req_id).cloned();
    let standalone_clicked = match (click.clicked, standalone.as_ref()) {
        (Some(message_id), Some(sent)) => sent.message_id == message_id,
        // No clicked-card id: a session with no live card means the click
        // landed on the standalone surface.
        (None, Some(_)) => !click.inline,
        _ => false,
    };
    Some(unverified_result_body(
        click.label,
        standalone_clicked,
        standalone.as_ref().map(|sent| sent.summary.as_str()),
        block_target.as_deref(),
    ))
}

/// Resolve the option id a permission click should send to the adapter:
/// blocked proofs refuse through the authoritative re-read request's offered
/// reject option (else the legacy callback field, else the neutral cancel
/// seam); ordinary/confirmation clicks use the inline callback id for short
/// ids, and otherwise resolve the selected index from the verified pending
/// request so unbounded ids never ride the card JSON.
pub(super) async fn resolve_permission_reply(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    proof: &ClickProof,
) -> Result<Option<String>, CardActionResult> {
    let proof_request = match proof {
        ClickProof::Confirmed { request, .. }
        | ClickProof::RiskConfirmed { request }
        | ClickProof::Uncertain { request }
        | ClickProof::Missing { request } => Some(request),
        ClickProof::None => None,
    };
    let needs_request =
        proof_request.is_none() && (click.options_digest.is_some() || click.option_index.is_some());
    let fetched = if needs_request {
        match pending_permission_request(flow, handles, click.req_id, click.directory).await {
            Some(p) => Some(p),
            None => {
                return Err(failed_result_card(
                    true,
                    "无法读取该权限请求的选项，请重试。",
                    "无法读取选项，请重试",
                ));
            }
        }
    } else {
        None
    };
    let request = proof_request.or(fetched.as_ref());
    if let Some(expected) = click.options_digest {
        let Some(request) = request else {
            return Err(failed_result_card(
                true,
                "无法读取该权限请求的选项，请重试。",
                "无法读取选项，请重试",
            ));
        };
        if !callback_options_match(request, Some(expected)) {
            return Err(stale_permission_card(click));
        }
    }
    if proof.is_blocked() {
        return Ok(proof
            .offered_reject_option_id()
            .or(click.reject_option_id)
            .map(str::to_string));
    }
    if !click.reply.is_empty() {
        return Ok(Some(click.reply.to_string()));
    }
    let Some(index) = click.option_index else {
        return Ok(Some(click.reply.to_string()));
    };
    let Some(request) = request else {
        return Err(failed_result_card(
            true,
            "无法读取该权限请求的选项，请重试。",
            "无法读取选项，请重试",
        ));
    };
    match request.options.get(index) {
        Some(option) => Ok(Some(option.option_id.clone())),
        None if click.options_digest.is_some() => Err(stale_permission_card(click)),
        None => Err(failed_result_card(
            true,
            "该权限选项已失效，请重试。",
            "该权限选项已失效",
        )),
    }
}

/// Send the reply to the instance owning the session and settle the blocks.
/// The card carries the owning directory (ADR-0010); without it the reply
/// cannot be routed, so that failure is surfaced instead of guessed at. A
/// resolving click reserves its receipt's position BEFORE the reply (issue
/// #1023): content a render delivers while the reply is in flight must sort
/// after the receipt, not above it.
pub(super) async fn settle_permission_reply(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    kind: &str,
    reply: Option<&str>,
    option_kind: PermissionOptionKind,
    proof: &ClickProof,
) -> Result<Option<serde_json::Value>, CardActionResult> {
    let reservation = Turn::reserve_interaction_cut(
        &handles.cards,
        click.host.as_deref().unwrap_or(click.session_id),
        click.req_id,
    )
    .await;
    let reply_result = match (click.directory, reply) {
        (Some(dir), Some(reply)) => {
            handles
                .backend
                .clone()
                .for_directory(dir)
                .reply_permission(click.session_id, click.req_id, reply)
                .await
        }
        (Some(dir), None) => {
            handles
                .backend
                .clone()
                .for_directory(dir)
                .cancel_permission(click.session_id, click.req_id)
                .await
        }
        (None, _) => Err(crate::error::BridgeError::OpenCode(
            "permission card carries no directory".into(),
        )),
    };
    match reply_result {
        Ok(()) => {
            // The span already carries the session; the id here is the
            // request's, so it is named as one.
            match reply {
                Some(reply) => tracing::info!("Permission reply sent: {} request={}", reply, click.req_id),
                None => tracing::info!("Permission cancel sent: request={}", click.req_id),
            }
            if let ClickProof::RiskConfirmed { request } = proof {
                // The one auditable record of an approval the card could not
                // fully show (ADR-0102 / #1013): WARN, with the request id, the
                // exact target length and the fact that the user confirmed
                // unseen text.
                tracing::warn!(
                    "risk-confirmed permission approval: request={} session={} decision={} \
                     target_len={} — the user confirmed unseen text; the card did not show the \
                     complete target",
                    request.request_id,
                    click.session_id,
                    reply.unwrap_or("cancel"),
                    request.total_target_len()
                );
            }
            // ADR-0038 rules 3+4: the clicked block becomes its Interaction
            // Receipt (rendered from the accumulator, so it survives later
            // flushes) and the ack carries the clicked card's updated JSON — no
            // PATCH race, no dependence on which card is current.
            let missing_receipt =
                |_target: &str| crate::feishu::card::question::MISSING_PERMISSION_RECEIPT.to_string();
            let uncertain_receipt =
                |_target: &str| crate::feishu::card::question::UNCERTAIN_PERMISSION_RECEIPT.to_string();
            let normal_receipt = |target: &str| permission_receipt(target, option_kind);
            let residue = match proof {
                ClickProof::Uncertain { .. } => Residue::PerBlock(&uncertain_receipt),
                ClickProof::Missing { .. } => Residue::PerBlock(&missing_receipt),
                // A fallback decision has no inline block (the surface is
                // withdrawn before the standalone card is posted), so its
                // result card is the decision record (ADR-0102).
                ClickProof::RiskConfirmed { .. } | ClickProof::Confirmed { .. } | ClickProof::None => {
                    Residue::PerBlock(&normal_receipt)
                }
            };
            Ok(resolve_blocks(
                flow,
                &handles.cards,
                &handles.requests,
                click.host,
                click.session_id,
                Origin::Click {
                    clicked: click.clicked,
                },
                &[click.req_id.to_string()],
                residue,
            )
            .await)
        }
        // 404: the permission is already resolved — by another client, or by a
        // click replayed after a restart cleared the in-memory guard. Benign:
        // keep the claim, leave the neutral receipt, and show the neutral
        // handled card.
        Err(e) if e.is_not_found() => {
            tracing::info!("Permission already resolved: {}", e);
            Err(permission_already_resolved(flow, handles, click, kind).await)
        }
        // Genuine failure (network, routing): roll the claim back so a retry can
        // reply again.
        Err(e) => {
            tracing::error!("perm reply failed: {}", e);
            flow.unmark_answered(&handles.requests, click.req_id).await;
            if let Some(token) = reservation {
                Turn::forget_interaction_reservation(
                    &handles.cards,
                    click.host.as_deref().unwrap_or(click.session_id),
                    click.req_id,
                    token,
                )
                .await;
            }
            Err(failed_result_card(
                click.inline,
                "该权限请求处理失败，请重试。",
                "处理失败，请重试",
            ))
        }
    }
}

/// The result for a reply the server no longer holds: leave the neutral
/// "handled elsewhere" receipt on the clicked card and settle the ack.
pub(super) async fn permission_already_resolved(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    kind: &str,
) -> CardActionResult {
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
        Residue::PerBlock(&handled_elsewhere_receipt),
    )
    .await;
    let mut r = already_handled_result(kind, click.inline, "该权限已处理");
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    flow.remember_answered_result(click.req_id, &r).await;
    r
}

/// The result card: the decision, no buttons. A forced refusal says why — it is
/// not the decision the button label claimed.
pub(super) async fn finish_permission_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
    option_kind: PermissionOptionKind,
    proof: &ClickProof,
    clicked_body: Option<String>,
    cached: Option<serde_json::Value>,
) -> CardActionResult {
    let (label, toast, body, color) = match proof {
        ClickProof::Confirmed { request, delivery } => (
            click.label,
            toast_for(option_kind),
            // The approval re-read the request from the server; the result card
            // describes exactly that request, never the callback's stale copy.
            describe_permission_for(request, delivery.as_ref()),
            click.color,
        ),
        ClickProof::Uncertain { .. } => (
            crate::feishu::card::question::UNCERTAIN_PERMISSION_CLICK_LABEL,
            "已拒绝：完整内容送达结果未知".to_string(),
            crate::feishu::card::question::uncertain_permission_note().to_string(),
            "red",
        ),
        ClickProof::Missing { .. } => (
            crate::feishu::card::question::MISSING_PERMISSION_CLICK_LABEL,
            "已拒绝：没有匹配的完整内容".to_string(),
            crate::feishu::card::question::missing_permission_click_note(),
            "red",
        ),
        ClickProof::RiskConfirmed { request } => (
            click.label,
            toast_for(option_kind),
            // The whole fallback summary — target summary, content claim and
            // risk paragraph — so the result names what was not fully shown
            // and why.
            crate::feishu::card::permission::fallback_permission_summary(
                &describe_permission_target_summary(request),
                click.loss,
                false,
            ),
            click.color,
        ),
        ClickProof::None => (
            click.label,
            toast_for(option_kind),
            clicked_body.unwrap_or_else(|| click.label.to_string()),
            click.color,
        ),
    };
    let mut r = result_card(label, color, &body);
    r.toast = Some(toast);
    settle_ack(
        &handles.cards,
        click.host,
        click.session_id,
        click.inline,
        cached,
        &mut r,
    )
    .await;
    flow.remember_answered_result(click.req_id, &r).await;
    r
}

/// The Interaction Receipt for a permission decision (ADR-0038, rule 4):
/// `✅ 已允许一次：⚡ 执行 Shell 命令 \`ls -la\``. The target comes from the
/// block being resolved, so the residue always names what it resolved. It
/// carries no clock: the decision happens in cola's world, and a cola time in
/// the same `· HH:MM` costume as the server-stamped panels would mix two
/// clocks on one card (#183 follow-up). Its timeline position already places
/// it between what the Host could see and what followed.
pub(super) fn permission_receipt(target: &str, option_kind: PermissionOptionKind) -> String {
    let line = match option_kind {
        PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways => {
            let prefix = if option_kind == PermissionOptionKind::AllowOnce {
                "✅ 已允许一次"
            } else {
                "✅ 已始终允许"
            };
            if target.is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}：{target}")
            }
        }
        PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => {
            return receipt_line(DENIED_PREFIX, target);
        }
    };
    clip::clip(&line).cut(SurfaceBudget::chars(RECEIPT_MAX_CHARS))
}

/// Build the second step's confirmation card from the summary the fallback
/// card already showed. The summary is the standalone record's, so the two
/// steps cannot disagree about the target. Returns `None` when no record backs
/// the click (a stale card from before the request was surfaced).
#[allow(clippy::too_many_arguments)] // the routing triple, decision and copy context
pub(super) async fn fallback_confirmation_card(
    flow: &RequestFlow,
    req_id: &str,
    session_id: &str,
    directory: &str,
    selected: &PermissionOption,
    option_index: Option<usize>,
    options_digest: Option<&str>,
    surface: crate::backend::types::PermissionDecision,
    always_supported: bool,
    custom_options: bool,
    target_digest: Option<u64>,
    loss: FallbackLoss,
) -> Option<serde_json::Value> {
    let summary = flow.sent_cards.lock().await.get(req_id)?.summary.clone();
    if summary.is_empty() {
        return None;
    }
    let mut card = crate::feishu::card::permission::build_fallback_permission_confirm_card(
        session_id,
        req_id,
        directory,
        &summary,
        target_digest?,
        selected,
        option_index,
        options_digest,
        surface,
        always_supported,
        custom_options,
        loss,
    );
    name_surface(flow, &mut card, req_id, session_id, directory);
    Some(card)
}

/// The confirmation card's two facts from the first-step click: the decision
/// being confirmed and the surface it belongs to (issue #1094 — the Cancel
/// callback must keep an Explicit request Explicit).
pub(super) fn confirm_decision(
    value: &serde_json::Value,
) -> (
    String,
    PermissionOptionKind,
    crate::backend::types::PermissionDecision,
) {
    let decision = value
        .get("decision")
        .and_then(|v| v.as_str())
        .unwrap_or("once")
        .to_string();
    let kind = value
        .get("option_kind")
        .and_then(|v| v.as_str())
        .and_then(PermissionOptionKind::from_callback_key)
        .unwrap_or(if decision == "always" {
            PermissionOptionKind::AllowAlways
        } else {
            PermissionOptionKind::AllowOnce
        });
    let surface = crate::backend::types::PermissionDecision::from_callback_key(
        value.get("permission_decision").and_then(|v| v.as_str()),
    );
    (decision, kind, surface)
}

/// Re-read a request whose surface digest did not parse (a card from an older
/// build, or a malformed callback) and rebuild an actionable fallback card with
/// a fresh digest. This keeps a legacy card from ending on a buttonless ack.
#[allow(clippy::too_many_arguments)] // the routing triple and the request
pub(super) async fn rebuild_fallback_from_server(
    flow: &RequestFlow,
    handles: &FlowHandles,
    req_id: &str,
    directory: Option<&str>,
    session_id: &str,
    host: &Option<String>,
    loss: FallbackLoss,
    inline: bool,
) -> CardActionResult {
    // A failed read must not replace the only surface with a buttonless
    // result: keep the controls and let the toast ask for a retry.
    let Some(dir) = directory else {
        return failed_result_card(
            true,
            "无法校验该权限请求的目标，未批准；请重试。",
            "无法校验目标，未批准",
        );
    };
    let listed = crate::bridge::bounded_call(
        "permission fallback: list pending",
        flow.list_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
        handles.backend.clone().for_directory(dir).list_permissions(),
    )
    .await;
    match listed {
        Some(Ok(perms)) => match perms.iter().find(|p| p.request_id == req_id) {
            Some(p) => {
                recover_from_risk_mismatch(
                    flow, handles, p, dir, session_id, host, req_id, loss, false, inline,
                )
                .await
            }
            None => already_handled_result("权限", inline, "该权限已处理"),
        },
        Some(Err(e)) => {
            tracing::warn!("permission {req_id}: could not verify its target: {e}");
            failed_result_card(
                true,
                "无法校验该权限请求的目标，未批准；请重试。",
                "无法校验目标，未批准",
            )
        }
        None => {
            tracing::warn!("permission {req_id}: verifying its target timed out; not approved");
            failed_result_card(
                true,
                "无法校验该权限请求的目标，未批准；请重试。",
                "无法校验目标，未批准",
            )
        }
    }
}

/// Answer a risk confirmation (or a summary allow) whose surface proof no
/// longer matches the re-read request. The ack replaces the clicked card with a
/// FRESH fallback card — all four controls, the new target's summary and digest,
/// and (when the target changed) a note saying so. Nothing is replied or
/// claimed, so the request stays actionable and the user can confirm again
/// (ADR-0102 / #1013).
#[allow(clippy::too_many_arguments)] // the click context is the helper's whole point
pub(super) async fn recover_from_risk_mismatch(
    flow: &RequestFlow,
    handles: &FlowHandles,
    p: &crate::backend::types::PermissionRequest,
    dir: &str,
    session_id: &str,
    host: &Option<String>,
    req_id: &str,
    loss: FallbackLoss,
    changed: bool,
    inline: bool,
) -> CardActionResult {
    let target_summary = describe_permission_target_summary(p);
    // The changed-target note is ephemeral to the card that says it: the
    // stored summary (which seeds the next confirmation) stays clean.
    let stored_summary =
        crate::feishu::card::permission::fallback_permission_summary(&target_summary, loss, false);
    let card_summary =
        crate::feishu::card::permission::fallback_permission_summary(&target_summary, loss, changed);
    let digest = patterns_target_digest(p);
    // Refresh the standalone record once. `set_standalone` stamps the owning
    // client scope, so the empty placeholder here is not persisted as-is.
    let sent = {
        let mut cards = flow.sent_cards.lock().await;
        cards.get_mut(req_id).map(|entry| {
            entry.summary = stored_summary.clone();
            entry.clone()
        })
    };
    let had_sent = sent.is_some();
    if let Some(sent) = sent {
        flow.surfaces.set_standalone(
            req_id,
            crate::bridge::surfaces::StandaloneSurface {
                client_id: String::new(),
                kind: InteractionKind::Permission,
                message_id: sent.message_id,
                summary: stored_summary,
                directory: sent.directory,
                session_id: sent.session_id,
                session_title: sent.session_title,
            },
        );
    }
    tracing::warn!(
        "permission {req_id}: the surface's target proof no longer matches the pending request; \
         rebuilding the fallback card without approving or rejecting"
    );
    let toast = if changed {
        "目标已变化，请查看新的确认卡片".to_string()
    } else {
        "请查看新的确认卡片".to_string()
    };
    if inline {
        // The old controls live on a streaming card: post a NEW standalone card
        // first (the ack must not replace the streaming card), then withdraw the
        // old block. A failed post leaves the old block live and retryable.
        if !flow.post_fallback_card(handles, p, dir, loss, changed).await {
            return failed_result_card(true, "无法发送新的权限卡片，请重试。", "无法发送新的权限卡片");
        }
        let req = PendingRequest::Permission(p.clone());
        if !flow
            .withdraw_block_for_fallback(handles, &req, host.as_deref())
            .await
        {
            // The new card is the actionable surface; the old block may still
            // be clickable, which the next sweep/click will recover again.
            tracing::warn!(
                "permission {req_id}: the replacement fallback card landed but its old block \
                 could not be withdrawn"
            );
        }
        return CardActionResult {
            // The ack leaves the streaming card in place (its block now carries
            // the move receipt when the withdrawal landed); the new fallback
            // card is its own message.
            card: None,
            toast: Some(toast),
        };
    }
    if !had_sent {
        // A rebuilt fallback with no standalone record would otherwise loop:
        // its next allow has no summary to seed the confirmation. Post a fresh
        // card (and its record) instead of acking an unusable one.
        if flow.post_fallback_card(handles, p, dir, loss, changed).await {
            return CardActionResult {
                card: None,
                toast: Some(toast),
            };
        }
        return failed_result_card(true, "无法发送新的权限卡片，请重试。", "无法发送新的权限卡片");
    }
    let mut card = crate::feishu::card::permission::build_fallback_permission_card(
        session_id,
        req_id,
        dir,
        &card_summary,
        &p.options,
        p.decision,
        digest,
        loss,
    );
    name_surface(flow, &mut card, req_id, session_id, dir);
    CardActionResult {
        card: Some(card),
        toast: Some(toast),
    }
}

/// Read the pending request from the backend for a page/cancel rebuild. `None`
/// when the request is gone or the bounded read fails/times out.
async fn pending_permission_request(
    flow: &RequestFlow,
    handles: &FlowHandles,
    req_id: &str,
    directory: Option<&str>,
) -> Option<crate::backend::types::PermissionRequest> {
    let dir = directory?;
    let listed = crate::bridge::bounded_call(
        "permission rebuild: list pending",
        flow.list_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
        handles.backend.clone().for_directory(dir).list_permissions(),
    )
    .await;
    match listed {
        Some(Ok(perms)) => perms.into_iter().find(|p| p.request_id == req_id),
        Some(Err(e)) => {
            tracing::warn!("permission {req_id}: could not read pending request: {e}");
            None
        }
        None => {
            tracing::warn!("permission {req_id}: listing pending request timed out");
            None
        }
    }
}

/// Flip a permission card to another option page. Page controls never reply or
/// claim the request: the inline block's page is remembered in the
/// accumulator, while standalone/fallback cards rebuild from the pending
/// request at the target page.
pub(super) async fn permission_option_page_click(
    flow: &RequestFlow,
    handles: &FlowHandles,
    click: &PermissionClick<'_>,
) -> CardActionResult {
    let target = click
        .value
        .get("option_page")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let dir = action_directory(click.directory, handles, click.session_id).await;
    let fallback = click
        .value
        .get("fallback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let verified = match verified_pending_permission(flow, handles, click).await {
        Ok(verified) => verified,
        Err(result) => return result,
    };
    if click.inline && !fallback {
        let host = click.host.as_deref().unwrap_or(click.session_id);
        let write_lock = handles.cards.write_lock(host).await;
        let actual = {
            let _guard = write_lock.lock().await;
            Turn::update_permission_page(&handles.cards, host, click.req_id, target).await
        };
        if let Some(actual) = actual {
            let card = ack_inline_card(&handles.cards, click.host, click.session_id).await;
            return CardActionResult {
                card,
                toast: Some(format!("已切到第 {} 页选项", actual + 1)),
            };
        }
        // No inline block for this request: the click landed on an old
        // standalone card while the session also has a live card. Fall through
        // to the standalone rebuild from the pending request.
    }
    let p = match verified {
        Some(p) => p,
        None => match pending_permission_request(flow, handles, click.req_id, click.directory).await {
            Some(p) => p,
            None => {
                return failed_result_card(
                    true,
                    "无法读取该权限请求的选项，请重试。",
                    "无法读取选项，请重试",
                );
            }
        },
    };
    let actual =
        target.min(crate::feishu::card::permission::permission_option_page_count(p.options.len()) - 1);
    let toast = format!("已切到第 {} 页选项", actual + 1);
    if fallback {
        let summary = flow
            .sent_cards
            .lock()
            .await
            .get(click.req_id)
            .map(|c| c.summary.clone());
        let Some(summary) = summary.filter(|s| !s.is_empty()) else {
            return failed_result_card(true, "无法读取该权限请求的卡片，请重试。", "无法读取卡片，请重试");
        };
        let decision = crate::backend::types::PermissionDecision::from_callback_key(
            click.value.get("permission_decision").and_then(|v| v.as_str()),
        );
        let mut card = crate::feishu::card::permission::build_fallback_permission_card_at_page(
            click.session_id,
            click.req_id,
            &dir,
            &summary,
            &p.options,
            decision,
            click.digest.unwrap_or_default(),
            click.loss,
            actual,
        );
        name_surface(flow, &mut card, click.req_id, click.session_id, &dir);
        return CardActionResult {
            card: Some(card),
            toast: Some(toast),
        };
    }
    let mut card = crate::bridge::request::kind::permission_card_at_page(flow, &p, &dir, actual);
    name_surface(flow, &mut card, click.req_id, click.session_id, &dir);
    CardActionResult {
        card: Some(card),
        toast: Some(toast),
    }
}

/// The option list an older fallback callback carried (the 65aae card shape),
/// when present and decodable.
fn callback_permission_options(value: &serde_json::Value) -> Option<Vec<PermissionOption>> {
    value
        .get("permission_options")
        .and_then(|options| serde_json::from_value::<Vec<PermissionOption>>(options.clone()).ok())
}

/// Rebuild a fallback card from the click's own callback and the option list
/// reconstructed from the pending request (or the legacy callback projection).
/// The callback carries the decision it was rendered with, so a rebuild cannot
/// re-introduce a control the surface withheld (issue #1094).
#[allow(clippy::too_many_arguments)] // callback routing, summary and options — #1094
pub(super) fn fallback_card_from_callback(
    value: &serde_json::Value,
    session_id: &str,
    req_id: &str,
    directory: Option<&str>,
    summary: &str,
    options: &[PermissionOption],
    digest: u64,
    loss: FallbackLoss,
) -> serde_json::Value {
    let decision = crate::backend::types::PermissionDecision::from_callback_key(
        value.get("permission_decision").and_then(|v| v.as_str()),
    );
    crate::feishu::card::permission::build_fallback_permission_card(
        session_id,
        req_id,
        directory.unwrap_or(""),
        summary,
        options,
        decision,
        digest,
        loss,
    )
}

/// The directory a permission click answers in: the callback's when it has
/// one, else the session's own (a card from before the directory rode it).
pub(super) async fn action_directory(
    directory: Option<&str>,
    handles: &FlowHandles,
    session_id: &str,
) -> String {
    match directory {
        Some(directory) => directory.to_string(),
        None => handles
            .sessions
            .store
            .lock()
            .await
            .directory_for_session(session_id)
            .unwrap_or_default(),
    }
}

/// The result body for a click that ran no verification read (a rejection).
///
/// The surface the click landed on decides what it showed: a standalone card
/// contributes its own summary, an inline block its one-line receipt target
/// under the callback's display label, and a click with neither falls back to
/// the label. The source is chosen by surface, never by the text's shape (a
/// heredoc target contains newlines but is still a one-line summary).
pub(super) fn unverified_result_body(
    display_label: &str,
    on_standalone: bool,
    standalone_summary: Option<&str>,
    block_target: Option<&str>,
) -> String {
    let summary = standalone_summary.filter(|summary| !summary.is_empty());
    if on_standalone && let Some(summary) = summary {
        return summary.to_string();
    }
    if let Some(target) = block_target.filter(|target| !target.is_empty()) {
        return format!("{display_label}：{target}");
    }
    summary.map_or_else(|| display_label.to_string(), str::to_string)
}
