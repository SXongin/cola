//! Session seeding: entries, pending dirs, cards and surfaces.

use super::*;

/// The Supplement split's continuation: the ONE card the platform replied to
/// the supplement message, carrying the receipt line (ADR-0043). Panics when
/// the reply is missing or duplicated — a split sends exactly one
/// continuation, and a competing Turn would reply its own Loading card to the
/// same message. Analyzed under one lock on the recorded calls.
pub(crate) async fn supplement_continuation(
    platform: &RecordingPlatform,
    reply_to: &str,
) -> serde_json::Value {
    let calls = platform.calls.lock().await;
    let mut replies = calls.iter().filter_map(|c| match c {
        PlatformCall::ReplyCard { reply_to: mid, card } if mid == reply_to => Some(card.clone()),
        _ => None,
    });
    let card = replies
        .next()
        .unwrap_or_else(|| panic!("no Supplement continuation replied to {reply_to}: {calls:?}"));
    assert!(
        replies.next().is_none(),
        "exactly one card may reply to {reply_to} (a competing Turn would): {calls:?}"
    );
    assert!(
        card_text(&card).contains("📨 已收到补充"),
        "the continuation must carry the Supplement receipt: {card}"
    );
    card
}

/// Map `entry` as its thread's active session and persist the store — the
/// setup tests need instead of reaching into `app.sessions` directly.
pub(crate) async fn seed_entry(app: &Arc<App>, entry: crate::config::SessionEntry) {
    let mut store = app.sessions.lock().await;
    store.set_active(entry);
    store
        .persist()
        .expect("seed_entry: persisting the seeded store failed");
}

/// Seed a mapped session carrying the per-session overrides the re-adoption
/// tests assert on: `provider/model-a`, variant `high`, Auto-Accept on.
pub(crate) async fn seed_overridden_entry(
    app: &Arc<App>,
    thread_key: crate::config::ThreadKey,
    session_id: &str,
    directory: &str,
) {
    let mut entry = crate::config::SessionEntry::new(thread_key, session_id, directory);
    entry.model = Some("provider/model-a".into());
    entry.variant = Some("high".into());
    entry.auto_accept = true;
    seed_entry(app, entry).await;
}

/// Seed a Pending Session for a thread (ADR-0041): the `set_pending` write,
/// with the same persist-failure panic policy as [`seed_entry`].
pub(crate) async fn seed_pending(app: &Arc<App>, pending: crate::bridge::session::PendingEntry) {
    app.sessions
        .lock()
        .await
        .set_pending(pending)
        .expect("seed_pending: persisting the seeded store failed");
}

/// The directories `sessions.json` records for its Pending Sessions, read back
/// through JSON: a Windows path appears escaped in the file, so a raw
/// `contains(path)` would never match.
pub(crate) fn saved_pending_dirs(path: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(store) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    store["pending"]
        .as_array()
        .map(|pending| {
            pending
                .iter()
                .filter_map(|entry| entry["directory"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Seed the cover-title cache for `session_id` (the topic cover card's title
/// memory) — the `app.core` setup tests would otherwise do by hand.
pub(crate) async fn seed_cover_title(app: &Arc<App>, session_id: &str, title: &str) {
    app.core.cover_titles.lock().await.insert(
        session_id.into(),
        crate::bridge::core::CoverTitle {
            title: title.into(),
            model: None,
            pending: false,
        },
    );
}

/// Seed the chat_1 lobby thread's session with the default entry shape.
pub(crate) async fn seed_session(app: &Arc<App>, session_id: &str, directory: &str) {
    seed_entry(
        app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: session_id.into(),
            directory: directory.into(),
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
}

/// The test harness's plain per-session card insert: seed one Session's card
/// without repeating the whole-map closure at every fixture. Production takes
/// `CardMap::with_map` only where the insert shares a critical section with a
/// check (its doc names those callers); a test that just seeds a card uses this
/// facade, which takes that door once here instead of at every call site.
impl crate::bridge::handles::card_map::CardMap {
    pub(crate) async fn insert(&self, session_id: impl Into<String>, card: crate::bridge::turn::CardSession) {
        self.with_map(|live| {
            live.insert(session_id.into(), card);
        })
        .await;
    }
}

impl crate::bridge::handles::CardsHandle {
    pub(crate) async fn insert(&self, session_id: impl Into<String>, card: crate::bridge::turn::CardSession) {
        self.with_map(|live| {
            live.insert(session_id.into(), card);
        })
        .await;
    }
}

/// Seed a LIVE card host for poll/click fixtures: map the Session to `chat_1`
/// at a real fixture directory, install its card (with `message_id`), mark it
/// `Streaming`, and give it a reply target. A finished card is no inline host
/// (ADR-0100), and `handle_message` runs its scripted prompt to the end, so a
/// test that needs an in-flight card seeds one directly.
pub(crate) async fn seed_live_card(app: &Arc<App>, session_id: &str, message_id: &str) {
    seed_session(app, session_id, &fixture_dir("work")).await;
    let cards = app.cards_handle();
    Turn::seed_card(&cards, session_id, Some(message_id)).await;
    Turn::set_card_state(&cards, session_id, crate::feishu::card::CardState::Streaming).await;
    Turn::set_reply_target(&cards, session_id, "msg_1").await;
}

/// A bare [`SharedCore`](crate::bridge::core::SharedCore) over a fresh config
/// with a recording platform and the given Backend — the handle-level seam for
/// tests that drive `FlowHandles` without building an `App`.
pub(crate) fn core_with(
    cfg: &crate::config::Config,
    backend: MockBackend,
) -> Arc<crate::bridge::core::SharedCore> {
    let layout = crate::state::StateLayout::from_config(cfg);
    let platform = Arc::new(RecordingPlatform::new());
    Arc::new(
        crate::bridge::core::SharedCore::new(
            cfg,
            layout,
            std::path::PathBuf::from("cola.toml"),
            Arc::new(backend),
            platform,
            crate::bridge::services::BridgeServices::production(),
        )
        .expect("the test core builds"),
    )
}

/// #144 rig: the two live surfaces a pending request may own. The caller seeds
/// the one session (`ses_1`, `/work`) before passing these to
/// [`assert_failed_dir_keeps_surfaces`].
pub(crate) struct FailedDirSurfaces {
    /// The standalone card's request id and Message id.
    pub card_id: &'static str,
    pub card_message_id: &'static str,
    /// The inline request id, seeded onto the streaming card by the rig.
    pub inline_id: &'static str,
    /// The request inlined on the streaming card, seeded onto it by the rig.
    pub inline_request: crate::bridge::request::kind::PendingRequest,
}

/// Seed `request` as an inline block on `session_id`'s card, kind-agnostically —
/// the #144 rig's fixture builder.
async fn seed_inline_request(
    cards: &crate::bridge::handles::CardsHandle,
    session_id: &str,
    request: &crate::bridge::request::kind::PendingRequest,
    directory: &str,
) {
    use crate::bridge::request::kind::PendingRequest;
    match request {
        PendingRequest::Permission(p) => {
            Turn::add_permission(cards, session_id, p, directory).await;
        }
        PendingRequest::Question(q) => {
            Turn::add_question(
                cards,
                session_id,
                q,
                directory,
                &crate::bridge::question::QuestionPaint::blank(q.questions.len()),
                None,
            )
            .await;
        }
        PendingRequest::Auth(a) => {
            let _ = a;
        }
    }
}

/// #144: drive one hanging-list sweep and one successful-list sweep over the
/// two surfaces: the first must keep them both ("unknown must never be read as
/// resolved"), the second must still fire every cleanup. `flow` and `hang` pick
/// the kind; `surfaces` carries its kind-specific fixtures.
pub(crate) async fn assert_failed_dir_keeps_surfaces(
    app: &Arc<App>,
    flow: &crate::bridge::request::flow::RequestFlow,
    hang: &std::sync::atomic::AtomicUsize,
    platform: &Arc<RecordingPlatform>,
    surfaces: FailedDirSurfaces,
) {
    flow.list_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);

    // One live surface per request, all owned by the failing directory /work.
    flow.sent_cards.lock().await.insert(
        surfaces.card_id.into(),
        crate::bridge::request::flow::SentCard {
            message_id: surfaces.card_message_id.into(),
            summary: "待处理的请求".into(),
            directory: "/work".into(),
            session_id: "ses_1".into(),
            session_title: String::new(),
        },
    );
    let cards = app.core.cards_handle();
    Turn::seed_card(&cards, "ses_1", None).await;
    seed_inline_request(&cards, "ses_1", &surfaces.inline_request, "/work").await;

    // The list call hangs: /work said nothing this sweep.
    hang.store(1, std::sync::atomic::Ordering::SeqCst);
    let mut seen = std::collections::HashSet::new();
    flow.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        flow.sent_cards.lock().await.contains_key(surfaces.card_id),
        "a failed list must not mark the standalone card stale"
    );
    assert!(
        inline_surface_live(app, surfaces.inline_id).await,
        "a failed list must not drop the inline section"
    );
    let first_calls = platform.calls.lock().await.clone();
    assert!(
        first_calls.iter().all(|c| !matches!(
            c,
            PlatformCall::UpdateMessage { message_id, .. }
                if message_id == surfaces.card_message_id
        )),
        "a failed list must not re-render any surface: {first_calls:?}"
    );

    // The next sweep lists /work successfully with the requests gone: every
    // cleanup fires.
    flow.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        !flow.sent_cards.lock().await.contains_key(surfaces.card_id),
        "a successful list must still stale the gone card"
    );
    assert!(
        !inline_surface_live(app, surfaces.inline_id).await,
        "a successful list must still drop the gone inline section"
    );
    assert!(
        inline_handled_elsewhere_receipt_present(app).await,
        "a successful list must leave the gone inline block's receipt (#175)"
    );
    let calls = platform.calls.lock().await.clone();
    assert!(
        calls.iter().any(|c| matches!(
            c,
            PlatformCall::UpdateMessage { message_id, card }
                if message_id == surfaces.card_message_id && card.to_string().contains("已处理")
        )),
        "the standalone card is marked stale: {calls:?}"
    );
}

/// Whether any card still carries a LIVE inline block for `id` (either kind) —
/// the #144 rig's surface probe. A resolved block left its receipt tombstone in
/// the section, which is not live (ADR-0038).
async fn inline_surface_live(app: &Arc<App>, id: &str) -> bool {
    Turn::has_live_interaction(&app.cards_handle(), id).await
}

/// #175: whether any card carries an Interaction Receipt left by a sweep over a
/// vanished inline block — the #144 rig proves it lands once a SUCCESSFUL list
/// resolves the block.
async fn inline_handled_elsewhere_receipt_present(app: &Arc<App>) -> bool {
    Turn::has_receipt_prefix(&app.cards_handle(), "⏱ 已由其他客户端处理").await
}

// ===== Session discovery & adoption (ADR-0008) =====

/// A helper: a session in the shared store with the given title/dir/id.
pub(crate) fn list_session(
    id: &str,
    title: &str,
    directory: &str,
    updated: i64,
) -> crate::backend::types::SessionListInfo {
    crate::backend::types::SessionListInfo {
        id: id.into(),
        title: title.into(),
        directory: directory.into(),
        parent_id: None,
        agent: None,
        model: None,
        time: Some(crate::backend::types::SessionTime {
            created: updated,
            updated,
            archived: None,
        }),
    }
}

/// ADR-0028 re-switch scenario: `ses_own1`（本项目会话, /work/cola）is both
/// the thread's mapped active session and the shared store's only session,
/// so `/switch 本项目` takes the mapped-hit branch of `handle_switch`. The
/// backend arrives pre-scripted with the cell under test (cola/external
/// newest message, status, pendings).
pub(crate) async fn build_reeswitch_app(
    backend: MockBackend,
) -> (Arc<App>, Arc<RecordingPlatform>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = backend;
    backend.given_sessions(vec![list_session("ses_own1", "本项目会话", "/work/cola", 500)]);
    let (app, platform) = build_app(cfg, backend).await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_own1".into(),
            directory: "/work/cola".into(),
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
    (app, platform, dir)
}

// ===== ADR-0028 adopt-time pending claim (ticket 05) =====

/// A permission request helper for the claim tests.
pub(crate) fn perm_request(
    request_id: &str,
    session_id: &str,
    pattern: &str,
) -> crate::backend::types::PermissionRequest {
    crate::backend::types::PermissionRequest {
        request_id: request_id.into(),
        session_id: Some(session_id.into()),
        permission: Some("bash".into()),
        patterns: vec![pattern.into()],
        metadata: None,
        always: vec![],
        options: crate::backend::types::default_permission_options(true),
        decision: Default::default(),
        tool: None,
    }
}
