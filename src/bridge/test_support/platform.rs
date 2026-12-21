//! `RecordingPlatform`: the recorded Feishu surface and its scripting.

use super::*;

mod impls;

/// Every card SEND (a reply or a top-level send) carrying the Wake
/// continuation's 承接 line, in call order. A re-post would be another SEND,
/// while the render updates the one continuation card in place many times —
/// so this is the counter for "was a new continuation card posted?", never
/// `updated_cards` nor a payload scan that also sees PATCHes.
pub(crate) async fn continuation_sends(platform: &RecordingPlatform) -> Vec<serde_json::Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::SendCard { card, .. }
                if card_text(card).contains(WAKE_LEAD) =>
            {
                Some(card.clone())
            }
            _ => None,
        })
        .collect()
}

/// Every card POST (a reply or a top-level send) the platform recorded — the
/// counter for "was a new card posted?" (an in-place PATCH updates one, so it
/// is never counted). Shared by the collect and Wake tests so their new-card
/// assertions read the same call set.
pub(crate) async fn card_posts(platform: &RecordingPlatform) -> usize {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count()
}

/// A recorded `reply_question` call: (request_id, answers).
pub(super) type QuestionReplyRecord = (String, Vec<Vec<String>>);

/// A recorded keyed `reply_question` call: (request_id, form answers).
pub(super) type KeyedQuestionReply = (String, Vec<crate::backend::types::FormAnswer>);

/// A recorded Location Form reply/cancel: `(request_id, answers, directory)`;
/// `answers` is `None` for a cancel.
pub(super) type LocationFormReply = (
    String,
    Option<Vec<crate::backend::types::FormAnswer>>,
    Option<String>,
);

/// A recorded session-backed question route: `(request_id, session_id,
/// directory)`.
pub(super) type QuestionRouteRecord = (String, String, Option<String>);

/// One `session_diff` read's arguments, in call order: `(session_id, from,
/// to, context)` (#801).
pub(crate) type SessionDiffCall = (String, Option<String>, Option<String>, Option<u32>);

#[derive(Debug, Clone)]
#[allow(dead_code)] // the recording adapter captures full call details for assertions
pub enum PlatformCall {
    ReplyCard {
        reply_to: String,
        card: serde_json::Value,
    },
    SendCard {
        receive_id: String,
        card: serde_json::Value,
    },
    /// A messenger send into a chat (no reply target): the chat-target
    /// counterpart of `SendMessageReply`.
    SendMessage {
        receive_id_type: String,
        receive_id: String,
        msg_type: String,
        content: serde_json::Value,
    },
    UpdateMessage {
        message_id: String,
        card: serde_json::Value,
    },
    EditMessage {
        message_id: String,
        msg_type: String,
        content: serde_json::Value,
        outcome: crate::feishu::MessageEditOutcome,
        business_code: Option<i32>,
    },
    EditMessageFailed {
        message_id: String,
        content: serde_json::Value,
    },
    ReplyText {
        message_id: String,
        text: String,
    },
    ReplyInThread {
        message_id: String,
        text: String,
        thread_id: Option<String>,
    },
    CompletionNotice {
        reply_to: String,
        open_id: String,
        name: Option<String>,
        text: String,
    },
    /// An Instant Reminder (`time_sensitive`, ADR-0043) call: the pinned
    /// Chat/Topic, its kind, the targeted users and whether it was pinned
    /// (`true`) or cleared (`false`).
    InstantReminder {
        chat_id: String,
        is_group: bool,
        user_ids: Vec<String>,
        on: bool,
    },
    /// A waiting-message pin call (ADR-0043 amendment): the message put into
    /// (or removed from) its Chat/Topic's pinned-message list.
    PinMessage {
        message_id: String,
        on: bool,
    },
    /// An image upload (ADR-0076): the File Content's mime and decoded length,
    /// recorded so a test can assert how many uploads a turn made.
    UploadImage {
        mime: String,
        size: u64,
    },
    /// A file upload (ADR-0076, #649): the File Content's name, mime, decoded
    /// length and bytes, recorded so a test can assert how many file uploads a
    /// turn made — and inspect the exact artifact it delivered (#801).
    UploadFile {
        name: String,
        mime: String,
        size: u64,
        content: Vec<u8>,
    },
    /// A generic reply message send (ADR-0076, #649): the live card it replied
    /// under and the `msg_type`/`content` it carried — the File Message path
    /// records `msg_type:"file"` with `{"file_key": …}`. The reply omits
    /// `reply_in_thread`, so Feishu keeps it in the card's own container
    /// (ADR-0076's amendment), which is why no mode is recorded.
    SendMessageReply {
        message_id: String,
        msg_type: String,
        content: serde_json::Value,
    },
}

/// A one-shot gate on one platform call, so a test can freeze a card write
/// mid-send and interleave another writer (the concurrency races ADR-0038's
/// "one writer per card" invariant depends on).
pub struct CallGate {
    /// `"update"` (= `update_message`), `"reply"` (= `reply_card`) or
    /// `"card_view"` (= `get_card_view`).
    pub method: &'static str,
    /// The message the gated call targets (`message_id` / `reply_to`).
    pub target: String,
    /// Signalled when the gated call has been entered (the caller is parked).
    pub entered: Arc<tokio::sync::Notify>,
    /// The parked call proceeds once this is signalled.
    pub release: Arc<tokio::sync::Notify>,
    /// Whether the test models Feishu accepting a message before the response
    /// is held, making a timeout explicitly ambiguous.
    pub accepted_before_reply: bool,
}

/// A scripted `reply_card` outcome (spec #561, review #569).
#[derive(Clone, Copy, Debug)]
pub enum ReplyOutcome {
    /// The send lands (the next scripted id, or the mock's default).
    Lands,
    /// An ambiguous transport failure: the create may have landed.
    Ambiguous,
    /// A plain Feishu API error: a definite failure, no message created (the
    /// restart-announce fallback, a continuation receipt that stays queued).
    Failed,
    /// A definite card-content rejection (`230099`): no message was created.
    Rejected,
    /// A card-content rejection whose attempt is recorded first — the
    /// continuation-send tests count the refused create alongside its retry.
    RejectedRecorded,
    /// A definite HTTP refusal with this status (a 4xx): no message was
    /// created.
    Refused(u16),
    /// The send is recorded — as if Feishu accepted it — and then a
    /// transport-class error is returned: the "accepted remotely, response
    /// lost" shape a single-shot create must never repeat (spec #561, review
    /// #569).
    AfterSend,
}

/// "No count": a scripted failure stays until the test clears it.
pub(crate) const ALWAYS: usize = usize::MAX;

/// The consequence a scripted `update_message` call has. The five shapes all
/// steer the same call, so a test expresses its failure with one knob — this
/// enum — instead of a counter per shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateFailure {
    /// A plain Feishu API error: the caller only warns (spec #391).
    Permanent,
    /// `230099` card-content rejection: degrade and retry.
    ContentRefused,
    /// `230002` message gone, inside a 2xx body: permanent, stop retrying.
    MessageGone,
    /// A bare HTTP 404: says nothing about the message, keep the retry state.
    Http404,
    /// A transport-class error (`BridgeError::Io`): ambiguous, the PATCH may
    /// have landed.
    Transport,
    /// A `230429`-class refusal: the per-message frequency limit. Nothing was
    /// written, so the identical body may land later (issue #1103).
    RateLimited,
    /// A plain Feishu error only for a card whose JSON contains this needle.
    /// The live patch loop rewrites its card on its own cadence, so a global
    /// count cannot aim at one write under test (a pull's freeze, say); a
    /// content match can.
    Content(&'static str),
}

/// Records every card cola would send, instead of posting to Feishu.
pub struct RecordingPlatform {
    pub calls: Arc<tokio::sync::Mutex<Vec<PlatformCall>>>,
    /// open_id → display name served by `user_name` (empty = lookup fails).
    pub user_names: std::collections::HashMap<String, String>,
    /// Every `user_name` call, in order: a test counts lookups (one per
    /// distinct sender) or proves they ran in parallel.
    pub user_name_calls: std::sync::Mutex<Vec<String>>,
    /// How long `user_name` parks before answering: a hanging lookup must not
    /// cost a rendered transcript.
    pub user_name_delay: std::sync::Mutex<Option<std::time::Duration>>,
    /// chat_id → display name served by `chat_name` (absent = None).
    pub chat_names: std::collections::HashMap<String, String>,
    /// The next N `send_card` calls fail definitely (the topic cover falls
    /// back to the command root; a Location Form reopen's failed send leaves
    /// the dismissal in place). 0 = none, [`ALWAYS`] = until cleared.
    pub fail_send_card: std::sync::atomic::AtomicUsize,
    /// When true, `list_messages` returns nothing: a topic with no reachable
    /// anchor (a Location Form push defers rather than falling back to the
    /// Chat lobby).
    pub no_topic_messages: std::sync::atomic::AtomicBool,
    /// Scripted `list_messages` history per `(container_id_type, container_id)`,
    /// layered over the default topic-anchor row for follow reconciliation.
    pub message_history: std::sync::Mutex<
        std::collections::HashMap<(String, String), Vec<crate::feishu::client::ChatMessage>>,
    >,
    /// The next N `list_messages` calls hang: the Location Form target walk
    /// must be bounded like every other sweep read.
    pub hang_topic_messages: std::sync::atomic::AtomicUsize,
    /// The next N `reply_in_thread` calls fail, then the call succeeds — a
    /// transient failure a test can retry past; [`ALWAYS`] never recovers, so
    /// a failed in-topic confirmation is propagated instead of adopting with
    /// no anchor.
    pub fail_reply_in_thread: std::sync::atomic::AtomicUsize,
    /// The scripted `update_message` failure: `Some((failure, remaining))`,
    /// where `remaining` is how many calls it still applies to ([`ALWAYS`]
    /// keeps it until [`clear_fail_update`]). One field, one consequence per
    /// call: the five shapes all steer the same call, so a test names the
    /// consequence it means and nothing else.
    pub fail_update: std::sync::Mutex<Option<(UpdateFailure, usize)>>,
    /// Scripted `reply_card` outcomes, popped in call order; empty falls to
    /// `reply_card_always` (a create's failure class, spec #561 review #569).
    pub reply_card_outcomes: std::sync::Mutex<std::collections::VecDeque<ReplyOutcome>>,
    /// Every `reply_card` call's outcome once the queue drains (one repeat
    /// slot, so "forever" never queues copies); `None` = the send lands.
    pub reply_card_always: std::sync::Mutex<Option<ReplyOutcome>>,
    /// When set, `set_instant_reminder` fails after recording the attempt
    /// (tests the best-effort pin path: failures log and never affect a turn).
    /// Atomic so a test can flip it mid-lifecycle and watch a recovery.
    pub fail_instant_reminder: std::sync::atomic::AtomicBool,
    /// When set, `pin_message`/`unpin_message` fail after recording the
    /// attempt (tests the best-effort waiting-card pin path: a failed pin is
    /// retried, a failed unpin stays tracked). Atomic so a test can flip it
    /// mid-lifecycle.
    pub fail_pin: std::sync::atomic::AtomicBool,
    /// The thread_id `reply_in_thread` returns; `None` simulates a chat
    /// without topic support (the create-topic surfaces degrade with a
    /// message instead of mapping).
    pub reply_in_thread_thread_id: Option<String>,
    /// message_id → quoted-parent content served by `get_message` (absent =
    /// the default text parent). Lets tests script quote-injection cases.
    pub quoted_messages:
        std::sync::Mutex<std::collections::HashMap<String, crate::feishu::client::FeishuMessage>>,
    /// Every `get_message` call's target, in order — including a merged
    /// forward's receive-path fetch.
    pub get_message_calls: std::sync::Mutex<Vec<String>>,
    /// How long `get_message` parks before answering, so a quote test can
    /// spend the budget before the card-view read starts. `None` = immediate.
    pub quoted_message_delay: std::sync::Mutex<Option<std::time::Duration>>,
    /// message_id → the card view served by `get_card_view`: the schema-2.0
    /// JSON a real whole-card read returns. Absent = the read fails (like a
    /// missing permission), which is what every reap test that expects the
    /// bare ending relies on.
    pub card_views: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
    /// Every `get_card_view` call's target, in call order, recorded on entry
    /// (a parked read still counts). The reap's stamp tests count the reads a
    /// settled key must never repeat (spec #571, ticket #575).
    pub card_view_reads: std::sync::Mutex<Vec<String>>,
    /// The next N `get_card_view` calls fail with a transport-class error
    /// (a 5xx/connection loss): a Location Form re-adoption must keep the
    /// surface rather than read it as deleted.
    pub fail_card_view_transport_count: std::sync::atomic::AtomicUsize,
    /// Message ids a test deleted: `get_card_view` reports Feishu's
    /// `230002: message not found` for them, the proven-gone signal.
    pub deleted_messages: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Feishu message-dedupe ids already accepted, mapped to the returned
    /// message id. Re-sending the same uuid returns this id without recording
    /// a second message, matching Feishu's 1-hour dedupe contract.
    pub sent_uuids: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// One-shot mid-send pause installed by a concurrency test (absent in
    /// every other test). Taken by the first matching call.
    pub pause_call: std::sync::Mutex<Option<CallGate>>,
    /// Scripted `reply_card` return ids, popped in call order; none left means
    /// the mock's default `msg_reply`. A concurrency test that must tell two
    /// racing creates apart (the Turn's card vs. a projection's late one) names
    /// each reply itself.
    pub reply_ids: std::sync::Mutex<std::collections::VecDeque<String>>,
    /// How long a writer awaits an issued keyed submission's ticket (spec #571
    /// review): production's delivery bound by default, shortened by a test
    /// that parks a keyed write and must watch a caller give up on it.
    pub keyed_ticket_await: std::sync::Mutex<std::time::Duration>,
    /// The `image_key` `upload_image` returns (ADR-0076).
    pub image_key: std::sync::Mutex<String>,
    /// The next N `upload_image` calls fail with a Feishu error after recording
    /// nothing (tests the best-effort path: a failed upload leaves the card
    /// intact and never fails the Turn).
    pub fail_upload_image_count: std::sync::atomic::AtomicUsize,
    /// Every `upload_image` entry — including a non-embeddable content the mock
    /// answers `Ok(None)` for — so a test can assert the bridge asks the
    /// platform at most once for a content it has already decided.
    pub upload_image_calls: std::sync::atomic::AtomicUsize,
    /// The `file_key` `upload_file` returns (ADR-0076, #649).
    pub file_key: std::sync::Mutex<String>,
    /// The next N `upload_file` calls fail with a Feishu error after recording
    /// nothing (tests the best-effort path: a failed file upload leaves the
    /// card intact and never fails the Turn).
    pub fail_upload_file_count: std::sync::atomic::AtomicUsize,
    /// The next N `reply_message` calls fail with a Feishu error (tests that a
    /// File Message failure degrades to `未发送` and never blocks the card).
    pub fail_send_message_count: std::sync::atomic::AtomicUsize,
    /// The next N `reply_message` calls fail with a DEFINITE 4xx (no message was
    /// created): the shape a companion lane may fall through to the next lane.
    pub fail_send_message_definite_count: std::sync::atomic::AtomicUsize,
    /// The next N `reply_text` calls fail with a Feishu error (the companion
    /// caption is best-effort and must not block the file).
    pub fail_reply_text_count: std::sync::atomic::AtomicUsize,
    /// The next N `reply_message` calls fail ambiguously after the request
    /// went out (a 5xx/transport-shaped error): the send may have landed, so a
    /// caller must treat the outcome as unknown rather than retry.
    pub ambiguous_send_message_count: std::sync::atomic::AtomicUsize,
    /// The next N non-card message edits are definitively refused by Feishu.
    pub refuse_edit_message_count: std::sync::atomic::AtomicUsize,
    /// The next N non-card edits simulate Feishu's 230020 frequency-limit refusal.
    pub rate_limit_edit_message_count: std::sync::atomic::AtomicUsize,
    /// The next N non-card edits are refused for a business reason other than
    /// the edit budget or the frequency limit (the plain `Refused` verdict).
    pub reject_edit_message_count: std::sync::atomic::AtomicUsize,
    /// The next N non-card message edits fail ambiguously at transport.
    pub fail_edit_message_count: std::sync::atomic::AtomicUsize,
    /// Scripted ids returned by `reply_message`; defaults to `msg_file`.
    pub message_reply_ids: std::sync::Mutex<std::collections::VecDeque<String>>,
    /// file_key → the payload `download_file` serves. A present `Some` is
    /// served; a present `None` fails the download (the 下载失败 omission); an
    /// absent key serves a small PDF with the caller's name.
    pub downloaded_files:
        std::sync::Mutex<std::collections::HashMap<String, Option<crate::feishu::client::FileAttachment>>>,
    /// Every `download_file` call `(message_id, file_key, name)`, in order.
    pub download_file_calls: std::sync::Mutex<Vec<(String, String, String)>>,
    /// When set, `download_file` sleeps this long before answering — a slow
    /// parent download for the Quoted Context budget tests.
    pub download_file_delay: std::sync::Mutex<Option<std::time::Duration>>,
}

impl RecordingPlatform {
    pub fn new() -> Self {
        Self {
            calls: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            user_names: std::collections::HashMap::new(),
            user_name_calls: std::sync::Mutex::new(Vec::new()),
            user_name_delay: std::sync::Mutex::new(None),
            chat_names: std::collections::HashMap::new(),
            fail_send_card: std::sync::atomic::AtomicUsize::new(0),
            fail_reply_in_thread: std::sync::atomic::AtomicUsize::new(0),
            no_topic_messages: std::sync::atomic::AtomicBool::new(false),
            message_history: std::sync::Mutex::new(std::collections::HashMap::new()),
            hang_topic_messages: std::sync::atomic::AtomicUsize::new(0),
            fail_update: std::sync::Mutex::new(None),
            reply_card_outcomes: std::sync::Mutex::new(std::collections::VecDeque::new()),
            reply_card_always: std::sync::Mutex::new(None),
            fail_instant_reminder: std::sync::atomic::AtomicBool::new(false),
            fail_pin: std::sync::atomic::AtomicBool::new(false),
            reply_in_thread_thread_id: Some("omt_created_topic".into()),
            quoted_messages: std::sync::Mutex::new(std::collections::HashMap::new()),
            get_message_calls: std::sync::Mutex::new(Vec::new()),
            quoted_message_delay: std::sync::Mutex::new(None),
            card_views: std::sync::Mutex::new(std::collections::HashMap::new()),
            card_view_reads: std::sync::Mutex::new(Vec::new()),
            fail_card_view_transport_count: std::sync::atomic::AtomicUsize::new(0),
            deleted_messages: std::sync::Mutex::new(std::collections::HashSet::new()),
            sent_uuids: std::sync::Mutex::new(std::collections::HashMap::new()),
            pause_call: std::sync::Mutex::new(None),
            reply_ids: std::sync::Mutex::new(std::collections::VecDeque::new()),
            keyed_ticket_await: std::sync::Mutex::new(crate::feishu::delivery::KEYED_TICKET_AWAIT),
            image_key: std::sync::Mutex::new("img_test".into()),
            fail_upload_image_count: std::sync::atomic::AtomicUsize::new(0),
            upload_image_calls: std::sync::atomic::AtomicUsize::new(0),
            file_key: std::sync::Mutex::new("file_test".into()),
            fail_upload_file_count: std::sync::atomic::AtomicUsize::new(0),
            fail_send_message_count: std::sync::atomic::AtomicUsize::new(0),
            fail_send_message_definite_count: std::sync::atomic::AtomicUsize::new(0),
            fail_reply_text_count: std::sync::atomic::AtomicUsize::new(0),
            ambiguous_send_message_count: std::sync::atomic::AtomicUsize::new(0),
            refuse_edit_message_count: std::sync::atomic::AtomicUsize::new(0),
            rate_limit_edit_message_count: std::sync::atomic::AtomicUsize::new(0),
            reject_edit_message_count: std::sync::atomic::AtomicUsize::new(0),
            fail_edit_message_count: std::sync::atomic::AtomicUsize::new(0),
            message_reply_ids: std::sync::Mutex::new(std::collections::VecDeque::new()),
            downloaded_files: std::sync::Mutex::new(std::collections::HashMap::new()),
            download_file_calls: std::sync::Mutex::new(Vec::new()),
            download_file_delay: std::sync::Mutex::new(None),
        }
    }

    /// Shorten the bound a writer awaits an issued keyed submission's ticket
    /// (spec #571 review), so a test can park a keyed write and watch its
    /// caller proceed without a verdict.
    pub fn given_keyed_ticket_await(&self, bound: std::time::Duration) {
        *self.keyed_ticket_await.lock().unwrap() = bound;
    }

    /// Queue the id the next `reply_card` call returns (call order); a call
    /// with none queued keeps the mock's default `msg_reply`.
    pub fn given_reply_id(&self, id: &str) {
        self.reply_ids.lock().unwrap().push_back(id.to_string());
    }

    /// Queue the id the next `reply_message` call returns.
    pub fn given_message_reply_id(&self, id: &str) {
        self.message_reply_ids.lock().unwrap().push_back(id.to_string());
    }

    /// Simulate a Feishu session-dedupe entry from an earlier process: a
    /// resend carrying `uuid` answers `message_id` without recording a card.
    pub fn given_sent_uuid(&self, uuid: &str, message_id: &str) {
        self.sent_uuids
            .lock()
            .unwrap()
            .insert(uuid.to_string(), message_id.to_string());
    }

    /// Script the `list_messages` history of one container for follow
    /// reconciliation after the one-hour UUID dedupe window.
    pub fn given_message_history(
        &self,
        container_type: &str,
        container_id: &str,
        messages: Vec<crate::feishu::client::ChatMessage>,
    ) {
        self.message_history
            .lock()
            .unwrap()
            .insert((container_type.to_string(), container_id.to_string()), messages);
    }

    /// Set the `image_key` every `upload_image` returns (ADR-0076).
    pub fn given_image_key(&self, key: &str) {
        *self.image_key.lock().unwrap() = key.to_string();
    }

    /// Set the `file_key` every `upload_file` returns (ADR-0076, #649).
    pub fn given_file_key(&self, key: &str) {
        *self.file_key.lock().unwrap() = key.to_string();
    }

    /// Queue the next `reply_card` call's outcome; a failed send is not
    /// recorded (it never reached Feishu).
    pub fn given_reply_card_outcome(&self, outcome: ReplyOutcome) {
        self.reply_card_outcomes.lock().unwrap().push_back(outcome);
    }

    /// Queue `times` copies of `outcome`; `ALWAYS` repeats it, `0` clears both
    /// the queue and the slot.
    pub fn given_reply_card_outcomes(&self, outcome: ReplyOutcome, times: usize) {
        if times == ALWAYS {
            *self.reply_card_always.lock().unwrap() = Some(outcome);
            return;
        }
        if times == 0 {
            self.reply_card_outcomes.lock().unwrap().clear();
            *self.reply_card_always.lock().unwrap() = None;
            return;
        }
        self.reply_card_outcomes
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(outcome, times));
    }

    /// Fail the next `times` `send_card` calls; [`ALWAYS`] keeps it until the
    /// counter is reset to zero.
    pub fn fail_send_card(&self, times: usize) {
        self.fail_send_card
            .store(times, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fail the next `times` `reply_in_thread` calls; [`ALWAYS`] never recovers.
    pub fn fail_reply_in_thread(&self, times: usize) {
        self.fail_reply_in_thread
            .store(times, std::sync::atomic::Ordering::SeqCst);
    }

    /// Script the next `times` `update_message` calls to fail with `failure`;
    /// `0` clears, [`ALWAYS`] keeps it until [`clear_fail_update`].
    pub fn fail_update(&self, failure: UpdateFailure, times: usize) {
        *self.fail_update.lock().unwrap() = (times > 0).then_some((failure, times));
    }

    /// Stop scripting `update_message` failures.
    pub fn clear_fail_update(&self) {
        *self.fail_update.lock().unwrap() = None;
    }

    /// Park the first `method` call targeting `target` until `release`, after
    /// signalling `entered`. Returns `(entered, release)` for the test to
    /// await and trigger.
    pub fn pause(
        &self,
        method: &'static str,
        target: &str,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.pause_call.lock().unwrap() = Some(CallGate {
            method,
            target: target.to_string(),
            entered: entered.clone(),
            release: release.clone(),
            accepted_before_reply: false,
        });
        (entered, release)
    }

    /// Park the first matching reply after recording it as accepted, so a
    /// caller timing out observes an accepted-but-unacknowledged send.
    pub fn pause_after_accept(
        &self,
        method: &'static str,
        target: &str,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.pause_call.lock().unwrap() = Some(CallGate {
            method,
            target: target.to_string(),
            entered: entered.clone(),
            release: release.clone(),
            accepted_before_reply: true,
        });
        (entered, release)
    }

    /// Script the card view `get_card_view` serves for `message_id`: the
    /// schema-2.0 JSON a real whole-card read returns. An unscripted message
    /// fails the read, exactly like a missing `im:message` grant.
    pub fn given_card_view(&self, message_id: &str, view: serde_json::Value) {
        self.card_views
            .lock()
            .unwrap()
            .insert(message_id.to_string(), view);
    }

    /// Mark `message_id` deleted: `get_card_view` returns Feishu's `230002`
    /// "message not found", the signal the Location Form re-adoption treats as
    /// proven-gone.
    pub fn delete_message(&self, message_id: &str) {
        self.deleted_messages
            .lock()
            .unwrap()
            .insert(message_id.to_string());
    }

    /// Take the installed gate when this call matches it.
    fn take_gate(&self, method: &str, target: &str) -> Option<CallGate> {
        let mut slot = self.pause_call.lock().unwrap();
        match slot.as_ref() {
            Some(gate) if gate.method == method && gate.target == target => slot.take(),
            _ => None,
        }
    }

    /// Every card the app replied to a message with, in call order (C4 query
    /// helper — no fluent DSL, just the structured payload).
    pub(crate) async fn replied_cards(&self) -> Vec<serde_json::Value> {
        self.cards_of(|c| match c {
            PlatformCall::ReplyCard { card, .. } => Some(card),
            _ => None,
        })
        .await
    }

    /// Every replied card paired with the message id it replied under, in call
    /// order (asserts a reply lands under the right message).
    pub(crate) async fn replied_cards_with_targets(&self) -> Vec<(String, serde_json::Value)> {
        self.calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::ReplyCard { reply_to, card } => Some((reply_to.clone(), card.clone())),
                _ => None,
            })
            .collect()
    }

    /// Every card the app sent to a chat.
    pub(crate) async fn sent_cards(&self) -> Vec<serde_json::Value> {
        self.cards_of(|c| match c {
            PlatformCall::SendCard { card, .. } => Some(card),
            _ => None,
        })
        .await
    }

    /// Every in-place card update (the streaming card's flushes).
    pub(crate) async fn updated_cards(&self) -> Vec<serde_json::Value> {
        self.cards_of(|c| match c {
            PlatformCall::UpdateMessage { card, .. } => Some(card),
            _ => None,
        })
        .await
    }

    /// Every plain text reply.
    pub(crate) async fn texts(&self) -> Vec<String> {
        self.calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::ReplyText { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Every Instant Reminder call in order: `(chat_id, is_group, user_ids,
    /// on)` — `on = true` is the pin, `false` the clear (ADR-0043).
    pub(crate) async fn reminders(&self) -> Vec<(String, bool, Vec<String>, bool)> {
        self.calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::InstantReminder {
                    chat_id,
                    is_group,
                    user_ids,
                    on,
                } => Some((chat_id.clone(), *is_group, user_ids.clone(), *on)),
                _ => None,
            })
            .collect()
    }

    /// Every Completion Notice call in order: `(reply_to, open_id, name, text)`
    /// — the reply that notifies the requester a Turn ended (ADR-0043
    /// amendment 2026-09-21).
    pub(crate) async fn completion_notices(&self) -> Vec<(String, String, Option<String>, String)> {
        self.calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::CompletionNotice {
                    reply_to,
                    open_id,
                    name,
                    text,
                } => Some((reply_to.clone(), open_id.clone(), name.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    /// Every waiting-message pin call in order: `(message_id, on)` — `on`
    /// `true` puts the message into its Chat/Topic's pinned-message list,
    /// `false` removes it (ADR-0043 amendment).
    pub(crate) async fn message_pins(&self) -> Vec<(String, bool)> {
        self.calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::PinMessage { message_id, on } => Some((message_id.clone(), *on)),
                _ => None,
            })
            .collect()
    }

    /// Every button `value` payload on every card the platform saw (replied,
    /// sent, in-thread or updated), in card walk order.
    pub(crate) async fn button_values(&self) -> Vec<serde_json::Value> {
        let calls = self.calls.lock().await;
        let mut out = Vec::new();
        for call in calls.iter() {
            match call {
                PlatformCall::ReplyCard { card, .. }
                | PlatformCall::SendCard { card, .. }
                | PlatformCall::UpdateMessage { card, .. } => {
                    collect_button_values(card, &mut out);
                }
                _ => {}
            }
        }
        out
    }

    async fn cards_of(
        &self,
        pick: impl Fn(&PlatformCall) -> Option<&serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        self.calls.lock().await.iter().filter_map(pick).cloned().collect()
    }
}

/// Park on `gate` until the test releases it.
async fn wait_gate(gate: CallGate) {
    gate.entered.notify_one();
    gate.release.notified().await;
}

/// Walk a card and collect every button's `value` payload (buttons nest in
/// column sets and action blocks, so the walk is recursive).
fn collect_button_values(value: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    for button in card_tags(value, ElementTag::Button) {
        if let Some(value) = button.get("value") {
            out.push(value.clone());
        }
    }
}
