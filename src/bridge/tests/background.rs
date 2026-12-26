//! `/background` (issue #1304): the command that moves blocking foreground
//! shell/subagent work into the background on V2.

use crate::backend::types::SessionStatus;
use crate::bridge::test_support::*;

const REQUESTED: &str = "⏩ 已请求把前台阻塞的工作转入后台。";
const NO_WORK: &str = "当前没有正在执行的工作。";

/// No mapped session: the command answers that there is no session to act on
/// and spends no wire call.
#[tokio::test]
async fn background_without_a_session_answers_a_hint() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let background_calls = backend.background_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;

    send_command(&app, "/background", "msg_background_none").await;

    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前没有正在执行的会话。"),
        "no mapped session answers the missing-session hint: {text}"
    );
    assert!(
        background_calls.lock().await.is_empty(),
        "no session must spend no background write"
    );
}

/// An unsupported Agent Client answers the shared capability refusal before
/// reading status or issuing the write.
#[tokio::test]
async fn background_on_an_unsupported_client_is_refused() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    let background_calls = backend.background_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    send_command(&app, "/background", "msg_background_unsupported").await;

    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("当前 Agent Client（OpenCode）不提供把前台工具转入后台，`/background` 不可用。"),
        "an unsupported client reports the shared refusal: {text}"
    );
    assert!(
        background_calls.lock().await.is_empty(),
        "an unsupported client spends no background write"
    );
}

/// A busy session on a supporting client sends the background write for that
/// session and confirms that the request was made.
#[tokio::test]
async fn background_on_a_busy_session_requests_the_write() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_background_supported(true);
    backend.with_session_status("ses_test", Some(SessionStatus::Busy));
    let background_calls = backend.background_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    send_command(&app, "/background", "msg_background_busy").await;

    assert_eq!(
        background_calls.lock().await.as_slice(),
        ["ses_test".to_string()],
        "the busy session receives the background write"
    );
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains(REQUESTED),
        "the command confirms the request: {text}"
    );
}

/// The hidden `/bg` alias drives the same write path.
#[tokio::test]
async fn background_alias_drives_the_same_write() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_background_supported(true);
    backend.with_session_status("ses_test", Some(SessionStatus::Busy));
    let background_calls = backend.background_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    send_command(&app, "/bg", "msg_background_alias").await;

    assert_eq!(
        background_calls.lock().await.as_slice(),
        ["ses_test".to_string()],
        "/bg is an alias for the same write"
    );
    let text = platform.texts().await.join("\n");
    assert!(text.contains(REQUESTED), "the alias confirms the request: {text}");
}

/// An idle pre-read answers that nothing is running and skips the write.
#[tokio::test]
async fn background_on_an_idle_session_skips_the_write() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_background_supported(true);
    let background_calls = backend.background_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    send_command(&app, "/background", "msg_background_idle").await;

    assert!(
        background_calls.lock().await.is_empty(),
        "an idle session must skip the background write"
    );
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains(NO_WORK),
        "the idle pre-read answers no work: {text}"
    );
}

/// A failed best-effort pre-read does not block the write: unknown proceeds.
#[tokio::test]
async fn background_proceeds_when_the_status_read_fails() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_background_supported(true);
    backend.status_read_fails("status endpoint down");
    let background_calls = backend.background_calls.clone();
    let status_reads = backend.session_status_reads.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", "/work").await;

    send_command(&app, "/background", "msg_background_read_failed").await;

    assert!(
        status_reads.lock().await.iter().any(|id| id == "ses_test"),
        "the command must attempt the best-effort status read"
    );
    assert_eq!(
        background_calls.lock().await.as_slice(),
        ["ses_test".to_string()],
        "a failed status read still requests the background write"
    );
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains(REQUESTED),
        "the command confirms the request: {text}"
    );
}
