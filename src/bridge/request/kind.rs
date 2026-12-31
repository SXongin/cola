//! The request-kind adapters (spec #298, ticket C): everything that differs
//! between a permission wait and a question wait — the endpoint each lists,
//! the card each builds, the state each keeps, and the click semantics each
//! applies. The poll engine, the guards and the delivery seam are shared, so a
//! third request kind is one adapter here (plus its registration in
//! `SharedCore`).

use std::sync::Arc;

use tracing::Instrument;

use crate::backend::ToolDetail;
use crate::backend::{PERMISSION_BODY_MAX_CHARS, PERMISSION_TARGET_MAX_CHARS};
use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::{CardsHandle, FlowHandles, RequestsHandle, SessionsHandle};
use crate::bridge::surfaces::CompanionDelivery;
use crate::bridge::turn::Turn;
use crate::feishu::card::budget::{self, SurfaceBudget};
use crate::feishu::card::clip;
use crate::feishu::card::lang::language_for_path;
use crate::feishu::card::permission::FallbackLoss;
use crate::feishu::card::tool_render::{DIFF_TRUNCATION_NOTE, diff_from_metadata, parse_edit_diff};
use crate::feishu::card::tool_view::{PermissionView, permission_view, permission_view_for_tool};

use super::companion::{describe_permission_card_body, describe_permission_for, patterns_target_digest};
use super::delivery::{RECEIPT_MAX_CHARS, list_question_pending};

use super::flow::{RequestFlow, session_belongs_to};
use super::permission_click::{
    PermissionClick, cancel_permission_click, clicked_permission_body, confirm_permission_click,
    enable_auto_accept_click, finish_permission_click, permission_click_proof, permission_option_page_click,
    resolve_permission_reply, settle_permission_reply,
};
use super::question_click::{
    QuestionClick, answer_question_click, cancel_question_click, defer_question_click, open_question_click,
    option_page_click, reject_question_click, submit_question_click, url_elicitation_click,
};

/// How long the 「稍后」 handler waits for its best-effort Message Pin release.
/// The explicit card PATCH is the withdrawal; a timed-out unpin is retried by
/// the next sweep (the sent-card record is already gone), so this must never
/// spend the card callback's ack budget.
pub(super) const DEFER_PIN_RELEASE_TIMEOUT_MS: u64 = 300;

/// Which interaction-block kind a live card section belongs to (ADR-0038). One
/// registry holds both kinds' blocks, and each flow's poll sweep only touches
/// blocks of its own kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum InteractionKind {
    Permission,
    Question,
    Auth,
}

/// A pending request surfaced by a poll loop before it becomes a card. Carries
/// whichever backend payload the kind produced — permission or question.
#[derive(Clone)]
pub enum PendingRequest {
    Permission(crate::backend::types::PermissionRequest),
    Question(crate::backend::types::QuestionRequest),
    Auth(crate::backend::types::AuthRequest),
}

impl PendingRequest {
    pub fn id(&self) -> &str {
        match self {
            PendingRequest::Permission(p) => &p.request_id,
            PendingRequest::Question(q) => &q.id,
            PendingRequest::Auth(a) => &a.id,
        }
    }

    pub fn session_id(&self) -> &str {
        match self {
            PendingRequest::Permission(p) => p.session_id.as_deref().unwrap_or(""),
            PendingRequest::Question(q) => &q.session_id,
            PendingRequest::Auth(a) => &a.session_id,
        }
    }

    /// The interaction-block kind of this request.
    pub fn interaction_kind(&self) -> InteractionKind {
        match self {
            PendingRequest::Permission(_) => InteractionKind::Permission,
            PendingRequest::Question(_) => InteractionKind::Question,
            PendingRequest::Auth(_) => InteractionKind::Auth,
        }
    }

    /// Whether this request belongs to a directory (a Location Form) rather
    /// than a Session (ADR-0103).
    pub fn is_location(&self) -> bool {
        match self {
            PendingRequest::Permission(_) => false,
            PendingRequest::Question(q) => q.is_location(),
            PendingRequest::Auth(_) => false,
        }
    }

    /// Whether this request is an ACP request-scoped elicitation.
    pub fn is_request(&self) -> bool {
        match self {
            PendingRequest::Permission(_) => false,
            PendingRequest::Question(q) => q.is_request(),
            PendingRequest::Auth(_) => false,
        }
    }

    /// Whether this request is a URL elicitation consent surface.
    pub fn is_url(&self) -> bool {
        match self {
            PendingRequest::Permission(_) => false,
            PendingRequest::Question(q) => q.is_url(),
            PendingRequest::Auth(_) => false,
        }
    }

    /// Whether this request has no Session to inline on or track liveness for:
    /// a Location Form, a directory-scoped auth request, or a request-scoped
    /// elicitation whose initiator is unknown.
    pub fn is_addressless(&self) -> bool {
        self.is_location()
            || self.is_directory_scoped()
            || (self.is_request() && self.session_id().is_empty())
    }
}

/// The deltas that make a permission request and a question request different.
/// Everything else — the poll sweep, the double-click and claim guards, and
/// the card-delivery helpers — lives once in the flow engine and the delivery
/// module.
///
/// [`RequestKind::prepare`] runs before a card is built; a permission the card
/// cannot show takes the companion lane (ADR-0102), and a companion that cannot
/// be delivered takes the flow's fallback card. Only a request with no usable
/// card target is settled by the flow's decline path.
#[async_trait::async_trait]
#[allow(clippy::too_many_arguments)] // the action context is the trait's whole point
pub trait RequestKind: Send + Sync {
    /// Human label for logs and the stale-card text ("权限" / "问答").
    fn label(&self) -> &'static str;

    /// List pending requests for one server instance (the directory is owned by
    /// the handle, ADR-0010).
    async fn list(
        &self,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
    ) -> crate::error::Result<Vec<PendingRequest>>;

    /// Reject one of this kind's pending requests on the server — the #187
    /// turn-end leftover path — and settle any kind-side in-flight state the
    /// landed rejection leaves behind. `backend` is already scoped to the
    /// request's directory.
    async fn reject(
        &self,
        flow: &RequestFlow,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
        req: &PendingRequest,
    ) -> crate::error::Result<()>;

    /// Runs once per newly-seen request before it becomes a card.
    /// Permissions answer `/autoaccept` sessions here and return
    /// [`Prepared::Handled`] (no card); questions remember the full request
    /// (via the flow) for later card rebuilds and return
    /// [`Prepared::NotHandled`].
    async fn prepare(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        req: &PendingRequest,
        dir: &str,
    ) -> Prepared;

    /// Remember a request that reached a card WITHOUT the poll loop surfacing
    /// it (a busy-follow host), so its block's buttons still resolve —
    /// `prepare` never runs for those. Defaults to nothing: a kind with no
    /// in-flight state has nothing to remember.
    async fn remember_surfaced(&self, _flow: &RequestFlow, _req: &PendingRequest, _dir: &str) {}

    /// The card JSON to repaint when the restart re-adoption re-hosts this
    /// kind's block on a card whose accumulator is gone (ADR-0038 restart
    /// re-adoption). Defaults to the cached JSON as-is: a kind whose block is
    /// deterministic from the request (a permission) has nothing to refresh.
    /// A kind with remembered display state (a question) overrides this to
    /// re-render the block from that state — its partial answers did not
    /// survive the restart, so the card must not keep showing them. `None`
    /// when the cached JSON cannot render the block.
    async fn refresh_cached_block(
        &self,
        _flow: &RequestFlow,
        cards: &CardsHandle,
        message_id: &str,
        _req: &PendingRequest,
        _dir: &str,
    ) -> Option<serde_json::Value> {
        cards.card_handles.lock().await.cached_card(message_id)
    }

    /// Add this kind's inline block to the `host` card (the poller path and
    /// the cross-turn re-host). Permissions rebuild deterministically from the
    /// request; questions restore their remembered partial state (已选 /
    /// finalized slots), so a block that moves onto a new turn's card keeps
    /// what the Host already answered (ADR-0038, rule 1). Returns whether the
    /// block was added (false when the card already carries it, or is gone).
    async fn add_inline(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool;

    /// [`Self::add_inline`] for a caller that already holds the host's card
    /// write lock — the sweep's one surfacing decision (ADR-0100). `asked_at`
    /// is the asking tool part's server time from the surfacing drain (issue
    /// #1023): the block keeps it as its Interaction Receipt's server-time cut,
    /// so a later read's post-click content cannot outrank the receipt under
    /// clock skew. `None` when the caller did not read the session first.
    async fn add_inline_locked(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool;

    /// Seed this kind's inline block on a NEW host card with the request's
    /// initial (adopt-time) state — the busy-follow host path, which
    /// reproduces the static read's blocks before the renderer takes over and
    /// remembers the request right after. The caller holds the host's card
    /// write lock: `/card`'s post, arm and seed are one critical section
    /// (ADR-0100). `asked_at` is the same surfacing drain anchor as
    /// [`Self::add_inline_locked`]; this path has no drain of its own.
    async fn add_initial_inline_locked(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        self.add_inline_locked(flow, cards, host, req, dir, asked_at)
            .await
    }

    /// Build the standalone interactive card (used when no streaming card hosts
    /// the request inline). The flow supplies the companion delivery a
    /// permission's summary needs.
    async fn build_card(&self, flow: &RequestFlow, req: &PendingRequest, dir: &str) -> serde_json::Value;

    /// The description shown on the card when it is marked stale (resolved by
    /// another client). The flow supplies the companion delivery.
    fn summary(&self, flow: &RequestFlow, req: &PendingRequest) -> String;

    /// Resolve the kind's own inline blocks whose request vanished into their
    /// Interaction Receipts; `dead` names the owning sessions whose run is
    /// over, which get the interrupted line, every other session the neutral
    /// one. An item owned by a directory whose list call failed stays live:
    /// unknown must never be read as resolved (#130, #144). An item cola itself
    /// is answering (`answered`) also stays: the settlement owns its receipt,
    /// the sweep's line would be a lie. Returns the affected session ids — the
    /// sweep repaints each affected card so the receipt lands within one poll.
    async fn resolve_vanished_inline(
        &self,
        cards: &CardsHandle,
        pending: &std::collections::HashSet<String>,
        failed_dirs: &std::collections::HashSet<String>,
        cola_claimed: &std::collections::HashSet<String>,
        dead: &std::collections::HashSet<String>,
    ) -> Vec<String>;

    /// The interaction-block kind of this flow's requests: each flow's poll
    /// sweep only touches blocks of its own kind.
    fn interaction_kind(&self) -> InteractionKind;

    /// Handle a card action click on this kind's card. `clicked` is the message
    /// id the click landed on (`open_message_id`), so the ack can update THAT
    /// card through its handle even when it is no longer the accumulator's
    /// current card (ADR-0038, rule 3).
    #[allow(clippy::too_many_arguments)] // the click context is the trait's whole point
    async fn handle_action(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        session_id: &str,
        req_id: &str,
        reply: &str,
        value: &serde_json::Value,
        directory: Option<&str>,
        inline: bool,
        host: &Option<String>,
        clicked: Option<&str>,
        // Who owns the clicked request (ADR-0103): a Location owner routes the
        // reply/cancel through the directory, and a retryable refusal must keep
        // the card instead of replacing it.
        scope: crate::backend::types::RequestScope,
        deadline: tokio::time::Instant,
    ) -> Option<CardActionResult>;
}

/// Why a permission is being declined on the server. One reason type keeps the
/// reply skeleton shared while the copy follows the actual failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeclineReason {
    /// The card (and companion) cannot show the request in full: the target or
    /// rendered-body bound failed.
    Overflow(PermissionOverflow),
    /// The companion's delivery outcome is unknown; it may or may not have
    /// landed. An unconfirmed delivery is not a completeness proof.
    CompanionUncertain,
}

/// What [`decline_permission`] decided for one listed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Refused on the server. The request must not be surfaced, and any
    /// surface a previous process persisted for it is withdrawn. Carries the
    /// reason, so the reason card names it without re-deciding.
    Refused(DeclineReason),
    /// The server no longer holds the request: another client (or an earlier
    /// sweep) settled it. The stored surface is withdrawn **neutrally** — cola
    /// did not reject anything, so no auto-reject copy may be left behind — and
    /// nothing is posted.
    ResolvedElsewhere,
    /// The refusal could not be applied. The request is still pending, so it
    /// is retried on the next sweep — unmarked, and never surfaced meanwhile.
    /// A stored card is still made non-interactive, but with a "will retry"
    /// receipt that claims nothing.
    Failed,
}

/// What [`RequestKind::prepare`] did for one listed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Prepared {
    /// The kind handled the request: no card is needed.
    Handled,
    /// Not this kind's pre-card case: the flow continues to the surface.
    NotHandled,
    /// The handling was attempted and failed. The request is still pending, so
    /// the flow must leave it unsurfaced and **unmarked**, and the next sweep
    /// retries it. Without this arm a transient reply failure would retire the
    /// request from `seen` while no card exists — pending, invisible, and
    /// impossible to approve.
    Retry,
}

/// The permission kind: `/autoaccept` sessions are answered automatically, and
/// the card carries a friendly description of what the AI wants to do.
pub struct PermissionKind;

#[async_trait::async_trait]
impl RequestKind for PermissionKind {
    fn label(&self) -> &'static str {
        "权限"
    }

    async fn list(
        &self,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
    ) -> crate::error::Result<Vec<PendingRequest>> {
        backend
            .list_permissions()
            .await
            .map(|v| v.into_iter().map(PendingRequest::Permission).collect())
    }

    async fn reject(
        &self,
        _flow: &RequestFlow,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
        req: &PendingRequest,
    ) -> crate::error::Result<()> {
        let PendingRequest::Permission(p) = req else {
            return Ok(());
        };
        refuse_permission(backend, p).await
    }

    async fn prepare(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        req: &PendingRequest,
        dir: &str,
    ) -> Prepared {
        let PendingRequest::Permission(p) = req else {
            return Prepared::NotHandled;
        };
        let sid = p.session_id.clone().unwrap_or_default();
        // `/autoaccept` sessions: answer the request automatically instead of
        // showing a card (mirrors OpenChamber's toggle). Resolves sub-task child
        // sessions up their parent chain so they inherit the parent's flag.
        //
        // Auto-Accept is a delegation of the decision, not a surface: it
        // returns before the companion step and renders no card. A target past
        // the card budget is approved unseen, and the log line names its length
        // — that record is what keeps the decision auditable without a card (#892).
        match should_auto_accept(flow, &handles.sessions, &handles.backend, &sid, dir, p.decision).await {
            AutoAcceptFlag::On => {}
            AutoAcceptFlag::Off | AutoAcceptFlag::Capped => return Prepared::NotHandled,
            // Unknown: retry rather than surface a card the toggle may have
            // replaced (see `should_auto_accept`).
            AutoAcceptFlag::Unknown => return Prepared::Retry,
        }
        auto_accept_permission(flow, handles, dir, p, &sid).await
    }

    async fn add_inline(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        let PendingRequest::Permission(p) = req else {
            return false;
        };
        let companion = flow.companion_for(req);
        Turn::add_permission_with_companion(cards, host, p, dir, companion, asked_at).await
    }

    async fn add_inline_locked(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        let PendingRequest::Permission(p) = req else {
            return false;
        };
        let companion = flow.companion_for(req);
        Turn::add_permission_with_companion_locked(cards, host, p, dir, companion, asked_at).await
    }

    async fn build_card(&self, flow: &RequestFlow, req: &PendingRequest, dir: &str) -> serde_json::Value {
        let PendingRequest::Permission(p) = req else {
            return serde_json::json!({});
        };
        permission_card(flow, p, dir)
    }

    fn summary(&self, flow: &RequestFlow, req: &PendingRequest) -> String {
        match req {
            PendingRequest::Permission(p) => {
                let companion = flow.companion_for(req);
                describe_permission_for(p, companion.as_ref())
            }
            PendingRequest::Question(_) | PendingRequest::Auth(_) => String::new(),
        }
    }

    async fn resolve_vanished_inline(
        &self,
        cards: &CardsHandle,
        pending: &std::collections::HashSet<String>,
        failed_dirs: &std::collections::HashSet<String>,
        cola_claimed: &std::collections::HashSet<String>,
        dead: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        Turn::resolve_vanished_permissions(cards, pending, failed_dirs, cola_claimed, dead).await
    }

    fn interaction_kind(&self) -> InteractionKind {
        InteractionKind::Permission
    }

    async fn handle_action(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        session_id: &str,
        req_id: &str,
        reply: &str,
        value: &serde_json::Value,
        directory: Option<&str>,
        inline: bool,
        host: &Option<String>,
        clicked: Option<&str>,
        _scope: crate::backend::types::RequestScope,
        _deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        let display_label = match value.get("perm_label").and_then(|v| v.as_str()) {
            Some(label) if !label.is_empty() => label,
            _ => reply,
        };
        let fallback = value.get("fallback").and_then(|v| v.as_bool()).unwrap_or(false);
        let risk_confirmed = value
            .get("risk_confirmed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let option_id = value.get("option_id").and_then(|v| v.as_str());
        // New cards mark controls explicitly so an agent-supplied option id
        // can never be mistaken for one of cola's control verbs. A card from
        // an older build carries no such marker and still routes its bare
        // verb replies.
        let control = value.get("perm_control").and_then(|v| v.as_str()).or_else(|| {
            (option_id.is_none() && matches!(reply, "confirm" | "cancel_confirm" | "autoaccept"))
                .then_some(reply)
        });
        let option_kind = value
            .get("option_kind")
            .and_then(|v| v.as_str())
            .and_then(crate::backend::types::PermissionOptionKind::from_callback_key)
            .unwrap_or(match reply {
                "always" => crate::backend::types::PermissionOptionKind::AllowAlways,
                "once" => crate::backend::types::PermissionOptionKind::AllowOnce,
                _ => crate::backend::types::PermissionOptionKind::RejectOnce,
            });
        let action_control = control.is_some();
        let click = PermissionClick {
            session_id,
            req_id,
            value,
            reply: option_id.unwrap_or(reply),
            label: display_label,
            color: value
                .get("perm_color")
                .and_then(|v| v.as_str())
                .unwrap_or("green"),
            directory,
            inline: inline && !fallback,
            host,
            clicked,
            always_supported: value
                .get("always_supported")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            loss: FallbackLoss::from_key(value.get("loss").and_then(|v| v.as_str())),
            summary: value.get("summary").and_then(|v| v.as_bool()).unwrap_or(false),
            risk_surface: risk_confirmed && fallback,
            digest: value
                .get("target_digest")
                .and_then(|v| v.as_str())
                .and_then(|hex| u64::from_str_radix(hex, 16).ok()),
            approval: !action_control && option_kind.is_allow(),
            option_kind,
            reject_option_id: value.get("reject_option_id").and_then(|v| v.as_str()),
            option_index: value
                .get("option_index")
                .and_then(|v| v.as_u64())
                .map(|index| index as usize),
            options_digest: value.get("options_digest").and_then(|v| v.as_str()),
        };
        match control {
            Some("confirm") => return Some(confirm_permission_click(flow, handles, &click).await),
            Some("cancel_confirm") => return Some(cancel_permission_click(flow, handles, &click).await),
            Some("option_page") => {
                return Some(permission_option_page_click(flow, handles, &click).await);
            }
            Some("autoaccept") => return Some(enable_auto_accept_click(flow, handles, &click).await),
            _ => {}
        }

        // The completeness guard again, at the decision point (whole-branch
        // re-review #883): an Allow click must never approve a target the card
        // could not show in full. Since ADR-0102 the proof is a DELIVERY fact:
        // an over-budget approval is allowed only when the full target's
        // companion record exists for this request and its digest matches the
        // request the server still holds. The server's pending list is the
        // authority — the payload only describes what the card displayed — so
        // the click reads the request and refuses when the companion is missing
        // or stale. That same read rebuilds the result body: the callback no
        // longer carries it.
        let proof = match permission_click_proof(flow, handles, &click).await {
            Ok(proof) => proof,
            Err(result) => return Some(result),
        };
        // A blocked proof is always declined, whatever the button asked for:
        // the click sought an approval the user could not have reviewed.
        let reply = match resolve_permission_reply(flow, handles, &click, &proof).await {
            Ok(reply) => reply,
            Err(result) => return Some(result),
        };
        let option_kind = if proof.is_blocked() {
            crate::backend::types::PermissionOptionKind::RejectOnce
        } else {
            click.option_kind
        };

        // Double-click guard: the atomic claim decides who replies. A click
        // that loses the race re-serves the winning click's result; only the
        // winner may reach the backend.
        if !flow.try_mark_answered(&handles.requests, req_id).await {
            return flow.answered_result(req_id).await;
        }
        // A rejection runs no verification read (it approves nothing), so the
        // result body names what the click showed from what cola already
        // recorded: the standalone card's own summary when the click landed on
        // it, else the inline block's one-line target. Read before
        // `resolve_blocks` forgets either, and only when this click has no
        // verified request to describe — an allow never needs them.
        let clicked_body = clicked_permission_body(flow, handles, &click, &proof).await;
        let cached = match settle_permission_reply(
            flow,
            handles,
            &click,
            self.label(),
            reply.as_deref(),
            option_kind,
            &proof,
        )
        .await
        {
            Ok(cached) => cached,
            Err(result) => return Some(result),
        };
        Some(finish_permission_click(flow, handles, &click, option_kind, &proof, clicked_body, cached).await)
    }
}

/// Whether a permission request for `session_id` should be auto-accepted.
///
/// Mirrors the `/autoaccept` flag, resolved like `resolve_card_target` does for
/// card delivery: a sub-task child session is NOT in cola's SessionStore, so a
/// direct lookup misses it and it would surface a card even though its parent
/// session has autoaccept on. Walking the parent chain makes the child inherit
/// the parent's flag, consistent with `approve_pending_for_session`.
/// What the parent-chain read says about a session's Auto-Accept flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoAcceptFlag {
    /// The session, or an ancestor, has it on.
    On,
    /// The chain was walked to its end and nothing mapped has it on.
    Off,
    /// A hop failed transiently: retrying can succeed.
    Unknown,
    /// The chain is deeper than the walk cap, so its end was never reached.
    /// Retrying cannot fix a structural bound; the surface decides instead.
    Capped,
}

/// `On` / `Off` for a resolved flag, `Unknown` when a hop failed (callers must
/// retry an unknown instead of reading it as off — declining on a guess is the
/// irreversible outcome #892 is about), and `Capped` when a too-deep chain left
/// the answer unreachable (a retry loop would hang the turn forever).
async fn should_auto_accept(
    flow: &RequestFlow,
    sessions: &SessionsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: &str,
    decision: crate::backend::types::PermissionDecision,
) -> AutoAcceptFlag {
    // A privileged request is the user's decision: `/autoaccept` must never
    // answer a browser authorization or a host-only verification. Returning
    // Off surfaces the ordinary card without walking the parent chain.
    if !decision.auto_acceptable() {
        return AutoAcceptFlag::Off;
    }
    // The walk calls `session_info`, which has no timeout of its own; it runs in
    // the sweep before any surface exists, so a half-open server would freeze
    // permission surfacing for every session. Bound it like the companion and
    // host walks; a timeout is UNKNOWN, not "off" (ADR-0048/ADR-0102).
    let walk_timeout_ms = flow.list_timeout_ms.load(std::sync::atomic::Ordering::Relaxed);
    let found = crate::bridge::bounded_call_quiet(walk_timeout_ms, async {
        Ok::<_, crate::error::BridgeError>(
            crate::bridge::pollers::walk_parent_chain_result(
                backend,
                session_id,
                Some(directory),
                |current| {
                    let current = current.to_string();
                    async move {
                        sessions
                            .store
                            .lock()
                            .await
                            .entry_for_session(&current)
                            .map(|e| e.auto_accept)
                    }
                },
            )
            .await,
        )
    })
    .await;
    let Some(Ok(found)) = found else {
        // ADR-0048's latch: WARN once, DEBUG identical repeats, INFO on
        // recovery. A half-open server must not log a WARN every poll tick.
        flow.note_autoaccept_read_failure(
            session_id,
            format!("parent walk timed out after {walk_timeout_ms}ms"),
        )
        .await;
        return AutoAcceptFlag::Unknown;
    };
    match found {
        Ok(Some(true)) => {
            flow.note_autoaccept_read_success(session_id).await;
            AutoAcceptFlag::On
        }
        Ok(_) => {
            flow.note_autoaccept_read_success(session_id).await;
            AutoAcceptFlag::Off
        }
        Err(crate::bridge::pollers::WalkFailure::Transient(e)) => {
            // ADR-0048: the sweep retries this read every tick, so the latch
            // WARNs the first failure and DEBUGs identical repeats. The request
            // is never declined on the unknown.
            flow.note_autoaccept_read_failure(session_id, &e).await;
            AutoAcceptFlag::Unknown
        }
        Err(crate::bridge::pollers::WalkFailure::Capped) => {
            // Rare and permanent: log once per sweep at DEBUG and let the
            // ordinary surface rule decide rather than wait forever.
            tracing::debug!(
                "auto-accept: {session_id}'s parent chain exceeds the walk cap; \
                 deciding on the surface instead"
            );
            AutoAcceptFlag::Capped
        }
    }
}

/// Turn a session's Auto-Accept flag on/off, resolving the owning session
/// (which may be a parent of a sub-task child) and approving any already-pending
/// permissions when turning on. Mirrors `/autoaccept` and is shared by the
/// permission-card toggle and the coordinator's wrapper so both paths stay in
/// lockstep. Returns `None` when the flag could not be persisted (nothing was
/// approved: the mode did not change), else the ids of the pending requests that
/// were approved (empty when `on` is false), so the caller can drop their inline
/// card sections.
pub(crate) async fn set_auto_accept(
    sessions: &SessionsHandle,
    requests: &RequestsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: &str,
    on: bool,
) -> Option<Vec<String>> {
    // Persist the flag BEFORE approving the pending requests: a sweep landing
    // in the approval window must already read the session as auto-accept, or
    // its `prepare` surfaces an over-budget request this very call is about to
    // approve (#892). A persist that did not take effect — a store error, or
    // the mapped entry vanishing between the walk and the write — approves
    // nothing: the mode never changed.
    //
    // Resolve the SessionStore entry that owns the flag: `session_id`
    // itself, or its nearest ancestor (sub-task children are not in the
    // store, ADR-0010). Walking the chain makes a child's card flip the
    // parent's flag, consistent with `should_auto_accept`.
    let owner = crate::bridge::pollers::walk_parent_chain(backend, session_id, Some(directory), |current| {
        let current = current.to_string();
        async move { sessions.entry_for_session(&current).await }
    })
    .await;
    let persisted = match owner {
        Some(entry) => match sessions.update(&entry.session_id, |e| e.auto_accept = on).await {
            // `Ok(None)` = the entry vanished between the walk and the write
            // (a concurrent forget/unmap). Nothing was persisted.
            Ok(Some(_)) => true,
            Ok(None) => {
                tracing::warn!(
                    "set_auto_accept: session {} disappeared before the flag was persisted",
                    entry.session_id
                );
                false
            }
            Err(e) => {
                tracing::warn!("set_auto_accept: persist failed: {}", e);
                false
            }
        },
        None => {
            tracing::warn!("set_auto_accept: no store entry to persist the flag on");
            false
        }
    };
    // Approving with the flag unpersisted would apply a mode the store does not
    // record: the next sweep reads it as off, and an over-budget request would
    // be approved unseen under a session that never opted in (#892).
    if !persisted {
        return None;
    }
    Some(if on {
        approve_pending_for_session(sessions, requests, backend, session_id, directory).await
    } else {
        Vec::new()
    })
}

/// Refuse a pending permission: send the request's offered reject option id
/// when the agent supplied one, else use the neutral cancel seam so cola never
/// fabricates an unoffered option id.
async fn refuse_permission(
    backend: &Arc<dyn crate::backend::DirectoryBackend>,
    p: &crate::backend::types::PermissionRequest,
) -> crate::error::Result<()> {
    let session_id = p.session_id.as_deref().unwrap_or("");
    match p.reject_option_id() {
        Some(option_id) => {
            backend
                .reply_permission(session_id, &p.request_id, option_id)
                .await
        }
        None => backend.cancel_permission(session_id, &p.request_id).await,
    }
}

/// Settle a permission on the server with `reject` — the ONE refusal skeleton
/// for both an over-budget bound and an uncertain companion outcome.
///
/// The turn is blocked on the reply, so it must land first; whether the user
/// gets the reason card or their persisted card is withdrawn is the flow's
/// decision (`withdraw_stored_surface`). **A failed reply is not a refusal**:
/// it returns [`Refusal::Failed`] so the flow keeps the request retryable
/// instead of reporting it settled. A request the server no longer lists
/// (another sweep or client settled it first) is already refused.
pub(crate) async fn decline_permission(
    handles: &FlowHandles,
    p: &crate::backend::types::PermissionRequest,
    directory: &str,
    reason: DeclineReason,
) -> Refusal {
    let session_id = p.session_id.clone().unwrap_or_default();
    let backend = handles.backend.clone().for_directory(directory);
    match refuse_permission(&backend, p).await {
        Ok(()) => {
            match reason {
                DeclineReason::Overflow(overflow) => tracing::warn!(
                    "declined permission {} on session {session_id}: its targets total {} \
                     characters (rendered content is {}), past the card's {} character budget",
                    p.request_id,
                    p.total_target_len(),
                    rendered_permission_chars(p),
                    overflow.budget()
                ),
                DeclineReason::CompanionUncertain => tracing::warn!(
                    "declined permission {} on session {session_id}: its companion delivery \
                     outcome is unknown; no interactive approval is offered",
                    p.request_id
                ),
            }
            Refusal::Refused(reason)
        }
        // Another client (or an earlier sweep) settled it before us: there is
        // nothing left to refuse, and nothing cola may claim it rejected.
        Err(crate::error::BridgeError::NotFound(_)) => Refusal::ResolvedElsewhere,
        Err(e) => {
            tracing::warn!(
                "declining permission {} on session {session_id} failed: {e}; it will be \
                 retried on the next sweep and is never offered in the meantime",
                p.request_id
            );
            Refusal::Failed
        }
    }
}

/// After `/autoaccept on`: answer every eligible pending permission request for
/// `session_id` (or one of its sub-task child sessions) through its own
/// allow-once option. The permission poller's `seen` set skips requests it has
/// already surfaced, so enabling autoaccept would otherwise leave old cards
/// hanging forever. Returns the ids of the requests that were approved.
pub(crate) async fn approve_pending_for_session(
    sessions: &SessionsHandle,
    requests: &RequestsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: &str,
) -> Vec<String> {
    // ADR-0048: `/autoaccept on` runs under the inbound-message span (chat and
    // topic only), so the unseen-approval audit line must take its `session=`
    // from an own span or `rg 'session=ses_x'` cannot retrieve it.
    let thread_key = sessions
        .store
        .lock()
        .await
        .entry_for_session(session_id)
        .map(|entry| entry.thread_key.clone());
    approve_pending_inner(sessions, requests, backend, session_id, directory)
        .instrument(crate::bridge::span::request(session_id, thread_key.as_ref()))
        .await
}

async fn approve_pending_inner(
    sessions: &SessionsHandle,
    requests: &RequestsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: &str,
) -> Vec<String> {
    let perms = match backend.clone().for_directory(directory).list_permissions().await {
        Ok(perms) => perms,
        Err(e) => {
            // The read's body diagnostic rides at DEBUG (its poll caller owns
            // the WARN); this one-shot approval path must not drop the failure
            // silently.
            tracing::warn!("auto-accept: listing pending permissions failed: {e}");
            return Vec::new();
        }
    };
    let mut approved = Vec::new();
    for p in &perms {
        // Match the session itself or a sub-task child (its parent chain).
        // A browser authorization is outside `/autoaccept`: enabling the flag
        // must leave it pending for the user (issue #1054 / ADR-0121). An MCP
        // tool call is Ordinary by the operator's 2026-11-30 decision, so it
        // is approved here like any other permission.
        if !p.decision.auto_acceptable() {
            continue;
        }
        let Some(option_id) = p.allow_once_option_id() else {
            continue;
        };
        let sid = p.session_id.clone().unwrap_or_default();
        if !session_belongs_to(sessions, backend, &sid, session_id, directory).await {
            continue;
        }
        // Auto-Accept returns before the companion step, so the completeness
        // proof must not reappear here: a target past the card budget is
        // approved unseen (this path renders no card either), and
        // `log_unshowable_auto_accept` records the length (#892).
        // Take the settlement claim BEFORE the reply lands: the request
        // leaves the server's pending list the moment it is applied, and a
        // sweep landing in that window would otherwise read the
        // disappearance as another client's resolution and stamp
        // `⏱ 已由其他客户端处理` on the card — the lie the Host saw when
        // enabling auto-accept. `resolve_blocks` clears the claim once the
        // true receipt rendered; a failed reply releases it right here.
        let claimed_here = requests
            .settling_requests
            .lock()
            .await
            .insert(p.request_id.clone(), std::time::Instant::now())
            .is_none();
        match backend
            .clone()
            .for_directory(directory)
            .reply_permission(&sid, &p.request_id, option_id)
            .await
        {
            Ok(()) => {
                tracing::info!(
                    "Auto-accepted pending permission {} on session {} ({})",
                    p.request_id,
                    sid,
                    p.permission.as_deref().unwrap_or("?")
                );
                log_unshowable_auto_accept(p);
                approved.push(p.request_id.clone());
            }
            Err(e) => {
                if claimed_here {
                    requests.settling_requests.lock().await.remove(&p.request_id);
                }
                tracing::warn!("auto-accept pending {} on session {}: {}", p.request_id, sid, e);
            }
        }
    }
    approved
}

/// How much of an unseen target's first line the Auto-Accept audit record
/// carries. The whole target is exactly what did not fit, so the line names its
/// length and a bounded prefix.
const AUTO_ACCEPT_TARGET_LOG_CHARS: usize = 120;

/// The record an Auto-Accept approval leaves when its card could not show it in
/// full. Nothing was shown, so this line is the only trace of what the session
/// approved unseen (#892): it names the request, the rendered length that made
/// it unshowable (and the summed target length), and the target's first line.
/// INFO, like every other auto-accepted transition (ADR-0048); the "unseen"
/// wording is what sets it apart from an ordinary auto-accept.
fn log_unshowable_auto_accept(p: &crate::backend::types::PermissionRequest) {
    let Some(overflow) = permission_overflow(p) else {
        return;
    };
    let budget = overflow.budget();
    let first_line = p
        .longest_target()
        .map(|target| target.lines().next().unwrap_or(""))
        .unwrap_or("");
    tracing::info!(
        "auto-accept approved permission {} on session {} unseen: its rendered content is {} \
         characters (targets total {}), past the card's {} character budget; first line: {}",
        p.request_id,
        p.session_id.as_deref().unwrap_or(""),
        rendered_permission_chars(p),
        p.total_target_len(),
        budget,
        clip::clip(first_line).cut(SurfaceBudget::chars(AUTO_ACCEPT_TARGET_LOG_CHARS))
    );
}

/// Receipt for the Auto-Accept toggle: it names the MODE change, never the
/// requests it resolved — naming a command made the line read as "only this
/// command is now auto-approved". One per toggle, however many pending blocks
/// it swallowed (the blocks are dismissed without lines of their own). Shared
/// by the card button and the `/autoaccept on` command. It names the trade the
/// mode accepts: a target the card cannot show in full is approved too, unseen
/// (#892).
pub(crate) const AUTOACCEPT_RECEIPT: &str =
    "🔄 已开启自动授权：后续权限请求将自动批准（卡片无法完整显示的也会批准）";

/// How many characters the permission summary spends on its target object.
/// A one-line label, not the target budget the full body carries.
const PERMISSION_TARGET_OBJECT_CHARS: usize = 60;

/// Whether `summary_object` displays the complete `raw` target on one line
/// (no clipping, no newline structure, no backtick substitution, no edge
/// whitespace dropped): the detail body may then omit that target.
fn summary_object_matches(summary_object: &str, raw: &str) -> bool {
    !raw.contains(['`', '\n', '\r']) && summary_object == raw
}

/// The permission card's icon/sentence for a request: an agent permission
/// request's neutral tool-call context when present, else the action-name
/// table existing adapters project.
pub(crate) fn permission_request_view(p: &crate::backend::types::PermissionRequest) -> PermissionView {
    match &p.tool {
        Some(context) => permission_view_for_tool(context.kind, &context.detail),
        None => permission_view(p.permission.as_deref().unwrap_or("?")),
    }
}

/// The one-line target object a neutral tool-call context names in its summary:
/// the shared detail's own first subject, else the first location, else the
/// title.
fn context_object(context: &crate::backend::types::PermissionToolContext) -> Option<String> {
    context
        .detail_subjects()
        .into_iter()
        .next()
        .or_else(|| {
            context
                .locations
                .first()
                .map(crate::backend::types::PermissionToolContext::location_text)
        })
        .or_else(|| context.title.clone().filter(|title| !title.trim().is_empty()))
}

/// The card summary's one-line object (pattern, edited file or diff path),
/// flattened to one line with backticks made safe and clipped to the summary
/// column. Only embedded line breaks become spaces, so a valid path or command
/// with consecutive spaces keeps them (and can still match the body exactly).
fn permission_object(p: &crate::backend::types::PermissionRequest) -> Option<String> {
    let clip_object = |object: &str| {
        let flattened = object.replace("\r\n", "\n").replace(
            [
                '\r', '\n', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
            ],
            " ",
        );
        let safe = flattened.trim().replace('`', "'");
        clip::clip(&safe).cut(SurfaceBudget::chars(PERMISSION_TARGET_OBJECT_CHARS))
    };
    if let Some(context) = &p.tool {
        return context_object(context).map(|object| clip_object(&object));
    }
    let action = p.permission.as_deref().unwrap_or("?");
    let pattern = p
        .patterns
        .first()
        .map(|pattern| clip_object(pattern))
        .filter(|object| !object.is_empty());
    let file = p
        .metadata
        .as_ref()
        .and_then(|m| m.get("filepath"))
        .and_then(|v| v.as_str())
        .filter(|file| !file.trim().is_empty())
        .map(clip_object);
    // An edit/patch is about the file (the body shows its diff); every other
    // action is about its first pattern. A diff carrying its path only in the
    // patch (V2 `files`) still names that file in the summary.
    if permission_view(action).renders_diff_body {
        file.or_else(|| {
            diff_from_metadata(p.metadata.as_ref())
                .and_then(|diff| parse_edit_diff(&diff))
                .and_then(|diff| diff.path)
                .filter(|path| !path.trim().is_empty())
                .map(|path| clip_object(&path))
        })
        .or(pattern)
    } else {
        pattern.or(file)
    }
}

/// Compact one-line target for a permission's receipt and card summary: the
/// action plus the first pattern (or the edited file for edit/patch) — what the
/// decision was about, for when the position alone cannot say (a sub-task
/// child's block has no command panel on the parent card; a toggle resolves
/// several at once). Whitespace line breaks are flattened to one line and
/// backticks become apostrophes, so server-provided content cannot break the
/// markdown element or split the card's summary line.
pub(crate) fn permission_target(p: &crate::backend::types::PermissionRequest) -> String {
    let PermissionView { icon, label, .. } = permission_request_view(p);
    match permission_object(p) {
        Some(object) => format!("{icon} {label} `{object}`"),
        None => format!("{icon} {label}"),
    }
}

/// The block's receipt target for an over-budget request: the action and first
/// target (its 60-character line), the summed length and the companion lane,
/// clipped to the one-line receipt budget. The card uses the longer summary;
/// the receipt carries this shorter budget-clipped form (ADR-0102).
pub(crate) fn permission_receipt_target(
    p: &crate::backend::types::PermissionRequest,
    companion: Option<&CompanionDelivery>,
) -> String {
    match companion {
        Some(delivery) => clip::clip(&format!(
            "{} · {} 字符 · {}",
            permission_target(p),
            p.total_target_len(),
            delivery.lane.short_label()
        ))
        .cut(SurfaceBudget::chars(RECEIPT_MAX_CHARS)),
        None => permission_target(p),
    }
}

/// Answer one auto-accepted permission through its allow-once option and
/// record the outcome. Extracted from `PermissionKind::prepare` so the
/// auto-accept decision and the reply keep one home each.
async fn auto_accept_permission(
    flow: &RequestFlow,
    handles: &FlowHandles,
    dir: &str,
    p: &crate::backend::types::PermissionRequest,
    sid: &str,
) -> Prepared {
    // `/autoaccept` answers an ordinary request through its own allow-once
    // option id: a client whose ids differ from cola's legacy spelling still
    // receives the choice the option list declared.
    let Some(option_id) = p.allow_once_option_id() else {
        return Prepared::NotHandled;
    };
    match handles
        .backend
        .clone()
        .for_directory(dir)
        .reply_permission(sid, &p.request_id, option_id)
        .await
    {
        Ok(()) => {
            tracing::info!(
                "Auto-accepted permission {} on session {} ({})",
                p.request_id,
                sid,
                p.permission.as_deref().unwrap_or("?")
            );
            log_unshowable_auto_accept(p);
            flow.note_autoaccept_success(&p.request_id).await;
            Prepared::Handled
        }
        // The request is still pending: hand it back to the sweep instead of
        // retiring it in `seen` with no card (see `Prepared::Retry`). The latch
        // WARNs the first failure and DEBUGs identical repeats (ADR-0048) — a
        // broken reply path must not flood the log.
        Err(e) => {
            flow.note_autoaccept_failure(&p.request_id, &e).await;
            Prepared::Retry
        }
    }
}

/// Name the Session on a rebuilt standalone card (issue #815). The title was
/// captured when the card was first sent and persisted with its surface record,
/// so a repaint reproduces the same identity line without a `session_info` read
/// — and without depending on which builder this rebuild used.
pub(super) fn name_surface(
    flow: &RequestFlow,
    card: &mut serde_json::Value,
    req_id: &str,
    session_id: &str,
    directory: &str,
) {
    let title = flow.standalone_session_title(req_id);
    crate::feishu::card::question::name_session(
        card,
        session_id,
        directory,
        Some(title.as_str()).filter(|title| !title.is_empty()),
    );
}

/// The standalone permission card for one request: its body (with the
/// companion summary when one was delivered) and the decision controls.
fn permission_card(
    flow: &RequestFlow,
    p: &crate::backend::types::PermissionRequest,
    dir: &str,
) -> serde_json::Value {
    permission_card_at_page(flow, p, dir, 0)
}

/// [`permission_card`] for one option page (page clicks rebuild the standalone
/// card without resetting it to page 0).
pub(super) fn permission_card_at_page(
    flow: &RequestFlow,
    p: &crate::backend::types::PermissionRequest,
    dir: &str,
    option_page: usize,
) -> serde_json::Value {
    let companion = flow.companion_for(&PendingRequest::Permission(p.clone()));
    let body = describe_permission_card_body(p, companion.as_ref());
    let summary = permission_target(p);
    let summary_digest = companion.as_ref().map(|_| patterns_target_digest(p));
    let content = crate::feishu::card::permission::PermissionCardBody {
        summary: &summary,
        body: &body,
    };
    if option_page == 0 {
        crate::feishu::card::permission::build_permission_card(
            p.session_id.as_deref().unwrap_or(""),
            &p.request_id,
            content,
            dir,
            &p.options,
            p.decision,
            summary_digest,
        )
    } else {
        crate::feishu::card::permission::build_permission_card_at_page(
            p.session_id.as_deref().unwrap_or(""),
            &p.request_id,
            content,
            dir,
            &p.options,
            p.decision,
            summary_digest,
            option_page,
        )
    }
}

/// The question kind: remembers the full request (via the flow, to rebuild
/// cards with partial answers), accumulates answers across slots, and submits
/// once every question is answered (or the user clicks submit/skip). The
/// per-request state lives on the [`RequestFlow`] ([`QuestionState`]), so tests
/// seed it through [`RequestFlow::remember_question`].
pub struct QuestionKind;

#[async_trait::async_trait]
impl RequestKind for QuestionKind {
    fn label(&self) -> &'static str {
        "问答"
    }

    async fn list(
        &self,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
    ) -> crate::error::Result<Vec<PendingRequest>> {
        // The question surface is a capability (ADR-0106): a client with no
        // question axis lists nothing (no card, no inline block), and a client
        // with session-only questions drops directory-owned Location Forms
        // before they can surface. `QuestionMode::accepts` is the one rule this
        // poll listing and `/mcp`'s form rows share; the Session Card relies on
        // its own `session_id` filter instead.
        let mode = backend.capabilities().questions;
        list_question_pending(mode, backend.list_questions(), false).await
    }

    async fn reject(
        &self,
        flow: &RequestFlow,
        backend: &Arc<dyn crate::backend::DirectoryBackend>,
        req: &PendingRequest,
    ) -> crate::error::Result<()> {
        let PendingRequest::Question(q) = req else {
            return Ok(());
        };
        backend.reject_question(&q.session_id, &q.id).await?;
        // The reply landed: drop the in-flight state like a reject click does,
        // so nothing serves stale answers.
        flow.remove_question(&q.id).await;
        Ok(())
    }

    async fn prepare(
        &self,
        flow: &RequestFlow,
        _handles: &FlowHandles,
        req: &PendingRequest,
        dir: &str,
    ) -> Prepared {
        if let PendingRequest::Question(q) = req {
            flow.remember_question(q, dir).await;
        }
        Prepared::NotHandled
    }

    async fn remember_surfaced(&self, flow: &RequestFlow, req: &PendingRequest, dir: &str) {
        if let PendingRequest::Question(q) = req {
            flow.remember_question(q, dir).await;
        }
    }

    async fn refresh_cached_block(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        message_id: &str,
        req: &PendingRequest,
        dir: &str,
    ) -> Option<serde_json::Value> {
        let PendingRequest::Question(q) = req else {
            return None;
        };
        // Re-render the block from the state this process holds (empty after a
        // restart): the persisted card may show 已选 markers whose toggles did
        // not survive, and a card that lies about a selection is worse than an
        // un-answered one.
        let paint = flow
            .with_question_state(&q.id, |state| state.paint())
            .await
            .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(q.questions.len()));
        let elements = crate::feishu::card::question::question_elements(
            &q.title,
            q.uncollectable,
            &q.id,
            &q.session_id,
            &q.questions,
            dir,
            &paint.display,
            &paint.done,
            paint.open,
            &paint.drafts,
            &paint.option_pages,
            q.supports_cancel || q.is_request(),
        );
        cards
            .card_handles
            .lock()
            .await
            .refresh_on(message_id, &q.id, elements)
    }

    async fn add_inline(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        let PendingRequest::Question(q) = req else {
            return false;
        };
        // Restore what the Host already answered: a re-hosted question keeps
        // its 已选 markers and finalized slots (ADR-0038, rule 1).
        let paint = flow
            .with_question_state(&q.id, |state| state.paint())
            .await
            .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(q.questions.len()));
        Turn::add_question(cards, host, q, dir, &paint, asked_at).await
    }

    async fn add_inline_locked(
        &self,
        flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        let PendingRequest::Question(q) = req else {
            return false;
        };
        let paint = flow
            .with_question_state(&q.id, |state| state.paint())
            .await
            .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(q.questions.len()));
        Turn::add_question_locked(cards, host, q, dir, &paint, asked_at).await
    }

    async fn add_initial_inline_locked(
        &self,
        _flow: &RequestFlow,
        cards: &CardsHandle,
        host: &str,
        req: &PendingRequest,
        dir: &str,
        asked_at: Option<i64>,
    ) -> bool {
        let PendingRequest::Question(q) = req else {
            return false;
        };
        let paint = crate::bridge::question::QuestionPaint::blank(q.questions.len());
        Turn::add_question_locked(cards, host, q, dir, &paint, asked_at).await
    }

    async fn build_card(&self, flow: &RequestFlow, req: &PendingRequest, dir: &str) -> serde_json::Value {
        let PendingRequest::Question(q) = req else {
            return serde_json::json!({});
        };
        if q.is_url() {
            return crate::feishu::card::question::build_url_elicitation_card(q, dir);
        }
        // A Location Form card is always standalone and carries the
        // server/message/directory context plus the shared-connection caveat
        // (ADR-0103). A session-backed form keeps its ordinary card (and its
        // uncollectable variant), unchanged.
        if !q.is_location() && q.uncollectable.is_some() {
            return crate::feishu::card::question::build_uncollectable_card(q, dir);
        }
        let paint = flow
            .with_question_state(&q.id, |state| state.paint())
            .await
            .unwrap_or_else(|| crate::bridge::question::QuestionPaint::blank(q.questions.len()));
        question_surface(flow, q, dir, &paint)
    }

    fn summary(&self, _flow: &RequestFlow, req: &PendingRequest) -> String {
        match req {
            PendingRequest::Question(q) if q.is_location() => {
                crate::feishu::card::question::location_form_summary(q)
            }
            PendingRequest::Question(q) if q.is_url() => {
                crate::feishu::card::question::url_elicitation_summary(q)
            }
            PendingRequest::Question(q) => crate::feishu::card::question::question_summary(&q.questions),
            PendingRequest::Auth(_) | PendingRequest::Permission(_) => String::new(),
        }
    }

    async fn resolve_vanished_inline(
        &self,
        cards: &CardsHandle,
        pending: &std::collections::HashSet<String>,
        failed_dirs: &std::collections::HashSet<String>,
        cola_claimed: &std::collections::HashSet<String>,
        dead: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        Turn::resolve_vanished_questions(cards, pending, failed_dirs, cola_claimed, dead).await
    }

    fn interaction_kind(&self) -> InteractionKind {
        InteractionKind::Question
    }

    async fn handle_action(
        &self,
        flow: &RequestFlow,
        handles: &FlowHandles,
        session_id: &str,
        req_id: &str,
        reply: &str,
        value: &serde_json::Value,
        directory: Option<&str>,
        inline: bool,
        host: &Option<String>,
        clicked: Option<&str>,
        scope: crate::backend::types::RequestScope,
        _deadline: tokio::time::Instant,
    ) -> Option<CardActionResult> {
        let click = QuestionClick {
            session_id,
            req_id,
            reply,
            value,
            directory,
            inline,
            host,
            clicked,
            scope,
            kind: self.label(),
            location_form: scope == crate::backend::types::RequestScope::Location,
        };
        match click.reply {
            "answer" | "custom" | "confirm" => answer_question_click(flow, handles, &click).await,
            "open" => open_question_click(flow, handles, &click).await,
            "option_page" => option_page_click(flow, handles, &click).await,
            "submit" => submit_question_click(flow, handles, &click).await,
            "defer" => defer_question_click(flow, handles, &click).await,
            "reject" => reject_question_click(flow, handles, &click).await,
            "cancel" => cancel_question_click(flow, handles, &click).await,
            "accept" | "decline" => url_elicitation_click(flow, handles, &click).await,
            _ => None,
        }
    }
}

/// Choose the standalone card body: a permission fallback card when the
/// delivery proof changed, else the kind's own card builder.
pub(super) async fn surface_card(
    flow: &super::flow::RequestFlow,
    fallback_summary: Option<&String>,
    fallback_loss: crate::feishu::card::permission::FallbackLoss,
    req: &PendingRequest,
    dir: &str,
) -> serde_json::Value {
    match (fallback_summary, req) {
        (Some(summary), PendingRequest::Permission(p)) => {
            super::flow::fallback_permission_card(p, dir, summary, fallback_loss)
        }
        _ => flow.kind().build_card(flow, req, dir).await,
    }
}

/// Build the right standalone question surface for a request: the ordinary
/// Question card, or the directory-owned Location Form card (ADR-0103). One
/// chooser, so every rebuild (first surface, partial answer, a resumed
/// question) cannot pick a different shape.
pub(super) fn question_surface(
    flow: &RequestFlow,
    req: &crate::backend::types::QuestionRequest,
    directory: &str,
    paint: &crate::bridge::question::QuestionPaint,
) -> serde_json::Value {
    let mut card = if req.is_url() {
        crate::feishu::card::question::build_url_elicitation_card(req, directory)
    } else if req.is_location() {
        crate::feishu::card::question::build_location_form_card(
            req,
            directory,
            &paint.display,
            &paint.done,
            paint.open,
            &paint.drafts,
            &paint.option_pages,
        )
    } else {
        crate::feishu::card::question::build_question_card(
            &req.title,
            &req.id,
            &req.session_id,
            &req.questions,
            directory,
            &paint.display,
            &paint.done,
            paint.open,
            &paint.drafts,
            &paint.option_pages,
            req.supports_cancel || req.is_request(),
        )
    };
    // A standalone question card names its Session (issue #815): a first
    // surface has no record yet, so this writes the hash+directory line and the
    // send path renames it with the title it read; every later rebuild finds
    // the persisted title here.
    name_surface(flow, &mut card, &req.id, &req.session_id, directory);
    card
}

/// How much of a permission's explanatory `reason` the card shows. The reason
/// is context, not the decision target, and it keeps its own short budget even
/// though the target budget is much larger — the spec's fixed 150 characters.
const PERMISSION_REASON_MAX_CHARS: usize = 150;

/// The permission card's caption for a request's free-form `input` field: the
/// card's one shared word (ADR-0107 §6).
const PERMISSION_INPUT_CAPTION: &str = crate::feishu::card::vocab::INPUT_LABEL;

/// A friendly description of what a permission request asks to do: the full
/// result/stale-summary body and the source text whose action/object prefix a
/// permission card's detail omits ([`describe_permission_details`]).
pub(crate) fn describe_permission(p: &crate::backend::types::PermissionRequest) -> String {
    describe_permission_with(p, false)
}

/// The detail body below a permission card's summary, prompt and controls: the
/// same complete description minus the action heading, any target bullet or
/// metadata line that just repeats the one-line summary already shown above,
/// and the decision prompt (the card puts that above the controls). The full
/// pattern stays when the summary clipped it, and reason, diff, counts and
/// remaining metadata stay intact.
pub(crate) fn describe_permission_details(p: &crate::backend::types::PermissionRequest) -> String {
    describe_permission_with(p, true)
}

fn describe_permission_with(p: &crate::backend::types::PermissionRequest, details_only: bool) -> String {
    let PermissionView {
        icon,
        label,
        renders_diff_body,
        ..
    } = permission_request_view(p);
    let summary_object = details_only.then(|| permission_object(p)).flatten();
    let mut s = if details_only {
        String::new()
    } else {
        format!("{icon} **{label}**\n")
    };

    // A client-agnostic explanatory line: Codex's approval requests carry a
    // `reason` (a network rule, extra write access), and showing it is the
    // difference between "allow something" and knowing what is being allowed.
    if let Some(reason) = p
        .metadata
        .as_ref()
        .and_then(|m| m.get("reason"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        s.push_str(&format!(
            "**原因**: {}\n",
            clip::clip(reason).cut(SurfaceBudget::chars(PERMISSION_REASON_MAX_CHARS))
        ));
    }

    if let Some(context) = &p.tool {
        append_tool_context(&mut s, context, details_only, summary_object.as_deref());
        if details_only {
            return s.trim_end_matches('\n').to_string();
        }
        s.push('\n');
        s.push_str(crate::feishu::card::vocab::PERMISSION_ASK);
        return s;
    }

    if !p.patterns.is_empty() {
        // Every target shares the one display budget, charged against their
        // SUM. The permission flow proves the sum fits before offering the card
        // (`PermissionRequest::targets_are_fully_shown`), so a per-pattern clip
        // here is only reachable on a surface that bypasses that proof — never
        // on a button a user can approve.
        let budget = crate::backend::PERMISSION_TARGET_MAX_CHARS;
        let targets: Vec<String> = p
            .patterns
            .iter()
            .filter(|pattern| {
                !(details_only
                    && summary_object
                        .as_deref()
                        .is_some_and(|object| summary_object_matches(object, pattern)))
            })
            .filter_map(|pattern| sanitize_inline_field(pattern, budget))
            .collect();
        if !targets.is_empty() {
            s.push_str("**对象**:\n");
            for target in targets {
                s.push_str(&format!("- `{target}`\n"));
            }
        }
    }

    if !append_permission_diff(&mut s, p, renders_diff_body) {
        append_permission_metadata(&mut s, p, details_only, summary_object.as_deref());
    }

    if details_only {
        return s.trim_end_matches('\n').to_string();
    }
    s.push('\n');
    s.push_str(crate::feishu::card::vocab::PERMISSION_ASK);
    s
}

/// Append the unified diff (and its change counts) of an edit/patch
/// permission. Returns whether a diff was rendered.
fn append_permission_diff(
    s: &mut String,
    p: &crate::backend::types::PermissionRequest,
    renders_diff_body: bool,
) -> bool {
    // An edit/patch/apply_patch permission carries its unified diff — V1's
    // `{filepath, diff}`, V2's `{files: [{file, patch, …}]}` — and that IS the
    // request, so show the actual changed lines instead of dumping raw metadata
    // JSON (which used to make the card show a wall of escaped diff text).
    let diff = diff_from_metadata(p.metadata.as_ref());
    let Some(diff) = diff.as_deref().filter(|_| renders_diff_body) else {
        return false;
    };
    let parsed = parse_edit_diff(diff);
    let metadata_filepath = p
        .metadata
        .as_ref()
        .and_then(|m| m.get("filepath"))
        .and_then(|v| v.as_str());
    let path = metadata_filepath
        .or_else(|| parsed.as_ref().and_then(|d| d.path.as_deref()))
        .or_else(|| p.patterns.first().map(String::as_str))
        .unwrap_or("?");
    append_diff_change(s, path, diff, parsed.as_ref());
    true
}

/// Append the diff header and fenced hunk body shared by a legacy
/// metadata-diff permission and a neutral `ToolDetail::FileEdits` context.
fn append_diff_change(
    s: &mut String,
    path: &str,
    diff: &str,
    parsed: Option<&crate::feishu::card::tool_render::EditDiff>,
) {
    let shown_path = sanitize_inline_field(path, 200).unwrap_or_else(|| "?".to_string());
    match parsed {
        Some(d) => s.push_str(&format!(
            "**改动**: 📄 `{shown_path}` (+{} −{})\n",
            d.additions, d.deletions
        )),
        None => s.push_str(&format!("**改动**: 📄 `{shown_path}`\n")),
    }
    // The fence language follows the ONE path the card already selected for
    // its header — metadata `filepath`, else the diff's own path, else the
    // first pattern (#794). No agreement check runs across every touched
    // file, so a multi-file patch fences with the selected file's grammar.
    let language = language_for_path(path);
    let body = parsed.map(|d| d.body.clone()).unwrap_or_else(|| diff.to_string());
    // Clip BARE, then say so outside the fence: the `…` a marked cut
    // appends immediately before the closing fence stops Feishu rendering
    // the block as code at all (#788) — and this is the card where a reader
    // decides whether to approve the change, so losing the code block is
    // worse here than anywhere. The budget is the Tool Panel's own escaped
    // byte cap (#792): the same diff renders under the same limit on both
    // surfaces, and bytes are what the card's JSON budget counts. The
    // language passed here is the same one the fence below is given, so the
    // opening tag's bytes are inside the cap, not beside it.
    let clipped = clip::clip(&body).cut_fenced(Some(language), budget::DIFF_FENCED);
    let was_clipped = clipped.len() != body.len();
    s.push_str(&crate::feishu::card::fenced_code(&clipped, Some(language)));
    s.push('\n');
    if was_clipped {
        s.push_str(DIFF_TRUNCATION_NOTE);
        s.push('\n');
    }
}

/// Sanitize one agent-supplied inline field: flatten line breaks, replace
/// backticks so a value cannot break its code span, and clip per field. The
/// raw value stays in the context targets for the card budget and companion.
fn sanitize_inline_field(value: &str, max_chars: usize) -> Option<String> {
    let flattened = value.replace("\r\n", "\n").replace(
        [
            '\r', '\n', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
        ],
        " ",
    );
    let safe = flattened.trim().replace('`', "'");
    (!safe.is_empty()).then(|| clip::clip(&safe).cut(SurfaceBudget::chars(max_chars)))
}

fn inline_context_value(value: &str) -> Option<String> {
    sanitize_inline_field(value, PERMISSION_TARGET_MAX_CHARS)
}

/// Render the neutral tool-call context an agent permission request carries:
/// its title, every detail-specific fact, every edit diff, every renderable
/// content block and every location the call named.
fn append_tool_context(
    s: &mut String,
    context: &crate::backend::types::PermissionToolContext,
    details_only: bool,
    summary_object: Option<&str>,
) {
    let render_value = |s: &mut String, label: &str, value: &str| {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        if details_only && summary_object.is_some_and(|object| summary_object_matches(object, value)) {
            return;
        }
        let Some(display) = inline_context_value(value) else {
            return;
        };
        s.push_str(&format!("**{label}**: `{display}`\n"));
    };
    if let Some(title) = &context.title {
        render_value(s, "标题", title);
    }
    match &context.detail {
        ToolDetail::Command {
            command,
            cwd,
            description,
            ..
        } => {
            render_value(s, "命令", command);
            if let Some(cwd) = cwd {
                render_value(s, "目录", cwd);
            }
            if let Some(description) = description {
                render_value(s, "说明", description);
            }
        }
        ToolDetail::FileEdits(edits) => {
            for edit in edits {
                let path = edit.rename_to.as_deref().unwrap_or(&edit.path);
                if let Some(diff) = edit.diff.as_deref().filter(|diff| !diff.trim().is_empty()) {
                    append_tool_diff(s, path, diff);
                } else {
                    render_value(s, "对象", path);
                }
            }
        }
        ToolDetail::Read { path, directory, .. } => {
            if let Some(path) = path {
                render_value(s, "路径", path);
            }
            if *directory {
                s.push_str("**类型**: 目录\n");
            }
        }
        ToolDetail::Search { query, scope, .. } => {
            if let Some(query) = query {
                render_value(s, "查询", query);
            }
            let scope = match scope {
                crate::backend::SearchScope::FileName => "文件名",
                crate::backend::SearchScope::Content => "内容",
                crate::backend::SearchScope::Web => "网页",
            };
            s.push_str(&format!("**范围**: {scope}\n"));
        }
        _ => {}
    }
    append_tool_blocks(s, context);
    if !context.locations.is_empty() {
        let locations: Vec<String> = context
            .locations
            .iter()
            .map(crate::backend::types::PermissionToolContext::location_text)
            .filter(|location| {
                !(details_only
                    && summary_object.is_some_and(|object| summary_object_matches(object, location)))
            })
            .filter_map(|location| inline_context_value(&location))
            .collect();
        if !locations.is_empty() {
            s.push_str("**位置**:\n");
            for location in locations {
                s.push_str(&format!("- `{location}`\n"));
            }
        }
    }
}

/// Render every renderable content block a neutral tool-call context carries.
fn append_tool_blocks(s: &mut String, context: &crate::backend::types::PermissionToolContext) {
    for block in &context.blocks {
        match block {
            crate::backend::ContentBlock::Text(text) if !text.trim().is_empty() => {
                s.push_str("**内容**:\n");
                s.push_str(&crate::feishu::card::fenced_code(text, None));
                s.push('\n');
            }
            crate::backend::ContentBlock::Terminal {
                output, truncated, ..
            } if !output.trim().is_empty() => {
                s.push_str("**终端输出**:\n");
                s.push_str(&crate::feishu::card::fenced_code(output, None));
                s.push('\n');
                if *truncated {
                    s.push_str("**说明**: 输出已截断\n");
                }
            }
            crate::backend::ContentBlock::SessionReference(id) if !id.trim().is_empty() => {
                let Some(display) = inline_context_value(id) else {
                    continue;
                };
                s.push_str(&format!("**会话**: `{display}`\n"));
            }
            _ => {}
        }
    }
}

fn append_tool_diff(s: &mut String, path: &str, diff: &str) {
    let parsed = parse_edit_diff(diff);
    append_diff_change(s, path, diff, parsed.as_ref());
}

/// Append the non-diff metadata block (or its compact fallback), skipping a
/// value the detail-only body already shows whole in its summary.
fn append_permission_metadata(
    s: &mut String,
    p: &crate::backend::types::PermissionRequest,
    details_only: bool,
    summary_object: Option<&str>,
) {
    let Some(meta) = &p.metadata else {
        return;
    };
    // Metadata often carries richer context (e.g. bash command, tool input)
    let mut present = 0;
    let mut shown = 0;
    for (key, label) in [
        ("command", "命令"),
        ("cwd", "目录"),
        ("description", "说明"),
        ("input", PERMISSION_INPUT_CAPTION),
        ("path", "路径"),
    ] {
        if let Some(v) = meta.get(key) {
            present += 1;
            let val = v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string());
            if details_only && summary_object.is_some_and(|object| summary_object_matches(object, &val)) {
                continue;
            }
            let Some(display) = sanitize_inline_field(&val, 200) else {
                continue;
            };
            s.push_str(&format!("**{}**: `{display}`\n", label));
            shown += 1;
            if shown >= 3 {
                break;
            }
        }
    }
    if present == 0 {
        let compact = serde_json::to_string(meta).unwrap_or_default();
        let Some(display) = sanitize_inline_field(&compact, 300) else {
            return;
        };
        if !compact.is_empty() && compact != "{}" {
            s.push_str(&format!("**详情**: `{display}`"));
        }
    }
}

/// The character count of the body `describe_permission` renders, after the
/// card's markdown sanitizer — exactly what the single card element carries.
/// The ONE measurement both the completeness proof and the card build use.
fn rendered_permission_chars(p: &crate::backend::types::PermissionRequest) -> usize {
    let body = describe_permission(p);
    crate::feishu::card::sanitize::CardMarkdown::new()
        .clean(&body)
        .chars()
        .count()
}

/// Which bound a permission card crosses when it cannot show the request in
/// full. One type, so no caller can mistake a budget for an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionOverflow {
    /// The summed targets exceed [`PERMISSION_TARGET_MAX_CHARS`].
    Targets,
    /// The rendered body exceeds the measured single-element ceiling
    /// [`PERMISSION_BODY_MAX_CHARS`].
    Body,
}

impl PermissionOverflow {
    /// The bound the fallback and refusal copy names.
    pub(crate) fn budget(self) -> usize {
        match self {
            Self::Targets => PERMISSION_TARGET_MAX_CHARS,
            Self::Body => PERMISSION_BODY_MAX_CHARS,
        }
    }
}

/// Whether `describe_permission` renders a diff for this request (the diff
/// carries its own escaped-byte cap and truncation note, #792/#794). Keyed on
/// the metadata actually carrying a diff, never on the action name alone: an
/// `edit` with no diff still renders its scaffolding in one element.
fn renders_diff_body(p: &crate::backend::types::PermissionRequest) -> bool {
    if let Some(context) = &p.tool {
        return permission_request_view(p).renders_diff_body
            && matches!(
                &context.detail,
                ToolDetail::FileEdits(edits)
                    if edits
                        .iter()
                        .any(|edit| edit.diff.as_deref().is_some_and(|diff| !diff.is_empty()))
            );
    }
    let action = p.permission.as_deref().unwrap_or("?");
    permission_view(action).renders_diff_body && diff_from_metadata(p.metadata.as_ref()).is_some()
}

/// The ONE proof for "can the card show this request in full?".
///
/// `None` means yes. Otherwise the returned bound is the one that failed — the
/// summed target display budget or the rendered-body render invariant. The body
/// is measured from the renderer's own sanitized output, so the proof and the
/// element cannot disagree.
///
/// A request that renders a unified diff is exempt from the **summed-target**
/// budget: `describe_permission` shows the diff under its own escaped-byte cap
/// (`budget::DIFF_FENCED`) with a truncation note, so the target-overflow
/// companion (paths only) would deliver the diff nowhere. It is **not**
/// exempt from the rendered-body ceiling: the body still carries every pattern
/// before the diff, and a body past `PERMISSION_BODY_MAX_CHARS` must take the
/// companion, whose body is the rendered description (the clipped diff
/// included).
pub(crate) fn permission_overflow(
    p: &crate::backend::types::PermissionRequest,
) -> Option<PermissionOverflow> {
    if !renders_diff_body(p) && !p.targets_are_fully_shown() {
        return Some(PermissionOverflow::Targets);
    }
    (rendered_permission_chars(p) > PERMISSION_BODY_MAX_CHARS).then_some(PermissionOverflow::Body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::request::permission_click::{fallback_card_from_callback, unverified_result_body};
    use crate::bridge::request::question_click::{SwitchApplied, question_receipt, switch_toast};

    fn perm(action: &str, metadata: serde_json::Value) -> crate::backend::types::PermissionRequest {
        crate::backend::types::PermissionRequest {
            request_id: "per_1".into(),
            session_id: Some("ses_1".into()),
            permission: Some(action.into()),
            patterns: vec!["/proj/src/main.rs".into()],
            metadata: Some(metadata),
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        }
    }

    /// A rebuilt fallback card reads the decision its callback carried, so it
    /// cannot re-introduce the Auto-Accept control a privileged surface
    /// withheld (issue #1094).
    #[test]
    fn a_rebuilt_fallback_card_keeps_its_decision() {
        let explicit = serde_json::json!({ "permission_decision": "explicit" });
        let options = crate::backend::types::default_permission_options(true);
        let card = fallback_card_from_callback(
            &explicit,
            "ses",
            "per",
            Some("/w"),
            "summary",
            &options,
            1,
            FallbackLoss::NotDelivered,
        );
        let text = card.to_string();
        assert!(!text.contains("开启自动授权"), "{text}");
        assert!(text.contains("允许一次"), "{text}");

        // A card from an older build carries no key: the ordinary surface.
        let ordinary = serde_json::json!({});
        let card = fallback_card_from_callback(
            &ordinary,
            "ses",
            "per",
            Some("/w"),
            "summary",
            &options,
            1,
            FallbackLoss::NotDelivered,
        );
        assert!(card.to_string().contains("开启自动授权"));
    }

    /// A switch click's toast names what happened — including the arms a stale
    /// card can reach.
    #[test]
    fn a_switch_toast_names_the_outcome() {
        assert_eq!(
            switch_toast(1, SwitchApplied::Opened, &[false, false]),
            "已切到第 2 题"
        );
        assert_eq!(
            switch_toast(1, SwitchApplied::Stale, &[false, false]),
            "已按最新的选择更新"
        );
        // Out of range: the card names a question that no longer exists.
        assert_eq!(
            switch_toast(9, SwitchApplied::Refused, &[false, false]),
            "这张卡片已过期"
        );
        assert_eq!(
            switch_toast(1, SwitchApplied::Refused, &[false, true]),
            "这道题已经答完"
        );
        assert_eq!(
            switch_toast(1, SwitchApplied::Refused, &[false, false]),
            "已经停在第 2 题"
        );
    }

    /// A receipt is a one-line residue: a genuinely over-budget set of answers
    /// is clipped at the receipt budget, while the answered prefix stays.
    #[test]
    fn a_question_receipt_clips_at_the_receipt_budget() {
        let question = |index: usize| crate::backend::types::QuestionInfo {
            key: format!("q{index}"),
            // 40 characters is the per-question label budget; three of them
            // plus the answers and separators exceed the 120-char receipt.
            question: "哪".repeat(40),
            header: "选择".into(),
            options: vec![crate::backend::types::QuestionOption {
                value: "a".into(),
                label: "A".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let questions: Vec<_> = (0..3).map(question).collect();
        let answers: Vec<_> = (0..3).map(|_| Some(vec!["a".to_string()])).collect();
        let receipt = question_receipt(&questions, &answers);
        assert!(
            receipt.ends_with('…'),
            "an over-budget receipt must be clipped: {receipt}"
        );
        assert!(
            receipt.chars().count() <= RECEIPT_MAX_CHARS + 1,
            "receipt over its budget ({}): {receipt}",
            receipt.chars().count()
        );
        assert!(receipt.starts_with("✅ 已回答："), "{receipt}");
    }

    #[test]
    fn a_masked_question_receipt_never_contains_the_raw_answer() {
        let masked = crate::backend::types::QuestionInfo {
            key: "password".into(),
            question: "密码".into(),
            header: "密码".into(),
            kind: crate::backend::types::FormFieldKind::String,
            masked: true,
            ..Default::default()
        };
        let receipt = question_receipt(&[masked], &[Some(vec!["hunter2".into()])]);
        assert!(!receipt.contains("hunter2"), "{receipt}");
        assert!(receipt.contains("已隐藏"), "{receipt}");
    }

    #[test]
    fn describe_edit_permission_shows_diff_not_raw_metadata() {
        let diff = "\
Index: /proj/src/main.rs
===================================================================
--- /proj/src/main.rs
+++ /proj/src/main.rs
@@ -1 +1 @@
-old line
+new line";
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "/proj/src/main.rs", "diff": diff }),
        );
        let s = describe_permission(&p);
        assert!(
            s.contains("**改动**: 📄 `/proj/src/main.rs` (+1 −1)"),
            "count line: {}",
            s
        );
        assert!(s.contains("@@ -1 +1 @@"), "hunk header: {}", s);
        assert!(s.contains("-old line"), "removed line: {}", s);
        assert!(s.contains("+new line"), "added line: {}", s);
        assert!(
            s.contains("```rust\n@@ -1 +1 @@"),
            "the diff is fenced with the edited file's language: {}",
            s
        );
        assert!(s.contains("是否允许"), "closing prompt: {}", s);
        assert!(
            !s.contains(DIFF_TRUNCATION_NOTE),
            "a one-line change stays under the budget: {}",
            s
        );
        // The diff must not leak as escaped raw JSON metadata.
        assert!(!s.contains("\\n"), "no escaped JSON: {}", s);
    }

    /// The result body of an unverified click (a rejection) is chosen by the
    /// surface the click landed on, not by the text's shape: a standalone
    /// card's summary wins even when the same request also has an inline block;
    /// an inline click names the block target under the callback label.
    #[test]
    fn an_unverified_result_body_names_the_clicked_surface() {
        assert_eq!(
            unverified_result_body(
                "🚫 已拒绝",
                true,
                Some("⚡ **执行 Shell 命令**\n- `standalone`"),
                Some("⚡ 执行 Shell 命令 `inline`"),
            ),
            "⚡ **执行 Shell 命令**\n- `standalone`",
            "the standalone card's own summary wins"
        );
        assert_eq!(
            unverified_result_body(
                "🚫 已拒绝",
                false,
                Some("standalone summary"),
                Some("⚡ 执行 Shell 命令 `inline`"),
            ),
            "🚫 已拒绝：⚡ 执行 Shell 命令 `inline`",
            "an inline click names the block target under the label"
        );
        assert_eq!(
            unverified_result_body("🚫 已拒绝", false, Some("standalone summary"), None),
            "standalone summary",
            "no block target falls back to the recorded summary"
        );
        assert_eq!(
            unverified_result_body("🚫 已拒绝", false, None, None),
            "🚫 已拒绝",
            "nothing recorded falls back to the callback label"
        );
    }

    /// Every target shares ONE display budget: a command is rendered whole up
    /// to it (not clipped at a short pattern budget), and every other action
    /// gets the same budget. The renderer's clip is only a last resort for a
    /// surface that bypasses the completeness proof.
    #[test]
    fn describe_permission_renders_a_target_at_the_one_budget() {
        let budget = crate::backend::types::PERMISSION_TARGET_MAX_CHARS;
        let command = "x".repeat(budget);
        let p = crate::backend::types::PermissionRequest {
            request_id: "n:1".into(),
            session_id: Some("thread-1".into()),
            permission: Some("command".into()),
            patterns: vec![command.clone()],
            metadata: None,
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let rendered = describe_permission(&p);
        assert!(
            rendered.contains(&command),
            "the whole command is on the card at the shared budget"
        );
        assert!(!rendered.contains('…'), "nothing was clipped: {rendered}");

        // The same budget applies to a path: ordinary paths are no longer
        // clipped at the old 150-character pattern budget.
        let path = format!("/proj/{}", "d/".repeat(80));
        let mut p = p;
        p.permission = Some("write".into());
        p.patterns = vec![path.clone()];
        let rendered = describe_permission(&p);
        assert!(rendered.contains(&path), "an ordinary path fits: {rendered}");
        assert!(!rendered.contains('…'), "and is not clipped: {rendered}");

        // Only a bypassing surface can reach the renderer's clip.
        p.patterns = vec!["x".repeat(budget + 1)];
        let rendered = describe_permission(&p);
        assert!(rendered.contains('…'), "past the budget is clipped: {rendered}");
    }

    /// The card proof measures the body the renderer actually produces, so the
    /// scaffolding counts: a bare max-budget command fits the measured element
    /// ceiling, while the same command plus one metadata line does not.
    #[test]
    fn the_card_proof_charges_the_rendered_body_not_only_the_targets() {
        let command = "x".repeat(crate::backend::PERMISSION_TARGET_MAX_CHARS);
        let mut p = crate::backend::types::PermissionRequest {
            request_id: "n:1".into(),
            session_id: Some("thread-1".into()),
            permission: Some("bash".into()),
            patterns: vec![command],
            metadata: None,
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let bare = rendered_permission_chars(&p);
        assert!(
            bare > crate::backend::PERMISSION_TARGET_MAX_CHARS,
            "the bare body carries its scaffolding"
        );
        assert!(
            bare <= crate::backend::PERMISSION_BODY_MAX_CHARS,
            "a bare max-budget command fits the measured element ceiling: {bare}"
        );
        assert_eq!(permission_overflow(&p), None, "and is showable");

        // A real V1 bash permission carries `metadata.command`; the extra
        // metadata line is exactly the scaffolding the target-only proof missed.
        p.metadata = Some(serde_json::json!({ "command": "y".repeat(200) }));
        let with_metadata = rendered_permission_chars(&p);
        assert!(
            with_metadata > crate::backend::PERMISSION_BODY_MAX_CHARS,
            "the metadata line pushes the one element past the ceiling: {with_metadata}"
        );
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "the refusal names the body ceiling it crossed"
        );
    }

    /// The render ceiling is character-based and enforced at its exact
    /// boundary. A `<` inside a code span is ONE sanitized character (targets
    /// render in backticks), so the target budget governs it; outside a code
    /// span the same `<` costs five, which is why the body measure is the
    /// sanitized character count and not the authored one.
    #[test]
    fn the_render_ceiling_is_character_based_at_its_boundary() {
        let mut p = crate::backend::types::PermissionRequest {
            request_id: "n:1".into(),
            session_id: Some("thread-1".into()),
            permission: Some("bash".into()),
            patterns: vec!["x".repeat(crate::backend::PERMISSION_TARGET_MAX_CHARS - 1)],
            metadata: Some(serde_json::json!({ "cwd": "x" })),
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        assert_eq!(
            rendered_permission_chars(&p),
            crate::backend::PERMISSION_BODY_MAX_CHARS,
            "the measured boundary itself"
        );
        assert_eq!(permission_overflow(&p), None, "exactly the ceiling fits");

        p.metadata = Some(serde_json::json!({ "cwd": "xx" }));
        assert_eq!(
            rendered_permission_chars(&p),
            crate::backend::PERMISSION_BODY_MAX_CHARS + 1,
            "the boundary is character-counted"
        );
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "one character over the ceiling is refused"
        );

        // The same 3,000 `<` glyphs as a target are inside a code span: the
        // sanitizer leaves them at one character each, so the card fits.
        p.patterns = vec!["<".repeat(crate::backend::PERMISSION_TARGET_MAX_CHARS)];
        p.metadata = None;
        assert_eq!(rendered_permission_chars(&p), 3_049);
        assert_eq!(permission_overflow(&p), None);

        // Outside a code span (a reason), each `<` expands five-fold; a max
        // target plus a 150-`<` reason crosses the ceiling.
        p.metadata = Some(serde_json::json!({ "reason": "<".repeat(150), "cwd": "/w" }));
        assert!(
            rendered_permission_chars(&p) > crate::backend::PERMISSION_BODY_MAX_CHARS,
            "the five-byte expansion is charged against the element ceiling"
        );
        assert_eq!(permission_overflow(&p), Some(PermissionOverflow::Body));
    }

    /// The diff exemption is keyed on the diff actually being present in the
    /// metadata, not on the action name: a Codex `edit` file-change with no
    /// diff renders its scaffolding and must obey the ceiling.
    #[test]
    fn an_edit_without_a_rendered_diff_is_not_exempt_from_the_ceiling() {
        let mut p = crate::backend::types::PermissionRequest {
            request_id: "n:1".into(),
            session_id: Some("thread-1".into()),
            permission: Some("edit".into()),
            patterns: vec!["x".repeat(crate::backend::PERMISSION_TARGET_MAX_CHARS)],
            metadata: Some(serde_json::json!({
                "reason": "<".repeat(150),
                "command": "y".repeat(200),
                "cwd": "z".repeat(200),
                "description": "w".repeat(200),
            })),
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        assert!(
            rendered_permission_chars(&p) > crate::backend::PERMISSION_BODY_MAX_CHARS,
            "the no-diff edit renders a large element"
        );
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "no diff means no exemption"
        );

        // A real diff renders and keeps its own escaped-byte cap.
        p.metadata = Some(serde_json::json!({
            "filepath": "/proj/src/main.rs",
            "diff": format!("--- a\n+++ b\n@@ -1 +1 @@\n-{}\n+new\n", "x".repeat(5_000)),
        }));
        assert!(
            rendered_permission_chars(&p) > crate::backend::PERMISSION_BODY_MAX_CHARS,
            "the diff body is large"
        );
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "a diff is exempt only from the target budget, not the element ceiling"
        );
    }

    /// A diff-carrying request skips the **summed-target** budget (the card
    /// carries the diff), but still obeys the rendered-body ceiling. Past that
    /// ceiling it takes the Body companion, whose payload is the rendered
    /// description — the clipped diff and its truncation note included.
    #[test]
    fn a_diff_request_skips_the_target_budget_but_not_the_render_ceiling() {
        let paths: Vec<String> = (0..25)
            .map(|i| format!("/proj/src/{:0>2}_{}.rs", i, "x".repeat(124)))
            .collect();
        let diff = format!(
            "--- /proj/src/00.rs\n+++ /proj/src/00.rs\n@@ -1 +1 @@\n-{}\n+new\n",
            "x".repeat(1_000)
        );
        let mut p = crate::backend::types::PermissionRequest {
            request_id: "per_diff".into(),
            session_id: Some("ses_1".into()),
            permission: Some("edit".into()),
            patterns: paths.clone(),
            metadata: Some(serde_json::json!({
                "files": [{ "file": paths[0], "patch": diff }]
            })),
            always: vec![],
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        assert!(
            p.total_target_len() > crate::backend::PERMISSION_TARGET_MAX_CHARS,
            "the paths are over the summed budget: {}",
            p.total_target_len()
        );
        // The target budget is skipped, but the rendered body carries every
        // pattern plus the diff and crosses the element ceiling.
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "many paths plus a diff still overflow the rendered body"
        );
        let companion = crate::bridge::request::companion::companion_text(&p);
        assert!(
            companion.contains("@@ -1 +1 @@") && companion.contains("+new"),
            "the Body companion is the rendered description, diff included: {companion}"
        );

        // A diff past its escaped-byte cap travels in that same companion,
        // clipped by its own cap with its own note.
        p.metadata = Some(serde_json::json!({
            "files": [{
                "file": paths[0],
                "patch": format!(
                    "--- /proj/src/00.rs\n+++ /proj/src/00.rs\n@@ -1 +1 @@\n-{}\n+new\n",
                    "x".repeat(20_000)
                )
            }]
        }));
        let companion = crate::bridge::request::companion::companion_text(&p);
        assert!(
            companion.contains(crate::feishu::card::tool_render::DIFF_TRUNCATION_NOTE),
            "the oversized diff is clipped by its own cap, with the note: {companion}"
        );
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Body),
            "a clipped diff is still a body overflow"
        );

        // A normal diff with one short path fits the card: no companion.
        p.patterns = vec!["/proj/src/main.rs".into()];
        p.metadata = Some(serde_json::json!({
            "filepath": "/proj/src/main.rs",
            "diff": "--- a\n+++ b\n@@ -1 +1 @@\n-old\n+new\n",
        }));
        assert_eq!(
            permission_overflow(&p),
            None,
            "a normal diff stays on the card with no companion"
        );
        let rendered = describe_permission(&p);
        assert!(
            rendered.contains("@@ -1 +1 @@") && rendered.contains("+new"),
            "the card shows the unified diff: {rendered}"
        );

        // Without a diff the same many paths are an ordinary target overflow.
        p.patterns = paths;
        p.metadata = None;
        assert_eq!(
            permission_overflow(&p),
            Some(PermissionOverflow::Targets),
            "no diff means the summed budget applies"
        );
    }

    /// The explanatory reason keeps its own short budget (150) even though the
    /// target budget is much larger: it is context, not the decision target.
    #[test]
    fn describe_permission_keeps_the_reason_at_its_own_short_budget() {
        let reason = "r".repeat(400);
        let rendered = describe_permission(&perm(
            "bash",
            serde_json::json!({ "reason": reason, "cwd": "/work" }),
        ));
        assert!(
            rendered.contains(&format!("**原因**: {}…", "r".repeat(150))),
            "the reason is clipped at its own budget: {rendered}"
        );
        assert!(
            !rendered.contains(&"r".repeat(151)),
            "no reason text survives past 150 characters: {rendered}"
        );
    }

    /// V2's `edit` records `{files: [{file, patch, status, additions,
    /// deletions}]}` with NO top-level `diff`. The permission card must read
    /// that shape, or the approve-an-edit card shows no change at all.
    #[test]
    fn describe_v2_edit_permission_renders_the_files_patch() {
        let p = perm(
            "edit",
            serde_json::json!({
                "files": [{
                    "file": "/proj/src/main.rs",
                    "patch": "===\n--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n context",
                    "status": "modified",
                    "additions": 1,
                    "deletions": 1
                }]
            }),
        );
        let s = describe_permission(&p);
        assert!(
            s.contains("**改动**: 📄 `/proj/src/main.rs` (+1 −1)"),
            "the header names the file and its patch's counts: {s}"
        );
        assert!(
            s.contains("```rust\n@@ -1,2 +1,2 @@"),
            "the patch is fenced with the file's language: {s}"
        );
        assert!(s.contains("-old") && s.contains("+new"), "hunks shown: {s}");
        assert!(
            !s.contains("**详情**"),
            "the diff never falls through to the generic metadata dump: {s}"
        );
    }

    /// when an edit's only file path lives inside the patch (`files`),
    /// the one-line card summary still names that file instead of only the
    /// action.
    #[test]
    fn permission_target_names_the_diff_path_when_no_pattern_or_filepath_exists() {
        let mut p = perm(
            "edit",
            serde_json::json!({
                "files": [{
                    "file": "/proj/src/from_patch.rs",
                    "patch": "--- /proj/src/from_patch.rs\n+++ /proj/src/from_patch.rs\n@@ -1 +1 @@\n-old\n+new",
                    "status": "modified"
                }]
            }),
        );
        p.patterns.clear();
        let target = permission_target(&p);
        assert!(
            target.contains("编辑文件") && target.contains("/proj/src/from_patch.rs"),
            "the summary names the tool and patch path: {target}"
        );
    }

    /// A multiline target still yields a one-line summary: newlines flatten to
    /// spaces and backticks are flattened, so the card summary cannot split or
    /// leave an unclosed code span above the controls.
    #[test]
    fn permission_target_flattens_multiline_targets_into_one_safe_line() {
        let p = crate::backend::types::PermissionRequest {
            request_id: "per_multi".into(),
            session_id: Some("ses_1".into()),
            permission: Some("bash".into()),
            patterns: vec!["echo ok\n`rm -rf /`".into()],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let target = permission_target(&p);
        assert!(
            target.contains("`echo ok 'rm -rf /'`") && !target.contains('\n'),
            "the summary is one line with a safe code span: {target:?}"
        );
    }

    /// A short target shown whole above the controls is not repeated in the
    /// A short target shown whole above the controls leaves no detail body;
    /// the card renders the decision prompt above the controls too.
    #[test]
    fn permission_card_details_omit_the_action_and_a_whole_short_target() {
        let p = crate::backend::types::PermissionRequest {
            request_id: "per_short".into(),
            session_id: Some("ses_1".into()),
            permission: Some("read".into()),
            patterns: vec!["/tmp/opencode/permission-demo.env".into()],
            metadata: None,
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        assert_eq!(
            permission_target(&p),
            "📖 读取文件 `/tmp/opencode/permission-demo.env`"
        );
        assert_eq!(
            describe_permission_details(&p),
            "",
            "the action heading, whole target and decision prompt stay out of the detail"
        );
    }

    /// A clipped, multiline or backtick-bearing target is not represented
    /// wholly by the one-line summary, so the detail still carries it below the
    /// controls (without repeating the action heading), sanitized into one
    /// safe inline code span.
    #[test]
    fn permission_card_details_keep_long_multiline_and_backtick_targets() {
        let long = "echo ".to_owned() + &"x".repeat(100);
        for (target, expected) in [
            (long.as_str(), long.clone()),
            ("echo ok\nrm -rf /", "echo ok rm -rf /".to_owned()),
            ("echo `x`", "echo 'x'".to_owned()),
        ] {
            let p = crate::backend::types::PermissionRequest {
                request_id: "per_long".into(),
                session_id: Some("ses_1".into()),
                permission: Some("bash".into()),
                patterns: vec![target.into()],
                metadata: None,
                always: Vec::new(),
                options: crate::backend::types::default_permission_options(true),
                decision: Default::default(),
                tool: None,
            };
            let details = describe_permission_details(&p);
            assert!(
                details.contains(&format!("- `{expected}`")),
                "the sanitized target stays below: {details}"
            );
            assert!(
                !details.contains("**执行 Shell 命令**"),
                "the action heading is not repeated: {details}"
            );
        }
    }

    /// Consecutive spaces inside a path or command are preserved in the
    /// summary (and an unchanged one-line target is not repeated in detail).
    #[test]
    fn permission_target_preserves_consecutive_spaces_inside_paths_and_commands() {
        for (action, pattern, expected) in [
            ("read", "/proj/a  b.rs", "📖 读取文件 `/proj/a  b.rs`"),
            ("bash", "echo \"a  b\"", "⚡ 执行 Shell 命令 `echo \"a  b\"`"),
        ] {
            let p = crate::backend::types::PermissionRequest {
                request_id: "per_spaces".into(),
                session_id: Some("ses_1".into()),
                permission: Some(action.into()),
                patterns: vec![pattern.into()],
                metadata: None,
                always: Vec::new(),
                options: crate::backend::types::default_permission_options(true),
                decision: Default::default(),
                tool: None,
            };
            assert_eq!(permission_target(&p), expected);
            assert_eq!(
                describe_permission_details(&p),
                "",
                "an unchanged one-line target leaves no detail body"
            );
        }
    }

    /// Edge whitespace is trimmed and line breaks flattened: a target that
    /// trims to the summary stays a one-line sanitized inline span in the
    /// detail below the controls.
    #[test]
    fn permission_card_details_sanitize_targets_with_edge_whitespace() {
        for raw in ["foo ", " foo", "foo\n"] {
            let p = crate::backend::types::PermissionRequest {
                request_id: "per_edge".into(),
                session_id: Some("ses_1".into()),
                permission: Some("read".into()),
                patterns: vec![raw.into()],
                metadata: None,
                always: Vec::new(),
                options: crate::backend::types::default_permission_options(true),
                decision: Default::default(),
                tool: None,
            };
            let details = describe_permission_details(&p);
            assert!(
                details.contains("- `foo`"),
                "the target with edge whitespace is sanitized below: {details:?}"
            );
            assert!(
                !details.contains("foo\n"),
                "the target stays one line: {details:?}"
            );
        }
    }

    /// An edit keeps its change line and fenced diff below the controls, while
    /// the action heading and the single path bullet already shown in the
    /// summary are not repeated.
    #[test]
    fn permission_card_details_keep_the_diff_without_repeating_the_summary() {
        let diff = "--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1 +1 @@\n-old\n+new";
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "/proj/src/main.rs", "diff": diff }),
        );
        let details = describe_permission_details(&p);
        assert!(
            !details.contains("**编辑文件**") && !details.contains("**对象**"),
            "the action and duplicate single target are omitted: {details}"
        );
        assert!(
            details.contains("**改动**: 📄 `/proj/src/main.rs` (+1 −1)")
                && details.contains("```rust\n@@ -1 +1 @@")
                && details.contains("+new"),
            "the diff and its counts stay below: {details}"
        );
    }

    /// Metadata already carried whole by the summary is omitted from the
    /// detail, while other metadata keys stay.
    #[test]
    fn permission_card_details_skip_metadata_equal_to_the_summary() {
        let p = crate::backend::types::PermissionRequest {
            request_id: "per_bash".into(),
            session_id: Some("ses_1".into()),
            permission: Some("bash".into()),
            patterns: vec!["ls -la".into()],
            metadata: Some(serde_json::json!({ "command": "ls -la", "cwd": "/work" })),
            always: Vec::new(),
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        let details = describe_permission_details(&p);
        assert!(
            !details.contains("**命令**: `ls -la`") && !details.contains("**对象**"),
            "the duplicate command and bullet are omitted: {details}"
        );
        assert!(
            details.contains("**目录**: `/work`")
                && !details.contains(crate::feishu::card::vocab::PERMISSION_ASK),
            "other metadata stays and the decision prompt is left to the card header: {details}"
        );
    }

    /// A V2 edit can record several files: their patches join in file order and
    /// parse as one diff.
    #[test]
    fn describe_v2_edit_permission_joins_multiple_file_patches() {
        let p = perm(
            "edit",
            serde_json::json!({
                "files": [
                    {
                        "file": "/proj/src/a.rs",
                        "patch": "===\n--- /proj/src/a.rs\n+++ /proj/src/a.rs\n@@ -1 +1 @@\n-a\n+a2",
                        "status": "modified"
                    },
                    {
                        "file": "/proj/src/b.rs",
                        "patch": "===\n--- /proj/src/b.rs\n+++ /proj/src/b.rs\n@@ -1 +1 @@\n-b\n+b2",
                        "status": "modified"
                    }
                ]
            }),
        );
        let s = describe_permission(&p);
        assert!(
            s.contains("**改动**: 📄 `/proj/src/a.rs` (+2 −2)"),
            "the joined patches count both files: {s}"
        );
        for line in ["-a", "+a2", "-b", "+b2"] {
            assert!(s.contains(line), "`{line}` from the joined patches: {s}");
        }
        assert!(s.contains("```rust\n"), "one shared language: {s}");
    }

    /// With no patch anywhere — neither `diff` nor a non-empty `files[].patch`
    /// — an `edit` permission keeps the generic metadata rendering.
    #[test]
    fn describe_edit_permission_without_any_diff_keeps_generic_metadata() {
        let p = perm(
            "edit",
            serde_json::json!({ "files": [{ "file": "/proj/x.rs", "status": "modified" }] }),
        );
        let s = describe_permission(&p);
        assert!(s.contains("**详情**"), "generic metadata branch: {s}");
        assert!(!s.contains("```"), "no empty diff fence: {s}");
    }

    #[test]
    fn describe_permission_fences_by_the_touched_files_language() {
        for (path, diff_path, needle) in [
            ("/proj/notes.md", "/proj/notes.md", "```markdown\n@@ -1 +1 @@"),
            ("/proj/script.py", "/proj/script.py", "```python\n@@ -1 +1 @@"),
            (
                "/proj/thing.unknownext",
                "/proj/thing.unknownext",
                "```plain_text\n@@ -1 +1 @@",
            ),
        ] {
            let diff = format!("--- {diff_path}\n+++ {diff_path}\n@@ -1 +1 @@\n-old\n+new");
            let p = perm("edit", serde_json::json!({ "filepath": path, "diff": diff }));
            let s = describe_permission(&p);
            assert!(s.contains(needle), "`{path}` fence language: {s}");
        }
    }

    /// #792 review: the permission card passes the language it fences with into
    /// the byte budget, so the opening fence's tag is inside the cap. A body
    /// that fits at 11,998 bytes without a tag is pushed over by `.rs`'s 4-byte
    /// `rust` tag at 12,002, and must clip.
    #[test]
    fn a_permission_diff_counts_its_language_tag_inside_the_byte_budget() {
        // `@@ -1,1 +1,1 @@\n` (16) + `+` (1) + filler + `\n` (1).
        let filler = "a".repeat(11_972);
        let diff = format!("--- /proj/big.rs\n+++ /proj/big.rs\n@@ -1,1 +1,1 @@\n+{filler}\n");
        let parsed = parse_edit_diff(&diff).expect("a one-line hunk");
        assert_eq!(parsed.body.len(), 11_990, "the fixture sits at the tag edge");
        assert_eq!(
            parsed.body,
            clip::clip(&parsed.body).cut_fenced(None, budget::DIFF_FENCED),
            "the body and its fence fit without a language tag"
        );
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "/proj/big.rs", "diff": diff }),
        );
        let s = describe_permission(&p);
        assert!(
            s.contains(DIFF_TRUNCATION_NOTE),
            "the 4-byte rust tag pushes the block over the cap: {s}"
        );
        assert!(s.contains("```rust\n"), "and the fence keeps the tag: {s}");
    }

    /// #794's path precedence: one selected path — metadata `filepath`, else
    /// the diff's own path, else the first pattern — and the fence language is
    /// that path's language. No agreement check across a patch's files.
    #[test]
    fn describe_permission_fence_language_follows_the_path_precedence() {
        // 1. Metadata `filepath` wins over the diff's header, even when the
        //    two disagree: a `.md` permission is fenced as markdown, not
        //    `plain_text`.
        let diff = "--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1 +1 @@\n-old\n+new";
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "/proj/README.md", "diff": diff }),
        );
        let s = describe_permission(&p);
        assert!(
            s.contains("```markdown\n@@ -1 +1 @@"),
            "metadata filepath wins: {s}"
        );
        assert!(!s.contains("```plain_text"), "metadata filepath wins: {s}");

        // 2. Without a metadata `filepath`, the diff's own path wins over the
        //    request's patterns (which name a `.rs` file here).
        let py = "--- /proj/script.py\n+++ /proj/script.py\n@@ -1 +1 @@\n-old\n+new";
        let p = perm("edit", serde_json::json!({ "diff": py }));
        let s = describe_permission(&p);
        assert!(
            s.contains("```python\n@@ -1 +1 @@"),
            "the diff's path beats the patterns: {s}"
        );

        // 3. Only when neither names a file does the first pattern decide.
        let p = perm("edit", serde_json::json!({ "diff": "not a unified diff" }));
        let s = describe_permission(&p);
        assert!(s.contains("```rust\n"), "the pattern decides: {s}");
    }

    /// A multi-file patch fences with the ONE selected path's language, not an
    /// agreement across every touched file: a mixed patch is not forced to
    /// `plain_text`. These are V2-shaped diffs (headers, no `Index:`), so the
    /// parsed path is the first file's.
    #[test]
    fn describe_permission_multi_file_diff_uses_one_selected_path() {
        let same = "\
--- /proj/src/a.rs
+++ /proj/src/a.rs
@@ -1 +1 @@
-a
+a2
===
--- /proj/src/b.rs
+++ /proj/src/b.rs
@@ -1 +1 @@
-b
+b2";
        let p = perm("apply_patch", serde_json::json!({ "diff": same }));
        let s = describe_permission(&p);
        assert!(s.contains("```rust\n@@ -1 +1 @@"), "shared .rs language: {s}");

        let mixed = same.replace("/proj/src/a.rs", "/proj/notes.md");
        let p = perm("apply_patch", serde_json::json!({ "diff": mixed }));
        let s = describe_permission(&p);
        assert!(
            s.contains("```markdown\n@@ -1 +1 @@"),
            "the first file's language fences a mixed patch: {s}"
        );
        assert!(
            !s.contains("```plain_text"),
            "a mixed patch no longer forces plain_text: {s}"
        );
    }

    /// #788/#792/#794: a permission diff past the byte budget clips BARE and
    /// says so after the fence. The `…` inside a fenced body stops Feishu
    /// rendering it as code — and this card is where the reader decides
    /// whether to approve.
    #[test]
    fn a_clipped_permission_diff_keeps_its_code_block_and_says_so() {
        let mut diff = String::from(
            "Index: /proj/src/main.rs\n===\n--- /proj/src/main.rs\n+++ /proj/src/main.rs\n@@ -1,1 +1,1000 @@\n",
        );
        for n in 1..=1000 {
            diff.push_str(&format!("+let value_{n} = compute_something_fairly_long({n});\n"));
        }
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "/proj/src/main.rs", "diff": diff }),
        );
        let s = describe_permission(&p);
        let note = DIFF_TRUNCATION_NOTE;
        assert!(
            s.contains(&format!("```\n{note}")),
            "the fence closes bare, right before the note: {s}"
        );
        assert!(s.contains("```rust\n"), "the fence keeps its language: {s}");
        assert!(!s.contains('…'), "no ellipsis inside the fence: {s}");
        assert!(s.contains("是否允许"), "closing prompt still present: {s}");
    }

    #[test]
    fn describe_edit_permission_without_parseable_diff_shows_raw_diff() {
        let p = perm(
            "edit",
            serde_json::json!({ "filepath": "x.rs", "diff": "not a unified diff" }),
        );
        let s = describe_permission(&p);
        assert!(s.contains("not a unified diff"), "raw diff kept: {}", s);
        assert!(s.contains("是否允许"));
    }

    #[test]
    fn describe_bash_permission_stays_generic() {
        let p = perm("bash", serde_json::json!({ "command": "cargo test" }));
        let s = describe_permission(&p);
        assert!(s.contains("cargo test"), "command shown: {}", s);
        assert!(!s.contains("```"), "no diff fence for bash: {}", s);
        assert!(s.contains("是否允许"));
    }

    /// #794: only the diff arm changed. Every non-diff branch — bash, a
    /// question, the generic metadata fallback — must stay byte-identical, so
    /// these pin the WHOLE description, not just a substring.
    #[test]
    fn non_diff_permission_descriptions_are_byte_identical() {
        let bash = describe_permission(&perm("bash", serde_json::json!({ "command": "cargo test" })));
        assert_eq!(
            bash,
            "⚡ **执行 Shell 命令**\n**对象**:\n- `/proj/src/main.rs`\n**命令**: `cargo test`\n\nAI 想要执行这个操作，是否允许？"
        );

        let question = describe_permission(&perm("question", serde_json::json!({ "input": "Which?" })));
        assert_eq!(
            question,
            "❓ **向你提问**\n**对象**:\n- `/proj/src/main.rs`\n**输入**: `Which?`\n\nAI 想要执行这个操作，是否允许？"
        );

        let generic = describe_permission(&perm(
            "webfetch",
            serde_json::json!({ "url": "https://example.com" }),
        ));
        assert_eq!(
            generic,
            "🌐 **访问网页**\n**对象**:\n- `/proj/src/main.rs`\n**详情**: `{\"url\":\"https://example.com\"}`\nAI 想要执行这个操作，是否允许？"
        );
    }

    /// V2's permission action is the tool name, so `shell`/`subagent` must not
    /// fall through to the generic label — the V1 `bash` arm alone left every
    /// V2 shell card reading `🔐 执行操作` (and the receipt said the same).
    #[test]
    fn describe_v2_permission_actions_get_specific_labels() {
        for (action, label) in [
            ("shell", "执行 Shell 命令"),
            ("subagent", "调用子代理"),
            ("question", "向你提问"),
        ] {
            let p = perm(action, serde_json::json!({ "command": "cargo test" }));
            let s = describe_permission(&p);
            assert!(s.contains(label), "{action} label: {s}");
            assert!(!s.contains("执行操作"), "{action} fell through: {s}");
            let target = permission_target(&p);
            assert!(target.contains(label), "{action} receipt target: {target}");
        }
    }

    /// The permission surface's characterization: every action name the two
    /// generations report keeps exactly the words it rendered before #1135
    /// moved the name→view table out of this module. One owner must not change
    /// a human sentence.
    #[test]
    fn every_permission_action_keeps_its_words() {
        let expected = [
            ("bash", "⚡", "执行 Shell 命令"),
            ("shell", "⚡", "执行 Shell 命令"),
            ("command", "⚡", "执行 Shell 命令"),
            ("permissions", "🔑", "申请额外权限"),
            ("subagent", "🤖", "调用子代理"),
            ("task", "🤖", "调用子代理"),
            ("question", "❓", "向你提问"),
            ("read", "📖", "读取文件"),
            ("write", "✏️", "修改文件"),
            ("edit", "✏️", "编辑文件"),
            ("patch", "✏️", "应用补丁"),
            ("apply_patch", "🔐", "执行操作"),
            ("webfetch", "🌐", "访问网页"),
            ("fetch", "🌐", "获取网络资源"),
            ("websearch", "🌐", "网络搜索"),
            ("grep", "🔎", "搜索内容"),
            ("glob", "🔍", "查找文件"),
            ("skill", "🧩", "调用技能"),
            ("external_directory", "📁", "访问外部目录"),
            ("kill", "🛑", "终止进程"),
            ("ls", "📂", "列出目录"),
            ("list", "📂", "列出内容"),
            ("rename", "🔤", "重命名"),
            ("remove", "🗑️", "删除文件"),
            ("delete", "🗑️", "删除文件"),
            ("rm", "🗑️", "删除文件"),
            ("mkdir", "📁", "创建目录"),
            ("move", "📦", "移动文件"),
            ("mv", "📦", "移动文件"),
            ("copy", "📋", "复制文件"),
            ("cp", "📋", "复制文件"),
            ("link", "🔗", "创建链接"),
            ("ln", "🔗", "创建链接"),
            ("install", "📥", "安装依赖"),
            ("test", "🧪", "运行测试"),
            ("build", "🏗️", "构建项目"),
            ("git", "🌿", "执行 Git 操作"),
            ("mystery", "🔐", "执行操作"),
            ("", "🔐", "执行操作"),
            ("?", "🔐", "执行操作"),
        ];
        for (action, emoji, label) in expected {
            let p = perm(action, serde_json::json!({}));
            assert_eq!(
                describe_permission(&p),
                format!(
                    "{emoji} **{label}**\n**对象**:\n- `/proj/src/main.rs`\n\nAI 想要执行这个操作，是否允许？"
                ),
                "{action:?}: the permission body"
            );
        }
    }

    /// A resolved inline click restamps the cached card's header title and
    /// template from the accumulator's post-resolution state and leaves the
    /// subtitle (and everything below the header) untouched — the exact JSON
    /// the PATCH carries.
    #[test]
    fn a_resolved_click_restamps_only_the_header_title_and_template() {
        let card = serde_json::json!({
            "schema": "2.0",
            "header": {
                "title": { "tag": "plain_text", "content": "⏳ 等待你的授权" },
                "template": "blue",
                "subtitle": { "tag": "plain_text", "content": "会话" }
            },
            "body": { "elements": [{ "tag": "markdown", "content": "正文" }] }
        });
        let restamped = crate::bridge::request::delivery::restamped_header(
            card,
            Some(&("✅ 已完成".to_string(), "green")),
        );
        assert_eq!(
            restamped,
            serde_json::json!({
                "schema": "2.0",
                "header": {
                    "title": { "tag": "plain_text", "content": "✅ 已完成" },
                    "template": "green",
                    "subtitle": { "tag": "plain_text", "content": "会话" }
                },
                "body": { "elements": [{ "tag": "markdown", "content": "正文" }] }
            })
        );
    }
}
