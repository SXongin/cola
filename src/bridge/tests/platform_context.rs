//! The Platform Context (issue #1306): one fixed prefix on a Session's first
//! successful `Backend::prompt`, never on a steer, retry-safe, and stripped
//! from the Session Card's user tail.

use std::sync::Arc;

use crate::bridge::platform_context::{COLA_CONTEXT, strip_platform_context, with_platform_context};
use crate::bridge::test_support::*;
use crate::bridge::turn::Turn;
use crate::config::ThreadKey;
use crate::feishu::card::CardState;

#[test]
fn constant_is_bounded_in_english() {
    assert!(
        COLA_CONTEXT.chars().count() <= 500,
        "COLA_CONTEXT is {} chars, over the 500-char cap",
        COLA_CONTEXT.chars().count()
    );
    assert!(COLA_CONTEXT.is_ascii(), "the context is written in English");
}

#[test]
fn constant_leaks_no_internal_ids() {
    for token in ["ou_", "oc_", "ses_", "msg_"] {
        assert!(
            !COLA_CONTEXT.contains(token),
            "COLA_CONTEXT must not contain internal id token `{token}`"
        );
    }
}

#[test]
fn constant_states_the_platform_and_file_facts() {
    assert!(COLA_CONTEXT.contains("Feishu"));
    assert!(COLA_CONTEXT.contains("Markdown images"));
    assert!(COLA_CONTEXT.contains("oversized files are not sent"));
}

#[test]
fn unsupported_platform_context_version_is_refused_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("platform_context.json");
    let raw = r#"{"version":99,"messages":{}}"#;
    std::fs::write(&path, raw).unwrap();
    let Err(error) =
        crate::bridge::platform_context::open_delivered(path.clone(), crate::config::DEFAULT_CLIENT_ID)
    else {
        panic!("an unsupported version must be refused");
    };
    assert!(
        error.to_string().contains("unsupported format version 99"),
        "the refusal names the version: {error}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
}

#[test]
fn prefix_round_trips_to_the_users_text() {
    let user = "帮我看下这个报错";
    let sent = with_platform_context(user);
    assert!(sent.starts_with(COLA_CONTEXT));
    assert_eq!(strip_platform_context(&sent), user);
    assert_eq!(strip_platform_context(user), user);
    assert_eq!(strip_platform_context(COLA_CONTEXT), COLA_CONTEXT);
}

/// The scripted Turn context under test, with its own `msg_cola_` id.
fn prompt_ctx(session_id: &str, text: &str, cola_message_id: &str) -> crate::bridge::turn::PromptContext {
    crate::bridge::turn::PromptContext {
        session_id: session_id.into(),
        thread_key: ThreadKey::new("chat_1".into(), "chat_1".into()),
        text: text.into(),
        message_id: "msg_1".into(),
        subtitle: "p2p".into(),
        is_recovery: false,
        expected_anchor: None,
        requester_open_id: None,
        is_group: false,
        cola_message_id: Some(cola_message_id.into()),
        files: Vec::new(),
        skills: Vec::new(),
        skill_display: crate::feishu::card::skill::SkillDisplay::default(),
        advisory_live: false,
    }
}

/// First successful prompt of a Session carries the exact prefix; the next
/// prompt of that Session does not.
#[tokio::test]
async fn first_prompt_carries_platform_context_and_later_prompts_do_not() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "第一条", "msg_cola_1"),
    )
    .await
    .unwrap();
    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "第二条", "msg_cola_2"),
    )
    .await
    .unwrap();

    let calls = prompt_calls.lock().await.clone();
    assert_eq!(calls.len(), 2, "both prompts reached the Backend: {calls:?}");
    assert_eq!(calls[0], with_platform_context("第一条"));
    assert_eq!(
        calls[1], "第二条",
        "the second prompt carries no Platform Context"
    );
}

/// An accepted prompt is marked before the later commit step can be cancelled:
/// cancelling there must not re-inject the context on the next prompt.
#[tokio::test]
async fn accepted_prompt_stays_marked_when_cancelled_before_commit() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_codex_capabilities();
    let prompt_gate = backend.hold_prompts();
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let task = {
        let handles = app.turn_handles();
        tokio::spawn(async move { Turn::run(&handles, prompt_ctx("ses_test", "第一条", "msg_cola_1")).await })
    };
    wait_for("the first prompt reaches the Backend", || async {
        (!prompt_calls.lock().await.is_empty()).then_some(())
    })
    .await;
    let session_gate = app.session_gates.gate("ses_test");
    let held = session_gate.enter().await;
    prompt_gate.add_permits(1);
    wait_for("the accepted prompt is marked", || async {
        crate::bridge::platform_context::session_sent(&app.platform_context, "ses_test").then_some(())
    })
    .await;
    task.abort();
    let _ = task.await;
    drop(held);
    app.inflight.lock().await.remove("ses_test");
    app.cards_handle().remove("ses_test").await;

    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "第二条", "msg_cola_2"),
    )
    .await
    .unwrap();
    let calls = prompt_calls.lock().await.clone();
    assert_eq!(calls.len(), 2, "both prompts reached the Backend: {calls:?}");
    assert_eq!(calls[0], with_platform_context("第一条"));
    assert_eq!(calls[1], "第二条");
}

/// A failed first submit does not consume the context: the retry carries
/// exactly one copy, not zero and not two.
#[tokio::test]
async fn failed_first_prompt_retries_the_context_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.fail_prompts(1, "provider 503");
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let _ = Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "重试我", "msg_cola_1"),
    )
    .await;
    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "重试我", "msg_cola_2"),
    )
    .await
    .unwrap();

    let calls = prompt_calls.lock().await.clone();
    assert_eq!(
        calls.len(),
        2,
        "the failed submit and its retry both reached the Backend: {calls:?}"
    );
    assert_eq!(calls[0], with_platform_context("重试我"));
    assert_eq!(calls[1], with_platform_context("重试我"));
    assert_eq!(
        calls[1].matches(COLA_CONTEXT).count(),
        1,
        "the retry must carry exactly one copy of the context"
    );
}

/// The injected message id survives a cola restart so the Session Card tail
/// still hides the old prefix, while a user-pasted message with the same
/// leading text stays verbatim.
#[tokio::test]
async fn persisted_injected_message_is_stripped_from_tail_after_restart() {
    use crate::backend::{SessionTranscript, TailEntry};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let cfg = test_config(&session_file);
    let backend = MockBackend::new(realistic_parts());
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "第一条", "msg_cola_1"),
    )
    .await
    .unwrap();
    drop(app);

    let injected = with_platform_context("第一条");
    let pasted = with_platform_context("粘贴的上下文");
    let mut mock = MockBackend::new(Vec::new());
    mock.given_transcript(
        "ses_test",
        vec![SessionTranscript::new(vec![
            typed_message(
                "msg_cola_1",
                crate::backend::MessageRole::User,
                Some(1_000),
                vec![text_part(&injected)],
            ),
            typed_message(
                "msg_pasted",
                crate::backend::MessageRole::User,
                Some(2_000),
                vec![text_part(&pasted)],
            ),
        ])],
    );
    let backend: Arc<dyn crate::backend::Backend> = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let restarted = Arc::new(App::new(test_config(&session_file), backend.clone(), platform).unwrap());
    let data = crate::bridge::snapshot::gather_snapshot(
        &backend,
        &restarted.platform_context,
        "ses_test",
        &fixture_dir("work"),
    )
    .await;
    let texts: Vec<_> = data
        .tail
        .iter()
        .filter_map(TailEntry::message)
        .map(|message| message.text.as_str())
        .collect();
    assert_eq!(texts, vec!["第一条", pasted.as_str()]);
}

/// A restart keeps the process-local send set empty, so the first successful
/// prompt after the restart receives one context again.
#[tokio::test]
async fn restart_reinjects_the_context_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let session_file = dir.path().join("sessions.json");
    let backend = MockBackend::new(realistic_parts());
    let (app, _platform) = build_app(test_config(&session_file), backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    Turn::run(
        &app.turn_handles(),
        prompt_ctx("ses_test", "第一条", "msg_cola_1"),
    )
    .await
    .unwrap();
    drop(app);

    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let (restarted, _platform) = build_app(test_config(&session_file), backend).await;
    seed_session(&restarted, "ses_test", &fixture_dir("work")).await;
    Turn::run(
        &restarted.turn_handles(),
        prompt_ctx("ses_test", "第二条", "msg_cola_2"),
    )
    .await
    .unwrap();
    let calls = prompt_calls.lock().await.clone();
    assert_eq!(calls, vec![with_platform_context("第二条")]);
}

/// A Supplement (steer) is not a Turn submit: its text reaches the Backend
/// without the Platform Context.
#[tokio::test]
async fn steer_text_carries_no_platform_context() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let prompt_calls = backend.prompt_calls.clone();
    let (app, _platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_test", Some("om_live")).await;
    Turn::set_card_state(&cards, "ses_test", CardState::Streaming).await;
    Turn::push_text(&cards, "ses_test", "第一段进度。").await;
    Turn::set_reply_target(&cards, "ses_test", "msg_1").await;
    app.inflight.lock().await.insert("ses_test".to_string());

    app.handle_message(incoming(
        "msg_sup".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "补充一下".into(),
        None,
    ))
    .await;

    let calls = wait_for("the supplement steer reaches the Backend", || async {
        let calls = prompt_calls.lock().await.clone();
        (!calls.is_empty()).then_some(calls)
    })
    .await;
    assert_eq!(calls, vec!["补充一下".to_string()]);
}
