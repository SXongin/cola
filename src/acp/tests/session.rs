//! Session creation, prompt streaming and stop-reason tests against the real
//! compiled fake ACP agent over stdio pipes (#1590).

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{CreateSessionInput, Location, SessionStatus};
use crate::backend::{
    Backend, FinishReason, MessageErrorKind, MessageRole, Part, RestartOutcome, ServerLifecycle,
    SessionTranscript, TurnSettle,
};
use crate::codex::Authorship;

use super::agent::{FakeAcpAgent, config_with_args, update};

async fn wait_until<T, F, Fut>(label: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn create_session(client: &AcpClient, directory: &str) -> String {
    client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: directory.to_string(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
        })
        .await
        .expect("create_session")
        .id
}

async fn prompt(client: &AcpClient, session_id: &str, text: &str, message_id: &str) {
    client
        .prompt(session_id, text, &[], &[], None, None, None, Some(message_id))
        .await
        .expect("prompt");
}

async fn wait_idle(client: &AcpClient, session_id: &str) {
    wait_until("session idle", || async {
        (client.session_status(session_id, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
}

fn assistant_finish(transcript: &SessionTranscript) -> FinishReason {
    transcript
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant)
        .and_then(|message| {
            message.parts.iter().rev().find_map(|part| match part {
                Part::StepFinish(finish) => Some(finish.reason.clone()),
                _ => None,
            })
        })
        .expect("assistant StepFinish")
}

fn settle_for(transcript: &SessionTranscript, message_id: &str) -> TurnSettle {
    let anchor = transcript
        .anchor_of_user(message_id)
        .expect("the submitted user message anchors the turn");
    transcript.settle(Some(&anchor))
}

#[tokio::test]
async fn create_session_sends_absolute_cwd_and_two_sessions_share_one_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let dir_a = fake.dir().join("project-a");
    std::fs::create_dir_all(&dir_a).expect("project-a dir");
    let relative = format!("relative-acp-project-{}", std::process::id());
    let expected_relative = std::path::absolute(&relative).expect("absolute relative path");
    let expected_a = std::path::absolute(&dir_a).expect("absolute project-a path");

    let input_a = CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: Some(Location {
            directory: dir_a.to_string_lossy().into_owned(),
        }),
        origin: crate::config::ThreadOrigin::Unknown,
    };
    let input_relative = CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: Some(Location {
            directory: relative.clone(),
        }),
        origin: crate::config::ThreadOrigin::Unknown,
    };
    let (first, second) = tokio::join!(
        client.create_session(&input_a),
        client.create_session(&input_relative),
    );
    let first = first.expect("first session");
    let second = second.expect("second session");

    assert_ne!(first.id, second.id, "sessions must have distinct ACP ids");
    assert_eq!(fake.starts().len(), 1, "one process serves both sessions");
    let new_requests: Vec<Value> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/new")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(new_requests.len(), 2, "both sessions called session/new");
    let cwds: HashSet<String> = new_requests
        .iter()
        .map(|request| {
            let cwd = request["params"]["cwd"]
                .as_str()
                .expect("session/new carries a string cwd")
                .to_string();
            assert!(Path::new(&cwd).is_absolute(), "cwd must be absolute: {cwd}");
            cwd
        })
        .collect();
    assert!(
        cwds.contains(&expected_a.to_string_lossy().into_owned()),
        "{cwds:?}"
    );
    assert!(
        cwds.contains(&expected_relative.to_string_lossy().into_owned()),
        "{cwds:?}"
    );
    assert_eq!(
        first
            .location
            .as_ref()
            .and_then(|location| location["directory"].as_str()),
        Some(expected_a.to_string_lossy().as_ref())
    );
    assert!(first.time.is_some(), "created session carries a time");
}

#[tokio::test]
async fn prompt_sends_content_blocks_and_streams_text_and_reasoning_to_completion() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "先想" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "你好" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "世界" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    let empty = client.transcript(&session_id).await.expect("initial transcript");
    assert!(empty.messages.is_empty());
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Idle)
    );

    prompt(&client, &session_id, "问题", "msg_cola_prompt").await;
    wait_idle(&client, &session_id).await;

    let transcript = client.transcript(&session_id).await.expect("transcript");
    assert_eq!(transcript.messages.len(), 2, "one user and one assistant message");
    let user = &transcript.messages[0];
    assert_eq!(user.role, MessageRole::User);
    assert_eq!(user.id.as_str(), "msg_cola_prompt");
    assert_eq!(user.text(), "问题");
    assert!(user.time.is_some(), "the user message is a Turn anchor");
    let assistant = &transcript.messages[1];
    assert_eq!(assistant.role, MessageRole::Assistant);
    assert!(assistant.time.is_some_and(|time| time.completed.is_some()));
    assert_eq!(assistant.error, None, "end_turn is not a failure");
    assert!(assistant.parts.iter().any(|part| matches!(
        part,
        Part::Reasoning(reasoning) if reasoning.text == "先想"
    )));
    assert!(assistant.parts.iter().any(|part| matches!(
        part,
        Part::Text(text) if text.text == "你好世界"
    )));
    assert_eq!(assistant_finish(&transcript), FinishReason::Stop);
    assert_eq!(settle_for(&transcript, "msg_cola_prompt"), TurnSettle::Complete);

    let wire = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/prompt")
        .map(|(_, request)| request)
        .expect("the agent received session/prompt");
    assert_eq!(wire["params"]["sessionId"], json!(session_id));
    assert_eq!(
        wire["params"]["prompt"],
        json!([{ "type": "text", "text": "问题" }])
    );
}

#[tokio::test]
async fn prompt_streams_live_parts_while_busy() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "思考中" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "正在回答" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "问题", "msg_cola_live").await;

    wait_until("streamed text while busy", || async {
        let transcript = client.transcript(&session_id).await.ok()?;
        transcript
            .messages
            .iter()
            .any(|message| message.text() == "正在回答")
            .then_some(())
    })
    .await;
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Busy),
        "the turn stays Busy until the prompt response"
    );
    let live = client.transcript(&session_id).await.expect("live transcript");
    let assistant = live.messages.last().expect("assistant message");
    assert!(assistant.time.is_some_and(|time| time.completed.is_none()));
    assert!(assistant.parts.iter().any(|part| matches!(
        part,
        Part::Reasoning(reasoning) if reasoning.text == "思考中"
    )));
    assert!(assistant.parts.iter().any(|part| matches!(
        part,
        Part::Text(text) if text.text == "正在回答"
    )));
}

#[tokio::test]
async fn interrupt_sends_session_cancel_and_cancelled_stop_is_aborted() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "正在回答" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "问题", "msg_cola_live").await;
    fake.wait_for_requests("session/prompt", 1).await;

    client.interrupt(&session_id).await.expect("interrupt");
    wait_idle(&client, &session_id).await;

    let cancels: Vec<Value> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(cancels.len(), 1, "one session/cancel sent");
    assert_eq!(cancels[0]["params"]["sessionId"], json!(session_id));
    assert!(
        cancels[0].get("id").is_none(),
        "session/cancel is a notification: {cancels:?}"
    );

    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    assert_eq!(
        assistant.error.as_ref().map(|error| &error.kind),
        Some(&MessageErrorKind::Aborted),
        "cancelled maps to the aborted kind, never a generic failure"
    );
    assert_eq!(
        assistant_finish(&transcript),
        FinishReason::Other("cancelled".to_string())
    );
    assert!(matches!(
        settle_for(&transcript, "msg_cola_live"),
        TurnSettle::Failed(error) if error.kind.is_aborted()
    ));
}

#[tokio::test]
async fn interrupt_on_idle_session_sends_no_cancel() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .interrupt(&session_id)
        .await
        .expect("idle interrupt is a no-op");
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/cancel")
            .count(),
        0,
        "an idle turn has nothing to cancel"
    );
}

async fn run_stop_reason(stop_reason: &str, extra_args: &[String]) -> (FakeAcpAgent, AcpClient, String) {
    let fake = FakeAcpAgent::new();
    let mut args = vec!["--prompt-stop-reason".to_string(), stop_reason.to_string()];
    args.extend(extra_args.iter().cloned());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "问题", "msg_cola_stop").await;
    wait_idle(&client, &session_id).await;
    (fake, client, session_id)
}

#[tokio::test]
async fn stop_reason_max_tokens_and_max_turn_requests_are_terminal_completions() {
    for (reason, expected_finish) in [
        ("max_tokens", FinishReason::Length),
        (
            "max_turn_requests",
            FinishReason::Other("max_turn_requests".to_string()),
        ),
    ] {
        let (_, client, session_id) = run_stop_reason(reason, &[]).await;
        let transcript = client.transcript(&session_id).await.expect("transcript");
        let assistant = transcript.messages.last().expect("assistant message");
        assert_eq!(assistant.error, None, "{reason} is not a failure");
        assert_eq!(assistant_finish(&transcript), expected_finish, "{reason}");
        assert_eq!(
            settle_for(&transcript, "msg_cola_stop"),
            TurnSettle::Complete,
            "{reason} completes the turn"
        );
    }
}

#[tokio::test]
async fn unknown_stop_reason_is_a_turn_failure() {
    let (_, client, session_id) = run_stop_reason("future_reason", &[]).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    let error = assistant.error.as_ref().expect("an unknown reason fails closed");
    assert!(
        error.message.contains("unknown stopReason"),
        "names the unknown reason: {}",
        error.message
    );
    assert!(matches!(
        settle_for(&transcript, "msg_cola_stop"),
        TurnSettle::Failed(error) if !error.kind.is_aborted()
    ));
}

#[tokio::test]
async fn stop_reason_refusal_is_a_turn_failure() {
    let (_, client, session_id) = run_stop_reason("refusal", &[]).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    let error = assistant.error.as_ref().expect("refusal records an error");
    assert!(!error.kind.is_aborted(), "a refusal is not an interruption");
    assert!(error.message.contains("refused"), "{}", error.message);
    assert!(matches!(
        settle_for(&transcript, "msg_cola_stop"),
        TurnSettle::Failed(error) if !error.kind.is_aborted()
    ));
}

#[tokio::test]
async fn stop_reason_cancelled_is_aborted_not_failed() {
    let (_, client, session_id) = run_stop_reason("cancelled", &[]).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    let error = assistant
        .error
        .as_ref()
        .expect("cancellation is recorded as aborted");
    assert!(error.kind.is_aborted(), "cancelled must be Aborted: {error:?}");
    assert!(matches!(
        settle_for(&transcript, "msg_cola_stop"),
        TurnSettle::Failed(error) if error.kind.is_aborted()
    ));
}

#[tokio::test]
async fn agent_error_response_surfaces_as_a_turn_failure() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--fail-method".to_string(),
        "session/prompt".to_string(),
        "--fail-message".to_string(),
        "upstream unavailable".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "问题", "msg_cola_error").await;
    wait_idle(&client, &session_id).await;

    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    let error = assistant.error.as_ref().expect("the agent error is on the turn");
    assert!(!error.kind.is_aborted(), "an agent error is a failure");
    assert!(
        error.message.contains("upstream unavailable"),
        "the agent message reaches the turn: {}",
        error.message
    );
    assert_eq!(assistant_finish(&transcript), FinishReason::Error);
    assert!(matches!(
        settle_for(&transcript, "msg_cola_error"),
        TurnSettle::Failed(error) if !error.kind.is_aborted()
    ));
}

#[tokio::test]
async fn dead_process_mid_prompt_fails_reads_and_next_session_respawns() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--die-on-method".to_string(), "session/prompt".to_string()];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    prompt(&client, &session_id, "问题", "msg_cola_dead").await;
    wait_until("agent process dead", || async {
        (!process.is_alive().await).then_some(())
    })
    .await;

    assert_eq!(fake.starts().len(), 1);
    let first_pid = fake.starts()[0]["pid"].as_u64().expect("pid");
    let transcript_error = client
        .transcript(&session_id)
        .await
        .expect_err("a dead-process session must not return stale transcript");
    assert!(
        transcript_error.to_string().contains("lost") && transcript_error.to_string().contains("session"),
        "{transcript_error}"
    );
    let status_error = client
        .session_status(&session_id, None)
        .await
        .expect_err("a dead-process session must not return stale status");
    assert!(
        status_error.to_string().contains("lost") && status_error.to_string().contains("session"),
        "{status_error}"
    );

    let next_session = create_session(&client, &directory).await;
    assert_ne!(
        next_session, session_id,
        "a fresh process session has a distinct id"
    );
    let starts = fake.starts();
    assert_eq!(starts.len(), 2, "the next operation respawns one process");
    assert_ne!(starts[1]["pid"].as_u64(), Some(first_pid));
    assert_eq!(
        client.session_status(&next_session, None).await.expect("status"),
        Some(SessionStatus::Idle),
        "the fresh session reads normally"
    );
    assert!(
        client
            .transcript(&next_session)
            .await
            .expect("transcript")
            .messages
            .is_empty(),
        "the fresh session has a clean transcript"
    );

    let stale = client
        .prompt(
            &session_id,
            "旧会话",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_stale"),
        )
        .await
        .expect_err("a session from the dead process fails visibly");
    assert!(stale.to_string().contains("lost"), "{stale}");
    let stale_transcript = client
        .transcript(&session_id)
        .await
        .expect_err("the old generation stays lost after respawn");
    assert!(
        stale_transcript.to_string().contains("lost"),
        "{stale_transcript}"
    );
    let stale_status = client
        .session_status(&session_id, None)
        .await
        .expect_err("the old generation stays lost after respawn");
    assert!(stale_status.to_string().contains("lost"), "{stale_status}");
}

#[tokio::test]
async fn idle_process_restart_invalidates_session_reads_until_new_session() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Idle)
    );
    assert!(
        client
            .transcript(&session_id)
            .await
            .expect("transcript")
            .messages
            .is_empty()
    );

    assert_eq!(
        client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    assert_eq!(fake.starts().len(), 2, "restart spawns one replacement");
    let transcript_error = client
        .transcript(&session_id)
        .await
        .expect_err("the restarted process lost the session");
    assert!(
        transcript_error.to_string().contains("restarted") && transcript_error.to_string().contains("lost"),
        "{transcript_error}"
    );
    let status_error = client
        .session_status(&session_id, None)
        .await
        .expect_err("the restarted process lost the session");
    assert!(
        status_error.to_string().contains("restarted") && status_error.to_string().contains("lost"),
        "{status_error}"
    );

    let fresh = create_session(&client, &directory).await;
    assert_ne!(fresh, session_id);
    assert_eq!(
        client.session_status(&fresh, None).await.expect("fresh status"),
        Some(SessionStatus::Idle)
    );
    assert!(
        client
            .transcript(&fresh)
            .await
            .expect("fresh transcript")
            .messages
            .is_empty()
    );
}

#[tokio::test]
async fn idle_process_death_fails_session_reads_before_respawn() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;
    crate::process::terminate(pid).expect("terminate fake agent");
    wait_until("agent process dead", || async {
        (!process.is_alive().await).then_some(())
    })
    .await;
    assert_eq!(fake.starts().len(), 1, "reads did not respawn the process");

    let transcript_error = client
        .transcript(&session_id)
        .await
        .expect_err("a dead idle process loses its session");
    assert!(
        transcript_error.to_string().contains("lost") && transcript_error.to_string().contains("exited"),
        "{transcript_error}"
    );
    let status_error = client
        .session_status(&session_id, None)
        .await
        .expect_err("a dead idle process loses its session");
    assert!(
        status_error.to_string().contains("lost") && status_error.to_string().contains("exited"),
        "{status_error}"
    );

    let fresh = create_session(&client, &directory).await;
    assert_eq!(fake.starts().len(), 2, "the next operation respawns one process");
    assert_ne!(fresh, session_id);
    assert_eq!(
        client.session_status(&fresh, None).await.expect("fresh status"),
        Some(SessionStatus::Idle)
    );
    assert!(
        client
            .transcript(&fresh)
            .await
            .expect("fresh transcript")
            .messages
            .is_empty()
    );
}

#[tokio::test]
async fn is_cola_authored_uses_durable_record_across_restart_and_external_user_is_external() {
    let fake = FakeAcpAgent::new();
    let path = fake.dir().join("authored_turns.json");
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "来自另一客户端" }
        })),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "回答" }
        })),
    ];
    let authored = Authorship::open(path.clone(), "acp").expect("authorship record");
    let client = AcpClient::with_authorship(config_with_args(&fake, &args), authored);
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "问题", "msg_cola_owned").await;
    wait_idle(&client, &session_id).await;

    assert!(client.is_cola_authored("msg_cola_owned").await);
    assert!(
        !client.is_cola_authored("msg_cola_forged").await,
        "only recorded turns are cola-authored, not every msg_cola_ id"
    );
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let external = transcript
        .messages
        .iter()
        .find(|message| message.role == MessageRole::User && message.id.as_str() != "msg_cola_owned")
        .expect("agent-origin user message");
    assert_eq!(external.text(), "来自另一客户端");
    assert!(
        !client.is_cola_authored(external.id.as_str()).await,
        "a genuine agent-origin user message stays external"
    );
    let external_id = external.id.as_str().to_string();

    drop(client);
    let restarted_authored = Authorship::open(path, "acp").expect("reopened authorship record");
    let restarted = AcpClient::with_authorship(fake.config(&[]), restarted_authored);
    assert!(
        restarted.is_cola_authored("msg_cola_owned").await,
        "the record survives a client restart"
    );
    assert!(!restarted.is_cola_authored("msg_cola_forged").await);
    assert!(!restarted.is_cola_authored(&external_id).await);
}

#[tokio::test]
async fn cola_restart_without_restore_fails_lost_session_visibly() {
    // ADR-0147 Update (2026-12-29, ticket #1590): restore is staged for #1591,
    // so a restarted client must fail the lost session visibly, not read it as
    // an empty idle success and not pretend it survived.
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    drop(client);

    let restarted = AcpClient::new(fake.config(&[]));
    assert!(
        matches!(
            restarted.transcript(&session_id).await,
            Err(crate::error::BridgeError::SessionNotFound(id)) if id == session_id
        ),
        "an unknown restarted session must not read as an empty transcript"
    );
    assert!(
        matches!(
            restarted.session_status(&session_id, None).await,
            Err(crate::error::BridgeError::SessionNotFound(id)) if id == session_id
        ),
        "an unknown restarted session must not read as idle"
    );
    let error = restarted
        .prompt(
            &session_id,
            "继续",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_after_restart"),
        )
        .await
        .expect_err("a lost mapped session fails visibly");
    assert!(
        matches!(error, crate::error::BridgeError::SessionNotFound(ref id) if id == &session_id),
        "{error}"
    );
    assert_eq!(
        fake.starts().len(),
        1,
        "the lost-session refusal happens before spawning a useless replacement process"
    );
}
