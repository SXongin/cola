//! Companion handoff control channel and idle-release tests (issue #1442).

use crate::bridge::control::{
    ACTION_RELEASE_IDLE, HandoffAck, HandoffRequest, VERSION, handle_handoff_once, request_handoff,
};
use crate::bridge::test_support::{MockBackend, core_with, test_config};
use crate::config::{SessionEntry, ThreadKey};
use crate::state::StateLayout;
use std::sync::Arc;

fn layout(root: &std::path::Path) -> StateLayout {
    StateLayout::for_home(root)
}

fn write_json<T: serde::Serialize>(path: &std::path::Path, value: &T) {
    std::fs::write(path, serde_json::to_vec(value).expect("JSON")).expect("write JSON");
}

/// The companion request is acknowledged by the matching ack id and both
/// files are cleaned up.
#[tokio::test]
async fn a_handoff_request_round_trips_through_the_ack_file() {
    let home = tempfile::tempdir().expect("tempdir");
    let layout = layout(home.path());
    let responder_layout = layout.clone();
    let responder = tokio::spawn(async move {
        loop {
            let Ok(raw) = std::fs::read_to_string(responder_layout.handoff_request()) else {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                continue;
            };
            let request: HandoffRequest = serde_json::from_str(&raw).expect("request JSON");
            assert_eq!(request.action, ACTION_RELEASE_IDLE);
            write_json(
                &responder_layout.handoff_ack(),
                &HandoffAck {
                    version: VERSION,
                    id: request.id,
                    released: 2,
                    skipped: 1,
                    failed: 0,
                },
            );
            return;
        }
    });
    let ack = request_handoff(&layout, std::time::Duration::from_secs(1))
        .await
        .expect("acknowledged");
    assert_eq!((ack.released, ack.skipped, ack.failed), (2, 1, 0));
    responder.await.expect("responder");
    assert!(!layout.handoff_request().exists(), "the request is removed");
    assert!(!layout.handoff_ack().exists(), "the ack is removed");
}

/// An unanswered handoff times out and leaves no stale request behind.
#[tokio::test]
async fn an_unanswered_handoff_times_out_and_cleans_the_request() {
    let home = tempfile::tempdir().expect("tempdir");
    let layout = layout(home.path());
    let error = request_handoff(&layout, std::time::Duration::from_millis(40))
        .await
        .expect_err("no responder");
    assert!(error.to_string().contains("did not acknowledge"), "{error}");
    assert!(!layout.handoff_request().exists(), "the request is removed");
}

/// A timed-out companion must not delete a newer request another companion
/// wrote in the meantime.
#[tokio::test]
async fn a_timed_out_handoff_leaves_a_newer_request_in_place() {
    let home = tempfile::tempdir().expect("tempdir");
    let layout = layout(home.path());
    let request_layout = layout.clone();
    let timeout = std::time::Duration::from_millis(250);
    let pending = tokio::spawn(async move { request_handoff(&request_layout, timeout).await });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if layout.handoff_request().exists() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first request was never written"
        );
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    write_json(
        &layout.handoff_request(),
        &HandoffRequest {
            version: VERSION,
            id: "newer-request".into(),
            action: ACTION_RELEASE_IDLE.into(),
        },
    );
    let error = pending
        .await
        .expect("join")
        .expect_err("the original waited out its timeout");
    assert!(error.to_string().contains("did not acknowledge"), "{error}");
    let remaining: HandoffRequest = serde_json::from_str(
        &std::fs::read_to_string(layout.handoff_request()).expect("newer request remains"),
    )
    .expect("request JSON");
    assert_eq!(
        remaining.id, "newer-request",
        "timeout cleanup must not remove another request"
    );
}

/// Cola's handler releases idle mapped sessions and answers with the report
/// while keeping the mapping.
#[tokio::test]
async fn handle_handoff_releases_idle_mappings_and_keeps_them_mapped() {
    let home = tempfile::tempdir().expect("tempdir");
    let layout = layout(home.path());
    let cfg = test_config(layout.session_file());
    let backend = MockBackend::new(Vec::new());
    let release_calls = Arc::clone(&backend.release_idle_calls);
    let core = core_with(&cfg, backend);
    let thread_key = ThreadKey::new("chat-1".into(), "chat-1".into());
    core.sessions
        .lock()
        .await
        .set_active(SessionEntry::new(thread_key.clone(), "ses_1", "/work"));
    write_json(
        &layout.handoff_request(),
        &HandoffRequest {
            version: VERSION,
            id: "handoff-1".into(),
            action: ACTION_RELEASE_IDLE.into(),
        },
    );

    let ack = handle_handoff_once(&core, &layout).await.expect("processed");
    assert_eq!((ack.released, ack.skipped, ack.failed), (1, 0, 0));
    assert_eq!(release_calls.lock().await.as_slice(), &["ses_1".to_string()]);
    assert!(
        core.sessions.lock().await.get_active(&thread_key).is_some(),
        "handoff keeps the session mapping"
    );
    assert!(
        !layout.handoff_request().exists(),
        "the processed request file is removed"
    );
    assert!(
        layout.handoff_ack().exists(),
        "the acknowledgement file is written"
    );
}

/// A session holding an in-flight turn is counted skipped without asking
/// the backend to release it.
#[tokio::test]
async fn handle_handoff_skips_a_busy_mapping() {
    let home = tempfile::tempdir().expect("tempdir");
    let layout = layout(home.path());
    let cfg = test_config(layout.session_file());
    let backend = MockBackend::new(Vec::new());
    let release_calls = Arc::clone(&backend.release_idle_calls);
    let core = core_with(&cfg, backend);
    core.sessions.lock().await.set_active(SessionEntry::new(
        ThreadKey::new("chat-1".into(), "chat-1".into()),
        "ses_1",
        "/work",
    ));
    core.inflight.lock().await.insert("ses_1".into());
    write_json(
        &layout.handoff_request(),
        &HandoffRequest {
            version: VERSION,
            id: "handoff-2".into(),
            action: ACTION_RELEASE_IDLE.into(),
        },
    );

    let ack = handle_handoff_once(&core, &layout).await.expect("processed");
    assert_eq!((ack.released, ack.skipped, ack.failed), (0, 1, 0));
    assert!(release_calls.lock().await.is_empty());
}
