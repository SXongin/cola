use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::backend::lifecycle::{AttachOutcome, EnsureAttached};
use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::{CardsHandle, FlowHandles, SessionsHandle, WaitsHandle};
use crate::bridge::request::flow::SentCard;
use crate::bridge::request::kind::{InteractionKind, PendingRequest};
use crate::bridge::turn::Turn;

/// How often the server-reconcile loop rescans for a changed or newly-appeared
/// server (the same cadence the old reconnect loop used).
const RECONNECT_POLL_INTERVAL_SECS: u64 = 5;

/// The busy probe the client's lifecycle calls **under its own lock**.
///
/// Whether any session has a prompt in flight (a turn is streaming), or an
/// out-of-turn follow still rendering it (ADR-0059: the follow inherits the
/// inflight guard for its window). The yield is deferred while busy so killing
/// an Owned Server never truncates a mid-stream generation (ADR-0013) — and
/// since the follow holds the guard, a followed Session is never read as idle
/// here.
///
/// `try_lock`, never `lock`: the probe is called synchronously from inside the
/// client's serialized pass, so it must not await a handle lock there. A
/// contended read is **busy** — the conservative answer, because the other
/// holder is mutating the set, and migrating when the state cannot be read is
/// exactly the truncation this guard prevents.
fn busy_probe(waits: &WaitsHandle) -> impl Fn() -> bool + '_ {
    move || match waits.inflight.try_lock() {
        Ok(inflight) => !inflight.is_empty(),
        Err(_) => true,
    }
}

/// One pass of the client-owned "ensure attached" entry point.
///
/// The whole discover / attach / health / optionally-start policy lives behind
/// [`crate::backend::ServerLifecycle::ensure_attached`]; the bridge supplies
/// only the facts the client cannot know (is a message waiting, may a poll
/// heal a dead server, is a turn streaming) and maps the outcome to
/// attached/serverless, or to the one failure signal the latch reports. The
/// busy answer travels as a probe, not a value: the client reads it after
/// acquiring its lifecycle lock, so a turn that starts while this pass waits
/// behind another one is never missed.
///
/// Returns whether a server is attached (or was just started).
async fn reconcile(
    handles: &FlowHandles,
    allow_spawn: bool,
    heal_when_busy: bool,
) -> crate::error::Result<bool> {
    let busy = busy_probe(&handles.waits);
    let request = EnsureAttached {
        allow_spawn,
        heal_when_busy,
        busy: &busy,
        boot: false,
    };
    match handles.backend.ensure_attached(request).await? {
        AttachOutcome::Attached => Ok(true),
        AttachOutcome::Serverless => Ok(false),
        AttachOutcome::Inconclusive { url, evidence } => Err(crate::error::BridgeError::OpenCode(format!(
            "generation probe inconclusive at {url}; staying serverless: {evidence}"
        ))),
    }
}

/// Independent poller: the OpenCode server cola attaches to is managed by
/// another tool like OpenChamber, which can restart it (new pid/port/password)
/// or raise a Coexistent Server after cola started its own. Reconcile every few
/// seconds so cola re-attaches instead of 502ing against a dead port forever,
/// and yields its Owned Server when a Coexistent one appears. Does not spawn
/// for idle sessions — Lazy Start is the demand path — but heals a server that
/// died while a turn was in flight (`heal_when_busy`), so a mid-stream
/// generation's next poll finds a live server.
///
/// The [`PollLoop`] seam owns the cadence and the failure policy: a failing
/// reconcile WARNs once per distinct error instead of on every tick, identical
/// repeats are DEBUG, and a pass that recovers logs INFO (ADR-0048). The loop
/// has no serverless guard — a server must be able to APPEAR (attach) as well
/// as disappear, so every tick reconciles.
///
/// [`PollLoop`]: crate::bridge::poll::PollLoop
pub(crate) async fn reconnect_poll_loop(handles: &FlowHandles) -> crate::error::Result<()> {
    let cadence_ms = std::sync::atomic::AtomicU64::new(RECONNECT_POLL_INTERVAL_SECS * 1_000);
    let mut poll = reconnect_loop(&cadence_ms);
    poll.poll(|| true, move || reconnect_tick(handles)).await
}

/// One production reconcile tick, extracted so a test can drive it through
/// [`reconnect_loop`] with a fast cadence — the same pass the real loop runs.
async fn reconnect_tick(handles: &FlowHandles) -> std::result::Result<(), String> {
    reconcile(handles, false, true)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The reconnect loop's [`PollLoop`]: the production condition name, wired to
/// the injected cadence. Split out so the loop's failure policy is testable at
/// the seam — a reconcile pass is client-owned, so a fake client that reports
/// "attached, nothing to do" drives the loop without any adapter symbols.
///
/// [`PollLoop`]: crate::bridge::poll::PollLoop
fn reconnect_loop(cadence_ms: &std::sync::atomic::AtomicU64) -> crate::bridge::poll::PollLoop<'_> {
    crate::bridge::poll::PollLoop::new(cadence_ms, "server reconcile")
}

/// Lazy Start hook (ADR-0013): called at the moment a message needs a server.
/// The active client's lifecycle attaches if a server exists, starts one when
/// its policy allows, and reports serverless for attach-only. Returns whether a
/// server is ready.
pub(crate) async fn ensure_server(handles: &FlowHandles) -> crate::error::Result<bool> {
    reconcile(handles, true, true).await
}

/// Where to deliver a permission/question card.
pub enum CardTarget {
    /// Reply to a specific message (an in-flight prompt's streaming card, or a
    /// topic's anchor message).
    ReplyTo(String),
    /// Send into a chat (fallback when no replyable message is known).
    Chat(String),
    /// Send directly to a Feishu user open_id (the Host's p2p conversation
    /// fallback when no Session is mapped yet).
    OpenId(String),
}

impl CardTarget {
    /// The `(receive_id_type, receive_id)` pair for a top-level card send.
    pub(super) fn send_card_params(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Chat(id) => Some(("chat_id", id)),
            Self::OpenId(id) => Some(("open_id", id)),
            Self::ReplyTo(_) => None,
        }
    }

    /// The `(receive_id_type, receive_id)` pair for a top-level message send.
    pub(super) fn send_message_params(&self) -> Option<(&'static str, &str)> {
        self.send_card_params()
    }
}

/// Walk up a session's parent chain (sub-task children carry their own id and
/// are not in the SessionStore) until `predicate` returns `Some`, the chain
/// loops back on itself (a session whose parent is itself), or the 8-hop cap is
/// exhausted. The starting session is visited first. `directory` scopes the
/// `session_info` hops (ADR-0010); `None` restricts the walk to the starting
/// session only (the parent chain is not reachable without an instance handle).
///
/// The 8-hop cap and the "stop at self-parent" policy live here, exactly once —
/// every call site (card-target resolution, inline-host resolution, the
/// auto-accept flag walk, the descendant check) shares them.
pub(crate) async fn walk_parent_chain<F, Fut, T>(
    backend: &Arc<dyn crate::backend::Backend>,
    start: &str,
    directory: Option<&str>,
    predicate: F,
) -> Option<T>
where
    F: FnMut(&str) -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    walk_parent_chain_result(backend, start, directory, predicate)
        .await
        .ok()
        .flatten()
}

/// Why [`walk_parent_chain_result`] could not finish.
#[derive(Debug)]
pub(crate) enum WalkFailure {
    /// A `session_info` hop failed; retrying later can succeed.
    Transient(crate::error::BridgeError),
    /// The chain is deeper than the 8-hop cap: its end was never reached.
    /// Retrying cannot fix this — it is a structural bound, not a failure.
    Capped,
}

/// [`walk_parent_chain`] that tells "the chain ended without a match" from
/// "the walk could not finish", and tells a transient hop failure from the
/// structural cap. A caller that must not mistake an indeterminate answer for a
/// definite one uses this: `Ok(None)` means the chain was walked to its end (or
/// no directory was given). The auto-accept flag read is the case that needs it
/// — "unknown" must retry, never read as "off" and decline a request for good
/// (#892) — while the cap must not retry forever.
pub(crate) async fn walk_parent_chain_result<F, Fut, T>(
    backend: &Arc<dyn crate::backend::Backend>,
    start: &str,
    directory: Option<&str>,
    mut predicate: F,
) -> std::result::Result<Option<T>, WalkFailure>
where
    F: FnMut(&str) -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let mut current = start.to_string();
    for _ in 0..8 {
        if let Some(t) = predicate(&current).await {
            return Ok(Some(t));
        }
        let Some(dir) = directory else {
            return Ok(None);
        };
        let info = backend
            .clone()
            .for_directory(dir)
            .session_info(&current)
            .await
            .map_err(WalkFailure::Transient)?;
        let Some(parent) = info.parent_id.filter(|p| p != &current) else {
            return Ok(None);
        };
        current = parent;
    }
    Err(WalkFailure::Capped)
}

/// Resolve a `message_id` that lives INSIDE the given topic, so a card can
/// reply to it and land inside the topic.
///
/// Order:
/// 1. The session's persisted `topic_anchor` (the `/topic` confirmation card).
/// 2. The newest bot message in the thread (`list_messages` with
///    `container_id_type=thread`) — covers topic sessions created before the
///    anchor field existed, or whose anchor card was deleted.
///
/// Returns `None` when the session has no anchor and the thread query fails or
/// returns nothing usable.
pub(crate) async fn resolve_topic_anchor(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    thread_key: &crate::config::ThreadKey,
) -> Option<String> {
    if thread_key.thread_id == thread_key.chat_id {
        return None; // not a topic
    }
    // 1. Persisted anchor.
    let anchor = sessions
        .active_entry(thread_key)
        .await
        .and_then(|e| e.topic_anchor.clone());
    if let Some(a) = anchor {
        return Some(a);
    }
    // 2. Newest bot message inside the thread.
    let msgs = platform
        .list_messages("thread", &thread_key.thread_id)
        .await
        .ok()?;
    msgs.iter()
        .find(|m| {
            m.sender
                .as_ref()
                .map(|s| s.sender_type.as_deref() == Some("app"))
                .unwrap_or(false)
        })
        .map(|m| m.message_id.clone())
}

/// Resolve where a card for `session_id` should be delivered.
///
/// Sessions cola created map to a Feishu chat directly. Sub-task sessions
/// (created by the `task` tool) are NOT in cola's SessionStore, so when the
/// direct lookup fails we walk up the parent chain (via `session_info`) until
/// a session cola knows is found. The directory is passed through so the
/// parent session is looked up in the same server instance.
pub(crate) async fn resolve_card_target(
    sessions: &SessionsHandle,
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    platform: &Arc<dyn crate::feishu::Platform>,
    session_id: &str,
    directory: &str,
) -> Option<CardTarget> {
    walk_parent_chain(backend, session_id, Some(directory), |current| {
        let current = current.to_string();
        async move {
            // In-flight prompt for this session → reply to its streaming card.
            // A finished card stays in the map until the next Turn replaces it
            // and still carries its old reply target, so the map's presence is
            // NOT liveness: ask whether the card is running (ADR-0100).
            if Turn::is_running(cards, &current).await
                && let Some(msg_id) = Turn::reply_target(cards, &current).await
            {
                return Some(CardTarget::ReplyTo(msg_id));
            }
            // Session mapped to a chat. A topic-backed session must be reached by
            // replying to a message INSIDE the topic (the create API rejects
            // `receive_id_type=thread_id`). Resolve an in-topic anchor — the
            // persisted `/topic` confirmation card, or the newest bot message in
            // the thread (covers sessions created before the anchor existed).
            // Non-topic sessions, or topic sessions with no reachable anchor, fall
            // back to sending into the chat top level.
            let entry = sessions.entry_for_session(&current).await;
            if let Some(entry) = entry {
                return Some(
                    match target_for_thread(sessions, platform, &entry.thread_key).await {
                        ThreadTarget::ReplyTo(anchor) => CardTarget::ReplyTo(anchor),
                        // An unresolved topic falls back to the Chat lobby here.
                        ThreadTarget::Chat(chat_id) | ThreadTarget::UnresolvedTopic(chat_id) => {
                            CardTarget::Chat(chat_id)
                        }
                    },
                );
            }
            None
        }
    })
    .await
}

/// How one mapped Chat/Topic is reached.
enum ThreadTarget {
    /// A topic's in-topic anchor message.
    ReplyTo(String),
    /// A non-topic chat's top level.
    Chat(String),
    /// A topic whose anchor could not be resolved, with its chat id. The
    /// CALLER decides the fallback: ordinary cards use the lobby, while a
    /// Location Form must defer (ADR-0103).
    UnresolvedTopic(String),
}

/// Resolve one mapped Chat/Topic's delivery shape. Shared by the ordinary card
/// target and the Location Form target so the topic-anchor rule is written
/// once.
async fn target_for_thread(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    thread_key: &crate::config::ThreadKey,
) -> ThreadTarget {
    if thread_key.thread_id == thread_key.chat_id {
        return ThreadTarget::Chat(thread_key.chat_id.clone());
    }
    match resolve_topic_anchor(sessions, platform, thread_key).await {
        Some(anchor) => ThreadTarget::ReplyTo(anchor),
        None => ThreadTarget::UnresolvedTopic(thread_key.chat_id.clone()),
    }
}

/// Where a **Location Form** card should be delivered (ADR-0103).
pub(crate) enum LocationTarget {
    /// The directory's newest mapped Chat/Topic, reached by a chat send (no
    /// topic) or a reply to its topic anchor (a topic).
    Target(CardTarget),
    /// The directory has no mapped Chat/Topic: nothing may be sent and nothing
    /// suppressed; the next sweep retries.
    NoMapping,
    /// The newest mapped Session is in a Topic whose anchor cannot be
    /// resolved. The push is deferred — no card, no suppression — and retried
    /// next sweep. A Location Form never falls back to the Chat lobby.
    Deferred,
}

/// Resolve a directory-scoped card's delivery target (auth or directory-scoped
/// elicitation): the directory's newest mapped Chat/Topic, else a Pending
/// Session's Chat/Topic (so a `session/new` auth card reaches the Chat that
/// triggered it). Falls back to the Chat lobby for an unresolved topic.
pub(crate) async fn resolve_directory_card_target(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    directory: &str,
) -> Option<CardTarget> {
    let thread_key = {
        let store = sessions.store.lock().await;
        store.newest_thread_for_directory(directory)?
    };
    Some(card_target_for_thread(sessions, platform, &thread_key).await)
}

async fn card_target_for_thread(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    thread_key: &crate::config::ThreadKey,
) -> CardTarget {
    match target_for_thread(sessions, platform, thread_key).await {
        ThreadTarget::ReplyTo(anchor) => CardTarget::ReplyTo(anchor),
        ThreadTarget::Chat(chat_id) | ThreadTarget::UnresolvedTopic(chat_id) => CardTarget::Chat(chat_id),
    }
}

/// Resolve a Location Form's delivery target: the directory's **newest mapped
/// Session in the SessionStore's activation order** (filtered by directory and
/// Agent Client — `all_entries()` is client-scoped and newest-first), never a
/// Session's live card and never the Chat lobby as a topic fallback.
pub(crate) async fn resolve_location_form_target(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    directory: &str,
) -> LocationTarget {
    let mapped = {
        let store = sessions.store.lock().await;
        store
            .all_entries()
            .into_iter()
            .find(|entry| entry.directory == directory)
            .map(|entry| entry.thread_key.clone())
    };
    let Some(thread_key) = mapped else {
        return LocationTarget::NoMapping;
    };
    match target_for_thread(sessions, platform, &thread_key).await {
        ThreadTarget::ReplyTo(anchor) => LocationTarget::Target(CardTarget::ReplyTo(anchor)),
        ThreadTarget::Chat(chat_id) => LocationTarget::Target(CardTarget::Chat(chat_id)),
        // Never the Chat lobby: the request belongs to the topic, so wait for
        // its anchor instead.
        ThreadTarget::UnresolvedTopic(_) => LocationTarget::Deferred,
    }
}

/// Resolve the live inline host for one question, bounded by `timeout_ms`.
/// URL consent cards are always standalone, so `force_standalone` skips the
/// walk and returns `None`.
pub(crate) async fn resolve_inline_host(
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: &str,
    timeout_ms: u64,
    force_standalone: bool,
) -> Option<String> {
    if force_standalone {
        return None;
    }
    crate::bridge::bounded_call(&format!("inline host ({session_id})"), timeout_ms, async {
        Ok::<_, crate::error::BridgeError>(
            inline_host_session(cards, backend, session_id, Some(directory)).await,
        )
    })
    .await
    .and_then(Result::ok)
    .flatten()
}

/// Resolve the standalone card target for one question: a request-scoped
/// elicitation tries its initiating Session's Chat first when known, else the
/// Host's main conversation; every other request resolves its own Session.
pub(crate) struct QuestionTargetRequest<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) request_scoped: bool,
    pub(crate) directory: &'a str,
    pub(crate) access_file: &'a std::path::Path,
}

pub(crate) async fn resolve_question_target(
    sessions: &SessionsHandle,
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    platform: &Arc<dyn crate::feishu::Platform>,
    request: QuestionTargetRequest<'_>,
) -> Option<CardTarget> {
    if !request.request_scoped {
        return resolve_card_target(
            sessions,
            cards,
            backend,
            platform,
            request.session_id,
            request.directory,
        )
        .await;
    }
    if !request.session_id.is_empty()
        && let Some(target) = resolve_card_target(
            sessions,
            cards,
            backend,
            platform,
            request.session_id,
            request.directory,
        )
        .await
    {
        return Some(target);
    }
    resolve_host_main_target(sessions, platform, request.access_file).await
}

/// Resolve the Host's main conversation target for a request-scoped ACP
/// elicitation that names no Session and whose initiating operation is
/// unknown. It prefers the oldest mapped p2p/lobby Chat (the Host's primary
/// conversation) and never broadcasts: exactly one target is returned.
pub(crate) async fn resolve_host_main_target(
    sessions: &SessionsHandle,
    platform: &Arc<dyn crate::feishu::Platform>,
    access_file: &std::path::Path,
) -> Option<CardTarget> {
    let mapped = {
        let store = sessions.store.lock().await;
        let entries = store.all_entries();
        entries
            .iter()
            .rev()
            .find(|entry| !entry.is_group && entry.thread_key.thread_id == entry.thread_key.chat_id)
            .or_else(|| {
                entries
                    .iter()
                    .rev()
                    .find(|entry| entry.thread_key.thread_id == entry.thread_key.chat_id)
            })
            .or_else(|| entries.last())
            .map(|entry| entry.thread_key.clone())
    };
    if let Some(mapped) = mapped {
        return Some(match target_for_thread(sessions, platform, &mapped).await {
            ThreadTarget::ReplyTo(anchor) => CardTarget::ReplyTo(anchor),
            ThreadTarget::Chat(chat_id) | ThreadTarget::UnresolvedTopic(chat_id) => CardTarget::Chat(chat_id),
        });
    }
    let access_file = access_file.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::bridge::access::AccessList::load_read_only(&access_file)
            .host()
            .map(str::to_string)
    })
    .await
    .ok()
    .flatten()
    .filter(|id| !id.is_empty())
    .map(CardTarget::OpenId)
}

/// Find the session whose streaming card an inline permission/question should
/// be shown on: `session_id` itself when it has a LIVE card, else the nearest
/// ancestor that does. Sub-task child sessions carry their own id and have no
/// accumulator of their own, so the parent chain is walked (like
/// `resolve_card_target`); the host's card then carries the child's buttons,
/// and clicking them still replies to the actual (child) session via `directory`.
///
/// "Live" is [`Turn::is_running`], never a card-map entry (ADR-0100): a
/// finished card stays in the map until the next Turn replaces it, and an idle
/// Session Card is terminal by construction, so neither may host a block.
pub(crate) async fn inline_host_session(
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: Option<&str>,
) -> Option<String> {
    inline_host_session_checked(cards, backend, session_id, directory)
        .await
        .ok()
        .flatten()
}

/// [`inline_host_session`] with the walk's failure surfaced: a `session_info`
/// error is **not** "no ancestor" — a caller that would post a competing card
/// must treat it as unknown, because a host may well exist. `Ok(None)` is a
/// completed walk that found no live card.
pub(crate) async fn inline_host_session_checked(
    cards: &CardsHandle,
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: Option<&str>,
) -> crate::error::Result<Option<String>> {
    // An empty id names no Session at all (a Location Form has none): there is
    // no parent chain to walk, and a `session_info("")` read is always doomed.
    if session_id.is_empty() {
        return Ok(None);
    }
    let mut current = session_id.to_string();
    for _ in 0..8 {
        if Turn::is_running(cards, &current).await {
            return Ok(Some(current));
        }
        let Some(dir) = directory else {
            return Ok(None);
        };
        let info = backend.clone().for_directory(dir).session_info(&current).await?;
        let Some(parent) = info.parent_id.filter(|p| p != &current) else {
            return Ok(None);
        };
        current = parent;
    }
    Ok(None)
}

/// A JSON 2.0 result card for a card-action response (must stay 2.0 to remain
/// update-compatible with the 2.0 interactive cards — Feishu err 200830).
/// Shared by the permission and question flows (and the retry action).
pub(crate) fn result_card(title: &str, template: &str, body: &str) -> CardActionResult {
    CardActionResult {
        card: Some(crate::feishu::card::shell::card_shell(
            title,
            template,
            vec![crate::feishu::card::element::CardElement::markdown(body).into_value()],
        )),
        toast: None,
    }
}

/// Whether the run that owned a request is provably over: a successful,
/// recognised `session_status` read that is not live (ADR-0059). Any failed or
/// unrecognised read answers `false` — unknown is never read as an
/// interruption, exactly as a failed list is never read as resolved (#130).
/// Bounded like every sweep read: a half-open connection must not stall the
/// pass.
pub(crate) async fn run_is_over(
    backend: &Arc<dyn crate::backend::Backend>,
    session_id: &str,
    directory: Option<&str>,
    timeout_ms: u64,
) -> bool {
    let read = crate::bridge::bounded_call(
        &format!("session status ({session_id})"),
        timeout_ms,
        backend.session_status(session_id, directory),
    )
    .await;
    match read {
        Some(Ok(Some(status))) => !status.is_live(),
        // Present with an unrecognised type: never guessed.
        Some(Ok(None)) => false,
        Some(Err(e)) => {
            tracing::debug!("session status ({session_id}): {e}; keeping the neutral receipt");
            false
        }
        None => {
            tracing::debug!("session status ({session_id}) timed out; keeping the neutral receipt");
            false
        }
    }
}

/// Mark permission/question cards as "already handled" when the underlying
/// request disappeared without cola answering it. The copy is classified by
/// the owning session's run state (the sweep's `dead` set): a still-live run
/// was resolved by another client (`✅ 已处理` / "已在其他端处理"), a run that is
/// over left the request unhandled (`⏱ 已随会话中断` / "未处理") — never
/// claiming a decision nobody made. An empty owning session (a record written
/// before the id was persisted) is UNKNOWN and keeps the neutral copy. The
/// stale card keeps the original request description so the user can see what
/// it was about. The caller passes the stale list it already classified; this
/// pass only repaints and forgets the surfaces. Shared by the permission and
/// question flows.
pub(crate) async fn mark_stale_cards(
    platform: &Arc<dyn crate::feishu::Platform>,
    stale: Vec<(String, SentCard)>,
    sent: &Arc<Mutex<HashMap<String, SentCard>>>,
    surfaces: &crate::bridge::surfaces::Surfaces,
    kind: &str,
    dead: &std::collections::HashSet<String>,
    seen: &mut std::collections::HashSet<String>,
) {
    for (rid, card) in stale {
        sent.lock().await.remove(&rid);
        // The poll loop's `seen` set survives sweeps. A request that left the
        // pending list and later reappears must be allowed to surface again,
        // so the stale pass forgets the id it just withdrew (ADR-0103).
        seen.remove(&rid);
        surfaces.remove_standalone(&rid);
        // A stale Location Form has left the pending list, so its push/
        // dismissal decision describes a form that no longer exists. Leaving
        // the record behind would make a later reappearance (or `/mcp`) read
        // "已推送，见原卡片" with no card and no reopen control; the stale pass
        // is the one place that knows the card is gone.
        surfaces.remove_location_form(&rid);
        surfaces.remove_companion(&rid);
        let over = !card.session_id.is_empty() && dead.contains(&card.session_id);
        let card_json = if over {
            crate::feishu::card::notify::build_interrupted_card(kind, &card.summary)
        } else {
            crate::feishu::card::notify::build_resolved_elsewhere_card(kind, &card.summary)
        };
        if let Err(e) = platform.update_message(&card.message_id, &card_json).await {
            tracing::warn!("mark stale {} card {}: {}", kind, rid, e);
        } else if over {
            tracing::info!("Marked stale {} card {} as interrupted", kind, rid);
        } else {
            tracing::info!("Marked stale {} card {} as handled", kind, rid);
        }
    }
}

/// The directories one request sweep lists: every mapped Session directory,
/// plus Pending Session directories for the question/auth flows so a
/// directory-scoped surface can be listed before the Session is mapped.
pub(crate) fn poll_directories(
    store: &crate::bridge::session::SessionStore,
    kind: InteractionKind,
) -> Vec<String> {
    let mut directories = store.directories();
    if matches!(kind, InteractionKind::Auth | InteractionKind::Question) {
        for directory in store.pending_directories() {
            if !directories.contains(&directory) {
                directories.push(directory);
            }
        }
    }
    directories
}

/// Resolve one listed request's standalone delivery target (bounded like every
/// sweep read). A directory-scoped auth/elicitation routes through its
/// directory's newest mapped or Pending Chat, else the Host main conversation.
pub(crate) async fn resolve_request_target(
    handles: &FlowHandles,
    req: &PendingRequest,
    dir: &str,
    timeout_ms: u64,
) -> Option<Result<Option<CardTarget>, crate::error::BridgeError>> {
    crate::bridge::bounded_call_quiet(timeout_ms, async {
        if req.is_directory_scoped() {
            if let PendingRequest::Auth(auth) = req {
                if let Some(thread_key) = &auth.origin_thread {
                    return Ok::<_, crate::error::BridgeError>(Some(
                        card_target_for_thread(&handles.sessions, &handles.platform, thread_key).await,
                    ));
                }
                if !auth.session_id.is_empty() {
                    let thread_key = {
                        let store = handles.sessions.store.lock().await;
                        store.thread_for_session(&auth.session_id)
                    };
                    if let Some(thread_key) = thread_key {
                        return Ok::<_, crate::error::BridgeError>(Some(
                            card_target_for_thread(&handles.sessions, &handles.platform, &thread_key).await,
                        ));
                    }
                }
            }
            let directory = match req {
                PendingRequest::Auth(auth) if !auth.directory.is_empty() => auth.directory.as_str(),
                _ => dir,
            };
            return Ok::<_, crate::error::BridgeError>(
                match resolve_directory_card_target(&handles.sessions, &handles.platform, directory).await {
                    Some(target) => Some(target),
                    None => {
                        resolve_host_main_target(&handles.sessions, &handles.platform, &handles.access_file)
                            .await
                    }
                },
            );
        }
        Ok::<_, crate::error::BridgeError>(
            resolve_question_target(
                &handles.sessions,
                &handles.cards,
                &handles.backend,
                &handles.platform,
                QuestionTargetRequest {
                    session_id: req.session_id(),
                    request_scoped: req.is_request(),
                    directory: dir,
                    access_file: &handles.access_file,
                },
            )
            .await,
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::core::SharedCore;
    use crate::bridge::test_support::{MockBackend, RecordingPlatform, core_with, test_config};
    use std::sync::Arc;

    /// A card-action result is the shared shell around one markdown body — the
    /// exact JSON every permission/question/retry ack hands Feishu.
    #[test]
    fn a_result_card_is_the_shell_around_one_markdown_body() {
        let result = result_card("⚠️ 处理失败", "orange", "**已处理**");
        assert_eq!(
            result.card.expect("a result card"),
            serde_json::json!({
                "schema": "2.0",
                "config": { "wide_screen_mode": true },
                "header": {
                    "title": { "tag": "plain_text", "content": "⚠️ 处理失败" },
                    "template": "orange",
                },
                "body": { "elements": [{ "tag": "markdown", "content": "**已处理**" }] },
            })
        );
    }

    /// The poll loop's seam, driven by a client with no lifecycle of its own:
    /// it reports "attached, nothing to do", so the pass is a clean success
    /// and this test names no adapter symbol (spec #860, ticket #875).
    #[tokio::test]
    async fn a_fake_client_that_is_attached_drives_the_poll_loop() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let layout = crate::state::StateLayout::from_config(&cfg);
        let platform = Arc::new(RecordingPlatform::new());
        let core = Arc::new(
            SharedCore::new(
                &cfg,
                layout,
                std::path::PathBuf::from("cola.toml"),
                Arc::new(MockBackend::new(Vec::new())),
                platform,
                crate::bridge::services::BridgeServices::production(),
            )
            .unwrap(),
        );

        assert!(
            reconcile(&core.flow_handles(), false, true).await.unwrap(),
            "a client that reports attached leaves the pass successful"
        );
    }

    /// The busy probe runs inside the client's serialized pass, so it must be
    /// synchronous and conservative: a set it cannot read means a turn might
    /// be streaming, which is `busy` (never migrate on an unreadable state).
    #[tokio::test]
    async fn the_busy_probe_is_conservative_under_contention() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let core = core_with(&cfg, MockBackend::new(Vec::new()));
        let waits = core.waits_handle();
        let probe = busy_probe(&waits);

        assert!(!probe(), "an idle, unlocked set is not busy");
        let guard = waits.inflight.lock().await;
        assert!(probe(), "a contended read is conservatively busy");
        drop(guard);
        waits.inflight.lock().await.insert("ses_busy".into());
        assert!(probe(), "a set with an in-flight turn is busy");
    }

    /// The inline host is the Session's LIVE card, not a card-map entry
    /// (ADR-0100): a finished or idle card stays in the map until the next
    /// Turn replaces it, so it must never host a request's block. `Waiting`
    /// and `Restarted` still count as live — the chain's newest card and the
    /// still-owed restart orphan — and a streaming Turn behaves as before.
    #[tokio::test]
    async fn the_inline_host_is_a_live_card_not_a_map_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let core = core_with(&cfg, MockBackend::new(Vec::new()));
        let handles = core.flow_handles();
        let cards = &handles.cards;
        Turn::seed_card(cards, "ses_test", Some("om_card")).await;

        for live in [
            crate::feishu::card::CardState::Streaming,
            crate::feishu::card::CardState::Waiting,
            crate::feishu::card::CardState::Restarted,
        ] {
            Turn::set_card_state(cards, "ses_test", live.clone()).await;
            assert_eq!(
                inline_host_session(cards, &handles.backend, "ses_test", None)
                    .await
                    .as_deref(),
                Some("ses_test"),
                "{live:?} still owns the chain"
            );
        }
        for ended in [
            crate::feishu::card::CardState::Done,
            crate::feishu::card::CardState::Idle,
        ] {
            Turn::set_card_state(cards, "ses_test", ended.clone()).await;
            assert_eq!(
                inline_host_session(cards, &handles.backend, "ses_test", None).await,
                None,
                "{ended:?} is in the map but is not a live card"
            );
        }
    }

    /// `resolve_card_target`'s in-flight arm asks whether the card is running,
    /// never whether it has a reply target (ADR-0100): a terminal card's stale
    /// target must fall through to the chat, while a running Turn replies to
    /// its streaming card exactly as before.
    #[tokio::test]
    async fn a_finished_card_is_not_a_reply_target() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let core = core_with(&cfg, MockBackend::new(Vec::new()));
        let handles = core.flow_handles();
        handles
            .sessions
            .store
            .lock()
            .await
            .set_active(crate::config::SessionEntry::new(
                crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
                "ses_test",
                "/work",
            ));
        let cards = &handles.cards;
        Turn::seed_card(cards, "ses_test", Some("om_card")).await;
        Turn::set_reply_target(cards, "ses_test", "msg_1").await;

        Turn::set_card_state(cards, "ses_test", crate::feishu::card::CardState::Streaming).await;
        assert!(
            matches!(
                resolve_card_target(
                    &handles.sessions,
                    cards,
                    &handles.backend,
                    &handles.platform,
                    "ses_test",
                    "/work",
                )
                .await,
                Some(CardTarget::ReplyTo(ref id)) if id == "msg_1"
            ),
            "a running Turn replies to its streaming card"
        );

        for ended in [
            crate::feishu::card::CardState::Done,
            crate::feishu::card::CardState::Idle,
        ] {
            Turn::set_card_state(cards, "ses_test", ended.clone()).await;
            assert!(
                matches!(
                    resolve_card_target(
                        &handles.sessions,
                        cards,
                        &handles.backend,
                        &handles.platform,
                        "ses_test",
                        "/work",
                    )
                    .await,
                    Some(CardTarget::Chat(ref chat)) if chat == "chat_1"
                ),
                "{ended:?} must not keep a stale reply target"
            );
        }
    }

    /// The production poll loop — its own `reconnect_loop` seam, a fast
    /// cadence and the real production tick — drives a client that reports
    /// "attached, nothing to do", naming no adapter symbol (spec #860,
    /// ticket #875).
    #[tokio::test]
    async fn the_production_poll_loop_drives_an_attached_fake_client() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let layout = crate::state::StateLayout::from_config(&cfg);
        let platform = Arc::new(RecordingPlatform::new());
        let backend = Arc::new(MockBackend::new(Vec::new()));
        let calls = Arc::clone(&backend.ensure_attached_calls);
        let core = Arc::new(
            SharedCore::new(
                &cfg,
                layout,
                std::path::PathBuf::from("cola.toml"),
                backend,
                platform,
                crate::bridge::services::BridgeServices::production(),
            )
            .unwrap(),
        );
        let handles = core.flow_handles();
        let cadence = std::sync::atomic::AtomicU64::new(1);
        let mut poll = reconnect_loop(&cadence);
        let mut pass = || async { reconnect_tick(&handles).await };

        for _ in 0..2 {
            assert!(poll.tick(|| true, &mut pass).await, "the production tick ran");
        }
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the production pass drove the client's ensure_attached"
        );
    }

    /// The reconnect loop's failure policy (ADR-0048): a failing reconcile
    /// WARNs once with the cause, the identical repeat is DEBUG at the
    /// production 5 s cadence (injected as 1 ms here) — not a WARN every tick.
    /// Driven at the loop's own seam, with a pass closure standing in for the
    /// client-owned reconcile.
    #[tokio::test]
    async fn the_reconnect_loop_latches_its_failures() {
        let cadence = std::sync::atomic::AtomicU64::new(1);
        let mut poll = reconnect_loop(&cadence);
        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let mut pass = || async { Err("connection refused".to_string()) };
            poll.tick(|| true, &mut pass).await;
            poll.tick(|| true, &mut pass).await;
        })
        .await;

        use crate::bridge::test_support::level_count;
        assert_eq!(
            level_count(&logs, "server reconcile failed", "WARN"),
            1,
            "one warning, not one per tick:\n{logs}"
        );
        assert_eq!(
            level_count(&logs, "server reconcile still failing", "DEBUG"),
            1,
            "the identical repeat is DEBUG:\n{logs}"
        );
        assert!(
            logs.contains("connection refused"),
            "the warning carries the cause:\n{logs}"
        );
        assert!(!logs.contains("scope ;"), "no empty scope segment:\n{logs}");
    }

    /// A shared core whose `session_info` serves the given parent map, so the
    /// walker hops over scripted parent chains.
    async fn core_with_parents(parents: Vec<(String, String)>) -> Arc<SharedCore> {
        let mut backend = MockBackend::new(Vec::new());
        for (child, parent) in parents {
            backend.with_session_parent(&child, &parent);
        }
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let layout = crate::state::StateLayout::from_config(&cfg);
        let platform = Arc::new(RecordingPlatform::new());
        Arc::new(
            SharedCore::new(
                &cfg,
                layout,
                std::path::PathBuf::from("cola.toml"),
                Arc::new(backend),
                platform,
                crate::bridge::services::BridgeServices::production(),
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn walker_matches_the_starting_session_without_a_hop() {
        let core = core_with_parents(vec![]).await;
        // Predicate matches the start id directly — no session_info call.
        let found = walk_parent_chain(&core.client, "s0", Some("/w"), |current| {
            let current = current.to_string();
            async move { (current == "s0").then_some(current) }
        })
        .await;
        assert_eq!(found.as_deref(), Some("s0"));
    }

    #[tokio::test]
    async fn walker_follows_the_chain_until_the_predicate_matches() {
        let core = core_with_parents(vec![("child".into(), "parent".into())]).await;
        let found = walk_parent_chain(&core.client, "child", Some("/w"), |current| {
            let current = current.to_string();
            async move { (current == "parent").then_some(current) }
        })
        .await;
        assert_eq!(found.as_deref(), Some("parent"));
    }

    #[tokio::test]
    async fn walker_stops_at_a_self_parent_loop() {
        let core = core_with_parents(vec![("a".into(), "a".into())]).await;
        let found = walk_parent_chain(&core.client, "a", Some("/w"), |_| async move { None::<String> }).await;
        assert_eq!(found, None);
    }

    #[tokio::test]
    async fn walker_caps_at_eight_hops() {
        // s0 -> s1 -> ... -> s8: the predicate never matches, so the walk hits
        // the 8-hop cap and gives up instead of looping forever.
        let parents: Vec<(String, String)> = (0..8)
            .map(|i| (format!("s{}", i), format!("s{}", i + 1)))
            .collect();
        let core = core_with_parents(parents).await;
        let found =
            walk_parent_chain(&core.client, "s0", Some("/w"), |_| async move { None::<String> }).await;
        assert_eq!(found, None);
    }

    /// The cap is **unknown**, not a definite "no ancestor matched": a caller
    /// that must not read unknown as off (the auto-accept flag) gets the error
    /// and retries instead (#892).
    #[tokio::test]
    async fn the_walk_result_reports_the_hop_cap_as_unknown() {
        let parents: Vec<(String, String)> = (0..8)
            .map(|i| (format!("s{}", i), format!("s{}", i + 1)))
            .collect();
        let core = core_with_parents(parents).await;
        let found =
            walk_parent_chain_result(&core.client, "s0", Some("/w"), |_| async move { None::<String> }).await;
        assert!(
            matches!(found, Err(WalkFailure::Capped)),
            "exhausting the cap must report the structural bound, not a completed walk: {found:?}"
        );
    }

    #[tokio::test]
    async fn walker_without_a_directory_checks_only_the_start_session() {
        // No directory handle → the parent chain can't be walked (ADR-0010).
        let core = core_with_parents(vec![("child".into(), "parent".into())]).await;
        let found = walk_parent_chain(&core.client, "child", None, |current| {
            let current = current.to_string();
            async move { (current == "parent").then_some(current) }
        })
        .await;
        assert_eq!(found, None);
    }
}
