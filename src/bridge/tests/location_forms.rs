//! Location Forms (ADR-0103, ticket #1017): a directory-owned MCP
//! elicitation is delivered once as its own card into the directory's newest
//! mapped Chat/Topic, answered/cancelled through the directory route, or
//! deferred with 「稍后」 without declining. Session-backed elicitations keep
//! their ordinary Question path; unmarked session-less requests keep #489's
//! WARN-and-skip.
//!
//! These tests drive the real request flow through the mock backend and the
//! recording platform: they assert the card that was sent where, the route the
//! reply took, the pin transitions, and what the next sweep does — never a
//! private registry or cache shape.

use std::sync::Arc;

use crate::bridge::test_support::*;

use crate::backend::types::{
    FormFieldKind, McpServerState, McpServerStatus, QuestionInfo, QuestionOption, QuestionRequest,
    UncollectableReason,
};
use crate::bridge::request::flow::ReopenOutcome;
use crate::bridge::request::kind::PendingRequest;
use crate::config::{SessionEntry, ThreadKey};

/// A Location Form with one option-only field (a click answers it, no typed
/// input), naming an asking server and message.
fn location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "Context7 登录".into(),
        vec![QuestionInfo {
            key: "choice".into(),
            question: "是否现在登录？".into(),
            header: "登录".into(),
            kind: FormFieldKind::String,
            options: vec![QuestionOption {
                value: "yes".into(),
                label: "现在登录".into(),
                description: String::new(),
            }],
            custom: Some(false),
            ..Default::default()
        }],
        Some("context7".into()),
        Some("请先登录 Context7 再继续".into()),
        None,
    )
}

/// A Location Form with more options than one option page renders (#1283),
/// option-only so the page turn is an ordinary action.
fn option_paged_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "选择目标".into(),
        vec![QuestionInfo {
            key: "target".into(),
            question: "要部署到哪个目标？".into(),
            header: "目标".into(),
            kind: FormFieldKind::String,
            options: (0..20)
                .map(|i| QuestionOption {
                    value: format!("opt{i}"),
                    label: format!("/opt{i}"),
                    description: String::new(),
                })
                .collect(),
            custom: Some(false),
            ..Default::default()
        }],
        Some("deploy".into()),
        Some("请选择部署目标".into()),
        None,
    )
}

/// A Location Form whose only field is a free-text input (the primary
/// elicitation shape: a typed answer submitted through the card's form).
fn typed_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "Context7 登录".into(),
        vec![QuestionInfo {
            key: "token".into(),
            question: "令牌".into(),
            header: "令牌".into(),
            kind: FormFieldKind::String,
            custom: Some(true),
            ..Default::default()
        }],
        Some("context7".into()),
        Some("请输入访问令牌".into()),
        None,
    )
}

/// A legacy V2 MCP Location Form with a required string and no minLength.
/// Its empty value must remain unanswered (no accept with "") even though the
/// ACP elicitation path opts into explicit-empty required strings.
fn required_typed_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "Context7 登录".into(),
        vec![QuestionInfo {
            key: "token".into(),
            question: "令牌".into(),
            header: "令牌".into(),
            kind: FormFieldKind::String,
            custom: Some(true),
            required: true,
            ..Default::default()
        }],
        Some("context7".into()),
        Some("请输入访问令牌".into()),
        None,
    )
}

/// A Location Form whose only field is a multi-select: the partial-selection
/// shape 「稍后」 must preserve through a reopen.
fn multi_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "选择环境".into(),
        vec![QuestionInfo {
            key: "envs".into(),
            question: "部署到哪些环境？".into(),
            header: "环境".into(),
            kind: FormFieldKind::Multiselect,
            options: vec![
                QuestionOption {
                    value: String::new(),
                    label: "staging".into(),
                    description: String::new(),
                },
                QuestionOption {
                    value: String::new(),
                    label: "production".into(),
                    description: String::new(),
                },
            ],
            custom: Some(false),
            ..Default::default()
        }],
        Some("deploy".into()),
        Some("选择部署目标".into()),
        None,
    )
}

/// A multi-select Location Form whose option's submitted value differs from
/// its display label, with a custom entry allowed: proves a clicked wire value
/// is persisted, never the display label.
fn wire_value_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "选择部署目标".into(),
        vec![QuestionInfo {
            key: "target".into(),
            question: "要部署到哪个目标？".into(),
            header: "目标".into(),
            kind: FormFieldKind::Multiselect,
            options: vec![QuestionOption {
                value: "wire_deploy".into(),
                label: "Deploy".into(),
                description: String::new(),
            }],
            custom: Some(true),
            ..Default::default()
        }],
        Some("deploy".into()),
        Some("选择部署目标".into()),
        None,
    )
}

/// A two-field Location Form whose first question is a single-select `String`
/// with a wire value different from its label: answering it leaves the request
/// pending so the record can be restarted and the remaining answer submitted.
fn string_wire_value_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "选择部署目标".into(),
        vec![
            QuestionInfo {
                key: "target".into(),
                question: "要部署到哪个目标？".into(),
                header: "目标".into(),
                kind: FormFieldKind::String,
                options: vec![QuestionOption {
                    value: "wire_deploy".into(),
                    label: "Deploy".into(),
                    description: String::new(),
                }],
                custom: Some(false),
                ..Default::default()
            },
            QuestionInfo {
                key: "confirm".into(),
                question: "确认？".into(),
                header: "确认".into(),
                kind: FormFieldKind::Boolean,
                ..Default::default()
            },
        ],
        Some("deploy".into()),
        Some("选择部署目标".into()),
        None,
    )
}

/// A Location Form with an external sign-in acknowledgement plus one remaining
/// option: acknowledging the link leaves the request pending, so the persisted
/// final slot can be checked across a restart.
fn external_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "登录服务".into(),
        vec![
            QuestionInfo {
                key: "signin".into(),
                question: "打开登录页".into(),
                header: "登录".into(),
                kind: FormFieldKind::External,
                url: Some("https://example.com/oauth".into()),
                ..Default::default()
            },
            QuestionInfo {
                key: "choice".into(),
                question: "是否继续？".into(),
                header: "继续".into(),
                kind: FormFieldKind::String,
                options: vec![QuestionOption {
                    value: "yes".into(),
                    label: "继续".into(),
                    description: String::new(),
                }],
                custom: Some(false),
                ..Default::default()
            },
        ],
        Some("context7".into()),
        Some("请先登录".into()),
        None,
    )
}

/// A boolean Location Form: its buttons carry the literal `"true"`/`"false"`
/// strings the persisted-value filter accepts.
fn boolean_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "确认部署".into(),
        vec![
            QuestionInfo {
                key: "confirm".into(),
                question: "现在部署吗？".into(),
                header: "确认".into(),
                kind: FormFieldKind::Boolean,
                ..Default::default()
            },
            QuestionInfo {
                key: "later".into(),
                question: "备注".into(),
                header: "备注".into(),
                kind: FormFieldKind::String,
                custom: Some(true),
                ..Default::default()
            },
        ],
        Some("deploy".into()),
        Some("确认部署".into()),
        None,
    )
}

/// A free-text Location Form: its typed value is not a toggle and must never
/// reach the mirror. A second unanswered field keeps the request pending so the
/// record can be inspected before a sweep settles it.
fn free_text_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "输入备注".into(),
        vec![
            QuestionInfo {
                key: "note".into(),
                question: "备注".into(),
                header: "备注".into(),
                kind: FormFieldKind::String,
                custom: Some(true),
                ..Default::default()
            },
            QuestionInfo {
                key: "confirm".into(),
                question: "确认？".into(),
                header: "确认".into(),
                kind: FormFieldKind::Boolean,
                ..Default::default()
            },
        ],
        Some("deploy".into()),
        Some("输入备注".into()),
        None,
    )
}

/// A multi-select whose options are clicked, with custom entries allowed: the
/// custom entry is a deliberate toggle, not an unsubmitted draft.
fn custom_multi_location_form(request_id: &str) -> QuestionRequest {
    QuestionRequest::location(
        request_id,
        "选择标签".into(),
        vec![QuestionInfo {
            key: "tags".into(),
            question: "要附加哪些标签？".into(),
            header: "标签".into(),
            kind: FormFieldKind::Multiselect,
            options: vec![QuestionOption {
                value: String::new(),
                label: "staging".into(),
                description: String::new(),
            }],
            custom: Some(true),
            ..Default::default()
        }],
        Some("deploy".into()),
        Some("选择标签".into()),
        None,
    )
}

/// A plain session-backed form (the ordinary Question path).
fn session_form(request_id: &str, session_id: &str) -> QuestionRequest {
    QuestionRequest {
        id: request_id.into(),
        session_id: session_id.into(),
        title: "Questions".into(),
        questions: vec![QuestionInfo {
            key: "q0".into(),
            question: "继续吗？".into(),
            header: "继续".into(),
            kind: FormFieldKind::String,
            options: vec![QuestionOption {
                value: "yes".into(),
                label: "继续".into(),
                description: String::new(),
            }],
            custom: Some(false),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn entry(thread: &str, session_id: &str, directory: &str) -> SessionEntry {
    SessionEntry::new(
        ThreadKey::new(thread.into(), thread.into()),
        session_id,
        directory,
    )
}

fn topic_entry(thread_id: &str, session_id: &str, directory: &str, anchor: Option<&str>) -> SessionEntry {
    let mut entry = SessionEntry::new(
        ThreadKey::new("chat_1".into(), thread_id.into()),
        session_id,
        directory,
    );
    entry.topic_anchor = anchor.map(str::to_string);
    entry
}

/// The shared rig: a temp cwd and state dir (both kept alive for the test's
/// duration), the configured app, and its recording platform/backend.
struct Fixture {
    _cwd: tempfile::TempDir,
    _state: tempfile::TempDir,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    backend: Arc<MockBackend>,
}

impl Fixture {
    /// The session mapping (and the surface sidecar beside it) a restarted
    /// process loads.
    fn session_file(&self) -> std::path::PathBuf {
        self._state.path().join("sessions.json")
    }
}

async fn fixture(
    instant_reminder: bool,
    forms: &[(&str, QuestionRequest)],
    entries: &[SessionEntry],
    configure: impl FnOnce(&mut MockBackend),
) -> Fixture {
    let cwd = test_work_dir();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = test_config(&state.path().join("sessions.json"));
    cfg.bridge.instant_reminder = instant_reminder;
    let mut backend = MockBackend::new(realistic_parts());
    for (directory, form) in forms {
        backend.ask_question_in(directory, form.clone());
    }
    configure(&mut backend);
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    for entry in entries {
        seed_entry(&app, entry.clone()).await;
    }
    Fixture {
        _cwd: cwd,
        _state: state,
        app,
        platform,
        backend,
    }
}

/// One sweep with a caller-owned `seen` (the poll loop's own set survives
/// sweeps; reusing it is what makes an in-process dismissal stable).
async fn sweep_with(fixture: &Fixture, seen: &mut std::collections::HashSet<String>) {
    sweep_app(&fixture.app, seen).await;
}

/// One sweep with a fresh `seen` (the standalone push-once safety net is the
/// persisted delivery record, not the loop's set).
async fn sweep(fixture: &Fixture) {
    let mut seen = std::collections::HashSet::new();
    sweep_with(fixture, &mut seen).await;
}

/// Build the restarted process on the same store: fresh flows and registries,
/// the same pending forms served, and an empty platform so any new card is a
/// duplicate the restart should not create.
async fn restart_fixture(
    session_file: &std::path::Path,
    forms: &[(&str, QuestionRequest)],
) -> (Arc<App>, Arc<RecordingPlatform>, Arc<MockBackend>) {
    let mut backend = MockBackend::new(realistic_parts());
    for (directory, form) in forms {
        backend.ask_question_in(directory, form.clone());
    }
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(
        App::new(test_config(session_file), backend.clone(), platform.clone())
            .expect("the restarted app builds"),
    );
    (app, platform, backend)
}

/// One deterministic sweep of a restarted app.
async fn sweep_app(app: &Arc<App>, seen: &mut std::collections::HashSet<String>) {
    app.question.sweep(&app.flow_handles(), seen).await;
}

/// Whether the persisted record names a Location Form decision for `id`. A
/// missing file is the empty record, so `None` covers both "no record" and
/// "the last record pruned the file away".
fn persisted_location_form(session_file: &std::path::Path, id: &str) -> Option<serde_json::Value> {
    let path = crate::state::StateLayout::beside(session_file, "interactive_surfaces.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    value.get("location_forms").and_then(|clients| {
        clients
            .as_object()?
            .values()
            .find_map(|records| records.get(id).cloned())
    })
}

/// Every button value on a card whose `reply` matches.
fn button_with_reply(card: &serde_json::Value, reply: &str) -> Option<serde_json::Value> {
    fn walk(value: &serde_json::Value, reply: &str, found: &mut Option<serde_json::Value>) {
        match value {
            serde_json::Value::Object(map) => {
                if map
                    .get("value")
                    .and_then(|v| v.get("reply"))
                    .and_then(|v| v.as_str())
                    == Some(reply)
                {
                    *found = Some(map.get("value").cloned().unwrap());
                }
                for child in map.values() {
                    walk(child, reply, found);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    walk(child, reply, found);
                }
            }
            _ => {}
        }
    }
    let mut found = None;
    walk(card, reply, &mut found);
    found
}

/// Every card posted as a NEW message (send or reply), in call order.
async fn posted_cards(platform: &RecordingPlatform) -> Vec<serde_json::Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::SendCard { card, .. } | PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect()
}

/// The single card cola posted, panicking if there is not exactly one.
async fn posted_card(platform: &RecordingPlatform) -> serde_json::Value {
    let cards = posted_cards(platform).await;
    assert_eq!(cards.len(), 1, "expected exactly one posted card: {cards:?}");
    cards.into_iter().next().unwrap()
}

/// The chat a `SendCard` went to, when that is how the card was delivered.
async fn sent_to(platform: &RecordingPlatform) -> Option<String> {
    platform.calls.lock().await.iter().find_map(|call| match call {
        PlatformCall::SendCard { receive_id, .. } => Some(receive_id.clone()),
        _ => None,
    })
}

/// The message a `ReplyCard` replied to.
async fn replied_to(platform: &RecordingPlatform) -> Option<String> {
    platform.calls.lock().await.iter().find_map(|call| match call {
        PlatformCall::ReplyCard { reply_to, .. } => Some(reply_to.clone()),
        _ => None,
    })
}

/// The directory's newest mapped Chat/Topic receives the card, and a second
/// sweep (fresh `seen`) does not push it again.
#[tokio::test]
async fn a_location_form_is_pushed_once_to_the_newest_mapped_chat() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_1"))],
        &[
            entry("chat_old", "ses_old", "/work"),
            entry("chat_new", "ses_new", "/work"),
            entry("chat_elsewhere", "ses_else", "/elsewhere"),
        ],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    sweep(&fixture).await;

    assert_eq!(
        sent_to(&fixture.platform).await.as_deref(),
        Some("chat_new"),
        "the newest mapped Chat/Topic in the form's directory receives it"
    );
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "pushed exactly once"
    );
    let card = posted_card(&fixture.platform).await;
    let text = card_text(&card);
    for needle in [
        "context7",
        "请先登录 Context7 再继续",
        "/work",
        "整个目录",
        "其他目录",
    ] {
        assert!(text.contains(needle), "the card must name {needle:?}: {text}");
    }
    // Never the Instant Reminder, never a per-session wait.
    assert!(
        fixture.platform.reminders().await.is_empty(),
        "a Location Form takes no reminder"
    );
    assert!(!fixture.app.question.is_pending_for("ses_new").await);
    assert!(!fixture.app.question.is_pending_for("").await);
}

/// A Session mapped inside a Topic is reached through its topic anchor, not
/// the Chat lobby.
#[tokio::test]
async fn a_topic_location_form_replies_to_its_topic_anchor() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_topic"))],
        &[topic_entry("omt_topic", "ses_topic", "/work", Some("msg_anchor"))],
        |_| {},
    )
    .await;

    sweep(&fixture).await;

    assert_eq!(replied_to(&fixture.platform).await.as_deref(), Some("msg_anchor"));
    assert_eq!(
        fixture.platform.sent_cards().await.len(),
        0,
        "never posts into the lobby"
    );
}

/// A topic whose anchor cannot be resolved defers the push: no card, no
/// suppression, and the next sweep retries once the anchor is reachable.
#[tokio::test]
async fn an_unresolved_topic_anchor_defers_the_push_without_falling_back() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_deferred"))],
        &[topic_entry("omt_topic", "ses_topic", "/work", None)],
        |_| {},
    )
    .await;
    fixture
        .platform
        .no_topic_messages
        .store(true, std::sync::atomic::Ordering::SeqCst);

    sweep(&fixture).await;
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "an unresolvable topic anchor sends nothing — not into the lobby"
    );

    fixture
        .platform
        .no_topic_messages
        .store(false, std::sync::atomic::Ordering::SeqCst);
    sweep(&fixture).await;
    assert_eq!(
        replied_to(&fixture.platform).await.as_deref(),
        Some("msg_in_topic_anchor"),
        "the deferred push retries and lands in the topic"
    );
}

/// A hung topic-anchor read is bounded like every other sweep read: the push
/// defers instead of wedging the sweep, and the next sweep retries.
#[tokio::test]
async fn a_hung_topic_anchor_read_defers_the_push_without_wedging_the_sweep() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_hung"))],
        &[topic_entry("omt_topic", "ses_topic", "/work", None)],
        |_| {},
    )
    .await;
    fixture
        .app
        .question
        .list_timeout_ms
        .store(25, std::sync::atomic::Ordering::Relaxed);
    fixture
        .platform
        .hang_topic_messages
        .store(1, std::sync::atomic::Ordering::SeqCst);

    sweep(&fixture).await;
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "a timed-out target walk sends nothing"
    );

    sweep(&fixture).await;
    assert_eq!(
        replied_to(&fixture.platform).await.as_deref(),
        Some("msg_in_topic_anchor"),
        "the next sweep retries and lands"
    );
}

/// A form whose directory has no mapped Chat/Topic has no target: nothing is
/// sent and nothing suppressed. The sweep only lists mapped directories, so
/// this branch is otherwise reachable only as a listing→delivery race; the
/// test drives the real surface path directly, then proves a later mapping
/// still delivers (no suppression was recorded).
#[tokio::test]
async fn a_directory_without_a_mapped_chat_sends_nothing_and_suppresses_nothing() {
    use crate::bridge::request::kind::PendingRequest;

    let fixture = fixture(
        false,
        &[("/work", location_form("frm_unmapped"))],
        &[entry("chat_1", "ses_1", "/elsewhere")],
        |_| {},
    )
    .await;
    let handles = fixture.app.flow_handles();
    let req = PendingRequest::Question(location_form("frm_unmapped"));
    let mut seen = std::collections::HashSet::new();
    fixture
        .app
        .question
        .surface_location_form_for_request(&handles, &req, "/work", &mut seen)
        .await;

    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "an unmapped directory must not guess a chat"
    );

    // The mapping appears: the next sweep must still deliver, proving the
    // first attempt recorded nothing and suppressed nothing.
    seed_entry(&fixture.app, entry("chat_1", "ses_1", "/work")).await;
    sweep(&fixture).await;
    assert_eq!(
        sent_to(&fixture.platform).await.as_deref(),
        Some("chat_1"),
        "a later mapping still delivers the form"
    );
}

/// A definitively failed send is not recorded, so the next complete sweep
/// retries it.
#[tokio::test]
async fn a_failed_location_form_push_retries_on_the_next_sweep() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_retry"))],
        &[topic_entry("omt_topic", "ses_topic", "/work", Some("msg_anchor"))],
        |_| {},
    )
    .await;
    fixture
        .platform
        .given_reply_card_outcomes(ReplyOutcome::Failed, 1);

    sweep(&fixture).await;
    assert!(posted_cards(&fixture.platform).await.is_empty());
    sweep(&fixture).await;
    assert_eq!(
        replied_to(&fixture.platform).await.as_deref(),
        Some("msg_anchor"),
        "the retry lands the card"
    );
}

/// Answering a Location Form routes through the directory path (never the
/// session route), carrying the directory whose list produced the form.
#[tokio::test]
async fn answering_routes_the_location_form_with_its_directory() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_answer"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");

    let result = fixture.app.host_action(answer).await.expect("a click result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the click settles the card"
    );

    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "frm_answer");
    assert!(calls[0].1.is_some(), "an answer carries the keyed values");
    assert_eq!(
        calls[0].2.as_deref(),
        Some("/work"),
        "the reply carries the listing directory"
    );
    assert!(
        fixture.backend.reply_question_routes.lock().await.is_empty(),
        "a Location Form must never take the session route"
    );
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_answer").is_none(),
        "a settled Location Form clears its record immediately, not at the next sweep"
    );
}

/// A typed (form-submitted) Location Form answer survives the name-only
/// callback shape: Feishu omits `action.value`, `ws.rs` rebuilds the routing
/// from `submit|<req>||<i>` (no directory, no owner marker), and the flow must
/// still recover the remembered owner and directory.
#[tokio::test]
async fn a_typed_location_answer_keeps_its_directory_route() {
    let fixture = fixture(
        false,
        &[("/work", typed_location_form("frm_typed"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;

    let payload = serde_json::json!({
        "event": {
            "action": {
                "name": "submit|frm_typed||0",
                "form_value": {"custom_0": "hello"},
            }
        }
    });
    let value = crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes()).expect("value");
    assert!(
        value.get("directory").is_none(),
        "the name-only rebuild carries no directory: {value}"
    );
    assert!(
        value.get("location_form").is_none(),
        "the name-only rebuild carries no owner marker: {value}"
    );

    let result = fixture
        .app
        .host_action(value)
        .await
        .expect("a typed submit result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the typed answer settles the card"
    );

    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].2.as_deref(),
        Some("/work"),
        "the remembered owner recovers the listing directory"
    );
    let answers = calls[0].1.as_ref().expect("keyed answers");
    assert_eq!(
        answers[0].value,
        Some(crate::backend::types::FormValue::Text("hello".into())),
        "the typed text reaches the form reply"
    );
}

/// A required legacy V2 string with no minLength rejects an explicit empty
/// card submission instead of replying `""`; a real value still submits.
#[tokio::test]
async fn legacy_required_string_location_form_keeps_empty_unanswered() {
    let fixture = fixture(
        false,
        &[("/work", required_typed_location_form("frm_required_empty"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;

    let payload = serde_json::json!({
        "event": {
            "action": {
                "name": "submit|frm_required_empty||0",
                "form_value": {"custom_0": ""},
            }
        }
    });
    let value = crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes()).expect("value");
    let result = fixture.app.host_action(value).await.expect("a validation result");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("必填")),
        "the legacy required field rejects empty: {:?}",
        result.toast
    );
    assert!(result.card.is_none(), "a rejected click does not settle the form");
    assert!(
        fixture.backend.location_reply_calls.lock().await.is_empty(),
        "legacy required empty string must not submit an accept answer"
    );

    let valid = serde_json::json!({
        "event": {
            "action": {
                "name": "submit|frm_required_empty||0",
                "form_value": {"custom_0": "hello"},
            }
        }
    });
    let value = crate::feishu::ws::extract_card_action_value(valid.to_string().as_bytes()).expect("value");
    let result = fixture
        .app
        .host_action(value)
        .await
        .expect("a typed submit result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "a valid typed value still settles the location form"
    );
    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    let answers = calls[0].1.as_ref().expect("keyed answers");
    assert_eq!(
        answers[0].value,
        Some(crate::backend::types::FormValue::Text("hello".into())),
        "the non-empty answer reaches the Location Form reply"
    );
}

/// Cancelling uses the same Location route and remains an explicit decline.
#[tokio::test]
async fn cancelling_declines_through_the_location_route() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_cancel"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let reject = button_with_reply(&card, "reject").expect("a cancel control");
    fixture.app.host_action(reject).await.expect("a click result");

    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1.is_none(), "a cancel carries no answers");
    assert_eq!(calls[0].2.as_deref(), Some("/work"));
    assert!(fixture.backend.reply_question_routes.lock().await.is_empty());
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_cancel").is_none(),
        "a cancelled Location Form clears its record immediately"
    );
}

/// 「稍后」 withdraws the card and releases its Message Pin without declining:
/// no cancel call, the form stays pending, and no sweep auto-declines it.
#[tokio::test]
async fn defer_withdraws_the_card_and_releases_the_pin_without_declining() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_defer"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true)],
        "the waiting card is pinned"
    );
    assert!(
        fixture.platform.reminders().await.is_empty(),
        "a Location Form takes a message pin but never an Instant Reminder"
    );
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    // A real click names the card it landed on; the ack is that card's only
    // write (a PATCH from inside the handler is undone by the ack).
    let result = fixture
        .app
        .host_action_on_message(defer, "msg_sent")
        .await
        .expect("a click result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"), "the defer landed");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理") && card_text(card).contains("/mcp")),
        "the ack paints the deferred card and names the way back through /mcp"
    );
    assert!(
        updates_with_targets(&fixture.platform).await.is_empty(),
        "the clicked card is not PATCHed"
    );

    assert!(
        fixture.backend.location_reply_calls.lock().await.is_empty(),
        "稍后 must not decline or answer the form"
    );
    assert!(
        fixture.backend.reply_question_routes.lock().await.is_empty(),
        "稍后 must not reach the session route"
    );
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "稍后 releases the pin immediately"
    );

    // No timer, no auto-decline: later sweeps leave the pending form alone and
    // do not push a second card.
    sweep_with(&fixture, &mut seen).await;
    sweep_with(&fixture, &mut seen).await;
    assert!(
        fixture.backend.location_reply_calls.lock().await.is_empty(),
        "nothing may decline the deferred form on its own"
    );
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1, "no second push");

    // The form is still pending: a click on the withdrawn card still answers.
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    let result = fixture.app.host_action(answer).await.expect("a click result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the form stayed pending and answerable"
    );
    assert_eq!(
        fixture.backend.location_reply_calls.lock().await.len(),
        1,
        "the later click reaches the backend"
    );
}

/// The in-place card PATCHes, as `(message_id, text)` in call order.
async fn updates_with_targets(platform: &RecordingPlatform) -> Vec<(String, String)> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::UpdateMessage { message_id, card } => Some((message_id.clone(), card_text(card))),
            _ => None,
        })
        .collect()
}

/// The ordinary click — the Host hits 「稍后」 on the very card the flow tracks
/// — needs no PATCH: the click's own ack paints the deferred card, and a PATCH
/// issued inside the handler would be undone when that ack lands (ADR-0103).
#[tokio::test]
async fn a_defer_on_the_tracked_card_rides_the_ack_alone() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_defer_same"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    let tracked = fixture
        .app
        .question
        .sent_cards
        .lock()
        .await
        .get("frm_defer_same")
        .expect("the push tracked its card")
        .message_id
        .clone();

    let result = fixture
        .app
        .host_action_on_message(defer, &tracked)
        .await
        .expect("a click result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"));
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "the ack carries the deferred card"
    );
    assert!(
        updates_with_targets(&fixture.platform).await.is_empty(),
        "the ack is the clicked card's only write"
    );
}

/// With no tracked entry the click's ack is the only write; the click still
/// defers instead of reporting success over an unchanged form (issue #1254).
#[tokio::test]
async fn a_defer_without_a_tracked_card_paints_the_clicked_one_through_the_ack() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_defer_untracked"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    // The tracked entry is lost — the production shape the log shows: the
    // dismissal commits, the pin is released, and no card write is attempted.
    fixture
        .app
        .question
        .sent_cards
        .lock()
        .await
        .remove("frm_defer_untracked");

    let (result, logs) = capture_logs(fixture.app.host_action_on_message(defer, "om_clicked")).await;
    let result = result.expect("a click result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"));
    assert_line_level(&logs, "no tracked standalone card at defer time", "WARN");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "the clicked card is painted by the ack"
    );
    assert!(
        updates_with_targets(&fixture.platform).await.is_empty(),
        "nothing tracked means nothing to PATCH"
    );
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_defer_untracked").unwrap()["state"],
        "Dismissed",
        "the durable dismissal still leads"
    );
}

/// When the clicked card is not the tracked one (an older card still live after
/// a reopen), the ack paints the clicked card and the tracked one is PATCHed —
/// the one case an ack cannot reach. The PATCH runs while the click's answer
/// claim is held, so an answer on that card cannot settle underneath it.
#[tokio::test]
async fn a_defer_patches_only_the_tracked_card_and_acks_the_clicked_one() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_defer_two"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    assert!(
        fixture
            .app
            .question
            .sent_cards
            .lock()
            .await
            .contains_key("frm_defer_two"),
        "the push tracked its card"
    );

    let (result, logs) = capture_logs(fixture.app.host_action_on_message(defer, "om_older")).await;
    let result = result.expect("a click result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"));
    assert_line_level(
        &logs,
        "the clicked card om_older differs from the tracked card",
        "INFO",
    );
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "the clicked card is painted by the ack"
    );
    let updates = updates_with_targets(&fixture.platform).await;
    assert_eq!(
        updates
            .iter()
            .map(|(target, _)| target.as_str())
            .collect::<Vec<_>>(),
        vec!["msg_sent"],
        "only the non-clicked tracked card is PATCHed: {updates:?}"
    );
    assert!(updates[0].1.contains("已稍后处理"));
    assert!(
        !fixture
            .app
            .question
            .sent_cards
            .lock()
            .await
            .contains_key("frm_defer_two"),
        "the deferred form has no tracked card"
    );
}

/// A failed PATCH of the non-clicked tracked card is the accepted orphan: the
/// click still paints the card the Host is looking at, and the dismissal holds.
#[tokio::test]
async fn a_failed_other_card_patch_still_paints_the_clicked_card_through_the_ack() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_defer_retry"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.platform.fail_update(UpdateFailure::Permanent, 1);

    let (result, logs) = capture_logs(fixture.app.host_action_on_message(defer, "om_clicked")).await;
    let result = result.expect("a click result");
    assert_eq!(
        result.toast.as_deref(),
        Some("已稍后处理"),
        "the dismissal commits even when a PATCH fails"
    );
    assert_line_level(&logs, "the card PATCH on msg_sent did not land", "WARN");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "the clicked card's ack does not depend on the other PATCH"
    );
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_defer_retry").unwrap()["state"],
        "Dismissed"
    );
}

/// With no tracked entry and no clicked card the dismissal still commits; the
/// click only WARNs, and `/mcp` remains the way back.
#[tokio::test]
async fn a_defer_with_no_card_to_withdraw_still_commits_the_dismissal() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_defer_none"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    fixture
        .app
        .question
        .sent_cards
        .lock()
        .await
        .remove("frm_defer_none");
    let deferred = crate::feishu::card::question::build_location_form_deferred_card(Some("x"), None);
    let handles = fixture.app.flow_handles();
    let (committed, logs) = capture_logs(fixture.app.question.defer_standalone_surface(
        &handles,
        "frm_defer_none",
        "/work",
        &deferred,
        None,
    ))
    .await;
    assert!(committed, "the dismissal commits");
    assert_line_level(&logs, "neither a tracked card nor a clicked card", "WARN");
    assert!(
        fixture.platform.updated_cards().await.is_empty(),
        "nothing was PATCHed"
    );
    assert_eq!(
        fixture.app.question.location_form_state("frm_defer_none"),
        Some(crate::bridge::surfaces::LocationFormState::Dismissed)
    );
}

/// A partial multi-select survives 「稍后」 → reopen → submit: the fresh card
/// paints the remembered selection, and the next toggle acts on what the card
/// shows rather than on a hidden, undisplayed set.
#[tokio::test]
async fn a_partial_multi_select_round_trips_through_defer_and_reopen() {
    let fixture = fixture(
        false,
        &[("/work", multi_location_form("frm_multi"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let staging = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "staging")
        .map(|button| button["value"].clone())
        .expect("a staging option");
    fixture
        .app
        .host_action(staging.clone())
        .await
        .expect("a toggle result");

    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a defer result");

    let req = PendingRequest::Question(multi_location_form("frm_multi"));
    let handles = fixture.app.flow_handles();
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened
    );
    let reopened = posted_cards(&fixture.platform)
        .await
        .into_iter()
        .last()
        .expect("the reopened card");
    let text = card_text(&reopened);
    assert!(
        text.contains("已选：staging"),
        "the reopen paints the remembered selection: {text}"
    );
    assert!(
        card_buttons(&reopened)
            .iter()
            .any(|button| button["value"]["answer"] == "staging"
                && button["text"]["content"] == "✅ staging"),
        "the selected option renders checked: {reopened}"
    );

    // Clicking production ADDS to the visible selection (it does not act on an
    // empty hidden set and leave staging unshown).
    let production = card_buttons(&reopened)
        .into_iter()
        .find(|button| button["value"]["answer"] == "production")
        .map(|button| button["value"].clone())
        .expect("a production option");
    let added = fixture
        .app
        .host_action(production)
        .await
        .expect("a toggle result");
    assert!(
        added
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已选：staging、production")),
        "both selections are visible: {:?}",
        added.card
    );

    let confirm = card_buttons(&reopened)
        .into_iter()
        .find(|button| button["value"]["reply"] == "confirm")
        .map(|button| button["value"].clone())
        .expect("a confirm control");
    fixture.app.host_action(confirm).await.expect("a confirm result");
    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "the confirmed selection is submitted");
    assert_eq!(
        calls[0].1.as_ref().expect("answers")[0].value,
        Some(crate::backend::types::FormValue::List(vec![
            "staging".into(),
            "production".into()
        ])),
        "the submitted answer is the selection the card showed"
    );
}

/// #1283: a Location Form's option page persists in the partial record and a
/// restart restores it when the form is reopened.
#[tokio::test]
async fn a_location_form_option_page_survives_restart_and_reopen() {
    let fixture = fixture(
        false,
        &[("/work", option_paged_location_form("frm_options"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    assert!(card_text(&card).contains("选项 1–12 / 20"), "page 1: {card}");
    let turn = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["reply"] == "option_page")
        .map(|button| button["value"].clone())
        .expect("the next option-page control");
    assert_eq!(turn["option_page"], 1);
    let turned = fixture.app.host_action(turn).await.expect("a page turn result");
    let card = turned.card.expect("the next page repaints");
    assert!(
        card_text(&card).contains("选项 13–20 / 20"),
        "page 2: {}",
        card_text(&card)
    );
    let persisted = persisted_location_form(&fixture.session_file(), "frm_options").expect("the push record");
    assert_eq!(
        persisted["partial"]["option_pages"][0], 1,
        "the option page is in the partial record"
    );

    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a defer result");
    let session_file = fixture.session_file();
    let (app, platform, _backend) = restart_fixture(
        &session_file,
        &[("/work", option_paged_location_form("frm_options"))],
    )
    .await;
    let req = PendingRequest::Question(option_paged_location_form("frm_options"));
    let handles = app.flow_handles();
    assert_eq!(
        app.question.reopen_location_form(&handles, &req, "/work").await,
        ReopenOutcome::Reopened,
        "the restarted form reopens"
    );
    let reopened = posted_card(&platform).await;
    assert!(
        card_text(&reopened).contains("选项 13–20 / 20"),
        "the restored page paints on the reopened card: {}",
        card_text(&reopened)
    );
}

/// A restart restores a Location Form's partial multi-select into its state
/// WITHOUT repainting the live card: confirming the visible card then submits
/// the visible selection, not an empty list (ADR-0103).
#[tokio::test]
async fn a_restart_restores_a_partial_multi_select_before_confirm() {
    let fixture = fixture(
        false,
        &[("/work", multi_location_form("frm_multi_restart"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let staging = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "staging")
        .map(|button| button["value"].clone())
        .expect("a staging option");
    fixture.app.host_action(staging).await.expect("a toggle result");

    let persisted =
        persisted_location_form(&fixture.session_file(), "frm_multi_restart").expect("the push record");
    assert_eq!(persisted["partial"]["display"][0][0], "staging");

    let session_file = fixture.session_file();
    let (app, platform, backend) = restart_fixture(
        &session_file,
        &[("/work", multi_location_form("frm_multi_restart"))],
    )
    .await;
    // The read succeeds, so this is a real live-card re-adoption (not the
    // unknown-read fallback).
    platform.given_card_view("msg_sent", serde_json::json!({ "body": { "elements": [] } }));
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "a live card is re-adopted, never repainted or duplicated"
    );

    let confirm = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["reply"] == "confirm")
        .map(|button| button["value"].clone())
        .expect("a confirm control");
    let result = app.host_action(confirm).await.expect("a confirm result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the confirm submits"
    );
    let calls = backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.as_ref().expect("answers")[0].value,
        Some(crate::backend::types::FormValue::List(vec!["staging".into()])),
        "the submitted answer is the selection the card showed"
    );
}

/// An external acknowledgement is a fixed `"true"` final slot: after a restart
/// the visible acknowledgement is still included when the Host submits the
/// remaining (skipped) question.
#[tokio::test]
async fn an_external_acknowledgement_survives_restart_and_is_submitted() {
    let fixture = fixture(
        false,
        &[("/work", external_location_form("frm_external_restart"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let ack = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "true")
        .map(|button| button["value"].clone())
        .expect("the external acknowledgement");
    let result = fixture
        .app
        .host_action(ack)
        .await
        .expect("an acknowledgement result");
    let card_after = result.card.expect("the remaining question's card");
    let persisted =
        persisted_location_form(&fixture.session_file(), "frm_external_restart").expect("the record");
    assert_eq!(
        persisted["partial"]["display"][0],
        serde_json::json!(["true"]),
        "the external acknowledgement is persisted as a final slot"
    );
    assert_eq!(persisted["partial"]["done"][0], true);

    let session_file = fixture.session_file();
    let (app, platform, backend) = restart_fixture(
        &session_file,
        &[("/work", external_location_form("frm_external_restart"))],
    )
    .await;
    platform.given_card_view("msg_sent", serde_json::json!({ "body": { "elements": [] } }));
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;

    let submit = button_with_reply(&card_after, "submit").expect("the skip/submit control");
    let result = app.host_action(submit).await.expect("a submit result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the submit settles the form"
    );
    let calls = backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    let answers = calls[0].1.as_ref().expect("answers");
    assert_eq!(
        answers[0].value,
        Some(crate::backend::types::FormValue::Bool(true)),
        "the visible external acknowledgement is in the submitted answers"
    );
}

/// A custom multi-select entry is a deliberate toggle, not a draft: it is
/// persisted, and after a restart the card's confirm submits that token rather
/// than an empty list (ADR-0103).
#[tokio::test]
async fn a_custom_multi_select_toggle_survives_restart_and_confirm_submits_it() {
    let fixture = fixture(
        false,
        &[("/work", custom_multi_location_form("frm_custom_restart"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let custom = serde_json::json!({
        "action": "question",
        "reply": "custom",
        "request_id": "frm_custom_restart",
        "session_id": "",
        "directory": "/work",
        "question_index": 0,
        "answer": "custom-token",
        "location_form": true,
    });
    let result = fixture
        .app
        .host_action(custom)
        .await
        .expect("a custom toggle result");
    let card = result.card.expect("the re-rendered card");
    assert!(
        card_text(&card).contains("custom-token"),
        "the card shows the custom selection: {}",
        card_text(&card)
    );

    let persisted =
        persisted_location_form(&fixture.session_file(), "frm_custom_restart").expect("the record");
    assert_eq!(
        persisted["partial"]["display"][0],
        serde_json::json!(["custom-token"]),
        "the custom toggle is persisted with the wire selection"
    );

    let session_file = fixture.session_file();
    let (app, platform, backend) = restart_fixture(
        &session_file,
        &[("/work", custom_multi_location_form("frm_custom_restart"))],
    )
    .await;
    platform.given_card_view("msg_sent", serde_json::json!({ "body": { "elements": [] } }));
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "the live card is re-adopted, never repainted"
    );

    let confirm = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["reply"] == "confirm")
        .map(|button| button["value"].clone())
        .expect("a confirm control");
    let result = app.host_action(confirm).await.expect("a confirm result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the confirm submits"
    );
    let calls = backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.as_ref().expect("answers")[0].value,
        Some(crate::backend::types::FormValue::List(vec![
            "custom-token".into()
        ])),
        "the restored custom toggle is the submitted answer"
    );
}

/// A Location Form's persisted partial state holds a clicked option's WIRE
/// value, never its display label (ADR-0103).
#[tokio::test]
async fn a_location_form_record_stores_clicked_wire_values() {
    let fixture = fixture(
        false,
        &[("/work", wire_value_location_form("frm_wire"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let option = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "wire_deploy")
        .map(|button| button["value"].clone())
        .expect("the option's wire value");
    fixture.app.host_action(option).await.expect("a toggle result");
    let persisted = persisted_location_form(&fixture.session_file(), "frm_wire").expect("the record");
    assert_eq!(
        persisted["partial"]["display"][0],
        serde_json::json!(["wire_deploy"]),
        "the clicked wire value is persisted, not its display label"
    );

    let raw = persisted.to_string();
    assert!(
        !raw.contains("Deploy"),
        "the display label is not persisted: {raw}"
    );
}

/// A single-select `String` option's wire value survives a restart and is what
/// the eventual submit carries — the positive branch of
/// `persisted_field_value`, not just its multi-select arm.
#[tokio::test]
async fn a_string_wire_value_survives_restart_and_is_submitted() {
    let fixture = fixture(
        false,
        &[("/work", string_wire_value_location_form("frm_string_wire"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let option = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "wire_deploy")
        .map(|button| button["value"].clone())
        .expect("the option's wire value");
    let result = fixture
        .app
        .host_action(option)
        .await
        .expect("a single-select answer");
    let card_after = result.card.expect("the next question's card");
    let persisted = persisted_location_form(&fixture.session_file(), "frm_string_wire").expect("the record");
    assert_eq!(
        persisted["partial"]["display"][0],
        serde_json::json!(["wire_deploy"]),
        "the String option's wire value is persisted"
    );
    assert!(
        !persisted.to_string().contains("Deploy"),
        "its display label is not persisted"
    );

    let session_file = fixture.session_file();
    let (app, platform, backend) = restart_fixture(
        &session_file,
        &[("/work", string_wire_value_location_form("frm_string_wire"))],
    )
    .await;
    platform.given_card_view("msg_sent", serde_json::json!({ "body": { "elements": [] } }));
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;

    let confirm = card_buttons(&card_after)
        .into_iter()
        .find(|button| button["value"]["answer"] == "true")
        .map(|button| button["value"].clone())
        .expect("the boolean answer");
    app.host_action(confirm).await.expect("the final answer");
    let calls = backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1.as_ref().expect("answers")[0].value,
        Some(crate::backend::types::FormValue::Text("wire_deploy".into())),
        "the submit carries the clicked wire value, not the label"
    );
}

/// A boolean answer is the renderer's literal `"true"`/`"false"` button value,
/// which the persisted-value filter accepts.
#[tokio::test]
async fn a_boolean_location_answer_is_persisted_as_its_literal_value() {
    let fixture = fixture(
        false,
        &[("/work", boolean_location_form("frm_boolean"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let yes = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "true")
        .map(|button| button["value"].clone())
        .expect("the 是 button");
    fixture.app.host_action(yes).await.expect("a boolean answer");
    let persisted = persisted_location_form(&fixture.session_file(), "frm_boolean").expect("the record");
    assert_eq!(
        persisted["partial"]["display"][0],
        serde_json::json!(["true"]),
        "the literal boolean value is persisted"
    );
}

/// Free-text answers are not toggles: a typed value never reaches the record.
#[tokio::test]
async fn a_location_form_record_drops_free_text_answers() {
    let fixture = fixture(
        false,
        &[("/work", free_text_location_form("frm_free_text"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let custom = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "frm_free_text",
        "session_id": "",
        "directory": "/work",
        "question_index": 0,
        "answer": "a value I typed",
        "location_form": true,
    });
    fixture.app.host_action(custom).await.expect("a custom result");
    let persisted = persisted_location_form(&fixture.session_file(), "frm_free_text").expect("the record");
    assert!(
        persisted.get("partial").is_none_or(serde_json::Value::is_null),
        "a free-text answer leaves no partial selection: {persisted}"
    );
    assert!(
        !persisted.to_string().contains("a value I typed"),
        "typed text is not persisted: {persisted}"
    );
}

/// A card PATCH that fails after the durable dismissal still commits the
/// defer: the pin is released and the old card is an accepted live orphan
/// (answerable, but no longer the tracked surface; `/mcp` reopens).
#[tokio::test]
async fn a_failed_card_patch_still_commits_the_defer_and_releases_the_pin() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_defer_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true)]
    );

    fixture.platform.fail_update(UpdateFailure::Permanent, 1);
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    let result = fixture.app.host_action(defer).await.expect("a click result");
    assert_eq!(
        result.toast.as_deref(),
        Some("已稍后处理"),
        "the durable dismissal commits even when its card PATCH fails"
    );
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "a committed dismissal paints the deferred card through the ack even when the PATCH failed"
    );
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "a committed defer releases the pin even when the PATCH did not land"
    );
    // The old live card remains answerable (the accepted orphan), but it is no
    // longer the sent-card record the sweep tracks.
    assert!(
        !fixture
            .app
            .question
            .sent_cards
            .lock()
            .await
            .contains_key("frm_defer_fail"),
        "the promised dismissal drops the sent-card entry"
    );
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    fixture.app.host_action(answer).await.expect("a click result");
    assert_eq!(
        fixture.backend.location_reply_calls.lock().await.len(),
        1,
        "the old live card still answers"
    );
}

/// A retryable 404 (wrong location, or a cancelled pooled loser) keeps the
/// card and its record; a retry then succeeds, and only a complete sweep that
/// no longer lists the form withdraws it.
#[tokio::test]
async fn a_retryable_404_keeps_the_location_card_and_allows_a_retry() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_404"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.location_form_reply_404_retryable();
        },
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    let result = fixture
        .app
        .host_action(answer.clone())
        .await
        .expect("a click result");

    assert!(
        result.card.is_none(),
        "a retryable refusal must not replace the still-live card"
    );
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("未送达")),
        "the user is told the answer did not land: {:?}",
        result.toast
    );
    // The form is still listed: a sweep must neither duplicate nor stale it.
    sweep(&fixture).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "the pushed record survives, so no second card is posted"
    );
    assert!(
        fixture
            .platform
            .updated_cards()
            .await
            .iter()
            .all(|card| !card_text(card).contains("已处理")),
        "a still-listed form must not be marked handled"
    );

    // The failure clears: the same card's click is retryable.
    fixture
        .backend
        .location_form_retryable_404
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let retry = fixture.app.host_action(answer).await.expect("a retry result");
    assert!(
        retry
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the retry lands"
    );
    let calls = fixture.backend.location_reply_calls.lock().await.clone();
    assert_eq!(calls.len(), 2, "both attempts reached the backend");
    assert_eq!(calls[1].2.as_deref(), Some("/work"));
}

/// A late click on a withdrawn Location Form card takes the benign
/// already-handled path: it never reaches the backend and never claims a
/// decision.
#[tokio::test]
async fn a_late_click_on_a_withdrawn_location_card_is_handled() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_late"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");

    // Another client settles it; the complete sweep withdraws the card.
    fixture.backend.question_resolved_by_another("frm_late").await;
    sweep(&fixture).await;

    let result = fixture
        .app
        .host_action(answer)
        .await
        .expect("a late click still answers");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已处理")),
        "a late click gets the neutral handled receipt"
    );
    assert!(
        fixture.backend.location_reply_calls.lock().await.is_empty(),
        "a late click never reaches the backend"
    );
}

/// A 409 (already settled) takes the benign handled path: the card settles and
/// nothing survives.
#[tokio::test]
async fn a_settled_409_takes_the_handled_path() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_409"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.location_form_already_settled();
        },
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    let result = fixture.app.host_action(answer).await.expect("a click result");

    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已处理")),
        "409 is a neutral handled receipt: {:?}",
        result.card
    );
}

/// A URL-mode elicitation renders its link and an acknowledgement; it is not a
/// text input.
#[tokio::test]
async fn a_url_mode_elicitation_renders_its_link_and_acknowledgement() {
    let mut form = location_form("frm_url");
    form.questions = vec![QuestionInfo {
        key: "signin".into(),
        question: "打开登录页".into(),
        header: "登录".into(),
        kind: FormFieldKind::External,
        url: Some("https://example.com/oauth".into()),
        ..Default::default()
    }];
    let fixture = fixture(
        false,
        &[("/work", form)],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let text = card_text(&card);
    assert!(
        text.contains("https://example.com/oauth"),
        "link rendered: {text}"
    );
    assert!(text.contains("我已了解"), "acknowledgement rendered: {text}");
    assert!(
        button_with_reply(&card, "answer").is_some(),
        "the URL acknowledgement is an answer control"
    );
}

/// A secret-format Location Form is uncollectable: the existing secret-input
/// reason is shown and it can only be declined — never rendered as an input.
#[tokio::test]
async fn a_secret_location_form_is_uncollectable_and_only_declinable() {
    let mut form = location_form("frm_secret");
    form.questions = vec![QuestionInfo {
        key: "token".into(),
        question: "API token".into(),
        header: "Token".into(),
        kind: FormFieldKind::String,
        secret: true,
        ..Default::default()
    }];
    form.uncollectable = Some(UncollectableReason::SecretInput);
    let fixture = fixture(
        false,
        &[("/work", form)],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let text = card_text(&card);
    assert!(text.contains("私密输入"), "the secret reason is shown: {text}");
    assert!(
        !card.to_string().contains("\"tag\":\"input\""),
        "never an input control: {card}"
    );
    assert!(
        button_with_reply(&card, "reject").is_some(),
        "the only decision is an explicit decline"
    );
    assert!(
        text.contains("🚫 取消"),
        "a Location Form's decline is labelled 取消: {text}"
    );
    assert!(
        button_with_reply(&card, "defer").is_none(),
        "a secret form is decline-only: 「稍后」 would leave an unanswerable form with no card"
    );
}

/// A session-backed elicitation keeps the ordinary Question path: it is
/// answered on the session route, never the Location route.
#[tokio::test]
async fn a_session_backed_form_keeps_the_session_route() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.ask_questions(vec![session_form("q_session", "ses_1")]);
    })
    .await;

    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    fixture.app.host_action(answer).await.expect("a click result");

    let routes = fixture.backend.reply_question_routes.lock().await.clone();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].1, "ses_1", "the session route keeps its session id");
    assert_eq!(routes[0].2.as_deref(), Some("/work"));
    assert!(
        fixture.backend.location_reply_calls.lock().await.is_empty(),
        "a session-backed form never takes the Location route"
    );
}

/// A pooled no-caller form can list in several directories with its own form
/// id per holder: each listing gets its own card (no cross-location dedupe).
#[tokio::test]
async fn per_holder_listings_each_get_a_card() {
    let mut first = location_form("frm_a");
    first.server = Some("shared".into());
    let mut second = location_form("frm_b");
    second.server = Some("shared".into());
    let fixture = fixture(
        false,
        &[("/work/a", first), ("/work/b", second)],
        &[
            entry("chat_a", "ses_a", "/work/a"),
            entry("chat_b", "ses_b", "/work/b"),
        ],
        |_| {},
    )
    .await;

    sweep(&fixture).await;

    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "one card per holder"
    );
}

/// A pooled no-caller form's losing holder goes stale through the existing
/// resolved-elsewhere path, and its record is removed with its card: the
/// winner's card is untouched.
#[tokio::test]
async fn a_pooled_losers_stale_card_drops_its_record() {
    let mut first = location_form("frm_win");
    first.server = Some("shared".into());
    let mut second = location_form("frm_lose");
    second.server = Some("shared".into());
    let fixture = fixture(
        false,
        &[("/work/a", first), ("/work/b", second)],
        &[
            entry("chat_a", "ses_a", "/work/a"),
            entry("chat_b", "ses_b", "/work/b"),
        ],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 2);

    // Answering the winner cancels the other holder upstream.
    let cards = posted_cards(&fixture.platform).await;
    let winner = cards
        .iter()
        .find(|card| card_text(card).contains("/work/a"))
        .expect("the winner's card");
    let answer = button_with_reply(winner, "answer").expect("an answer control");
    fixture.app.host_action(answer).await.expect("a click result");
    fixture.backend.question_resolved_by_another("frm_lose").await;
    sweep(&fixture).await;

    assert!(
        persisted_location_form(&fixture.session_file(), "frm_lose").is_none(),
        "the losing holder's record is dropped with its stale card"
    );
    assert!(
        fixture
            .platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("已处理")),
        "the losing card is marked handled"
    );
}

/// Answering releases a Location Form's Message Pin on the next sweep.
#[tokio::test]
async fn answering_releases_the_location_form_pin() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_pin_answer"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true)]
    );

    let card = posted_card(&fixture.platform).await;
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    fixture.app.host_action(answer).await.expect("a click result");
    sweep(&fixture).await;

    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "a settled card releases its pin"
    );
}

/// Cancelling releases a Location Form's Message Pin on the next sweep.
#[tokio::test]
async fn cancelling_releases_the_location_form_pin() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_pin_cancel"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;

    let card = posted_card(&fixture.platform).await;
    let reject = button_with_reply(&card, "reject").expect("a cancel control");
    fixture.app.host_action(reject).await.expect("a click result");
    sweep(&fixture).await;

    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "a cancelled card releases its pin"
    );
}

/// A Location Form that leaves the pending list releases its pin while the
/// card goes stale.
#[tokio::test]
async fn staling_releases_the_location_form_pin() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_pin_stale"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;

    fixture
        .backend
        .question_resolved_by_another("frm_pin_stale")
        .await;
    sweep(&fixture).await;

    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "a stale card releases its pin"
    );
    assert!(
        fixture
            .platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("已处理")),
        "the card goes stale through the resolved-elsewhere path"
    );
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_pin_stale").is_none(),
        "the stale card's Location Form record is removed with its surface"
    );
}

/// A stale Location Form's record must not survive: the form left the pending
/// list, so a later reappearance (the same id listed again) can be pushed
/// instead of being suppressed by a decision that describes a dead card.
#[tokio::test]
async fn a_reappearing_form_after_staling_is_pushed_again() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reappear"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    // Production reuses ONE poll-loop `seen` set across sweeps; sharing it
    // here proves the stale path really frees a genuinely reappearing id.
    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);

    fixture.backend.question_resolved_by_another("frm_reappear").await;
    sweep_with(&fixture, &mut seen).await;
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_reappear").is_none(),
        "the stale pass removed the decision"
    );

    fixture
        .backend
        .replied_questions
        .lock()
        .await
        .remove("frm_reappear");
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "a reappearing form is pushed again once its stale record is gone"
    );
}

/// A card action whose session id is empty (a Location Form has none) never
/// probes `session_info("")`: the empty id names no Session and has no parent
/// chain to walk.
#[tokio::test]
async fn an_empty_session_id_card_action_never_probes_session_info() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |_| {}).await;

    let result = fixture
        .app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "frm_unknown",
            "session_id": "",
            "directory": "/work",
            "question_index": 0,
            "answer": "yes",
        }))
        .await
        .expect("a late click result");

    assert!(
        result.card.is_some(),
        "the click is classified, not a silent no-op"
    );
    assert!(
        !fixture
            .backend
            .session_info_calls
            .lock()
            .await
            .iter()
            .any(String::is_empty),
        "an empty session id must never reach session_info"
    );
}

/// A restart that finds a live Location Form card re-adopts it: no second
/// card is posted, and a click on the persisted card still answers through the
/// directory route.
#[tokio::test]
async fn a_restart_readopts_a_live_location_form_card() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_live"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let session_file = fixture.session_file();
    assert!(
        persisted_location_form(&session_file, "frm_live").is_some(),
        "the push decision is persisted with the surface"
    );

    let (app, platform, backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_live"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;

    assert!(
        posted_cards(&platform).await.is_empty(),
        "a live card is re-adopted, not duplicated"
    );
    assert!(
        platform
            .card_view_reads
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == "msg_sent"),
        "re-adoption reads the persisted card to prove it still exists"
    );
    assert!(
        platform.updated_cards().await.is_empty(),
        "a live card is not repainted, so an unanswered typed field keeps its text"
    );

    let answer = button_with_reply(&card, "answer").expect("an answer control");
    let result = app.host_action(answer).await.expect("a click result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the re-adopted card still answers"
    );
    assert_eq!(
        backend.location_reply_calls.lock().await.len(),
        1,
        "the re-adopted click reaches the Location route"
    );
}

/// A transport/5xx failure on the re-adoption read is UNKNOWN, not "deleted":
/// the live card and its record survive and no duplicate is posted.
#[tokio::test]
async fn a_restart_card_read_failure_keeps_the_live_surface() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_read_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let session_file = fixture.session_file();
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_read_fail"))]).await;
    platform
        .fail_card_view_transport_count
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "an unknown read never posts a duplicate"
    );
    assert!(
        persisted_location_form(&session_file, "frm_read_fail").is_some(),
        "the surface record survives a failed read"
    );
}

/// A timed-out re-adoption read is likewise UNKNOWN: keep the live surface.
#[tokio::test]
async fn a_restart_card_read_timeout_keeps_the_live_surface() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_read_timeout"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let session_file = fixture.session_file();
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_read_timeout"))]).await;
    app.question
        .withdrawal_timeout_ms
        .store(25, std::sync::atomic::Ordering::Relaxed);
    let (entered, release) = platform.pause("card_view", "msg_sent");
    let sweep = tokio::spawn({
        let app = app.clone();
        async move {
            let mut seen = std::collections::HashSet::new();
            sweep_app(&app, &mut seen).await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the re-adoption read is in flight");
    tokio::time::timeout(std::time::Duration::from_secs(2), sweep)
        .await
        .expect("a hung read is bounded")
        .expect("the sweep task joins");
    assert!(
        posted_cards(&platform).await.is_empty(),
        "a timed-out read never posts a duplicate"
    );
    release.notify_waiters();
}

/// A persisted Location Form card deleted while cola was down is proven gone by
/// the re-adoption read (Feishu `230002`) and re-surfaced as a fresh card in
/// the same sweep — ADR-0038's fallback, which ADR-0103 excepts only for a
/// dismissed form.
#[tokio::test]
async fn a_restart_resurfaces_a_deleted_location_form_card() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_deleted"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let session_file = fixture.session_file();

    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_deleted"))]).await;
    // The re-adoption read is the existence proof; make it report the message
    // deleted, as Feishu does for a removed card.
    platform.delete_message("msg_sent");
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;

    let cards = posted_cards(&platform).await;
    assert_eq!(
        cards.len(),
        1,
        "a proven-gone card is re-surfaced instead of staying lost"
    );
    assert!(
        card_text(&cards[0]).contains("Context7"),
        "the fresh card is the Location Form, not a stale receipt"
    );
}

#[tokio::test]
async fn a_restart_does_not_repush_a_deferred_location_form() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_deferred_restart"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    let session_file = fixture.session_file();

    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_deferred_restart"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;

    assert!(
        posted_cards(&platform).await.is_empty(),
        "the persisted dismissal keeps a deferred form withdrawn"
    );
}

/// A failed directory list never reads a pending form as gone: the dismissal
/// survives, and the recovered directory does not re-push the suppressed form.
#[tokio::test]
async fn a_suppressed_form_survives_a_failed_sweep_and_a_recovered_directory() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_suppressed"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);

    // The form resolves while the directory's list is failing. The failed
    // sweep cannot speak for the request, so the record must not be pruned.
    fixture
        .backend
        .question_resolved_by_another("frm_suppressed")
        .await;
    fixture
        .app
        .question
        .list_timeout_ms
        .store(25, std::sync::atomic::Ordering::Relaxed);
    fixture
        .backend
        .hang_list_questions
        .store(1, std::sync::atomic::Ordering::SeqCst);
    sweep(&fixture).await;

    // The directory recovers and lists the same form again: the dismissal is
    // still there, so nothing is pushed.
    fixture.backend.replied_questions.lock().await.clear();
    sweep(&fixture).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "a failed list must not read the suppressed form as gone"
    );
}

/// The record is pruned once a complete sweep can speak for the request: a
/// form that resolved loses its dismissal, so a later pending form with the
/// same id is pushed again.
#[tokio::test]
async fn a_location_form_record_is_pruned_only_by_a_complete_sweep() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_prune"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    // Production reuses ONE poll-loop `seen` set for the process's lifetime;
    // every sweep here shares it so the prune/seen interaction is real, not
    // reset by the test helper.
    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_prune").is_some(),
        "the dismissal is persisted"
    );

    // The durable dismissal suppresses the still-pending form, even though
    // the shared `seen` set remembers the original push.
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "the persisted dismissal suppresses the next sweep"
    );

    // Gone, and every one of these sweeps lists every directory successfully:
    // the omission grace runs out, the record is pruned, and the prune must
    // release the id from `seen`.
    fixture.backend.question_resolved_by_another("frm_prune").await;
    for _ in 0..crate::bridge::request::flow::LOCATION_FORM_OMISSION_GRACE_SWEEPS {
        sweep_with(&fixture, &mut seen).await;
    }
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_prune").is_none(),
        "consecutive complete sweeps prune the resolved form's record"
    );

    // The id is pending again with no dismissal left behind and no stale
    // `seen` entry: it must be pushed again.
    fixture.backend.replied_questions.lock().await.clear();
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "a re-listed form is pushed after its pruned record released `seen`"
    );
}

/// A live Location Form whose directory is unmapped (`/switch forget`) is not
/// said to be resolved by a sweep that cannot list that directory: the card
/// stays live, the record and partial selection survive, and remapping does not
/// duplicate the push.
#[tokio::test]
async fn an_unmapped_directory_keeps_its_live_location_form_card() {
    let fixture = fixture(
        false,
        &[("/work", multi_location_form("frm_unmap"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let staging = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["answer"] == "staging")
        .map(|button| button["value"].clone())
        .expect("a staging option");
    fixture.app.host_action(staging).await.expect("a toggle result");
    let updates_before = fixture.platform.updated_cards().await.len();

    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    fixture
        .app
        .sessions
        .lock()
        .await
        .remove_thread_persist(&key)
        .expect("forget the mapping");
    sweep(&fixture).await;

    assert_eq!(
        fixture.platform.updated_cards().await.len(),
        updates_before,
        "an unmapped directory's card is not repainted as handled"
    );
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);
    let record = persisted_location_form(&fixture.session_file(), "frm_unmap")
        .expect("the Location Form record survives an unmapped sweep");
    assert_eq!(record["partial"]["display"][0][0], "staging");

    // Remapping the same directory must not duplicate the still-live card.
    seed_entry(&fixture.app, entry("chat_1", "ses_1", "/work")).await;
    sweep(&fixture).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "the kept record suppresses a second push after remapping"
    );
}

/// A dismissed form survives a **transient** complete-sweep omission: the
/// omission grace keeps the record (and `seen`) so the re-listed form stays
/// withdrawn (ADR-0103). This is an omission, not another client's resolution.
#[tokio::test]
async fn a_transient_omission_keeps_a_dismissed_form_suppressed() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_transient_omission"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    fixture
        .backend
        .omit_question_from_list("frm_transient_omission")
        .await;
    sweep_with(&fixture, &mut seen).await;
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_transient_omission").is_some(),
        "one complete-sweep omission does not prune the dismissal"
    );
    assert!(
        fixture.backend.replied_questions.lock().await.is_empty(),
        "the form was omitted, never resolved"
    );

    fixture
        .backend
        .restore_question_to_list("frm_transient_omission")
        .await;
    sweep_with(&fixture, &mut seen).await;
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_transient_omission").is_some(),
        "the re-listed form's omission counter resets"
    );
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "the still-dismissed form is not pushed again"
    );
}

/// Only a run of complete-sweep omissions (the grace) ends a dismissal; the
/// pruned id is released from `seen`, so a later re-listing is a new request
/// and is pushed.
#[tokio::test]
async fn a_dismissed_form_pruned_after_the_omission_grace_is_repushed() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_prune_reappear"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    let mut seen = std::collections::HashSet::new();
    sweep_with(&fixture, &mut seen).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    fixture
        .backend
        .omit_question_from_list("frm_prune_reappear")
        .await;
    for _ in 0..crate::bridge::request::flow::LOCATION_FORM_OMISSION_GRACE_SWEEPS {
        sweep_with(&fixture, &mut seen).await;
    }
    assert!(
        persisted_location_form(&fixture.session_file(), "frm_prune_reappear").is_none(),
        "the omission grace ran out and pruned the dismissal"
    );

    fixture
        .backend
        .restore_question_to_list("frm_prune_reappear")
        .await;
    sweep_with(&fixture, &mut seen).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "the re-listed form is pushed after the pruned record released `seen`"
    );
}

/// The shared `Surfaces` record is pruned only by the flow that owns the kind:
/// a healthy Permission sweep must not delete a Question Location Form's
/// decision (its `pending` never contains a form id).
#[tokio::test]
async fn a_permission_sweep_does_not_prune_a_location_form_decision() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_cross_flow"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    let session_file = fixture.session_file();
    assert!(persisted_location_form(&session_file, "frm_cross_flow").is_some());

    // A healthy permission tick shares `Surfaces` but owns no Location Form.
    let mut permissions = std::collections::HashSet::new();
    fixture
        .app
        .permission
        .sweep(&fixture.app.flow_handles(), &mut permissions)
        .await;
    assert!(
        persisted_location_form(&session_file, "frm_cross_flow").is_some(),
        "the Permission flow must not prune the Question flow's decision"
    );

    // After a restart the dismissal is still authoritative: no re-push.
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_cross_flow"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "the cross-flow decision survived to the restart"
    );
}

/// A 「稍后」 that lands while the first push's send is in flight wins: the
/// push commit refuses to overwrite the dismissal and withdraws the fresh card
/// instead of leaving it live and untracked.
#[tokio::test]
async fn a_defer_during_the_push_send_wins() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_push_defer"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    let (entered, release) = fixture.platform.pause("send", "chat_1");
    let app = fixture.app.clone();
    let push = tokio::spawn(async move {
        let mut seen = std::collections::HashSet::new();
        app.question.sweep(&app.flow_handles(), &mut seen).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the first push is in flight");

    let deferred = crate::feishu::card::question::build_location_form_deferred_card(
        Some("context7"),
        Some("请先登录 Context7 再继续"),
    );
    let handles = fixture.app.flow_handles();
    assert!(
        fixture
            .app
            .question
            .defer_standalone_surface(&handles, "frm_push_defer", "/work", &deferred, None)
            .await,
        "the dismissal records before the push commits"
    );
    release.notify_one();
    push.await.expect("the push sweep ran");

    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);
    let record = persisted_location_form(&fixture.session_file(), "frm_push_defer")
        .expect("the dismissal is the durable decision");
    assert_eq!(record["state"], "Dismissed");
    assert!(
        fixture
            .platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("已稍后处理")),
        "the push withdraws the fresh card it can no longer record"
    );

    // Neither a later sweep nor a restart resurrects it.
    sweep(&fixture).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);
    let session_file = fixture.session_file();
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_push_defer"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(posted_cards(&platform).await.is_empty());
}

/// A reopen sends the fresh card first, then clears the dismissal and rewrites
/// the standalone surface: no later sweep duplicates it, and a restart
/// re-adopts the fresh card.
#[tokio::test]
async fn reopening_a_dismissed_form_sends_a_fresh_card_and_clears_the_dismissal() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reopen"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    let req = PendingRequest::Question(location_form("frm_reopen"));
    let handles = fixture.app.flow_handles();
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened,
        "a dismissed form reopens"
    );
    let mut cards = posted_cards(&fixture.platform).await;
    assert_eq!(cards.len(), 2, "the reopen posts one fresh card");

    // The push decision now sees the fresh record and does not duplicate it.
    sweep(&fixture).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 2);

    // The fresh card is the persisted surface: a restart re-adopts it.
    let reopened = cards.pop().unwrap();
    let session_file = fixture.session_file();
    let (app, platform, backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_reopen"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "the fresh card is re-adopted"
    );
    let answer = button_with_reply(&reopened, "answer").expect("an answer control");
    let result = app.host_action(answer).await.expect("a click result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the reopened card answers"
    );
    assert_eq!(backend.location_reply_calls.lock().await.len(), 1);
}

/// A failed reopen send leaves the form dismissed and retryable: the clear is
/// committed only after the fresh card lands.
#[tokio::test]
async fn a_failed_reopen_leaves_the_form_dismissed_and_retryable() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_failed_reopen"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    let req = PendingRequest::Question(location_form("frm_failed_reopen"));
    let handles = fixture.app.flow_handles();
    fixture.platform.fail_send_card(1);
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::SendFailed,
        "a failed send does not clear the dismissal"
    );
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);

    // Still dismissed: a sweep does not re-push it, and the retry can succeed.
    sweep(&fixture).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 1);
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened,
        "the retry lands"
    );
    assert_eq!(posted_cards(&fixture.platform).await.len(), 2);
}

/// A failed **conditional clear** write withdraws the fresh card and keeps the
/// form dismissed: the reopen's commit is the durability point, so a fresh
/// card must not stay live over a record that still says dismissed.
#[tokio::test]
async fn a_failed_clear_write_withdraws_the_reopen_card_and_stays_retryable() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_clear_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_clear_fail").unwrap()["state"],
        "Dismissed"
    );

    let surfaces_path = fixture
        .session_file()
        .parent()
        .expect("the state directory")
        .join("interactive_surfaces.json");
    let temp_path = surfaces_path.with_extension("tmp");
    std::fs::create_dir(&temp_path).unwrap();
    let req = PendingRequest::Question(location_form("frm_clear_fail"));
    let handles = fixture.app.flow_handles();
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::SendFailed,
        "a failed clear is a failed reopen, not a lost race"
    );
    assert!(
        fixture
            .platform
            .updated_cards()
            .await
            .iter()
            .any(|card| card_text(card).contains("已稍后处理")),
        "the fresh card is withdrawn back to the deferred state"
    );
    std::fs::remove_dir(&temp_path).unwrap();
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_clear_fail").unwrap()["state"],
        "Dismissed",
        "the rollback keeps the in-memory and on-disk records agreeing"
    );

    // The retry succeeds and the fresh card is the recorded one.
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened,
        "the retry lands"
    );
    assert_eq!(
        fixture.app.question.location_form_state("frm_clear_fail"),
        Some(crate::bridge::surfaces::LocationFormState::Pushed)
    );
}

/// A reopen with no mapped Chat/Topic (the directory was unmapped after the
/// dismissal) refuses with `NoTarget` and keeps the dismissal untouched.
#[tokio::test]
async fn a_reopen_without_a_mapped_chat_reports_no_target() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reopen_unmapped"))],
        &[entry("chat_1", "ses_1", "/elsewhere")],
        |_| {},
    )
    .await;
    let deferred = crate::feishu::card::question::build_location_form_deferred_card(
        Some("context7"),
        Some("请先登录 Context7 再继续"),
    );
    let handles = fixture.app.flow_handles();
    assert!(
        fixture
            .app
            .question
            .defer_standalone_surface(&handles, "frm_reopen_unmapped", "/work", &deferred, None)
            .await,
        "the dismissal records"
    );
    let handles = fixture.app.flow_handles();
    let req = PendingRequest::Question(location_form("frm_reopen_unmapped"));
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::NoTarget,
        "no mapped Chat/Topic means no card, and the dismissal stays"
    );
    assert_eq!(
        fixture.app.question.location_form_state("frm_reopen_unmapped"),
        Some(crate::bridge::surfaces::LocationFormState::Dismissed)
    );
}

/// A reopen whose mapped Session is in a Topic with no resolvable anchor
/// defers too — it must never fall back to posting in the Chat lobby.
#[tokio::test]
async fn a_reopen_with_an_unresolved_topic_anchor_reports_no_target() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reopen_topic"))],
        &[topic_entry("omt_topic", "ses_topic", "/work", None)],
        |_| {},
    )
    .await;
    fixture
        .platform
        .no_topic_messages
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let deferred = crate::feishu::card::question::build_location_form_deferred_card(
        Some("context7"),
        Some("请先登录 Context7 再继续"),
    );
    let handles = fixture.app.flow_handles();
    assert!(
        fixture
            .app
            .question
            .defer_standalone_surface(&handles, "frm_reopen_topic", "/work", &deferred, None)
            .await,
        "the dismissal records"
    );
    let handles = fixture.app.flow_handles();
    let req = PendingRequest::Question(location_form("frm_reopen_topic"));
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::NoTarget,
        "an unresolvable topic anchor sends nothing"
    );
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "never posted into the Chat lobby"
    );
}

/// A dismissal that lands during a reopen's in-flight send survives: the
/// reopen clears only the generation it read, and the form stays withdrawn.
#[tokio::test]
async fn a_dismissal_that_lands_during_a_reopen_survives() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reopen_race"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    fixture
        .app
        .host_action(defer.clone())
        .await
        .expect("a first defer result");
    let updates_before = fixture.platform.updated_cards().await.len();

    let (entered, release) = fixture.platform.pause("send", "chat_1");
    let app = fixture.app.clone();
    let handles = app.flow_handles();
    let req = PendingRequest::Question(location_form("frm_reopen_race"));
    let reopen =
        tokio::spawn(async move { app.question.reopen_location_form(&handles, &req, "/work").await });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the reopen send is in flight");

    // A second 「稍后」 lands while the reopen is sending.
    let result = fixture
        .app
        .host_action(defer)
        .await
        .expect("a second defer result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"));
    release.notify_one();
    assert_eq!(
        reopen.await.expect("the reopen task ran"),
        ReopenOutcome::LostToDismissal,
        "the newer dismissal wins"
    );

    // The dismissal is still authoritative: the fresh card is withdrawn, no
    // sweep re-pushes it, and a restart does not resurrect the form.
    let updates = fixture.platform.updated_cards().await;
    assert!(
        updates
            .get(updates_before..)
            .is_some_and(|after| after.iter().any(|card| card_text(card).contains("已稍后处理"))),
        "the reopen's fresh card is PATCHed to the deferred state: {updates:?}"
    );
    sweep(&fixture).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "only the original card and the withdrawn reopen card were sent"
    );
    let session_file = fixture.session_file();
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_reopen_race"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "the dismissal survived the in-flight reopen"
    );
}

/// KNOWN LIMIT (ADR-0103): the pushed/dismissed record and the standalone
/// surface share one best-effort write. When that write fails, a restart can
/// lose both and post one duplicate card; the feature does not claim to
/// prevent that.
#[tokio::test]
async fn a_failed_combined_write_may_duplicate_the_card_after_a_restart() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_write_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    // A directory at the sidecar path makes the atomic replace fail, so neither
    // half of the combined write lands.
    let surfaces_path = fixture
        .session_file()
        .parent()
        .expect("the state directory")
        .join("interactive_surfaces.json");
    std::fs::create_dir(&surfaces_path).unwrap();

    sweep(&fixture).await;
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        1,
        "the card is sent even though its mirror failed"
    );
    std::fs::remove_dir(&surfaces_path).unwrap();

    let session_file = fixture.session_file();
    let (app, platform, _backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_write_fail"))]).await;
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert_eq!(
        posted_cards(&platform).await.len(),
        1,
        "the lost mirror costs exactly one duplicate card after a restart"
    );
    assert!(
        persisted_location_form(&session_file, "frm_write_fail").is_some(),
        "the restarted push writes the durable record its predecessor lost"
    );
}

/// A failed **dismissal** write must not make the card terminal: the durable
/// record is written first and checked, so the live card and its pushed record
/// stay exactly as they were and the form remains answerable. This test fails
/// if the dismissal write is skipped (the card would then be withdrawn while
/// disk still says pushed — the stranded shape ADR-0103 forbids).
#[tokio::test]
async fn a_failed_dismissal_write_leaves_a_live_answerable_card() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_dismiss_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    let card = posted_card(&fixture.platform).await;
    let session_file = fixture.session_file();
    assert!(
        persisted_location_form(&session_file, "frm_dismiss_fail").is_some(),
        "the successful push wrote its durable record"
    );
    let updates_before = fixture.platform.updated_cards().await.len();

    // A directory at the writer's temp path makes the atomic replace fail
    // while the previously written file stays intact.
    let surfaces_path = fixture
        .session_file()
        .parent()
        .expect("the state directory")
        .join("interactive_surfaces.json");
    let temp_path = surfaces_path.with_extension("tmp");
    std::fs::create_dir(&temp_path).unwrap();
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    let result = fixture.app.host_action(defer).await.expect("a click result");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("未完成")),
        "the durable write failed, so 稍后 did not land: {:?}",
        result.toast
    );
    assert!(
        result.card.is_none(),
        "a failed record write must not paint a terminal card over the still-live form"
    );
    assert_eq!(
        fixture.platform.updated_cards().await.len(),
        updates_before,
        "the card was not PATCHed terminal before the record was durable"
    );
    assert_eq!(
        persisted_location_form(&session_file, "frm_dismiss_fail").unwrap()["state"],
        "Pushed",
        "the failed dismissal left the previously written push decision on disk"
    );
    std::fs::remove_dir(&temp_path).unwrap();

    // The card and its surface survived: the form is still pending, and the
    // restart below must re-adopt the same card rather than post a new one.
    assert!(
        fixture.app.question.has_question("frm_dismiss_fail").await,
        "the live card still has its pending state"
    );
    assert!(
        persisted_location_form(&session_file, "frm_dismiss_fail").is_some(),
        "the failed dismissal did not disturb the push record"
    );

    // And a restart re-adopts the live card rather than duplicating it. The
    // scripted read proves the re-adoption path, and the click proves the
    // adopted card is the live, answerable surface — not merely a suppressed
    // record over a fresh mock's re-listed form.
    let (app, platform, backend) =
        restart_fixture(&session_file, &[("/work", location_form("frm_dismiss_fail"))]).await;
    platform.given_card_view("msg_sent", serde_json::json!({ "body": { "elements": [] } }));
    let mut seen = std::collections::HashSet::new();
    sweep_app(&app, &mut seen).await;
    assert!(
        posted_cards(&platform).await.is_empty(),
        "the live card is re-adopted, never duplicated"
    );
    assert!(
        !platform.card_view_reads.lock().unwrap().is_empty(),
        "the restart actually read the persisted card"
    );
    let answer = button_with_reply(&card, "answer").expect("an answer control");
    let result = app.host_action(answer).await.expect("a click result");
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已回答")),
        "the re-adopted card is answerable"
    );
    assert_eq!(
        backend.location_reply_calls.lock().await.len(),
        1,
        "the answer reaches the restarted process's backend"
    );
}

/// A defer is a dismissal, not a decision: the form stays pending, the click's
/// ack is its only card write, and `/mcp` reopens it. (There is no card PATCH to
/// time out any more — the ack is the write.)
#[tokio::test]
async fn a_defer_leaves_the_form_reopenable() {
    let fixture = fixture(
        true,
        &[("/work", location_form("frm_defer_timeout"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;
    sweep(&fixture).await;
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true)],
        "the waiting card is pinned"
    );
    let card = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&card, "defer").expect("a 稍后 control");
    let result = fixture
        .app
        .host_action_on_message(defer, "msg_sent")
        .await
        .expect("a click result");
    assert_eq!(result.toast.as_deref(), Some("已稍后处理"));
    assert!(
        result
            .card
            .as_ref()
            .is_some_and(|card| card_text(card).contains("已稍后处理")),
        "the ack paints the deferred card"
    );
    assert!(
        updates_with_targets(&fixture.platform).await.is_empty(),
        "no card PATCH is issued"
    );
    assert_eq!(
        fixture.platform.message_pins().await,
        vec![("msg_sent".to_string(), true), ("msg_sent".to_string(), false)],
        "the committed defer releases the pin"
    );

    // `/mcp` sees a dismissed form and can reopen it.
    let req = PendingRequest::Question(location_form("frm_defer_timeout"));
    let handles = fixture.app.flow_handles();
    assert_eq!(
        fixture.app.question.location_form_state("frm_defer_timeout"),
        Some(crate::bridge::surfaces::LocationFormState::Dismissed)
    );
    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened,
        "the deferred form is reopenable"
    );
}

// ===== /mcp: the read-only pull surface (ticket #1018) =====

/// Every button value on a card whose `action` and `op` match, using the
/// harness's own element walk rather than string-matching the JSON dump.
fn button_with_action_op(card: &serde_json::Value, action: &str, op: &str) -> Option<serde_json::Value> {
    card_buttons(card).into_iter().find_map(|button| {
        let value = &button["value"];
        (value.get("action").and_then(|v| v.as_str()) == Some(action)
            && value.get("op").and_then(|v| v.as_str()) == Some(op))
        .then(|| value.clone())
    })
}

fn status(name: &str, state: McpServerState) -> McpServerStatus {
    McpServerStatus {
        name: name.into(),
        state,
        error: None,
    }
}

#[tokio::test]
async fn mcp_lists_statuses_and_only_location_forms() {
    let fixture = fixture(
        false,
        &[
            ("/work", location_form("frm_mcp_list")),
            ("/work", session_form("frm_session_mcp", "ses_1")),
        ],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in(
                "/work",
                vec![
                    status("codegraph", McpServerState::Connected),
                    McpServerStatus {
                        name: "context7".into(),
                        state: McpServerState::NeedsAuth,
                        error: Some("no credential".into()),
                    },
                ],
            );
        },
    )
    .await;

    send_command(&fixture.app, "/mcp", "msg_mcp").await;

    let cards = posted_cards(&fixture.platform).await;
    assert_eq!(cards.len(), 1, "the command renders one card");
    let text = card_text(&cards[0]);
    assert!(text.contains("/work"), "the card names the directory: {text}");
    assert!(text.contains("codegraph") && text.contains("已连接"), "{text}");
    assert!(
        text.contains("context7") && text.contains("needs_auth"),
        "a needs_auth server is unmistakable: {text}"
    );
    assert!(
        text.contains("context7：请先登录 Context7 再继续"),
        "the Location Form is listed: {text}"
    );
    assert!(
        !text.contains("Questions"),
        "a session-backed question's title is not duplicated here: {text}"
    );
    assert!(
        !text.contains("继续吗？"),
        "a session-backed question's body is not duplicated here: {text}"
    );
    assert!(
        text.contains("只读"),
        "the card states its read-only scope: {text}"
    );
}

#[tokio::test]
async fn mcp_empty_state_lists_no_servers_and_no_forms() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.with_mcp_statuses_in("/work", Vec::new());
    })
    .await;

    send_command(&fixture.app, "/mcp", "msg_mcp_empty").await;

    let card = posted_card(&fixture.platform).await;
    let text = card_text(&card);
    assert!(text.contains("未配置。"), "{text}");
    assert!(text.contains("无。"), "{text}");
}

#[tokio::test]
async fn mcp_uses_the_pending_sessions_directory_over_the_active_one() {
    let mut pending_form = location_form("frm_pending_dir");
    pending_form.server = Some("pending-server".into());
    pending_form.message = Some("pending form".into());
    let mut active_form = location_form("frm_active_dir");
    active_form.server = Some("active-server".into());
    active_form.message = Some("active form".into());
    let fixture = fixture(
        false,
        &[("/pending", pending_form), ("/active", active_form)],
        &[entry("chat_1", "ses_1", "/active")],
        |backend| {
            backend.with_mcp_statuses_in(
                "/pending",
                vec![status("pending-server", McpServerState::Connected)],
            );
            backend.with_mcp_statuses_in(
                "/active",
                vec![status("active-server", McpServerState::Connected)],
            );
        },
    )
    .await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(
            ThreadKey::new("chat_1".into(), "chat_1".into()),
            "/pending",
        ),
    )
    .await;

    send_command(&fixture.app, "/mcp", "msg_mcp_dir").await;

    let text = card_text(&posted_card(&fixture.platform).await);
    assert!(text.contains("/pending"), "the pending directory wins: {text}");
    assert!(text.contains("pending-server"), "{text}");
    assert!(text.contains("pending form"), "{text}");
    assert!(
        !text.contains("active-server") && !text.contains("active form"),
        "another directory's surface must not leak in: {text}"
    );
}

#[tokio::test]
async fn mcp_answers_unavailable_without_the_pull_surface() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_unsupported"))],
        &[entry("chat_1", "ses_1", "/work")],
        |_| {},
    )
    .await;

    send_command(&fixture.app, "/mcp", "msg_mcp_unavailable").await;

    let texts = fixture.platform.texts().await;
    assert_eq!(texts.len(), 1, "one clear sentence, not a card: {texts:?}");
    assert!(texts[0].contains("不可用"), "{texts:?}");
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "an unsupported client gets no status-only card"
    );
}

#[tokio::test]
async fn mcp_reopen_sends_a_fresh_card_then_clears_the_dismissal() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_reopen"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::NeedsAuth)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    send_command(&fixture.app, "/mcp", "msg_mcp_reopen").await;
    let listing = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    assert!(
        card_text(&listing).contains("已稍后"),
        "the dismissed form is listed as reopenable: {}",
        card_text(&listing)
    );
    let reopen =
        button_with_action_op(&listing, "mcp", "reopen").expect("a dismissed form has a reopen control");
    assert_eq!(
        reopen.get("directory").and_then(|v| v.as_str()),
        Some("/work"),
        "the control carries the exact directory that listed the form"
    );

    let result = fixture
        .app
        .host_action(reopen)
        .await
        .expect("the reopen click has a result");
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("已重新打开")),
        "the click reports the reopen: {:?}",
        result.toast
    );

    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        3,
        "the original, the /mcp listing, and the fresh card"
    );
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_mcp_reopen").expect("the record survives")["state"],
        "Pushed",
        "the dismissal is cleared only after the fresh card lands"
    );
    // A later sweep sees the fresh surface and does not duplicate it.
    sweep(&fixture).await;
    assert_eq!(posted_cards(&fixture.platform).await.len(), 3);
}

/// Characterization for the CardAction seam (#1121): the dismissed form's
/// 「↩️ 重新打开」 control carries exactly
/// `{action, op, chat_id, thread_id, request_id, directory}` — the directory is
/// the one whose list produced the form, never re-derived — and clicking the
/// rendered value acks with the reopen toast plus the rebuilt listing card.
#[tokio::test]
async fn the_mcp_reopen_click_carries_six_keys_and_acks_with_the_reopened_toast() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_contract"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    send_command(&fixture.app, "/mcp", "msg_mcp_contract").await;
    let listing = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    let reopen = button_with_action_op(&listing, "mcp", "reopen").expect("a reopen control");
    assert_eq!(
        value_keys(&reopen),
        ["action", "chat_id", "directory", "op", "request_id", "thread_id",],
        "the reopen click carries exactly these keys: {reopen}"
    );
    assert_eq!(reopen["action"], "mcp");
    assert_eq!(reopen["op"], "reopen");
    assert_eq!(reopen["request_id"], "frm_mcp_contract");
    assert_eq!(reopen["directory"], "/work");

    let ack = fixture
        .app
        .host_action(reopen)
        .await
        .expect("the reopen click has a result");
    assert_eq!(
        ack.toast.as_deref(),
        Some("已重新打开，请在新的卡片上作答。"),
        "the click acks with the reopen toast"
    );
    let card = ack.card.expect("the reopened listing is rebuilt as the ack card");
    assert!(
        card_text(&card).contains("🔌 MCP"),
        "the rebuilt listing card is returned: {}",
        card_text(&card)
    );
}

/// The optional status read must not hold the reopen past the click deadline:
/// the form list is enough to send the fresh card, and a repaint is optional.
#[tokio::test]
async fn mcp_reopen_does_not_wait_for_a_hanging_status_read() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_reopen_hang_status"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    fixture
        .backend
        .hang_mcp_statuses
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let value = serde_json::json!({
        "action": "mcp",
        "op": "reopen",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "request_id": "frm_reopen_hang_status",
        "directory": "/work",
    });
    let started = tokio::time::Instant::now();
    let result = crate::bridge::mcp::handle_action(
        &fixture.app.command_handles(),
        &value,
        started + std::time::Duration::from_millis(50),
    )
    .await
    .expect("the reopen has a result");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "the reopen did not wait for the optional status read: {:?}",
        started.elapsed()
    );
    assert!(
        result
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("已重新打开")),
        "the fresh card still lands: {:?}",
        result.toast
    );
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "the original and the fresh card"
    );
}

#[tokio::test]
async fn mcp_reopen_failure_leaves_the_form_dismissed_and_retryable() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_reopen_fail"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    send_command(&fixture.app, "/mcp", "msg_mcp_reopen_fail").await;
    let listing = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    let reopen = button_with_action_op(&listing, "mcp", "reopen").expect("a reopen control");

    fixture.platform.fail_send_card(1);
    let failed = fixture
        .app
        .host_action(reopen.clone())
        .await
        .expect("the failing click has a result");
    assert!(
        failed
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("失败")),
        "the failure is spoken: {:?}",
        failed.toast
    );
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        2,
        "the failed send posts no fresh card"
    );
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_mcp_reopen_fail")
            .expect("the dismissal survives")["state"],
        "Dismissed",
        "a failed send leaves the form dismissed and retryable"
    );

    let retried = fixture
        .app
        .host_action(reopen)
        .await
        .expect("the retry has a result");
    assert!(
        retried
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("已重新打开")),
        "the retry lands: {:?}",
        retried.toast
    );
    assert_eq!(posted_cards(&fixture.platform).await.len(), 3);
    assert_eq!(
        persisted_location_form(&fixture.session_file(), "frm_mcp_reopen_fail").expect("the record survives")
            ["state"],
        "Pushed"
    );
}

#[tokio::test]
async fn mcp_lists_an_unpushed_form_without_a_reopen_control() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_unpushed"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;

    send_command(&fixture.app, "/mcp", "msg_mcp_unpushed").await;

    let card = posted_card(&fixture.platform).await;
    let text = card_text(&card);
    assert!(text.contains("待推送"), "{text}");
    assert!(
        button_with_action_op(&card, "mcp", "reopen").is_none(),
        "a never-pushed form has no dismissal to reopen: {card}"
    );
}

#[tokio::test]
async fn mcp_lists_a_pushed_form_without_a_reopen_control() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_pushed"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;

    send_command(&fixture.app, "/mcp", "msg_mcp_pushed").await;

    let card = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    let text = card_text(&card);
    assert!(text.contains("已推送"), "{text}");
    assert!(
        button_with_action_op(&card, "mcp", "reopen").is_none(),
        "a live form already has its card: {card}"
    );
}

#[tokio::test]
async fn mcp_status_read_failure_is_a_clear_error_not_an_empty_card() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.with_mcp_statuses_in("/work", Vec::new());
    })
    .await;
    fixture
        .backend
        .fail_mcp_statuses
        .store(true, std::sync::atomic::Ordering::SeqCst);

    send_command(&fixture.app, "/mcp", "msg_mcp_status_error").await;

    let texts = fixture.platform.texts().await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("读取 MCP 状态失败"), "{texts:?}");
    assert!(texts[0].contains("simulated MCP status failure"), "{texts:?}");
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "a failed read must never become an empty card"
    );
}

#[tokio::test]
async fn mcp_form_read_failure_is_a_clear_error_not_an_empty_card() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.with_mcp_statuses_in("/work", Vec::new());
    })
    .await;
    fixture
        .backend
        .fail_list_questions
        .store(true, std::sync::atomic::Ordering::SeqCst);

    send_command(&fixture.app, "/mcp", "msg_mcp_form_error").await;

    let texts = fixture.platform.texts().await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("读取待处理 Location Form 失败"), "{texts:?}");
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "a failed form read must never become a partial card that looks complete"
    );
}

/// A stale `/mcp` card clicked after its form was already reopened tells the
/// truth: the form has a card now, it is not "still deferred".
#[tokio::test]
async fn mcp_reopen_after_success_is_not_reported_as_still_deferred() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_stale"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    send_command(&fixture.app, "/mcp", "msg_mcp_stale").await;
    let listing = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    let reopen = button_with_action_op(&listing, "mcp", "reopen").expect("a reopen control");

    let first = fixture
        .app
        .host_action(reopen.clone())
        .await
        .expect("the first reopen has a result");
    let repainted = first.card.expect("a successful reopen repaints the /mcp card");
    let repainted_text = card_text(&repainted);
    assert!(
        repainted_text.contains("已推送"),
        "the reopened row is marked pushed: {repainted_text}"
    );
    assert!(
        button_with_action_op(&repainted, "mcp", "reopen").is_none(),
        "the repainted card no longer offers reopen: {repainted}"
    );

    let second = fixture
        .app
        .host_action(reopen)
        .await
        .expect("the second click has a result");
    let toast = second.toast.as_deref().unwrap_or("");
    assert!(
        toast.contains("无需"),
        "a live form is not reported as still deferred: {toast}"
    );
    assert!(!toast.contains("稍后"), "{toast}");
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        3,
        "the stale click sends no second card"
    );
}

/// Two clicks racing on the same dismissed form send exactly one fresh card:
/// the in-flight claim makes the second observe the first instead of sending a
/// second card that the losing clear would withdraw.
#[tokio::test]
async fn a_double_click_sends_one_reopen_card() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_double"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");
    send_command(&fixture.app, "/mcp", "msg_mcp_double").await;
    let listing = posted_cards(&fixture.platform)
        .await
        .pop()
        .expect("the /mcp card");
    let reopen = button_with_action_op(&listing, "mcp", "reopen").expect("a reopen control");

    let (entered, release) = fixture.platform.pause("send", "chat_1");
    let app = fixture.app.clone();
    let first_click = reopen.clone();
    let first = tokio::spawn(async move { app.host_action(first_click).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the first reopen is in flight");
    let second = fixture
        .app
        .host_action(reopen)
        .await
        .expect("the second click has a result");
    assert!(
        second
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("正在重新打开")),
        "the second click observes the first: {:?}",
        second.toast
    );
    release.notify_one();
    let first = first.await.expect("the first click ran").expect("a result");
    assert!(
        first
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("已重新打开")),
        "the first click lands: {:?}",
        first.toast
    );
    assert_eq!(
        posted_cards(&fixture.platform).await.len(),
        3,
        "one fresh card only"
    );
}

#[tokio::test]
async fn mcp_reopen_toasts_cover_missing_ids_unknown_forms_and_list_failures() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.with_mcp_statuses_in("/work", Vec::new());
    })
    .await;
    let thread_key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let base = serde_json::json!({
        "action": "mcp",
        "op": "reopen",
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
    });

    let missing = fixture.app.host_action(base.clone()).await.expect("a result");
    assert!(
        missing
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("缺少表单或目录信息")),
        "{:?}",
        missing.toast
    );

    let mut unknown = base.clone();
    unknown["request_id"] = serde_json::json!("frm_missing");
    unknown["directory"] = serde_json::json!("/work");
    let gone = fixture.app.host_action(unknown).await.expect("a result");
    assert!(
        gone.toast
            .as_deref()
            .is_some_and(|toast| toast.contains("已不在待处理列表中")),
        "{:?}",
        gone.toast
    );

    let mut known = base;
    known["request_id"] = serde_json::json!("frm_missing");
    known["directory"] = serde_json::json!("/work");
    fixture
        .backend
        .fail_list_questions
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = fixture.app.host_action(known).await.expect("a result");
    assert!(
        failed
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("读取待处理表单失败")),
        "{:?}",
        failed.toast
    );
}

/// The command's form read is bounded: a wedged list answers a clear timeout
/// instead of hanging the command or rendering a partial card.
#[tokio::test]
async fn mcp_form_read_timeout_is_spoken() {
    let fixture = fixture(false, &[], &[entry("chat_1", "ses_1", "/work")], |backend| {
        backend.with_mcp_statuses_in("/work", Vec::new());
    })
    .await;
    fixture
        .app
        .question
        .list_timeout_ms
        .store(25, std::sync::atomic::Ordering::Relaxed);
    fixture
        .backend
        .hang_list_questions
        .store(1, std::sync::atomic::Ordering::SeqCst);

    send_command(&fixture.app, "/mcp", "msg_mcp_timeout").await;

    let texts = fixture.platform.texts().await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("超时"), "{texts:?}");
    assert!(
        posted_cards(&fixture.platform).await.is_empty(),
        "a timeout must never become a partial card"
    );
}

/// A reopen task cancelled while its send is in flight releases the in-flight
/// claim on drop: the next click is not told "already reopening" forever.
#[tokio::test]
async fn a_cancelled_reopen_releases_its_in_flight_claim() {
    let fixture = fixture(
        false,
        &[("/work", location_form("frm_mcp_cancelled"))],
        &[entry("chat_1", "ses_1", "/work")],
        |backend| {
            backend.with_mcp_statuses_in("/work", vec![status("context7", McpServerState::Connected)]);
        },
    )
    .await;
    sweep(&fixture).await;
    let original = posted_card(&fixture.platform).await;
    let defer = button_with_reply(&original, "defer").expect("a 稍后 control");
    fixture.app.host_action(defer).await.expect("a click result");

    let req = PendingRequest::Question(location_form("frm_mcp_cancelled"));
    let handles = fixture.app.flow_handles();
    let (entered, release) = fixture.platform.pause("send", "chat_1");
    let app = fixture.app.clone();
    let task_handles = handles.clone();
    let task_req = req.clone();
    let task = tokio::spawn(async move {
        app.question
            .reopen_location_form(&task_handles, &task_req, "/work")
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the reopen send is in flight");
    task.abort();
    let _ = task.await;
    release.notify_one();

    assert_eq!(
        fixture
            .app
            .question
            .reopen_location_form(&handles, &req, "/work")
            .await,
        ReopenOutcome::Reopened,
        "the cancelled task's claim is released, so the retry can land"
    );
}
