//! `MockBackend`: the scripted backend double and its script builders.

use super::*;

use super::platform::{KeyedQuestionReply, LocationFormReply, QuestionReplyRecord, QuestionRouteRecord};

mod impls;

/// One `task_runtime` call as the mock records it: the session id and the
/// shell / child ids the reconcile asked about, in order (issue #454).
pub(crate) type TaskRuntimeCall = (String, Vec<String>, Vec<String>);

/// A per-read test hook (spec #602 review, round 5): run on every `transcript`
/// read with the number of gate-entered reads so far, so a test can flip state
/// at a specific read without a timing race.
pub(crate) type TranscriptReadHook = Box<dyn Fn(usize) + Send + Sync>;

/// The per-session one-shot next-turn selections a test can seed and inspect
/// (spec #922): `(model reference, effort)`.
pub(crate) type PendingSelections =
    Arc<tokio::sync::Mutex<std::collections::HashMap<String, (Option<String>, Option<String>)>>>;

/// One `model_surface` request's callback-relevant context, recorded so a test
/// can pin what a caller sent — the `/think` validation read's `catalog_only`,
/// a callback's remaining budget, or a drilled page's scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelSurfaceQueryRecord {
    pub scope: Option<String>,
    pub selected: Option<String>,
    pub pending: Option<String>,
    pub catalog_only: bool,
    pub ack_budget: Option<std::time::Duration>,
}

/// One `update_thread_settings` request recorded by the mock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadSettingsUpdateCall {
    pub session_id: String,
    pub patch: crate::backend::types::ThreadSettingsPatch,
    pub directory: Option<String>,
}

/// One `select_auth_method` / `retry_auth` call recorded by the mock.
pub(crate) type AuthReplyRecord = (String, String, Option<String>);

/// One `set_session_config_option` call recorded by the mock.
pub(crate) type SetConfigOptionCall = (
    String,
    String,
    crate::backend::types::SessionConfigOptionValue,
    Option<String>,
);

/// Serves scripted parts/permissions instead of a live OpenCode server.
/// One `(session_id, directory)` pair recorded from `recover_pending_requests`.
pub type RecoverPendingCall = (String, Option<String>);

pub struct MockBackend {
    /// The parts the default assistant turn carries: reasoning → tool → text.
    pub parts: Vec<Part>,
    pub permissions: Arc<tokio::sync::Mutex<Vec<crate::backend::types::PermissionRequest>>>,
    /// Number of initial `list_permissions` calls to hang forever — simulates
    /// an in-flight request stuck on a half-open connection while the server
    /// restarts. Each hung call decrements the counter; once it reaches zero
    /// the call serves normally, so a bounded poller recovers on a later poll.
    pub hang_list_permissions: Arc<std::sync::atomic::AtomicUsize>,
    /// Same as `hang_list_permissions`, for `list_questions`.
    pub hang_list_questions: Arc<std::sync::atomic::AtomicUsize>,
    /// Same as `hang_list_permissions`, for `transcript` (the external
    /// poller's per-session read).
    pub hang_transcript: Arc<std::sync::atomic::AtomicUsize>,
    /// Same as `hang_list_permissions`, for `session_info` (the session
    /// subtitle fetch — a wedged first request on a freshly spawned server).
    pub hang_session_info: Arc<std::sync::atomic::AtomicUsize>,
    /// Hang the **nth** (1-based) `session_info` call rather than the next N.
    /// Lets a test let the auto-accept walk succeed and park only the common
    /// target walk. `0` is off.
    pub hang_session_info_on_call: Arc<std::sync::atomic::AtomicUsize>,
    /// Same as `hang_list_permissions`, for `list_sessions` (a stalled card
    /// refresh's read).
    pub hang_list_sessions: Arc<std::sync::atomic::AtomicUsize>,
    /// Same as `hang_list_permissions`, for `readiness_probe` (the Lazy Start
    /// readiness probe's wedged startup window).
    pub hang_readiness_probe: Arc<std::sync::atomic::AtomicUsize>,
    /// Delay every answered `readiness_probe` by this many milliseconds (a
    /// slow-but-live cold start that still answers within the attempt bound).
    pub readiness_probe_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// When set, `readiness_probe` fails at the transport layer with a
    /// distinct reason (exercises the timeout evidence).
    pub fail_readiness_probe: Arc<std::sync::atomic::AtomicBool>,
    /// While set, `list_permissions` fails with the structural 500 a deleted
    /// session directory produces (`FileSystem.realPath` ENOENT, #421) instead
    /// of serving the scripted requests. Flippable mid-test: a sweep must stop
    /// calling while the directory is gone and resume when it returns.
    pub fail_list_permissions: Arc<std::sync::atomic::AtomicBool>,
    /// Counts `list_permissions` calls. The sweep lists once per known
    /// directory — never once per session — so a store with many sessions in
    /// one directory still makes exactly one call per sweep (the V2 poller's
    /// no-iteration-storm contract).
    pub list_permission_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Counts `list_questions` calls, one per known directory per sweep.
    pub list_question_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Records every `session_info` call's session id, in call order — the
    /// parent-chain walk's read. A pending request whose session id cannot
    /// name a session must never trigger one (#489).
    pub session_info_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// When set, `messages` returns this as a fresh user message (simulates
    /// a message posted from OpenChamber).
    pub external_user_message: Option<String>,
    /// Per-session fresh user messages (simulates an external message posted on
    /// a SPECIFIC session). Takes precedence over `external_user_message` when
    /// a session has an entry, so tests can script an external message on a
    /// historical (non-active) session while the active one has none.
    pub external_user_messages: std::collections::HashMap<String, String>,
    /// Per-session cola-authored user messages: simulates cola's OWN prompt
    /// persisting on the store with a `msg_cola_` id (ADR-0026) — e.g. after a
    /// server died mid-turn and healed, so the poller sees it as newer than the
    /// stale watermark. Returned with the newest user-message slot taken, so a
    /// test can assert cola's own round is never notified as external.
    pub cola_user_messages: std::collections::HashMap<String, String>,
    /// Created time of each cola-authored message, captured on first read so it
    /// stays stable across polls.
    pub cola_user_created: Arc<std::sync::Mutex<std::collections::HashMap<String, i64>>>,
    /// When set, `transcript` returns this as the assistant reply to the
    /// external user message (simulates OpenCode answering it), replacing the
    /// default assistant turn. Returned only once `external_reply_ready`
    /// flips, so tests can script the reply arriving on a LATER poll.
    pub external_reply_parts: Option<Vec<Part>>,
    /// Gates whether the `external_reply_parts` assistant turn is returned.
    /// The test holds a clone of this `Arc` and flips it after the
    /// notification card is sent, to simulate the model answering later.
    pub external_reply_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Created time of the external user message, captured on first read so
    /// it stays stable across polls (the poller's watermark logic must not
    /// see the same message as "new" every call). A test may bump it via
    /// the `Arc` handle to simulate a SECOND external message arriving.
    pub external_user_created: Arc<std::sync::Mutex<Option<i64>>>,
    /// Records every `reply_permission` call: (request_id, reply).
    pub reply_permission_calls: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    /// Records every `cancel_permission` call (request ids), separately from
    /// option-id replies so a test can assert no unoffered option id was sent.
    pub cancel_permission_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Holds the next `reply_permission` calls until released, counting those
    /// that reached the gate (issue #910): lets a test park the `/autoaccept`
    /// approval sweep between the command's settings snapshot and its write.
    pub reply_permission_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `reply_permission` calls that reached [`Self::reply_permission_gate`].
    pub reply_permission_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// The session id each `reply_permission` was routed with, in call order —
    /// the child-session routing assertion (V2's reply is session-scoped).
    pub reply_permission_sessions: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records every `interrupt` call's session id (the `/stop` path).
    pub interrupt_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records every `compact` call's session id (the `/compact` path).
    pub compact_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records every `release_session` call's session id, in call order — the
    /// bridge's mirror teardown (a chat unmapping or switching away from a
    /// session).
    pub release_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records every `release_idle_session` call's session id (issue #1442).
    pub release_idle_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Number of initial `release_session` calls to fail; a consumer treats a
    /// failure as best-effort and must not fail the command that dropped the
    /// mapping.
    pub fail_release_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `release_session` calls to hang forever, proving a
    /// caller's bound keeps a wedged daemon from stalling the pass.
    pub hang_release: Arc<std::sync::atomic::AtomicUsize>,
    /// Request ids cola answered via `reply_permission` — filtered out of
    /// `list_permissions` like the real server drops a replied request. A test
    /// simulating resolution by ANOTHER client inserts the id here directly.
    pub replied_permissions: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// When true, `reply_permission` reports the request as already gone (404):
    /// simulates a click replayed after the request was resolved elsewhere (or
    /// after a cola restart cleared the in-memory guard).
    pub reply_permission_not_found: bool,
    /// Number of initial `reply_permission` calls to fail with a genuine
    /// (non-404) error — tests the guard rollback that lets the user retry.
    pub fail_reply_permission_count: Arc<std::sync::atomic::AtomicUsize>,
    /// The next N question replies fail with a transport-shaped error (not a
    /// 404): the request stays live, so the click can be retried.
    pub fail_reply_question_count: Arc<std::sync::atomic::AtomicUsize>,
    /// When true, `reply_question`/`reject_question` report the request as
    /// already gone (404), like a question resolved elsewhere.
    pub reply_question_not_found: bool,
    /// session_id → server title (simulates OpenChamber's session title).
    /// `std::sync::Mutex` for interior mutability: `update_session_title`
    /// writes it through `&self` (the trait requires `&self`).
    pub session_titles: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Session id → scripted Session Transcripts served by `transcript`,
    /// consumed one snapshot per call (the last repeating). Lets a test script
    /// the Backend's history call by call — e.g. the post-prompt drain's exit
    /// check seeing no supplement and the racing finish re-check seeing one —
    /// and mutate it mid-turn (a supplement that missed the run, then its
    /// assistant reply). Sessions absent from the map keep the default shape.
    pub transcript_scripts:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, Vec<SessionTranscript>>>>,
    /// Records every `transcript` call's session id — the neutral read the
    /// render poll, the drain and the follow poll on.
    pub transcript_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Whether `session_diff` serves a V2-shaped answer (`true`) or V1's
    /// `Ok(None)`, which means no Turn Diff at all (ADR-0087). Default
    /// `false`.
    pub session_diff_available: std::sync::atomic::AtomicBool,
    /// The Turn Diff `session_diff` serves when
    /// [`Self::session_diff_available`] is set; `None` reads as an empty diff
    /// (a Turn that changed no file).
    pub session_diff: Arc<std::sync::Mutex<Option<crate::backend::TurnDiff>>>,
    /// Every `session_diff` read's arguments: `(session_id, from, to,
    /// context)`, in call order (#801). Lets a test pin the exact Turn range
    /// the callback asks for instead of only its effect.
    pub session_diff_calls: Arc<tokio::sync::Mutex<Vec<SessionDiffCall>>>,
    /// When set, `session_diff` fails with a transport-level error, standing in
    /// for the transient/restart/unanswerable read (ADR-0087). The call is still
    /// recorded, so a test can prove the read happened.
    pub fail_session_diff: std::sync::atomic::AtomicBool,
    /// When set, `session_diff` never resolves, standing in for a hung read
    /// (ADR-0087's timeout arm). The call is recorded first.
    pub hang_session_diff: std::sync::atomic::AtomicBool,
    /// Session ids whose `transcript` read fails with a 500 (spec #501): the
    /// child-read failure the ledger's activity carry-over pins — a failed
    /// gather leaves the row's last successful fragment in place, its age
    /// still growing. Armable mid-life via [`MockBackend::fail_transcript_for`].
    pub fail_transcripts: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Session ids whose `transcript` read NEVER resolves (a half-open child
    /// read in a render's liveness gather, #457). The caller's own bound must
    /// abandon it. Reversible via [`MockBackend::release_transcript_for`].
    pub hang_transcripts: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Number of initial `transcript` calls to fail with a 500 (then the read
    /// serves normally) — a wedged or failed read on one arm of a caller that
    /// must degrade without failing the whole turn. Armable through `&self`.
    pub fail_transcript_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Pending questions served by `list_questions` when the directory has no
    /// override. Existing tests script this; Location Form tests use
    /// [`Self::ask_question_in`] so the same form is not listed in every
    /// directory.
    pub questions: Vec<crate::backend::types::QuestionRequest>,
    /// Pending auth surfaces served by `list_auth_requests` (ADR-0147).
    pub auth_requests: Arc<tokio::sync::Mutex<Vec<crate::backend::types::AuthRequest>>>,
    /// Every `select_auth_method` / `retry_auth` call: `(action, request_id,
    /// method_id)` where action is `"select"` or `"retry"`.
    pub auth_replies: Arc<tokio::sync::Mutex<Vec<AuthReplyRecord>>>,
    /// When set, `select_auth_method` records the failure on the request and
    /// keeps it pending instead of resolving it.
    pub auth_select_failure: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `select_auth_method` records a fallback on the request.
    pub auth_select_fallback: Arc<tokio::sync::Mutex<Option<crate::backend::types::AuthFallback>>>,
    /// Number of initial auth reply calls to fail with a transport error.
    pub fail_auth_reply_count: Arc<std::sync::atomic::AtomicUsize>,
    /// When true, auth reply calls report the request as already gone (404).
    pub auth_reply_not_found: bool,
    /// Number of initial `list_auth_requests` calls to hang forever.
    pub hang_list_auth_requests: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `list_auth_requests` calls to fail with a transient
    /// backend error.
    pub fail_list_auth_requests: Arc<std::sync::atomic::AtomicUsize>,
    /// Delay every auth reply by this many milliseconds (slow-callback tests).
    pub auth_reply_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// When true, retrying a terminal-only auth request simulates host login
    /// having succeeded: the request clears and its pending operation resumes.
    /// When false the pending operation re-registers a fresh auth request.
    pub terminal_auth_authenticated: bool,
    /// Directory → pending questions, served instead of [`Self::questions`]
    /// for that directory. The real V2 list is location-scoped; this is what
    /// lets a pooled/shared-connection test prove two directories see their
    /// own listings.
    pub questions_by_directory:
        std::collections::HashMap<String, Vec<crate::backend::types::QuestionRequest>>,
    /// Directory → MCP server statuses. `None` (the default) means the mock
    /// has no MCP pull surface at all, exactly like OpenCode V1 and Codex; a
    /// directory without an entry sees the server's default location list.
    pub mcp_statuses: Option<std::collections::HashMap<String, Vec<crate::backend::types::McpServerStatus>>>,
    /// When set, `mcp_server_statuses` fails with a transport-shaped error, so
    /// `/mcp` must answer a clear error instead of an empty card.
    pub fail_mcp_statuses: Arc<std::sync::atomic::AtomicBool>,
    /// The next N `mcp_server_statuses` calls hang: a /mcp reopen must not
    /// wait on this OPTIONAL read once the click deadline expires.
    pub hang_mcp_statuses: Arc<std::sync::atomic::AtomicUsize>,
    /// When set, `list_questions` fails (the `/mcp` form read and the reopen's
    /// live re-read both surface their own clear message).
    pub fail_list_questions: Arc<std::sync::atomic::AtomicBool>,
    /// Records `reply_question` calls: (request_id, answers). The answers are
    /// the positional string form the keyed neutral answers flatten to, so the
    /// existing click assertions read the submitted selection.
    pub reply_question_calls: Arc<tokio::sync::Mutex<Vec<QuestionReplyRecord>>>,
    /// The keyed answers each `reply_question` carried, in call order — the
    /// form-model assertion (V2 submits `Form.Answer` objects).
    pub reply_question_keyed_calls: Arc<tokio::sync::Mutex<Vec<KeyedQuestionReply>>>,
    /// `(request_id, session_id, directory)` each session-backed question
    /// reply/cancel was routed with, in call order: asserts the session path
    /// is unchanged.
    pub reply_question_routes: Arc<tokio::sync::Mutex<Vec<QuestionRouteRecord>>>,
    /// Location Form replies/cancels: `(request_id, answers, directory)`.
    /// `answers` is `None` for a cancel. The directory is the one whose form
    /// list produced the request.
    pub location_reply_calls: Arc<tokio::sync::Mutex<Vec<LocationFormReply>>>,
    /// When true, a Location Form reply/cancel fails with the adapter's
    /// retryable 404 shape (`FormNotFoundError` mapped to a plain error, NOT
    /// `BridgeError::NotFound`), as a real V2 adapter does. Flippable mid-test
    /// through the `Arc`.
    pub location_form_retryable_404: std::sync::atomic::AtomicBool,
    /// When true, a Location Form reply/cancel reports the form already
    /// settled (409) — the benign handled path.
    pub location_form_settled: std::sync::atomic::AtomicBool,
    /// Question ids cola answered/submitted/rejected via `reply_question` —
    /// filtered out of `list_questions` like the real server drops a replied
    /// request. A test simulating resolution by ANOTHER client inserts the id
    /// here directly.
    pub replied_questions: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Question ids a **complete, successful** listing transiently omits
    /// without resolving them. Reversible, so a test can model a form that is
    /// still pending upstream but absent from one sweep's list (ADR-0103's
    /// prune rule) rather than a form another client resolved.
    pub omitted_questions: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// When set, `prompt` fails with this message (simulates a provider 503).
    pub prompt_error: Option<String>,
    /// One-shot: `steer` reports `SteerOutcome::StartedTurn` (an adapter
    /// breaking the merge-only contract, ADR-0109) after submitting.
    pub steer_started_turn: Arc<std::sync::atomic::AtomicBool>,
    /// The next N `steer` calls report `SteerOutcome::RefusedNoLiveRun` — the
    /// typed refusal (#1086, ADR-0113) that submits NOTHING, so the bridge can
    /// re-route the same message.
    pub steer_refused_no_live_run: Arc<std::sync::atomic::AtomicUsize>,
    /// A callback run at the top of `steer` — before any outcome — so a test
    /// can release a seeded render lease exactly when the Supplement's steer
    /// begins (the handshake's retirement point, ADR-0113).
    pub on_steer: Option<Box<dyn Fn() + Send + Sync>>,
    /// Number of initial `prompt` calls to fail (for testing retry-after-error).
    pub fail_prompt_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `interrupt` calls to fail with a genuine error (the
    /// `/stop` abort's failure path); 0 succeeds like the real server.
    pub fail_interrupt_count: Arc<std::sync::atomic::AtomicUsize>,
    /// The message counted `interrupt` failures report; `None` keeps the
    /// generic one.
    pub fail_interrupt_message: Option<String>,
    /// Records every `prompt` call's text (the main dispatch and a Supplement
    /// go through the same submit, ADR-0056).
    pub prompt_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records the number of images attached to each `prompt` call.
    pub prompt_files: Arc<tokio::sync::Mutex<Vec<usize>>>,
    /// Every prompt's attached file parts as `(mime, name, data_base64)`, in
    /// call order — what `prompt_files` counts, but with the payload facts a
    /// classification regression would show.
    #[allow(clippy::type_complexity)]
    pub prompt_file_parts: Arc<tokio::sync::Mutex<Vec<Vec<(String, Option<String>, String)>>>>,
    /// Records every `prompt` call's attached skills (spec #652, ticket #654):
    /// the neutral `{ id, name }` list, so a `/skill` submit is asserted
    /// through the mock.
    pub prompt_skills: Arc<tokio::sync::Mutex<Vec<Vec<crate::backend::PromptSkill>>>>,
    /// Records the model passed to each `prompt` call ("provider/model").
    pub prompt_models: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// Records the variant passed to each `prompt` call (the `/think` override).
    pub prompt_variants: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// Records the agent passed to each `prompt` call.
    pub prompt_agents: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// Records the message_id passed to each `prompt` call (asserts every cola
    /// prompt carries a `msg_cola_` id and retries reuse it, ADR-0026).
    pub prompt_message_ids: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// A callback run inside `prompt` just before it succeeds — lets a test
    /// mutate the session's working tree mid-turn (e.g. switch branches or
    /// leave an uncommitted file) to exercise the Turn Footer's turn-end
    /// refresh (ADR-0019).
    pub on_prompt: Option<Box<dyn Fn() + Send + Sync>>,
    /// When set, `prompt` waits for a permit here before returning, so a test
    /// can hold a turn in flight (inline a pending request, then abort) and
    /// only afterwards let it finish — the mid-turn ordering the turn-end
    /// leftover rejection (#187) acts on.
    pub prompt_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// When set, every `transcript` read waits on this gate before serving —
    /// armable mid-life (`hold_transcripts`, same `&self` as the trait) so a
    /// test can park the ONE reader it owns (the out-of-turn follow, once the
    /// drain handed off) after it passed a tick's own marker check, inject a
    /// `/stop`, then release it — the mid-tick stop re-check (#394).
    /// [`Self::transcript_gate_entered`] counts reads that reached the gate.
    pub transcript_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `transcript` reads that reached [`Self::transcript_gate`] — the
    /// test's "the reader is now parked" signal.
    pub transcript_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// Holds the next `model_surface` calls (a card page, or the variant lookup a
    /// pick makes) until the returned semaphore is released, so a test can
    /// interleave a store change with the awaited catalog read.
    pub model_surface_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Holds **only the next** `model_surface` call, so a test can park an
    /// older pick's catalog lookup while a newer pick completes.
    pub next_model_surface_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `model_surface` calls that reached the gate.
    pub model_surface_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// Holds the next durable `switch_session_model` calls (V2 semantics)
    /// until released, so a test can prove a pick runs its RPCs outside the
    /// session gate (issue #910).
    pub switch_model_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `switch_session_model` calls that reached
    /// [`Self::switch_model_gate`].
    pub switch_model_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// Hangs the next `switch_session_model` calls forever (a server that
    /// accepted the call and then stopped answering); the bridge's own total
    /// bound must release the switch point (issue #910).
    pub hang_switch: std::sync::atomic::AtomicUsize,
    /// Hangs the next `session_selection` read forever — the initial selection
    /// read of a durable pick never answers (issue #910): its observation state
    /// is "unknown", not "no selection".
    pub hang_session_selection: std::sync::atomic::AtomicUsize,
    /// Applies the next `switch_session_model` to the mock's selection and then
    /// never answers — the response was lost (issue #910). The bridge must
    /// reconcile instead of assuming nothing happened.
    pub hang_after_apply: std::sync::atomic::AtomicUsize,
    /// When set, the next applied-then-lost switch leaves a **different**
    /// selection behind (another client moved it): the reconcile must report
    /// "unknown" rather than guess.
    pub after_switch_selection: std::sync::Mutex<Option<crate::backend::types::ModelInfo>>,
    /// Holds the next `create_session` calls (lazy creation / materialisation)
    /// until released, so a test can interleave a pair write with the creation
    /// window (issue #910).
    pub create_session_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `create_session` calls that reached
    /// [`Self::create_session_gate`].
    pub create_session_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// The session id `create_session` returns.
    pub session_id: String,
    /// Every `create_session` call's requested directory (ADR-0041: asserts
    /// lazy creation — nothing on `/new`, one creation on the first message,
    /// in the pending's directory).
    pub created_session_dirs: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// Number of initial `create_session` calls to fail — materialisation must
    /// keep the pending and retry on the next message.
    pub fail_create_session_count: Arc<std::sync::atomic::AtomicUsize>,
    /// When true, `prompt` 404s for any session id other than `session_id`
    /// (simulates a stale mapping to a session that no longer exists).
    pub stale_session_404: bool,
    /// child session_id → parent session_id, served by `session_info`
    /// (simulates sub-task sessions created by the `task` tool).
    pub session_parents: std::collections::HashMap<String, String>,
    /// The next `count` `session_info` calls fail — exercises the parent-chain
    /// walk's "unknown" answer (a transient hop failure must retry, never be
    /// read as a definite flag value).
    pub fail_session_info_count: Arc<std::sync::atomic::AtomicUsize>,
    /// The shared store served by `list_sessions` (for `/attach` and
    /// `/switch` tests).
    pub session_list: Vec<crate::backend::types::SessionListInfo>,
    /// Per-session single-read rows served by `session_info`, for exact-id
    /// resolution outside the (possibly truncated) list.
    pub session_infos: std::collections::HashMap<String, crate::backend::types::SessionListInfo>,
    /// Optional required directory scope per session for `session_info`: a
    /// read with another scope 404s, modelling V1's instance routing.
    pub session_info_required_directories: std::collections::HashMap<String, String>,
    /// Whether `list_sessions` reports its result as truncated at the page cap.
    pub session_list_truncated: bool,
    /// session_id → directory returned by `session_info` (the Session Sync
    /// reconcile read); absent entries read empty.
    pub session_directories: Arc<std::sync::Mutex<std::collections::HashMap<String, String>>>,
    /// Pending `(session_id, directory)` moves served by `take_session_moves`
    /// until drained.
    pub pending_session_moves: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// The reconnect epoch served by `event_stream_epoch`.
    pub event_stream_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Records `update_session_title` calls: (session_id, title).
    pub update_title_calls: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    /// When true, `update_session_title` fails — materialisation must keep the
    /// created session (never orphan it) and warn.
    pub fail_title_patch: bool,
    /// Counts `list_sessions` invocations (asserts the query-keyed cache).
    pub list_sessions_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Counts `readiness_probe` invocations (the Lazy Start readiness wait
    /// probes the lightweight readiness surface, never `list_sessions`).
    pub readiness_probe_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Records every structural query `list_sessions` received, in call order.
    pub session_list_queries: Arc<tokio::sync::Mutex<Vec<crate::backend::types::SessionListQuery>>>,
    /// Available agents served by `list_agents` (for the `/agent` card).
    pub agents: Vec<crate::backend::types::AgentInfo>,
    /// Registered skills served by `list_skills` (for the `/skill` picker and
    /// the `/skill <id>` resolution, spec #652, ticket #656).
    pub skills: Vec<crate::backend::SkillInfo>,
    /// Counts `list_skills` calls (a `/skill` dispatch must read the list
    /// exactly once).
    pub list_skills_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Records the directory each `list_skills` call was scoped to, in call
    /// order — the location a session's skill read must carry.
    pub list_skills_directories: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// Simulate a real adapter BEFORE Lazy Start: serverless (an empty
    /// `base_url`, so a read against it yields nothing) and reporting
    /// [`crate::backend::AttachOutcome::Serverless`]. Lets a test drive the
    /// attach-only / NoServer path that the default mock (attached, and
    /// therefore "nothing to do") never reaches.
    pub serverless: bool,
    /// The attachment `attachment_status` reports (`cola status`/`doctor`'s
    /// read). `None` means "nothing to report", the default.
    pub attachment: Option<crate::backend::lifecycle::AttachmentStatus>,
    /// When set, `attachment_status` fails with this discovery error.
    pub attachment_error: Option<String>,
    /// The client-scoped diagnosis `client_report` reports (`cola status`/
    /// `doctor`, ticket #883). `None` means "nothing to report", the default.
    pub client_report: Option<crate::backend::lifecycle::ClientReport>,
    /// The answer `probe_turn` gives (`cola doctor`'s turn probe).
    pub turn_probe: Option<crate::backend::lifecycle::TurnProbe>,
    /// Counts `probe_turn` calls so a test can prove the probe did not run.
    pub turn_probe_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Counts `ensure_attached` passes, so a poll-loop test can prove the
    /// client-owned pass actually ran.
    pub ensure_attached_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// Available models grouped by provider, served by `list_models` and
    /// mapped into an OpenCode-shaped `model_surface` when no explicit
    /// `model_surface` is set.
    pub provider_models: Vec<crate::backend::types::ProviderModels>,
    /// Every `model_surface` request's context, in call order.
    pub model_surface_queries: Arc<tokio::sync::Mutex<Vec<ModelSurfaceQueryRecord>>>,
    /// When set, served verbatim by `model_surface`, overriding the
    /// OpenCode-shaped mapping of `provider_models`. Lets a test declare any
    /// client's surface (Codex's flat catalog, a two-scope fake, …).
    pub model_surface: Option<crate::backend::types::ModelSurface>,
    /// The configured default model served by `configured_default_model` (the
    /// second rung of the `/think` effective-model resolution).
    pub default_model: Option<crate::backend::types::ModelInfo>,
    /// Whether `/model` exposes a provider→model navigation tree (OpenCode's
    /// shape). Codex's one-page surface has no stale provider drill target.
    pub provider_navigation: bool,
    /// Whether this client owns a one-shot next-turn pending (Codex's shape):
    /// the mock defaults to OpenCode's per-prompt selection.
    pub next_turn_pending: bool,
    /// Whether this client tracks a thread-level provider fact (Codex's shape).
    pub tracks_thread_provider: bool,
    /// What `known_thread_provider` answers (the cache-only thread fact).
    pub known_thread_provider: Option<String>,
    /// What `configured_provider` answers, keyed by the exact `config/read`
    /// directory (the cache-only config fact).
    pub configured_providers: std::collections::HashMap<String, String>,
    /// Current provider-fact cache generation (a test seam for a daemon
    /// replacement between pick validation and its write).
    pub provider_fact_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Count of generation snapshots, for deterministic replacement races.
    provider_fact_generation_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Bump the generation immediately after this snapshot returns its old
    /// value (zero disables the seam).
    provider_generation_change_after_snapshot: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-session one-shot next-turn selections (spec #922): the model ref
    /// and effort a live thread's next new turn will carry.
    pub pending_selections: PendingSelections,
    /// Effort an accepted turn applied, exposed through the backend seam.
    pub applied_efforts: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Option<String>>>>,
    /// When set, `record_pending_model` / `record_pending_variant` fail with
    /// this message, modelling a lifecycle with no attached client.
    pub pending_error: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Every `create_session` call's model id: a Pending Session's creation
    /// pick. There is no provider half (spec #930).
    pub created_session_models: Arc<tokio::sync::Mutex<Vec<Option<String>>>>,
    /// The context-window size `model_context_window` reports; `None`
    /// simulates a server that reports none (ADR-0044's used-only fallback).
    pub context_window: Option<i64>,
    /// Counts `model_context_window` calls, so a test can prove the per-turn
    /// memo fetches at most once per (provider, model).
    pub context_window_calls: Arc<std::sync::atomic::AtomicUsize>,
    /// The server-recorded session model served by `session_info` (the third
    /// rung of the `/think` effective-model resolution).
    pub session_model: Option<crate::backend::types::SessionModel>,
    /// Per-session last-run models served by `session_last_run_model` (the
    /// model of the newest assistant message — the durable ladder's last rung
    /// when the session has no selection and no configured default).
    pub session_last_run_models: std::collections::HashMap<String, crate::backend::types::ModelInfo>,
    /// When set, `session_last_run_model` fails with this message (the ladder
    /// must degrade to "no current model", never hang or guess).
    pub session_last_run_model_error: Option<String>,
    /// Per-session durable selections served by `session_selection` (V2's
    /// session-scoped switches). Empty by default: the mock speaks V1's
    /// per-prompt selection until a scenario seeds one or a switch lands.
    pub session_selections:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, crate::backend::types::SessionSelection>>>,
    /// Whether the mock speaks a generation with durable session selection
    /// (V2): `session_selection` serves the map and `keeps_session_selection`
    /// is true. Default false (V1: picks ride each prompt); a scenario that
    /// seeds a selection switches it on.
    pub durable_selection: bool,
    /// When set, `session_selection` fails with this message (a transient V2
    /// read failure) — the caller must not treat it as "no durable selection".
    pub session_selection_error: Option<String>,
    /// Whether the mock speaks a generation where a same-id re-post of an
    /// ADMITTED user message can continue the turn (V1's upsert-continue) —
    /// what [`crate::backend::Backend::reuse_continues_an_admitted_turn`]
    /// answers. Default true (V1); a V2 scenario sets it false, where admission
    /// makes the re-post a no-op.
    pub reuse_continues_an_admitted_turn: bool,
    /// Whether the mock speaks a generation with the resume endpoint (V2) —
    /// what [`crate::backend::Backend::resume_supported`] answers. Default
    /// false (V1: no resume endpoint, so the 重新发起 action degrades to a new
    /// Turn); a V2 scenario sets it true.
    pub resume_supported: bool,
    /// How a new attachment obtains pending requests from an earlier one
    /// (`Backend::pending_request_recovery`). Default `ServerListed`, the
    /// OpenCode shape; Codex-shaped tests set `Reattach`.
    pub pending_request_recovery: crate::backend::PendingRequestRecovery,
    /// Pending requests `recover_pending_requests` moves into the listed set,
    /// simulating a connection-scoped client that replays on reattach.
    pub pending_recovery_permissions: Arc<tokio::sync::Mutex<Vec<crate::backend::types::PermissionRequest>>>,
    pub pending_recovery_questions: Arc<tokio::sync::Mutex<Vec<crate::backend::types::QuestionRequest>>>,
    /// Questions moved into the listed set by `recover_pending_requests`.
    pub recovered_questions: Arc<tokio::sync::Mutex<Vec<crate::backend::types::QuestionRequest>>>,
    /// Every `recover_pending_requests` call, as `(session_id, directory)`.
    pub recover_pending_calls: Arc<tokio::sync::Mutex<Vec<RecoverPendingCall>>>,
    /// Next N `recover_pending_requests` calls return `Ok(false)` (adoption
    /// still in progress) before settling.
    pub pending_recovery_unsettled: Arc<std::sync::atomic::AtomicUsize>,
    /// When set, `rekey_pending_request` simulates a request resolved before
    /// the rekey: it removes the pending request and answers `false`.
    pub rekey_pending_misses: std::sync::atomic::AtomicBool,
    /// Whether the mock speaks a generation with the background endpoint (V2)
    /// — what [`crate::backend::Backend::background_supported`] answers.
    /// Default false (V1 and Codex have no background write).
    pub background_supported: bool,
    /// Records every `background` call's session id (the `/background` path).
    pub background_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Records every `resume` call's session id (the 重新发起 action, #437).
    pub resume_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// The ordered recovery-write sequence the 重新发起 action issues
    /// (`"interrupt:<sid>"` / `"resume:<sid>"`), so a test pins the order:
    /// interrupt must precede resume (#437). `/stop`'s interrupt writes the
    /// same entry; a recovery scenario issues nothing else.
    pub recovery_ops: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Number of initial `resume` calls to fail with a genuine error (the
    /// action's failure path); consumed one per call.
    pub fail_resume_count: Arc<std::sync::atomic::AtomicUsize>,
    /// The message counted `resume` failures report; `None` keeps the generic.
    pub fail_resume_message: Option<String>,
    /// Records `switch_session_model` calls: `(session_id, model)`.
    pub switch_model_calls: Arc<tokio::sync::Mutex<Vec<(String, crate::backend::types::ModelInfo)>>>,
    /// Records `switch_session_agent` calls: `(session_id, agent)`.
    pub switch_agent_calls: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    /// When set, both `switch_session_*` calls fail with this message.
    pub switch_error: Option<String>,
    /// Per-session server status served by `session_status` (session_id →
    /// status). A missing key means idle (matches the server: a finished run is
    /// removed from the status map). `Some(None)` inside simulates a session
    /// present but with an unrecognised status type (unknown). Behind a lock so
    /// a test can flip a session Busy → Idle while a loop (e.g. the #284 drain
    /// follow) is watching it.
    pub session_statuses: Arc<
        tokio::sync::Mutex<std::collections::HashMap<String, Option<crate::backend::types::SessionStatus>>>,
    >,
    /// Records the session ids each `session_status` read targeted — the `/sub`
    /// card asserts one read per rendered row (spec #344).
    pub session_status_reads: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// The runtime verdict `task_runtime` serves (issue #454): set per test to
    /// script a shell the runtime reports ended/missing, or a child session it
    /// reports inactive. Empty by default — no evidence, exactly like V1.
    pub task_runtime: Arc<std::sync::Mutex<crate::backend::TaskRuntime>>,
    /// The client's capability declaration (ADR-0106). The V2-shaped full
    /// surface by default — the client every card test drives — with the two
    /// task-surface scenarios folded in by [`Self::without_task_surface`] and
    /// [`Self::with_child_only_runs`]; a test that scripts another absent
    /// surface sets this field directly (the capability flags are construction
    /// facts, so before the App is built).
    pub capabilities: crate::backend::AgentCapabilities,
    /// Per-session capability status served by `session_capabilities` (issue
    /// #1440); a missing key means the client publishes no such read.
    pub session_capabilities: std::collections::HashMap<String, crate::backend::types::SessionCapabilities>,
    /// The next N `session_capabilities` calls hang forever (issue #1440):
    /// `/card` must bound the optional read and keep its other snapshot data.
    pub hang_session_capabilities: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-session Thread Settings served by `thread_settings` (ADR-0142); a
    /// missing key answers `None` (the OpenCode not-applicable shape).
    pub thread_settings:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, crate::backend::types::ThreadSettings>>>,
    /// The next N `thread_settings` calls hang forever.
    pub hang_thread_settings: Arc<std::sync::atomic::AtomicUsize>,
    /// Per-session generic Session Config Options served by
    /// `session_config_options`; a missing key answers `None` (not applicable).
    pub session_config_options: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, Vec<crate::backend::types::SessionConfigOption>>,
        >,
    >,
    /// Every `set_session_config_option` call, in order.
    pub set_config_option_calls: Arc<tokio::sync::Mutex<Vec<SetConfigOptionCall>>>,
    /// When set, `session_config_options` fails with this message.
    pub fail_session_config_options: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `try_model_surface` fails with a typed lost-session error.
    pub fail_model_surface: Arc<tokio::sync::Mutex<Option<String>>>,
    /// When set, `try_list_agents_for_session` / `try_session_agent` fail with a
    /// typed lost-session error.
    pub fail_agent_read: Arc<tokio::sync::Mutex<Option<String>>>,
    /// Holds only the next `session_supports_settings` check until released.
    pub session_supports_settings_gate: Arc<std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    /// Counts `session_supports_settings` calls that reached the gate.
    pub session_supports_settings_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// When set, `set_session_config_option` fails with this message.
    pub fail_set_config_option: Arc<tokio::sync::Mutex<Option<String>>>,
    /// The next N `set_session_config_option` calls hang forever.
    pub hang_set_config_option: Arc<std::sync::atomic::AtomicUsize>,
    /// Delay every answered `set_session_config_option` by this many ms.
    pub set_config_option_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// When set, a successful `set_session_config_option` replaces the
    /// Session's complete option list with these options (models growth).
    pub set_config_option_result:
        Arc<tokio::sync::Mutex<Option<Vec<crate::backend::types::SessionConfigOption>>>>,
    /// Optional delayed (still successful) Thread Settings read/update, for a
    /// click-ack bound test.
    pub thread_settings_delay: Arc<std::sync::Mutex<Option<std::time::Duration>>>,
    /// Every `thread_settings` session id read, in call order.
    pub thread_settings_read_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Every `update_thread_settings` request, in call order.
    pub thread_settings_update_calls: Arc<tokio::sync::Mutex<Vec<ThreadSettingsUpdateCall>>>,
    /// Message ids the client answers as cola-authored through the authorship
    /// seam (ADR-0090): a client that assigns its own ids answers from its own
    /// record, never from the `msg_cola_` prefix. Empty by default, so the mock
    /// keeps the neutral prefix rule.
    pub authored_message_ids: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Records every `task_runtime` call: `(session_id, shells, children)`.
    pub task_runtime_calls: Arc<tokio::sync::Mutex<Vec<TaskRuntimeCall>>>,
    /// Number of initial `task_runtime` calls to fail with a 500 (then later
    /// reads serve normally) — the shared reconcile must leave the transcript
    /// exactly as read, never guess a verdict (#589).
    pub fail_task_runtime_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `task_runtime` calls to hang forever — a wedged
    /// runtime read the caller's own request bound must abandon; the
    /// transcript must stay exactly as read (#589).
    pub hang_task_runtime: Arc<std::sync::atomic::AtomicUsize>,
    /// The child-evidence read's scripted answers, keyed by child session id
    /// (#591, issue #464): the newest assistant message's evidence for a
    /// suspect. A child with no entry answers `Unfinished` — no evidence,
    /// exactly like V1.
    pub child_evidence: Arc<tokio::sync::Mutex<std::collections::HashMap<String, ChildEvidence>>>,
    /// Records every `child_evidence` call's child session id, in order.
    pub child_evidence_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Number of initial `child_evidence` calls to fail with a 500 (then later
    /// reads serve normally) — an unreadable child leaves the row exactly as
    /// the runtime marked it (#591).
    pub fail_child_evidence_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `child_evidence` calls to hang forever — a wedged
    /// child read the cycle's own read budget must abandon, skipping the
    /// cycle's later reads instead of stacking another timeout (spec #588,
    /// review PR #595).
    pub hang_child_evidence: Arc<std::sync::atomic::AtomicUsize>,
    /// The output windows `shell_output` serves, keyed by shell id (spec #588,
    /// #592). A missing key (or a stored `None`) is the no-output case — a
    /// vanished record answers `Ok(None)`.
    pub shell_outputs:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Option<crate::backend::ShellOutputWindow>>>>,
    /// Records every `shell_output` call's shell id, in order — the shared
    /// reconcile's one-tail-read-per-shell-per-cycle bound.
    pub shell_output_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Number of initial `shell_output` calls to fail with a 500 (then later
    /// reads serve normally) — a window must be omitted, never guessed.
    pub fail_shell_output_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Number of initial `shell_output` calls to hang forever — a wedged
    /// capture the cycle's own read budget must abandon, skipping the cycle's
    /// later window reads instead of stacking another timeout (spec #588,
    /// review PR #595).
    pub hang_shell_output: Arc<std::sync::atomic::AtomicUsize>,
    /// The Background Task State handle (issue #454, review #588, ticket #682):
    /// the module's one handle — the same type the adapter holds and the Bridge
    /// records through. Its liveness tier is recorded through `record` /
    /// `set_unconfirmed` and applied inside `transcript`, exactly like the real
    /// adapter's. Kept named `overlay` for the tests that read it by name.
    pub overlay: crate::bridge::tasks::TasksHandle,
    /// When set, `session_status` fails with this message (simulates a read
    /// failure — the caller must not guess a status).
    pub session_status_error: Option<String>,
    /// When true, `session_status` fails from that moment on — the post-build
    /// toggle for a decision/observation read that must degrade to "unknown"
    /// (the retry's status leg, spec #391). Separate from
    /// [`Self::session_status_error`], which is fixed at construction.
    pub session_status_fails: Arc<std::sync::atomic::AtomicBool>,
    /// Holds ONLY the next `session_status` read until the returned semaphore is
    /// released, counting it in [`Self::status_gate_entered`] — the routing
    /// read's own window, where a test leases the guard between the route
    /// decision and the Turn's admission (ADR-0113).
    pub status_gate: std::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Counts `session_status` reads that reached [`Self::status_gate`].
    pub status_gate_entered: Arc<std::sync::atomic::AtomicUsize>,
    /// When set, every `transcript` read rewrites its last assistant text part
    /// with a fresh, numbered body (spec #602 review): a deterministic
    /// ever-changing stream, so each read carries content the card has not
    /// seen — without the text accumulating. Used to prove finalization cannot
    /// chase a continuing stream forever.
    pub growing_transcript: Arc<std::sync::atomic::AtomicBool>,
    /// The number of `transcript` reads the growing stream has rewritten.
    pub growing_transcript_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// A targeted, one-shot `transcript` read delay (spec #602 review, round 7):
    /// when set, the FIRST read whose newest assistant text equals the marker
    /// sleeps the duration before it is served — a delayed-but-SUCCESSFUL read
    /// carrying a specific late part, distinct from a hang. Used to prove the
    /// finalization read gets the full per-read timeout, never a grace-capped
    /// one.
    pub delay_reads_with_tail: std::sync::Mutex<Option<(String, std::time::Duration)>>,
    /// A test hook run on every `transcript` read with the number of
    /// gate-entered reads so far (spec #602 review, round 5): it lets a test
    /// flip state at a specific read — the finalization confirmation read is
    /// the third gate-entered read — without a timing race.
    pub on_transcript_read: std::sync::Mutex<Option<TranscriptReadHook>>,
    /// Scripts the ADR-0028 busy→idle race: the first `session_status` read
    /// returns Busy (and clears the flag), later reads serve the map.
    pub status_busy_once: std::sync::atomic::AtomicBool,
    /// Scripts the gather→arm idle→busy window: the first `session_status`
    /// read returns Idle, the next Busy, later reads serve the map.
    pub status_idle_then_busy_once: std::sync::atomic::AtomicBool,
    /// The Busy half of [`Self::status_idle_then_busy_once`].
    pub status_busy_after_idle: std::sync::atomic::AtomicBool,
    /// Arms [`Self::hang_second_session_status`]: the next status read serves,
    /// the one after hangs forever.
    pub hang_status_after_first: std::sync::atomic::AtomicBool,
    /// The hanging second status read's own flag.
    pub hang_status_next: std::sync::atomic::AtomicBool,
    /// Scenario state for [`MockBackend::given_prompt`]: `(needle, parts)`
    /// pairs matched against the prompt text, first match wins.
    prompt_scripts: Vec<(String, Vec<Part>)>,
    /// The parts the last matched prompt script streamed. `transcript` serves
    /// them instead of `parts` once set, so the scripted prompt's own turn
    /// renders consistently through both read paths.
    last_prompt_parts: std::sync::Mutex<Option<Vec<Part>>>,
    /// The message counted `prompt` failures report (see
    /// [`MockBackend::fail_prompts`]); `None` keeps the generic one.
    fail_prompt_message: Option<String>,
    /// Every `prompt` submit's `(message_id, text)`, recorded for the default
    /// transcript: the user messages a real server would have persisted by the
    /// time the Turn reads the turn (ADR-0056). An empty id falls back to the
    /// historical `msg_user`.
    prompts: std::sync::Mutex<Vec<(String, String)>>,
    /// `/restart-runtime`'s pure plan, scripted by [`Self::with_restart`]; the
    /// neutral default is "nothing to restart".
    pub restart_plan: std::sync::Arc<std::sync::Mutex<Option<crate::backend::RestartPlan>>>,
    /// What the scripted restart answers once a confirmed click executes it.
    pub restart_outcome: std::sync::Arc<std::sync::Mutex<Option<crate::backend::RestartOutcome>>>,
    /// How many times `restart_server` was actually executed: a command test
    /// proves the click spawned the restart, not just that it acked.
    pub restart_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl MockBackend {
    pub fn new(parts: Vec<Part>) -> Self {
        Self {
            parts,
            restart_plan: std::sync::Arc::new(std::sync::Mutex::new(None)),
            restart_outcome: std::sync::Arc::new(std::sync::Mutex::new(None)),
            restart_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            permissions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            hang_list_permissions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_list_questions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_transcript: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_session_info: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_session_info_on_call: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_list_sessions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_readiness_probe: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            readiness_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            fail_readiness_probe: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fail_list_permissions: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            list_permission_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            list_question_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_info_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            external_user_message: None,
            external_user_messages: std::collections::HashMap::new(),
            cola_user_messages: std::collections::HashMap::new(),
            cola_user_created: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            external_reply_parts: None,
            external_reply_ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            external_user_created: Arc::new(std::sync::Mutex::new(None)),
            reply_permission_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancel_permission_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            reply_permission_gate: std::sync::Mutex::new(None),
            reply_permission_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            reply_permission_sessions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            interrupt_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            compact_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            release_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            release_idle_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_release_count: std::sync::atomic::AtomicUsize::new(0).into(),
            hang_release: std::sync::atomic::AtomicUsize::new(0).into(),
            replied_permissions: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            reply_permission_not_found: false,
            fail_reply_permission_count: std::sync::atomic::AtomicUsize::new(0).into(),
            fail_reply_question_count: std::sync::atomic::AtomicUsize::new(0).into(),
            reply_question_not_found: false,
            session_titles: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            transcript_scripts: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            transcript_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            session_diff_available: std::sync::atomic::AtomicBool::new(false),
            session_diff: Arc::new(std::sync::Mutex::new(None)),
            session_diff_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_session_diff: std::sync::atomic::AtomicBool::new(false),
            hang_session_diff: std::sync::atomic::AtomicBool::new(false),
            fail_transcripts: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            hang_transcripts: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            fail_transcript_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            questions: Vec::new(),
            auth_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            auth_replies: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            auth_select_failure: Arc::new(tokio::sync::Mutex::new(None)),
            auth_select_fallback: Arc::new(tokio::sync::Mutex::new(None)),
            fail_auth_reply_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            auth_reply_not_found: false,
            hang_list_auth_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_list_auth_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            auth_reply_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            terminal_auth_authenticated: false,
            questions_by_directory: std::collections::HashMap::new(),
            mcp_statuses: None,
            fail_mcp_statuses: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            hang_mcp_statuses: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_list_questions: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reply_question_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            reply_question_keyed_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            reply_question_routes: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            location_reply_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            location_form_retryable_404: std::sync::atomic::AtomicBool::new(false),
            location_form_settled: std::sync::atomic::AtomicBool::new(false),
            replied_questions: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            omitted_questions: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            prompt_error: None,
            steer_started_turn: std::sync::atomic::AtomicBool::new(false).into(),
            steer_refused_no_live_run: std::sync::atomic::AtomicUsize::new(0).into(),
            on_steer: None,
            fail_prompt_count: std::sync::atomic::AtomicUsize::new(0).into(),
            fail_interrupt_count: std::sync::atomic::AtomicUsize::new(0).into(),
            fail_interrupt_message: None,
            prompt_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_files: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_file_parts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_skills: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_models: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_variants: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_agents: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            prompt_message_ids: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            on_prompt: None,
            prompt_gate: None,
            transcript_gate: std::sync::Mutex::new(None),
            transcript_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            model_surface_gate: std::sync::Mutex::new(None),
            next_model_surface_gate: std::sync::Mutex::new(None),
            model_surface_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            switch_model_gate: std::sync::Mutex::new(None),
            switch_model_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_switch: std::sync::atomic::AtomicUsize::new(0),
            hang_session_selection: std::sync::atomic::AtomicUsize::new(0),
            hang_after_apply: std::sync::atomic::AtomicUsize::new(0),
            after_switch_selection: std::sync::Mutex::new(None),
            create_session_gate: std::sync::Mutex::new(None),
            create_session_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_id: "ses_test".into(),
            created_session_dirs: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_create_session_count: std::sync::atomic::AtomicUsize::new(0).into(),
            stale_session_404: false,
            session_parents: std::collections::HashMap::new(),
            fail_session_info_count: std::sync::atomic::AtomicUsize::new(0).into(),
            session_list: Vec::new(),
            session_infos: std::collections::HashMap::new(),
            session_info_required_directories: std::collections::HashMap::new(),
            session_list_truncated: false,
            session_directories: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pending_session_moves: Arc::new(std::sync::Mutex::new(Vec::new())),
            event_stream_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            update_title_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_title_patch: false,
            list_sessions_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            readiness_probe_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_list_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            agents: Vec::new(),
            skills: Vec::new(),
            list_skills_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            list_skills_directories: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            serverless: false,
            attachment: None,
            attachment_error: None,
            client_report: None,
            turn_probe: None,
            turn_probe_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            ensure_attached_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            provider_models: Vec::new(),
            model_surface_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            model_surface: None,
            default_model: None,
            provider_navigation: true,
            next_turn_pending: false,
            tracks_thread_provider: false,
            known_thread_provider: None,
            configured_providers: std::collections::HashMap::new(),
            provider_fact_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            provider_fact_generation_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            provider_generation_change_after_snapshot: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            pending_selections: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            applied_efforts: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            pending_error: Arc::new(tokio::sync::Mutex::new(None)),
            created_session_models: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            context_window: Some(100_000),
            context_window_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_model: None,
            session_last_run_models: std::collections::HashMap::new(),
            session_last_run_model_error: None,
            session_selections: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            durable_selection: false,
            session_selection_error: None,
            reuse_continues_an_admitted_turn: true,
            pending_request_recovery: crate::backend::PendingRequestRecovery::ServerListed,
            pending_recovery_permissions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            pending_recovery_questions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            recovered_questions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            recover_pending_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            pending_recovery_unsettled: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            rekey_pending_misses: std::sync::atomic::AtomicBool::new(false),
            resume_supported: false,
            background_supported: false,
            background_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            resume_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            recovery_ops: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_resume_count: std::sync::atomic::AtomicUsize::new(0).into(),
            fail_resume_message: None,
            switch_model_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            switch_agent_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            switch_error: None,
            session_statuses: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            session_status_reads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            task_runtime: Arc::new(std::sync::Mutex::new(crate::backend::TaskRuntime::default())),
            capabilities: crate::backend::AgentCapabilities::full(),
            session_capabilities: std::collections::HashMap::new(),
            hang_session_capabilities: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            thread_settings: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            hang_thread_settings: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            session_config_options: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            set_config_option_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_session_config_options: Arc::new(tokio::sync::Mutex::new(None)),
            fail_model_surface: Arc::new(tokio::sync::Mutex::new(None)),
            fail_agent_read: Arc::new(tokio::sync::Mutex::new(None)),
            session_supports_settings_gate: Arc::new(std::sync::Mutex::new(None)),
            session_supports_settings_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail_set_config_option: Arc::new(tokio::sync::Mutex::new(None)),
            hang_set_config_option: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            set_config_option_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            set_config_option_result: Arc::new(tokio::sync::Mutex::new(None)),
            thread_settings_delay: Arc::new(std::sync::Mutex::new(None)),
            thread_settings_read_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            thread_settings_update_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            authored_message_ids: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            task_runtime_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_task_runtime_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_task_runtime: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            child_evidence: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            child_evidence_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_child_evidence_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_child_evidence: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            shell_outputs: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            shell_output_calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_shell_output_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hang_shell_output: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            overlay: crate::bridge::tasks::TasksHandle::new(),
            session_status_error: None,
            session_status_fails: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            status_gate: std::sync::Mutex::new(None),
            status_gate_entered: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            growing_transcript: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            growing_transcript_reads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            delay_reads_with_tail: std::sync::Mutex::new(None),
            on_transcript_read: std::sync::Mutex::new(None),
            status_busy_once: std::sync::atomic::AtomicBool::new(false),
            status_idle_then_busy_once: std::sync::atomic::AtomicBool::new(false),
            status_busy_after_idle: std::sync::atomic::AtomicBool::new(false),
            hang_status_after_first: std::sync::atomic::AtomicBool::new(false),
            hang_status_next: std::sync::atomic::AtomicBool::new(false),
            prompt_scripts: Vec::new(),
            last_prompt_parts: std::sync::Mutex::new(None),
            fail_prompt_message: None,
            prompts: std::sync::Mutex::new(Vec::new()),
        }
    }

    // ===== Scenario vocabulary =====
    //
    // The methods below script the common flows without the test reaching into
    // the fields above: "given a prompt, stream these parts / ask these
    // permissions / fail this call". Fields stay public for the exotic axes;
    // these are the front door for the flows tests actually build.

    /// Scenario: the shared store holds exactly `sessions` (drives `/switch`,
    /// `/dir` and the external poller's discovery).
    pub(crate) fn given_sessions(
        &mut self,
        sessions: Vec<crate::backend::types::SessionListInfo>,
    ) -> &mut Self {
        self.session_list = sessions;
        self
    }

    /// Scenario: the shared store holds `sessions` but the read hit its page
    /// cap (the list is truncated).
    pub(crate) fn given_truncated_sessions(
        &mut self,
        sessions: Vec<crate::backend::types::SessionListInfo>,
    ) -> &mut Self {
        self.session_list = sessions;
        self.session_list_truncated = true;
        self
    }

    /// Scenario: `session_info` serves this row for an exact-id read (e.g. a
    /// session outside a truncated full list).
    pub(crate) fn given_session_info(&mut self, info: crate::backend::types::SessionListInfo) -> &mut Self {
        self.session_infos.insert(info.id.clone(), info);
        self
    }

    /// Scenario: an exact-id `session_info` read for `session_id` succeeds only
    /// with this directory scope (models V1's instance routing).
    pub(crate) fn requiring_session_info_directory(
        &mut self,
        session_id: &str,
        directory: &str,
    ) -> &mut Self {
        self.session_info_required_directories
            .insert(session_id.to_string(), directory.to_string());
        self
    }

    /// Scenario: `session_info` reports `directory` for `session_id`.
    pub(crate) fn with_session_directory(&mut self, session_id: &str, directory: &str) -> &mut Self {
        self.session_directories
            .lock()
            .expect("session directories lock")
            .insert(session_id.to_string(), directory.to_string());
        self
    }

    /// Queue one `session.moved` event for the next Session Sync pass.
    pub(crate) fn push_session_move(&self, session_id: &str, directory: &str) {
        self.pending_session_moves
            .lock()
            .expect("pending moves lock")
            .push((session_id.to_string(), directory.to_string()));
    }

    /// Scenario: `request` is pending on the server (appends to the pending
    /// list `list_permissions` serves).
    pub(crate) fn ask_permission(&mut self, request: crate::backend::types::PermissionRequest) -> &mut Self {
        // Mutate through the lock, not `Arc::get_mut`: a test may hold a clone
        // of the pending list (five do) and still script a later request. The
        // setup phase is single-threaded, so the lock must be free.
        self.permissions
            .try_lock()
            .expect("the permission list is not contended during setup")
            .push(request);
        self
    }

    /// Scenario: exactly these permissions are pending.
    pub(crate) fn ask_permissions(
        &mut self,
        requests: Vec<crate::backend::types::PermissionRequest>,
    ) -> &mut Self {
        // See `ask_permission`: cloning the Arc must not make a later setup
        // mutation panic.
        *self
            .permissions
            .try_lock()
            .expect("the permission list is not contended during setup") = requests;
        self
    }

    /// Scenario: `request` is pending on the server (appends to the pending
    /// list `list_questions` serves).
    pub(crate) fn ask_question(&mut self, request: crate::backend::types::QuestionRequest) -> &mut Self {
        self.questions.push(request);
        self
    }

    /// Scenario: exactly these questions are pending.
    pub(crate) fn ask_questions(
        &mut self,
        requests: Vec<crate::backend::types::QuestionRequest>,
    ) -> &mut Self {
        self.questions = requests;
        self
    }

    /// Scenario: `request` is pending in `directory` only — the location-scoped
    /// shape a Location Form is listed in. Other directories keep their own
    /// override (or the default `questions` list).
    pub(crate) fn ask_question_in(
        &mut self,
        directory: &str,
        request: crate::backend::types::QuestionRequest,
    ) -> &mut Self {
        self.questions_by_directory
            .entry(directory.to_string())
            .or_default()
            .push(request);
        self
    }

    /// Scenario: the client has the `/mcp` pull surface and serves `statuses`
    /// for `directory` (a directory with no script sees the default-location
    /// list). Without this call the mock has no MCP surface — V1/Codex's
    /// not-applicable default.
    pub(crate) fn with_mcp_statuses_in(
        &mut self,
        directory: &str,
        statuses: Vec<crate::backend::types::McpServerStatus>,
    ) -> &mut Self {
        self.mcp_statuses
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(directory.to_string(), statuses);
        self
    }

    /// Scenario: the addressed Location Form reply/cancel hits the V2 wire's
    /// `FormNotFoundError` (404), which the adapter maps to a RETRYABLE error
    /// (never `NotFound`): the card/surface/record must survive.
    pub(crate) fn location_form_reply_404_retryable(&mut self) -> &mut Self {
        self.location_form_retryable_404
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the addressed Location Form was already settled (409) — the
    /// benign handled path.
    pub(crate) fn location_form_already_settled(&mut self) -> &mut Self {
        self.location_form_settled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: every `prompt` fails with `message`.
    pub(crate) fn fail_prompt(&mut self, message: &str) -> &mut Self {
        self.prompt_error = Some(message.to_string());
        self
    }

    /// Scenario: the next `count` `prompt` calls fail with `message`; the
    /// scripted failure is consumed, so later prompts succeed.
    pub(crate) fn fail_prompts(&mut self, count: usize, message: &str) -> &mut Self {
        self.fail_prompt_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self.fail_prompt_message = Some(message.to_string());
        self
    }

    /// Scenario: the next `steer` submits and reports
    /// [`crate::backend::SteerOutcome::StartedTurn`] — an adapter breaking the
    /// merge-only contract, which the bridge must treat as unconfirmed.
    pub(crate) fn report_started_turn_once(&mut self) -> &mut Self {
        self.steer_started_turn
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `steer` reports
    /// [`crate::backend::SteerOutcome::RefusedNoLiveRun`] **without submitting
    /// anything** — the typed refusal the handshake re-routes (#1086).
    pub(crate) fn refuse_steer_no_live_run_once(&mut self) -> &mut Self {
        self.refuse_steer_no_live_run(1)
    }

    /// Scenario: the next `times` `steer` calls report the typed refusal
    /// (#1086, ADR-0113). The handshake retries a merge only while a writer
    /// holds the guard, so a lease-only holder sees exactly one attempt.
    pub(crate) fn refuse_steer_no_live_run(&mut self, times: usize) -> &mut Self {
        self.steer_refused_no_live_run
            .store(times, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Run `hook` at the top of every `steer`, before any outcome.
    pub(crate) fn on_steer(&mut self, hook: impl Fn() + Send + Sync + 'static) -> &mut Self {
        self.on_steer = Some(Box::new(hook));
        self
    }

    /// Scenario: the next `count` `interrupt` calls fail with `message`; the
    /// scripted failure is consumed, so a later `/stop` succeeds (the `/stop`
    /// rollback path, #394).
    pub(crate) fn fail_interrupts(&mut self, count: usize, message: &str) -> &mut Self {
        self.fail_interrupt_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self.fail_interrupt_message = Some(message.to_string());
        self
    }

    /// Scenario: the mock speaks a generation with the resume endpoint (V2) —
    /// the 重新发起 action then interrupts and resumes instead of degrading to
    /// a new Turn.
    pub(crate) fn with_resume_supported(&mut self, supported: bool) -> &mut Self {
        self.resume_supported = supported;
        self
    }

    /// Scenario: the mock speaks a generation with the background endpoint
    /// (V2) — `/background` then issues its write instead of answering 不可用.
    pub(crate) fn with_background_supported(&mut self, supported: bool) -> &mut Self {
        self.background_supported = supported;
        self
    }

    /// Scenario: the next `count` `resume` calls fail with `message`; the
    /// scripted failure is consumed, so a later press succeeds.
    pub(crate) fn fail_resumes(&mut self, count: usize, message: &str) -> &mut Self {
        self.fail_resume_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self.fail_resume_message = Some(message.to_string());
        self
    }

    /// Scenario: `prompt` streams `parts` when the prompt text contains
    /// `needle` (first match wins; `""` matches any prompt).
    pub(crate) fn given_prompt(&mut self, needle: &str, parts: Vec<Part>) -> &mut Self {
        self.prompt_scripts.push((needle.to_string(), parts));
        self
    }

    /// Scenario: `list_models` serves `models`.
    pub(crate) fn with_models(&mut self, models: Vec<crate::backend::types::ProviderModels>) -> &mut Self {
        self.provider_models = models;
        self
    }

    /// Scenario: `/restart-runtime` reads `plan`, and a confirmed click's
    /// execution answers `outcome` (ADR-0128).
    pub(crate) fn with_restart(
        &mut self,
        plan: crate::backend::RestartPlan,
        outcome: crate::backend::RestartOutcome,
    ) -> &mut Self {
        *self.restart_plan.lock().unwrap() = Some(plan);
        *self.restart_outcome.lock().unwrap() = Some(outcome);
        self
    }

    /// Scenario: `model_surface` serves `surface` verbatim, whatever its
    /// scopes — a client shape other than OpenCode's provider tree.
    pub(crate) fn with_model_surface(&mut self, surface: crate::backend::types::ModelSurface) -> &mut Self {
        self.model_surface = Some(surface);
        self
    }

    /// Scenario: the client is Codex-shaped — it owns a one-shot next-turn
    /// pending *and* tracks a thread-level provider fact.
    pub(crate) fn with_codex_capabilities(&mut self) -> &mut Self {
        self.next_turn_pending = true;
        self.tracks_thread_provider = true;
        self.provider_navigation = false;
        self.provider_fact_generation
            .store(1, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the client's cache-only thread provider fact.
    pub(crate) fn with_known_thread_provider(&mut self, provider: Option<&str>) -> &mut Self {
        self.known_thread_provider = provider.map(str::to_string);
        self
    }

    /// Scenario: the client's cache-only configured provider fact for exactly
    /// `directory`.
    pub(crate) fn with_configured_provider(&mut self, directory: &str, provider: &str) -> &mut Self {
        self.configured_providers
            .insert(directory.to_string(), provider.to_string());
        self
    }

    /// Deterministically race a provider snapshot against replacement: the
    /// selected read returns its old generation, then advances the current one
    /// before the caller continues.
    pub(crate) fn change_provider_generation_after_snapshot(&mut self, read: usize) -> &mut Self {
        self.provider_fact_generation_reads
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.provider_generation_change_after_snapshot
            .store(read, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the client answers `id` as cola-authored through the
    /// authorship seam (a client that assigns its own ids, ADR-0090).
    pub(crate) fn with_authored_id(&mut self, id: &str) -> &mut Self {
        self.authored_message_ids
            .lock()
            .expect("authored ids")
            .insert(id.to_string());
        self
    }

    /// Hold every `create_session` call until the returned semaphore is
    /// released, counting the calls that reached the gate. Lets a test interleave
    /// a pair write with a materialisation (issue #910).
    pub(crate) fn hold_create_session(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.create_session_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Scenario: `list_agents` serves `agents`.
    pub(crate) fn with_agents(&mut self, agents: Vec<crate::backend::types::AgentInfo>) -> &mut Self {
        self.agents = agents;
        self
    }

    /// Scenario: the Session exposes these generic Session Config Options
    /// (`/settings` and the Session Card summary).
    pub(crate) fn with_session_config_options(
        &mut self,
        session_id: &str,
        options: Vec<crate::backend::types::SessionConfigOption>,
    ) -> &mut Self {
        self.session_config_options
            .try_lock()
            .expect("with_session_config_options before the app is built")
            .insert(session_id.to_string(), options);
        self
    }

    /// Scenario: `list_skills` serves `skills` (the `/skill` picker and the
    /// `/skill <id>` resolution, spec #652, ticket #656).
    pub(crate) fn with_skills(&mut self, skills: Vec<crate::backend::SkillInfo>) -> &mut Self {
        self.skills = skills;
        self
    }

    /// Scenario: `configured_default_model` serves `model`.
    pub(crate) fn with_default_model(&mut self, model: crate::backend::types::ModelInfo) -> &mut Self {
        self.default_model = Some(model);
        self
    }

    /// Scenario: the server records `model` for the session (`session_info`).
    pub(crate) fn with_session_model(&mut self, model: crate::backend::types::SessionModel) -> &mut Self {
        self.session_model = Some(model);
        self
    }

    /// Scenario: the newest assistant message of `session_id` ran `model`
    /// (`session_last_run_model`). Turns the mock into the durable-selection
    /// generation (V2 semantics): only a durable ladder reads this rung.
    pub(crate) fn with_session_last_run_model(
        &mut self,
        session_id: &str,
        model: crate::backend::types::ModelInfo,
    ) -> &mut Self {
        self.durable_selection = true;
        self.session_last_run_models.insert(session_id.to_string(), model);
        self
    }

    /// Scenario: the last-run model read fails with `message` (a transient V2
    /// failure) — the ladder must degrade to "no current model", never guess.
    pub(crate) fn fail_session_last_run_model(&mut self, message: &str) -> &mut Self {
        self.session_last_run_model_error = Some(message.to_string());
        self
    }

    /// Scenario: the session has `selection` durably (V2's session-scoped
    /// switches) — what `session_selection` serves before any pick. Turns the
    /// mock into the durable-selection generation (V2 semantics).
    pub(crate) fn with_session_selection(
        &mut self,
        session_id: &str,
        selection: crate::backend::types::SessionSelection,
    ) -> &mut Self {
        self.durable_selection = true;
        self.session_selections
            .try_lock()
            .expect("with_session_selection before the app is built")
            .insert(session_id.to_string(), selection);
        self
    }

    /// Scenario: both session switches fail with `message` (a V2 server that
    /// rejects the switch) — the pick must not be mirrored.
    pub(crate) fn fail_session_switch(&mut self, message: &str) -> &mut Self {
        self.switch_error = Some(message.to_string());
        self
    }

    /// Scenario: the durable selection read fails with `message` (a transient
    /// V2 failure) — a pick that needs the session's own selection must not
    /// pretend the generation has none.
    pub(crate) fn fail_session_selection(&mut self, message: &str) -> &mut Self {
        self.session_selection_error = Some(message.to_string());
        self
    }

    /// Scenario: `create_session` returns `id`.
    pub(crate) fn with_session_id(&mut self, id: &str) -> &mut Self {
        self.session_id = id.to_string();
        self
    }

    /// Scenario: `transcript` serves `snapshots` for `session_id`, one per
    /// call (the last repeating) — the neutral view of that session's history.
    /// Sessions without a script keep the default shape.
    pub(crate) fn given_transcript(
        &mut self,
        session_id: &str,
        snapshots: Vec<SessionTranscript>,
    ) -> &mut Self {
        self.transcript_scripts
            .try_lock()
            .expect("given_transcript before the app is built")
            .insert(session_id.to_string(), snapshots);
        self
    }

    /// Scenario: `session_capabilities` serves `capabilities` for
    /// `session_id` (issue #1440). Without this the mock answers `None` — the
    /// OpenCode shape, no session-scoped capability read.
    pub(crate) fn given_session_capabilities(
        &mut self,
        session_id: &str,
        capabilities: crate::backend::types::SessionCapabilities,
    ) -> &mut Self {
        self.session_capabilities
            .insert(session_id.to_string(), capabilities);
        self
    }

    /// Scenario: `thread_settings` serves `settings` for `session_id`
    /// (ADR-0142). Without this the mock answers `None` — the OpenCode shape.
    pub(crate) fn given_thread_settings(
        &mut self,
        session_id: &str,
        settings: crate::backend::types::ThreadSettings,
    ) -> &mut Self {
        self.thread_settings
            .try_lock()
            .expect("given_thread_settings before the app is built")
            .insert(session_id.to_string(), settings);
        self
    }

    /// Scenario: the backend serves the V2 session diff endpoint, answering
    /// `diff` for every read (#799, #801). Without this the mock keeps V1's
    /// `Ok(None)` — no Turn Diff on either surface (ADR-0087).
    pub(crate) fn given_session_diff(&mut self, diff: crate::backend::TurnDiff) -> &mut Self {
        *self
            .session_diff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(diff);
        self.session_diff_available
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// [`given_transcript`] after the app is built (through the `Arc` the app
    /// holds): script a session the pass must be able to read — a second
    /// mapped session whose reads are a test's proof-of-pass, or a session
    /// whose read changes mid-life.
    pub(crate) async fn given_transcript_after_build(
        &self,
        session_id: &str,
        snapshots: Vec<SessionTranscript>,
    ) {
        self.transcript_scripts
            .lock()
            .await
            .insert(session_id.to_string(), snapshots);
    }

    /// Scenario: `transcript` for `session_id` fails with a 500 — the child
    /// read a ledger row's activity gather must survive (spec #501): a failed
    /// gather leaves the row's last successful fragment in place, its age
    /// still growing. Armable mid-life (`&self`), and reversible:
    /// [`Self::heal_transcript`] clears it.
    pub(crate) async fn fail_transcript_for(&self, session_id: &str) {
        self.fail_transcripts.lock().await.insert(session_id.to_string());
    }

    /// [`Self::fail_transcript_for`]'s reversal: the session's reads serve its
    /// script again.
    pub(crate) async fn heal_transcript(&self, session_id: &str) {
        self.fail_transcripts.lock().await.remove(session_id);
    }

    /// Scenario: `transcript` for `session_id` never resolves — a half-open
    /// read (a wedged child session in the liveness gather, #457). Every
    /// caller must bound the read; the parked future is dropped when it does.
    /// Reversible via [`Self::release_transcript_for`].
    pub(crate) async fn hang_transcript_for(&self, session_id: &str) {
        self.hang_transcripts.lock().await.insert(session_id.to_string());
    }

    /// [`Self::hang_transcript_for`]'s reversal: the session's reads serve
    /// their script again (a previously parked future stays dropped).
    pub(crate) async fn release_transcript_for(&self, session_id: &str) {
        self.hang_transcripts.lock().await.remove(session_id);
    }

    /// Scenario: the next `count` `transcript` reads fail with a 500 (later
    /// reads serve normally) — one arm of a caller that must degrade without
    /// failing the whole turn.
    pub(crate) fn fail_transcript_reads(&self, count: usize) -> &Self {
        self.fail_transcript_reads
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: hold every `prompt` until the returned semaphore is released
    /// — the test can keep a turn in flight and interleave state through the
    /// normal seams.
    pub(crate) fn hold_prompts(&mut self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.prompt_gate = Some(Arc::clone(&gate));
        gate
    }

    /// Hold **only the next** `session_status` read until the returned
    /// semaphore is released, counting it in [`Self::status_gate_entered`]. The
    /// parking point is the routing read (ADR-0113): a test leases the guard
    /// there and releases the read, so the router decides a Turn and the
    /// admission refuses it — the exact window the handshake re-routes.
    pub(crate) fn hold_next_status_read(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.status_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Scenario: hold every `transcript` read until the returned semaphore is
    /// released, counting reads that reached the gate in
    /// [`Self::transcript_gate_entered`]. Armable through `&self` after the
    /// app is built, so a test can park the follow's next read (already past
    /// its tick's marker check) and inject a `/stop` before releasing it
    /// (#394).
    pub(crate) fn hold_transcripts(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.transcript_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Hold every `model_surface` call until the returned semaphore is released,
    /// counting the calls that reached the gate. Lets a test park the variant
    /// lookup a pick makes and change the store underneath it (issue #910).
    pub(crate) fn hold_model_surface(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.model_surface_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Hold **only the next** `model_surface` call. A concurrent second call
    /// proceeds, so a test can let a newer pick finish while an older one's
    /// catalog lookup is parked.
    pub(crate) fn hold_next_model_surface(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.next_model_surface_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Hold every `reply_permission` call until the returned semaphore is
    /// released, counting those that reached the gate. Lets a test park the
    /// `/autoaccept` approval sweep after its settings snapshot (issue #910).
    pub(crate) fn hold_reply_permission(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.reply_permission_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Scenario: the next `session_selection` read never answers (the initial
    /// read of a durable pick), so nothing about the previous state is known.
    pub(crate) fn hang_next_session_selection(&self) -> &Self {
        self.hang_session_selection
            .store(1, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `switch_session_model` **applies** the change and then
    /// never answers — the response was lost (issue #910).
    pub(crate) fn hang_after_apply(&self) -> &Self {
        self.hang_after_apply
            .store(1, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the applied-then-lost switch is followed by another client
    /// moving the selection to `model`, so the reconcile cannot attribute the
    /// server state to either the attempt or the previous selection.
    pub(crate) fn then_the_selection_becomes(&self, model: crate::backend::types::ModelInfo) -> &Self {
        *self
            .after_switch_selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(model);
        self
    }

    /// Scenario: the next `switch_session_model` call never answers — the
    /// request is accepted and the server goes silent (issue #910).
    pub(crate) fn hang_next_switch(&self) -> &Self {
        self.hang_switch.store(1, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Hold every durable `switch_session_model` call until the returned
    /// semaphore is released, counting the calls that reached the gate. Lets a
    /// test prove the pick is parked in a backend RPC while the session gate is
    /// free (issue #910).
    pub(crate) fn hold_session_switch(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.switch_model_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    /// Scenario: the addressed permission was resolved elsewhere — a reply
    /// reports it gone (404) instead of succeeding.
    pub(crate) fn permission_resolved_elsewhere(&mut self) -> &mut Self {
        self.reply_permission_not_found = true;
        self
    }

    /// Scenario: the addressed question was resolved elsewhere — a reply
    /// reports it gone (404) instead of succeeding.
    pub(crate) fn question_resolved_elsewhere(&mut self) -> &mut Self {
        self.reply_question_not_found = true;
        self
    }

    /// Scenario: the next `times` question replies fail like a dropped
    /// connection — the request stays pending, so the click can be retried.
    pub(crate) fn fail_next_question_reply(&mut self, times: usize) -> &mut Self {
        self.fail_reply_question_count
            .store(times, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: another client already resolved `request_id` — the server
    /// filters it out of the pending list, like a replied request. Usable
    /// mid-lifecycle (through the `Arc` the app holds).
    pub(crate) async fn permission_resolved_by_another(&self, request_id: &str) {
        self.replied_permissions
            .lock()
            .await
            .insert(request_id.to_string());
    }

    /// Scenario: another client already resolved `question_id` — the server
    /// filters it out of the pending list.
    pub(crate) async fn question_resolved_by_another(&self, question_id: &str) {
        self.replied_questions
            .lock()
            .await
            .insert(question_id.to_string());
    }

    /// Scenario: one complete listing transiently omits `question_id` while the
    /// request is still pending upstream. Reversible with
    /// [`Self::restore_question_to_list`], so this models a sweep omission
    /// rather than another client's resolution.
    pub(crate) async fn omit_question_from_list(&self, question_id: &str) {
        self.omitted_questions
            .lock()
            .await
            .insert(question_id.to_string());
    }

    /// Scenario: the next listing includes `question_id` again.
    pub(crate) async fn restore_question_to_list(&self, question_id: &str) {
        self.omitted_questions.lock().await.remove(question_id);
    }

    /// Scenario: the external message's server timestamp (captured on first
    /// read otherwise) — lets a test place it in the past.
    pub(crate) fn external_message_created_at(&self, ms: i64) -> &Self {
        *self.external_user_created.lock().unwrap() = Some(ms);
        self
    }

    /// Scenario: another client (e.g. OpenChamber) posts `text` into the
    /// session; the external poller sees it as a new user message.
    pub(crate) fn external_message(&mut self, text: &str) -> &mut Self {
        self.external_user_message = Some(text.to_string());
        self
    }

    /// Scenario: another client posts `text` into a SPECIFIC session (takes
    /// precedence over [`external_message`] for that session).
    pub(crate) fn external_message_for(&mut self, session_id: &str, text: &str) -> &mut Self {
        self.external_user_messages
            .insert(session_id.to_string(), text.to_string());
        self
    }

    /// Scenario: cola's OWN prompt persisted on the store with a `msg_cola_`
    /// id (ADR-0026) — e.g. after a server died mid-turn and healed. The
    /// poller must recognise it as cola-authored, never as external traffic.
    pub(crate) fn cola_message(&mut self, session_id: &str, text: &str) -> &mut Self {
        self.cola_user_messages
            .insert(session_id.to_string(), text.to_string());
        self
    }

    /// Scenario: the next `count` `reply_permission` calls fail with a genuine
    /// (non-404) error — the in-flight guard must roll back so the user can
    /// retry.
    pub(crate) fn fail_permission_replies(&self, count: usize) -> &Self {
        self.fail_reply_permission_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` `session_info` calls fail — the parent-chain
    /// walk returns "unknown" instead of a definite answer.
    pub(crate) fn fail_session_infos(&self, count: usize) -> &Self {
        self.fail_session_info_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: run `hook` inside `prompt` just before it succeeds — lets a
    /// test mutate the session's working tree mid-turn (e.g. switch branches
    /// or leave an uncommitted file) to exercise the Turn Footer's turn-end
    /// refresh (ADR-0019).
    pub(crate) fn on_prompt(&mut self, hook: impl Fn() + Send + Sync + 'static) -> &mut Self {
        self.on_prompt = Some(Box::new(hook));
        self
    }

    /// Scenario: the server's live status for `session_id` (`None` = an
    /// unrecognised status type; an absent entry means idle).
    pub(crate) fn with_session_status(
        &mut self,
        session_id: &str,
        status: Option<crate::backend::types::SessionStatus>,
    ) -> &mut Self {
        self.session_statuses
            .try_lock()
            .expect("with_session_status before the app is built")
            .insert(session_id.to_string(), status);
        self
    }

    /// Scenario: update the server's live status for `session_id` AFTER the
    /// app is built — e.g. a session that was Busy during the drain goes Idle
    /// while the out-of-turn follow watches it (#284).
    pub(crate) async fn set_session_status(
        &self,
        session_id: &str,
        status: Option<crate::backend::types::SessionStatus>,
    ) {
        self.session_statuses
            .lock()
            .await
            .insert(session_id.to_string(), status);
    }

    /// Scenario: a client with no Background Task surface (spec #860, #880):
    /// the card renders no ledger and the Bridge spends no runtime read, even
    /// when a scripted transcript carries task facts.
    pub(crate) fn without_task_surface(&mut self) -> &mut Self {
        self.capabilities.background_runs = false;
        self.capabilities.child_evidence = false;
        self
    }

    /// Scenario: a **child-only** client (Codex, spec #1057's P4) — no
    /// Background Task surface, but live runs reported through child threads.
    /// The ledger and the runtime reconciliation gate on `reports_live_runs`,
    /// so they still run.
    pub(crate) fn with_child_only_runs(&mut self) -> &mut Self {
        self.capabilities.background_runs = false;
        self.capabilities.child_evidence = true;
        self
    }

    /// Scenario: the server's title for `session_id` (the render poll's
    /// subtitle source, `session_info`).
    pub(crate) fn with_session_title(&mut self, session_id: &str, title: &str) -> &mut Self {
        self.session_titles
            .lock()
            .unwrap()
            .insert(session_id.to_string(), title.to_string());
        self
    }

    /// Scenario: the next `count` `list_permissions` calls hang forever (a
    /// request stuck on a half-open connection); later polls serve normally.
    pub(crate) fn hang_permission_lists(&self, count: usize) -> &Self {
        self.hang_list_permissions
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` `list_questions` calls hang forever.
    pub(crate) fn hang_question_lists(&self, count: usize) -> &Self {
        self.hang_list_questions
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` per-session transcript reads hang forever
    /// (a wedged per-session read).
    pub(crate) fn hang_transcript_reads(&self, count: usize) -> &Self {
        self.hang_transcript
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` runtime verdict reads hang forever (a wedged
    /// runtime registry, #589) — the caller's own request bound must abandon
    /// the read and change nothing.
    pub(crate) fn hang_task_runtime_reads(&self, count: usize) -> &Self {
        self.hang_task_runtime
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` child-evidence reads hang forever (a wedged
    /// child read). The cycle's one read budget must abandon the read and skip
    /// its later reads — not stack another full timeout per suspect (spec
    /// #588, review PR #595).
    pub(crate) fn hang_child_evidence_reads(&self, count: usize) -> &Self {
        self.hang_child_evidence
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` shell-output reads hang forever (a wedged
    /// capture). The cycle's one read budget must abandon the read and skip
    /// its later window reads — not stack another full timeout per shell
    /// (spec #588, review PR #595).
    pub(crate) fn hang_shell_output_reads(&self, count: usize) -> &Self {
        self.hang_shell_output
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` runtime verdict reads fail with a 500 (a
    /// flaky runtime, #589) — the shared reconcile must leave the transcript
    /// exactly as read and retry after its interval.
    pub(crate) fn fail_task_runtime_reads(&self, count: usize) -> &Self {
        self.fail_task_runtime_reads
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: script one child session's newest-assistant evidence (#591,
    /// issue #464) — the read the shared reconcile spends on a suspect it
    /// cannot confirm as running.
    pub(crate) async fn with_child_evidence(&self, child_id: &str, evidence: ChildEvidence) -> &Self {
        self.child_evidence
            .lock()
            .await
            .insert(child_id.to_string(), evidence);
        self
    }

    /// Scenario: the next `count` `session_info` calls hang forever (a wedged
    /// subtitle fetch on a freshly spawned server).
    pub(crate) fn hang_session_info_reads(&self, count: usize) -> &Self {
        self.hang_session_info
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the **nth** (1-based) `session_info` call hangs forever, after
    /// the earlier calls serve normally — lets a test leave the auto-accept
    /// walk healthy and park only the common target walk. `0` disables it.
    pub(crate) fn hang_session_info_on_call(&self, call: usize) -> &Self {
        self.hang_session_info_on_call
            .store(call, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` `list_sessions` calls hang forever.
    pub(crate) fn hang_session_lists(&self, count: usize) -> &Self {
        self.hang_list_sessions
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the next `count` `readiness_probe` calls hang forever (the
    /// Lazy Start readiness probe's wedged startup window).
    pub(crate) fn hang_readiness_probes(&self, count: usize) -> &Self {
        self.hang_readiness_probe
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: every `readiness_probe` takes `delay` to answer (a slow but
    /// live cold start).
    pub(crate) fn delay_readiness_probes(&self, delay: std::time::Duration) -> &Self {
        self.readiness_probe_delay_ms
            .store(delay.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: every `readiness_probe` fails with a transport error.
    pub(crate) fn fail_readiness_probes(&self) -> &Self {
        self.fail_readiness_probe
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the FIRST `session_status` read reports Busy, later reads
    /// serve the map (the ADR-0028 busy→idle race).
    pub(crate) fn busy_then_idle_once(&self) -> &Self {
        self.status_busy_once
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the gather's `session_status` reads Idle, the follow's arm-time
    /// read sees Busy (the run started in between), later reads serve the map.
    pub(crate) fn idle_then_busy_once(&self) -> &Self {
        self.status_idle_then_busy_once
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the first `session_status` read serves, the next hangs
    /// forever (the gather succeeds, the follow prepare stalls).
    pub(crate) fn hang_second_session_status(&self) -> &Self {
        self.hang_status_after_first
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: the model answers the external message with `parts`. Returns
    /// the gate the test flips once the notification card has been sent.
    pub(crate) fn external_reply(&mut self, parts: Vec<Part>) -> Arc<std::sync::atomic::AtomicBool> {
        self.external_reply_parts = Some(parts);
        Arc::clone(&self.external_reply_ready)
    }

    /// Scenario: `child` is a sub-task session whose parent is `parent`
    /// (`session_info` serves the parent chain).
    pub(crate) fn with_session_parent(&mut self, child: &str, parent: &str) -> &mut Self {
        self.session_parents.insert(child.to_string(), parent.to_string());
        self
    }

    /// Scenario: the mapped session no longer exists on the server — `prompt`
    /// 404s for any session other than the one `create_session` returns.
    pub(crate) fn stale_session_mapping(&mut self) -> &mut Self {
        self.stale_session_404 = true;
        self
    }

    /// Scenario: the next `count` `create_session` calls fail (materialisation
    /// must keep the pending and retry on the next message).
    pub(crate) fn fail_create_sessions(&mut self, count: usize) -> &mut Self {
        self.fail_create_session_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
        self
    }

    /// Scenario: `update_session_title` fails (materialisation must keep the
    /// created session and warn).
    pub(crate) fn title_patch_fails(&mut self) -> &mut Self {
        self.fail_title_patch = true;
        self
    }

    /// Scenario: `session_status` fails with `message` (the caller must not
    /// guess a status).
    pub(crate) fn status_read_fails(&mut self, message: &str) -> &mut Self {
        self.session_status_error = Some(message.to_string());
        self
    }

    /// Shared recording/error policy for the question reply endpoints: record
    /// the call (positional for the click assertions, keyed for the form-model
    /// assertions), honor a scripted 404, then mark the request replied (like
    /// the real server drops a replied request from the pending list).
    async fn record_question_reply(
        &self,
        request_id: &str,
        answers: Vec<Vec<String>>,
        keyed: Vec<crate::backend::types::FormAnswer>,
    ) -> crate::error::Result<()> {
        self.reply_question_calls
            .lock()
            .await
            .push((request_id.to_string(), answers));
        self.reply_question_keyed_calls
            .lock()
            .await
            .push((request_id.to_string(), keyed));
        if self.reply_question_not_found {
            return Err(crate::error::BridgeError::NotFound(format!(
                "question {request_id}"
            )));
        }
        self.replied_questions.lock().await.insert(request_id.to_string());
        Ok(())
    }
    /// The location reply/cancel outcome both mock methods share.
    async fn location_form_outcome(
        retryable_404: bool,
        settled: bool,
        request_id: &str,
        replied: &tokio::sync::Mutex<std::collections::HashSet<String>>,
    ) -> crate::error::Result<()> {
        if retryable_404 {
            // The adapter's Location mapping: a 404 is an ordinary error (the
            // wire cannot distinguish a wrong location from a cancelled pooled
            // loser), NOT `NotFound`.
            return Err(crate::error::BridgeError::OpenCode(format!(
                "form reply {request_id} failed: HTTP 404 — FormNotFoundError"
            )));
        }
        if settled {
            return Err(crate::error::BridgeError::NotFound(format!("form {request_id}")));
        }
        replied.lock().await.insert(request_id.to_string());
        Ok(())
    }

    /// The default transcript shape `transcript` serves when the test scripts
    /// no transcript for the session: cola's own or an external user message
    /// when modeled, otherwise the assistant side of cola's own turn.
    fn default_transcript(&self, session_id: &str) -> SessionTranscript {
        let now = jiff::Timestamp::now().as_millisecond();
        let mut messages: Vec<TranscriptMessage> = Vec::new();
        // cola's OWN user message persisting on the store (ADR-0026): id starts
        // with `msg_cola_`, created time stable across polls. Simulates a prompt
        // cola sent that the poller must recognise as cola-authored even when it
        // surfaces AFTER a stale watermark (server died mid-turn then healed).
        if let Some(cola_text) = self.cola_user_messages.get(session_id) {
            let created = {
                let mut map = self.cola_user_created.lock().unwrap();
                *map.entry(session_id.to_string())
                    .or_insert_with(|| jiff::Timestamp::now().as_millisecond())
            };
            messages.push(typed_message(
                "msg_cola_mock_user",
                MessageRole::User,
                Some(created),
                vec![text_part(cola_text)],
            ));
        }
        // When set, simulate a user message posted by ANOTHER client (e.g.
        // OpenChamber), for the external-message poller tests. If an AI
        // reply is also set (and `external_reply_ready` has flipped), return
        // it as the assistant turn — simulates OpenCode answering the
        // shared-store message.
        let text = self
            .external_user_messages
            .get(session_id)
            .cloned()
            .or_else(|| self.external_user_message.clone());
        if let Some(text) = text {
            // Stable created time: captured once, so the same message is not
            // seen as "new" on every poll.
            let created = {
                let mut slot = self.external_user_created.lock().unwrap();
                *slot.get_or_insert_with(|| jiff::Timestamp::now().as_millisecond())
            };
            // If cola's own message is also present, guarantee the external one
            // is NEWEST — it was posted after cola's (the heal scenario).
            let created = {
                let map = self.cola_user_created.lock().unwrap();
                map.get(session_id)
                    .map(|c| created.max(c + 1000))
                    .unwrap_or(created)
            };
            messages.push(typed_message(
                "msg_ext_user",
                MessageRole::User,
                Some(created),
                vec![text_part(&text)],
            ));
            if self
                .external_reply_ready
                .load(std::sync::atomic::Ordering::SeqCst)
                && let Some(parts) = &self.external_reply_parts
            {
                messages.push(typed_message(
                    "msg_ext_assist",
                    MessageRole::Assistant,
                    Some(created + 1000),
                    parts.clone(),
                ));
            }
            return SessionTranscript::new(messages);
        }
        // No cola-authored or external user message modeled: return the
        // assistant side of cola's own turn plus the user messages its prompts
        // admitted. The async-native Turn anchors on the `msg_cola_` user
        // message and renders the turn from the transcript (ADR-0056), so the
        // default read must carry what a real server persists. A modeled
        // cola-authored message keeps its historical shape (no assistant side).
        if !messages.is_empty() {
            return SessionTranscript::new(messages);
        }
        let parts = self
            .last_prompt_parts
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| self.parts.clone());
        let mut messages: Vec<TranscriptMessage> = self
            .prompts
            .lock()
            .unwrap()
            .iter()
            .map(|(id, text)| {
                let id = if id.is_empty() { "msg_user" } else { id.as_str() };
                typed_message(id, MessageRole::User, Some(now), vec![text_part(text)])
            })
            .collect();
        messages.push(typed_message(
            "msg_assist",
            MessageRole::Assistant,
            Some(now + 1000),
            parts,
        ));
        SessionTranscript::new(messages)
    }
}

/// Test scaffolding: while `counter` is positive, hang this call forever.
/// Decrements once per hung call, so a later poll (after a caller-side timeout
/// cancelled the first) serves normally. A future awaiting forever is exactly
/// the half-open-connection failure mode: only a caller-side timeout can end it.
pub(super) async fn hang_if_scripted(counter: &std::sync::atomic::AtomicUsize) {
    if counter.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        std::future::pending::<()>().await;
    }
}
