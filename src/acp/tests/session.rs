//! Session creation, prompt streaming and stop-reason tests against the real
//! compiled fake ACP agent over stdio pipes (#1590).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::acp::client::{AcpClient, AcpTimeouts};
use crate::backend::types::{CreateSessionInput, Location, SessionStatus};
use crate::backend::{
    AttachOutcome, Backend, FinishReason, MessageError, MessageErrorKind, MessageRole, Part, RestartOutcome,
    ServerLifecycle, SessionTranscript, TurnSettle,
};
use crate::codex::Authorship;

use super::agent::{FakeAcpAgent, config_with_args, update};
use super::{ensure, wait_until};

fn session_input(directory: &str) -> CreateSessionInput {
    CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: Some(Location {
            directory: directory.to_string(),
        }),
        origin: crate::config::ThreadOrigin::Unknown,
        origin_thread: None,
    }
}

async fn create_session(client: &AcpClient, directory: &str) -> String {
    client
        .create_session(&session_input(directory))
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
        origin_thread: None,
    };
    let input_relative = CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: Some(Location {
            directory: relative.clone(),
        }),
        origin: crate::config::ThreadOrigin::Unknown,
        origin_thread: None,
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

#[test]
fn reused_wire_ids_keep_generations_isolated_in_the_store() {
    use crate::acp::session::{AcpSessionStore, StopReason};
    let store = AcpSessionStore::new();
    let old = store
        .insert("reused".into(), "/old".into(), 1, 1_000)
        .expect("insert old");
    let new = store
        .insert("reused".into(), "/new".into(), 2, 2_000)
        .expect("insert new");
    assert_eq!(old, "reused");
    assert_ne!(new, old, "a reused wire id gets a distinct neutral id");
    assert_eq!(store.wire_id(&old).as_deref(), Some("reused"));
    assert_eq!(store.wire_id(&new).as_deref(), Some("reused"));
    let (new_turn, _cancel_rx) = store
        .begin_prompt(&new, 2, "msg_new", "new turn")
        .expect("new-generation prompt starts");

    store.complete_prompt(&new, 1, new_turn, StopReason::EndTurn);
    store.fail_prompt(&new, 1, new_turn, MessageError::unclassified("late old waiter"));
    assert_eq!(
        store.status(&new),
        Some(SessionStatus::Busy),
        "stale old-generation waiter results are ignored"
    );
    let tx = store
        .transcript_with_terminal(&new, &|_| None)
        .expect("new transcript");
    assert_eq!(tx.messages.len(), 1, "only the new user message exists");
    assert!(tx.messages[0].error.is_none());

    let old_update = json!({
        "sessionId": "reused",
        "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "old update" } }
    });
    store.apply_update(1, &old_update);
    assert_eq!(
        store
            .transcript_with_terminal(&new, &|_| None)
            .expect("new transcript")
            .messages
            .len(),
        1,
        "an old-generation update never touches the new generation"
    );
    assert!(
        store
            .transcript_with_terminal(&old, &|_| None)
            .expect("old transcript")
            .messages
            .iter()
            .any(|message| message.text() == "old update"),
        "the old-generation update stays on the old session"
    );
    let new_update = json!({
        "sessionId": "reused",
        "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "new update" } }
    });
    store.apply_update(2, &new_update);
    assert!(
        store
            .transcript_with_terminal(&new, &|_| None)
            .expect("new transcript")
            .messages
            .iter()
            .any(|message| message.text() == "new update"),
        "the new-generation update lands on the new session"
    );
}

#[tokio::test]
async fn reused_session_id_after_restart_isolates_old_stop_and_new_turn() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--fixed-session-id".to_string(),
        "reused-session".to_string(),
        "--prompt-wait-for-cancel".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let old_id = create_session(&client, &directory).await;
    assert_eq!(old_id, "reused-session");
    prompt(&client, &old_id, "旧问题", "msg_cola_old").await;
    fake.wait_for_requests("session/prompt", 1).await;

    assert_eq!(
        client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    assert_eq!(fake.starts().len(), 2);
    let new_id = create_session(&client, &directory).await;
    assert_ne!(
        new_id, old_id,
        "a reused wire id gets a distinct neutral session id"
    );
    prompt(&client, &new_id, "新问题", "msg_cola_new").await;
    fake.wait_for_requests("session/prompt", 2).await;

    let old_stop = client
        .interrupt(&old_id)
        .await
        .expect_err("old-generation /stop must fail visibly");
    assert!(
        old_stop.to_string().contains("lost") && old_stop.to_string().contains("restarted"),
        "{old_stop}"
    );
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/cancel")
            .count(),
        0,
        "old-generation /stop sends no cancel to the replacement process"
    );
    assert_eq!(
        client.session_status(&new_id, None).await.expect("new status"),
        Some(SessionStatus::Busy),
        "the old waiter/stop never settled the new-generation turn"
    );
    let new_transcript = client.transcript(&new_id).await.expect("new transcript");
    assert!(
        new_transcript
            .messages
            .iter()
            .all(|message| message.error.is_none()),
        "the new turn carries no old error"
    );
    assert!(
        new_transcript
            .messages
            .iter()
            .any(|message| message.text() == "新问题")
    );

    client.interrupt(&new_id).await.expect("new-generation /stop");
    wait_idle(&client, &new_id).await;
    let cancels: Vec<Value> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(cancels.len(), 1, "new-generation /stop sends one cancel");
    assert_eq!(cancels[0]["params"]["sessionId"], json!("reused-session"));
    let new_transcript = client.transcript(&new_id).await.expect("new transcript");
    let assistant = new_transcript.messages.last().expect("assistant message");
    assert_eq!(
        assistant.error.as_ref().map(|error| &error.kind),
        Some(&MessageErrorKind::Aborted)
    );
}

#[tokio::test]
async fn create_session_times_out_against_live_hung_agent() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--hang-on-method".to_string(), "session/new".to_string()];
    let settings = config_with_args(&fake, &args);
    let command = settings.command.clone();
    let client = AcpClient::new(settings).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(80),
        prompt: Duration::from_millis(80),
        cancel_grace: Duration::from_millis(100),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let started = Instant::now();
    let error = client
        .create_session(&session_input(&directory))
        .await
        .expect_err("a live agent withholding session/new must time out");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "the timeout must be prompt, took {elapsed:?}"
    );
    let message = error.to_string();
    for expected in [command.as_str(), "session/new", "80ms", "did not answer"] {
        assert!(
            message.contains(expected),
            "timeout error must name {expected:?}: {message}"
        );
    }
    let process = super::process_of(&client).await;
    assert_eq!(
        process.pending_count(),
        0,
        "the timed-out request leaves no pending entry"
    );
    assert!(process.is_alive().await, "the live agent process stays attached");
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn prompt_waiter_times_out_and_fails_the_turn_visibly() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--hang-on-method".to_string(), "session/prompt".to_string()];
    let settings = config_with_args(&fake, &args);
    let command = settings.command.clone();
    let client = AcpClient::new(settings).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_millis(80),
        cancel_grace: Duration::from_millis(300),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    prompt(&client, &session_id, "问题", "msg_cola_timeout").await;
    wait_until("timeout recorded during quarantine", || async {
        let status = client.session_status(&session_id, None).await.ok()??;
        if status != SessionStatus::Busy {
            return None;
        }
        let transcript = client.transcript(&session_id).await.ok()?;
        transcript
            .messages
            .last()
            .and_then(|message| message.error.as_ref())
            .filter(|error| error.message.contains("did not answer"))
            .map(|_| ())
    })
    .await;
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Busy),
        "the timed-out turn stays busy while its cancel is outstanding"
    );
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let assistant = transcript.messages.last().expect("assistant message");
    let error = assistant.error.as_ref().expect("timeout is a turn failure");
    let message = error.message.clone();
    assert!(!error.kind.is_aborted(), "a timeout is a failure");
    for expected in [command.as_str(), "session/prompt", "80ms", "did not answer"] {
        assert!(
            message.contains(expected),
            "timeout failure must name {expected:?}: {message}"
        );
    }
    assert!(matches!(
        settle_for(&transcript, "msg_cola_timeout"),
        TurnSettle::Failed(error) if !error.kind.is_aborted()
    ));
    let overlap = client
        .prompt(
            &session_id,
            "重叠",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_overlap"),
        )
        .await
        .expect_err("a timed-out turn still awaiting settlement blocks overlap");
    assert!(overlap.to_string().contains("still cancelling"), "{overlap}");

    wait_until("session abandoned after cancel grace", || async {
        match client.session_status(&session_id, None).await {
            Err(error) if error.to_string().contains("abandoned") => Some(()),
            _ => None,
        }
    })
    .await;
    assert!(process.is_alive().await, "the shared agent process stays alive");
    assert_eq!(
        process.pending_count(),
        0,
        "the abandoned prompt released its pending waiter"
    );
    let transcript_error = client
        .transcript(&session_id)
        .await
        .expect_err("the abandoned session fails reads visibly");
    assert!(
        transcript_error.to_string().contains("abandoned") && transcript_error.to_string().contains("lost"),
        "{transcript_error}"
    );
    let status_error = client
        .session_status(&session_id, None)
        .await
        .expect_err("the abandoned session fails status visibly");
    assert!(status_error.to_string().contains("abandoned"), "{status_error}");

    let stale = client
        .prompt(
            &session_id,
            "旧会话",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_old_again"),
        )
        .await
        .expect_err("the abandoned session fails prompts instead of staying quarantined");
    assert!(
        stale.to_string().contains("lost") && stale.to_string().contains("abandoned"),
        "{stale}"
    );
    assert_eq!(
        fake.starts().len(),
        1,
        "abandoning A does not respawn or disturb the live process"
    );
    let fresh = create_session(&client, &directory).await;
    assert_ne!(fresh, session_id);
    assert_eq!(
        fake.starts().len(),
        1,
        "the fresh session reuses the live process"
    );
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
async fn abandoned_timeout_session_does_not_disturb_shared_process_turns() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--hang-prompt-times".to_string(),
        "1".to_string(),
        "--prompt-delay-ms".to_string(),
        "60".to_string(),
        "--cancel-update-always".to_string(),
        "--cancel-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "A 迟到更新" }
        })),
        "--cancel-update-delay-ms".to_string(),
        "400".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_millis(80),
        cancel_grace: Duration::from_millis(300),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_a = create_session(&client, &directory).await;
    let session_b = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    assert_eq!(fake.starts().len(), 1);

    prompt(&client, &session_a, "A问题", "msg_cola_a").await;
    fake.wait_for_requests("session/prompt", 1).await;
    prompt(&client, &session_b, "B问题", "msg_cola_b").await;
    wait_idle(&client, &session_b).await;
    let b_transcript = client.transcript(&session_b).await.expect("B transcript");
    let b_anchor = b_transcript.anchor_of_user("msg_cola_b").expect("B turn anchor");
    assert_eq!(b_transcript.settle(Some(&b_anchor)), TurnSettle::Complete);
    assert!(
        b_transcript
            .messages
            .iter()
            .all(|message| message.error.is_none())
    );

    wait_until("A abandoned after cancel grace", || async {
        match client.session_status(&session_a, None).await {
            Err(error) if error.to_string().contains("abandoned") => Some(()),
            _ => None,
        }
    })
    .await;
    assert!(process.is_alive().await, "the shared process stays alive for B");
    assert_eq!(process.pending_count(), 0, "A and B pending entries are gone");
    assert_eq!(
        client.session_status(&session_b, None).await.expect("B status"),
        Some(SessionStatus::Idle),
        "B remains a healthy idle session"
    );

    let a_transcript = client
        .transcript(&session_a)
        .await
        .expect_err("A reads fail as an abandoned session");
    assert!(a_transcript.to_string().contains("abandoned"), "{a_transcript}");
    let a_status = client
        .session_status(&session_a, None)
        .await
        .expect_err("A status fails as an abandoned session");
    assert!(a_status.to_string().contains("abandoned"), "{a_status}");
    let a_prompt = client
        .prompt(
            &session_a,
            "A 重试",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_a_again"),
        )
        .await
        .expect_err("A prompt fails instead of staying quarantined");
    assert!(a_prompt.to_string().contains("abandoned"), "{a_prompt}");

    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        process.is_alive().await,
        "late A traffic does not kill the process"
    );
    let b_transcript = client
        .transcript(&session_b)
        .await
        .expect("B transcript after late A update");
    assert!(
        b_transcript
            .messages
            .iter()
            .all(|message| message.error.is_none())
    );
    assert!(
        b_transcript
            .messages
            .iter()
            .all(|message| !message.text().contains("A 迟到更新")),
        "late A updates never reach B: {b_transcript:?}"
    );
    assert_eq!(b_transcript.settle(Some(&b_anchor)), TurnSettle::Complete);
    let a_transcript = client
        .transcript(&session_a)
        .await
        .expect_err("late A updates do not revive A");
    assert!(a_transcript.to_string().contains("abandoned"), "{a_transcript}");

    let fresh = create_session(&client, &directory).await;
    assert_eq!(fake.starts().len(), 1, "a fresh session reuses the live process");
    assert_eq!(
        client.session_status(&fresh, None).await.expect("fresh status"),
        Some(SessionStatus::Idle)
    );
    prompt(&client, &fresh, "C问题", "msg_cola_c").await;
    wait_idle(&client, &fresh).await;
    let c_transcript = client.transcript(&fresh).await.expect("fresh transcript");
    let c_anchor = c_transcript
        .anchor_of_user("msg_cola_c")
        .expect("fresh turn anchor");
    assert_eq!(c_transcript.settle(Some(&c_anchor)), TurnSettle::Complete);
    assert!(
        c_transcript
            .messages
            .iter()
            .all(|message| !message.text().contains("A 迟到更新")),
        "late A updates never reach the fresh session: {c_transcript:?}"
    );
    assert!(process.is_alive().await);
}
#[tokio::test]
async fn prompt_timeout_cancels_quarantines_and_ignores_late_updates() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--cancel-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "迟到的更新" }
        })),
        "--cancel-delay-ms".to_string(),
        "150".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_millis(80),
        cancel_grace: Duration::from_millis(500),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "旧问题", "msg_cola_timeout").await;
    wait_until("timed-out turn recorded while busy", || async {
        let status = client.session_status(&session_id, None).await.ok()??;
        if status != SessionStatus::Busy {
            return None;
        }
        let transcript = client.transcript(&session_id).await.ok()?;
        transcript
            .messages
            .iter()
            .rev()
            .find_map(|message| message.error.as_ref())
            .filter(|error| error.message.contains("did not answer"))
            .map(|_| ())
    })
    .await;
    assert_eq!(
        client
            .session_status(&session_id, None)
            .await
            .expect("quarantine status"),
        Some(SessionStatus::Busy),
        "a timed-out turn still cancelling reports busy, never idle"
    );
    fake.wait_for_requests("session/cancel", 1).await;

    let overlap = client
        .prompt(
            &session_id,
            "重叠",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_overlap"),
        )
        .await
        .expect_err("a timed-out turn still cancelling blocks overlap");
    assert!(
        overlap.to_string().contains("still cancelling"),
        "clear quarantine error: {overlap}"
    );
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/prompt")
            .count(),
        1,
        "no overlapping prompt reached the agent"
    );

    wait_until("timeout quarantine release", || async {
        match client
            .prompt(
                &session_id,
                "新问题",
                &[],
                &[],
                None,
                None,
                None,
                Some("msg_cola_new"),
            )
            .await
        {
            Ok(()) => Some(()),
            Err(error) if error.to_string().contains("still cancelling") => None,
            Err(error) => panic!("unexpected prompt error while awaiting cleanup: {error}"),
        }
    })
    .await;
    fake.wait_for_requests("session/prompt", 2).await;
    let transcript = client
        .transcript(&session_id)
        .await
        .expect("transcript after quarantine");
    assert!(
        !transcript
            .messages
            .iter()
            .any(|message| message.text().contains("迟到的更新")),
        "late updates from the timed-out turn never reach the transcript: {transcript:?}"
    );
    assert!(
        transcript
            .messages
            .iter()
            .any(|message| message.text() == "新问题"),
        "the subsequent turn started cleanly"
    );
    assert_eq!(
        client
            .session_status(&session_id, None)
            .await
            .expect("new turn status"),
        Some(SessionStatus::Busy)
    );
    client.detach(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn delayed_stop_does_not_cancel_a_later_turn() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--prompt-delay-ms".to_string(), "120".to_string()];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "第一轮", "msg_cola_a").await;
    fake.wait_for_requests("session/prompt", 1).await;
    let snapshot = client
        .cancel_snapshot(&session_id)
        .expect("turn A is active when the stop snapshots it");
    wait_idle(&client, &session_id).await;

    prompt(&client, &session_id, "第二轮", "msg_cola_b").await;
    fake.wait_for_requests("session/prompt", 2).await;
    client
        .cancel_if_current(&session_id, snapshot)
        .await
        .expect("a delayed stop for turn A is a no-op against turn B");
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/cancel")
            .count(),
        0,
        "turn B must not receive the delayed turn-A cancel"
    );
    assert_eq!(
        client
            .session_status(&session_id, None)
            .await
            .expect("turn B status"),
        Some(SessionStatus::Busy),
        "turn B stays live"
    );
    wait_idle(&client, &session_id).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let anchor = transcript.anchor_of_user("msg_cola_b").expect("turn B anchor");
    assert_eq!(transcript.settle(Some(&anchor)), TurnSettle::Complete);
}

#[tokio::test]
async fn stalled_agent_queue_admission_and_stop_notify_are_bounded() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--stall-after-method".to_string(), "session/new".to_string()];
    let settings = config_with_args(&fake, &args);
    let command = settings.command.clone();
    let client = AcpClient::new(settings).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(80),
        prompt: Duration::from_secs(5),
        cancel_grace: Duration::from_millis(100),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "卡住", "msg_cola_stall").await;
    let process = super::process_of(&client).await;

    let pad = "x".repeat(16 * 1024);
    let started = Instant::now();
    let mut fill_count = 0usize;
    let fill_error = loop {
        match process
            .notify_after_permissions(
                "notifications/fill",
                json!({ "pad": pad }),
                &session_id,
                Duration::from_millis(20),
            )
            .await
        {
            Ok(()) => {
                fill_count += 1;
                assert!(fill_count < 500, "the stalled agent queue never filled");
            }
            Err(error) => break error,
        }
    };
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "queue admission must be bounded, took {:?} after {fill_count} frames",
        started.elapsed()
    );
    let fill_message = fill_error.to_string();
    for expected in [command.as_str(), "notifications/fill", "20ms"] {
        assert!(
            fill_message.contains(expected),
            "queue admission timeout names {expected:?}: {fill_message}"
        );
    }

    let started = Instant::now();
    let create_error = client
        .create_session(&session_input(&directory))
        .await
        .expect_err("a full outgoing queue bounds session/new");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "session/new queue admission must be bounded"
    );
    let create_message = create_error.to_string();
    for expected in [command.as_str(), "session/new", "80ms"] {
        assert!(
            create_message.contains(expected),
            "session/new timeout names {expected:?}: {create_message}"
        );
    }
    assert_eq!(
        process.pending_count(),
        1,
        "the timed-out session/new leaves no pending entry"
    );

    let started = Instant::now();
    let stop_error = client
        .interrupt(&session_id)
        .await
        .expect_err("a full outgoing queue bounds /stop notify");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "/stop notify queue admission must be bounded"
    );
    let stop_message = stop_error.to_string();
    for expected in [command.as_str(), "session/cancel", "80ms"] {
        assert!(
            stop_message.contains(expected),
            "/stop timeout names {expected:?}: {stop_message}"
        );
    }
    assert_eq!(
        process.pending_count(),
        1,
        "the queue-full /stop leaves only the active prompt waiter"
    );

    client.detach(Duration::from_secs(2)).await;
    wait_until("pending cleanup after stalled process stop", || async {
        (process.pending_count() == 0).then_some(())
    })
    .await;
}

#[tokio::test]
async fn create_session_preserves_leading_and_trailing_spaces_in_directory() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().join(" spaced ");
    std::fs::create_dir_all(&directory).expect("spaced project dir");
    let directory_string = directory.to_string_lossy().into_owned();
    let expected = std::path::absolute(&directory)
        .expect("absolute spaced path")
        .to_string_lossy()
        .into_owned();
    assert_ne!(
        expected.trim(),
        expected,
        "fixture path must keep its trailing space"
    );

    let session = client
        .create_session(&session_input(&directory_string))
        .await
        .expect("create session in spaced directory");
    let wire_cwd = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/new")
        .filter_map(|(_, request)| request["params"]["cwd"].as_str().map(str::to_string))
        .next_back()
        .expect("session/new carried a cwd");
    assert_eq!(wire_cwd, expected, "wire cwd preserves exact spaces");
    assert_eq!(
        session
            .location
            .as_ref()
            .and_then(|location| location["directory"].as_str()),
        Some(expected.as_str()),
        "Session location returns the exact cwd"
    );
    assert_eq!(
        client
            .session_info(&session.id, None)
            .await
            .expect("session info")
            .directory,
        expected,
        "session info returns the exact cwd"
    );
}

#[tokio::test]
async fn create_session_uses_current_directory_for_missing_or_empty_directory() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let expected = std::path::absolute(std::env::current_dir().expect("current directory"))
        .expect("absolute current directory")
        .to_string_lossy()
        .into_owned();

    let mut missing = session_input("");
    missing.location = None;
    let missing_session = client
        .create_session(&missing)
        .await
        .expect("missing directory falls back to current directory");
    let empty_session = client
        .create_session(&session_input(""))
        .await
        .expect("empty directory falls back to current directory");

    let cwds: Vec<String> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/new")
        .filter_map(|(_, request)| request["params"]["cwd"].as_str().map(str::to_string))
        .collect();
    assert_eq!(cwds, vec![expected.clone(), expected.clone()]);
    for session in [missing_session, empty_session] {
        assert_eq!(
            session
                .location
                .as_ref()
                .and_then(|location| location["directory"].as_str()),
            Some(expected.as_str())
        );
    }
}

#[tokio::test]
async fn stop_marks_turn_cancelled_promptly_and_abandons_when_agent_ignores_cancel() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--hang-prompt-times".to_string(), "1".to_string()];
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_secs(5),
        cancel_grace: Duration::from_millis(500),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_a = create_session(&client, &directory).await;
    let session_b = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    assert_eq!(fake.starts().len(), 1);

    prompt(&client, &session_a, "A 问题", "msg_cola_a").await;
    fake.wait_for_requests("session/prompt", 1).await;
    prompt(&client, &session_b, "B 问题", "msg_cola_b").await;
    wait_idle(&client, &session_b).await;
    let b_transcript = client.transcript(&session_b).await.expect("B transcript");
    let b_anchor = b_transcript.anchor_of_user("msg_cola_b").expect("B turn anchor");
    assert_eq!(b_transcript.settle(Some(&b_anchor)), TurnSettle::Complete);

    client.interrupt(&session_a).await.expect("stop A");
    let cancelled = client
        .transcript(&session_a)
        .await
        .expect("A transcript after stop");
    let a_anchor = cancelled.anchor_of_user("msg_cola_a").expect("A turn anchor");
    let assistant = cancelled.messages.last().expect("cancelled assistant message");
    assert_eq!(
        assistant.error.as_ref().map(|error| &error.kind),
        Some(&MessageErrorKind::Aborted),
        "stop marks the transcript aborted immediately"
    );
    assert!(matches!(
        cancelled.settle(Some(&a_anchor)),
        TurnSettle::Failed(error) if error.kind.is_aborted()
    ));
    assert_eq!(
        client.session_status(&session_a, None).await.expect("A status"),
        Some(SessionStatus::Busy),
        "A stays busy during cancel grace"
    );
    let overlap = client
        .prompt(
            &session_a,
            "重叠",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_overlap"),
        )
        .await
        .expect_err("A cannot start a new turn during cancel grace");
    assert!(overlap.to_string().contains("still cancelling"), "{overlap}");
    fake.wait_for_requests("session/cancel", 1).await;
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/cancel")
            .count(),
        1
    );

    wait_until("A abandoned after cancel grace", || async {
        match client.session_status(&session_a, None).await {
            Err(error) if error.to_string().contains("abandoned") => Some(()),
            _ => None,
        }
    })
    .await;
    assert!(process.is_alive().await, "shared process stays alive");
    assert_eq!(process.pending_count(), 0, "A pending waiter was released");
    let a_transcript = client
        .transcript(&session_a)
        .await
        .expect_err("A transcript fails as abandoned");
    assert!(a_transcript.to_string().contains("abandoned"), "{a_transcript}");
    let b_transcript = client
        .transcript(&session_b)
        .await
        .expect("B transcript stays healthy");
    assert_eq!(b_transcript.settle(Some(&b_anchor)), TurnSettle::Complete);
    assert_eq!(
        client.session_status(&session_b, None).await.expect("B status"),
        Some(SessionStatus::Idle)
    );
    let late_prompt = client
        .prompt(
            &session_a,
            "A 再试",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_a_again"),
        )
        .await
        .expect_err("A stays lost after abandonment");
    assert!(late_prompt.to_string().contains("abandoned"), "{late_prompt}");

    let fresh = create_session(&client, &directory).await;
    assert_eq!(fake.starts().len(), 1, "fresh session reuses the live process");
    prompt(&client, &fresh, "C 问题", "msg_cola_c").await;
    wait_idle(&client, &fresh).await;
    let fresh_transcript = client.transcript(&fresh).await.expect("fresh transcript");
    let fresh_anchor = fresh_transcript
        .anchor_of_user("msg_cola_c")
        .expect("fresh anchor");
    assert_eq!(fresh_transcript.settle(Some(&fresh_anchor)), TurnSettle::Complete);
}

#[tokio::test]
async fn stop_settles_cancelled_turn_when_agent_answers_within_grace() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--cancel-delay-ms".to_string(),
        "100".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_secs(5),
        cancel_grace: Duration::from_millis(500),
        auth: std::time::Duration::from_secs(5),
    });
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    prompt(&client, &session_id, "问题", "msg_cola_stop").await;
    fake.wait_for_requests("session/prompt", 1).await;

    client.interrupt(&session_id).await.expect("stop turn");
    let pending = client
        .transcript(&session_id)
        .await
        .expect("transcript during grace");
    assert_eq!(
        pending
            .messages
            .last()
            .and_then(|message| message.error.as_ref())
            .map(|e| &e.kind),
        Some(&MessageErrorKind::Aborted),
        "stop records aborted promptly before the agent replies"
    );
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Busy)
    );

    wait_idle(&client, &session_id).await;
    let settled = client.transcript(&session_id).await.expect("settled transcript");
    let anchor = settled.anchor_of_user("msg_cola_stop").expect("stop turn anchor");
    assert!(matches!(
        settled.settle(Some(&anchor)),
        TurnSettle::Failed(error) if error.kind.is_aborted()
    ));
    assert_eq!(process.pending_count(), 0);
    assert!(process.is_alive().await);

    prompt(&client, &session_id, "之后", "msg_cola_after").await;
    fake.wait_for_requests("session/prompt", 2).await;
    assert_eq!(
        client
            .session_status(&session_id, None)
            .await
            .expect("later status"),
        Some(SessionStatus::Busy),
        "a settled stop releases the session for the next prompt"
    );
    client.interrupt(&session_id).await.expect("stop later turn");
    wait_idle(&client, &session_id).await;
    assert_eq!(process.pending_count(), 0);
}

#[tokio::test]
async fn delayed_stop_past_prompt_deadline_settles_cancelled_within_grace() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        "--prompt-wait-for-cancel".to_string(),
        "--cancel-delay-ms".to_string(),
        "50".to_string(),
    ];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            request: Duration::from_millis(500),
            prompt: Duration::from_millis(80),
            cancel_grace: Duration::from_millis(600),
            auth: std::time::Duration::from_secs(5),
        }),
    );
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    prompt(&client, &session_id, "问题", "msg_cola_race").await;
    fake.wait_for_requests("session/prompt", 1).await;

    let lock = client.session_lock(&session_id);
    let guard = lock.lock().await;
    let stop_client = Arc::clone(&client);
    let stop_session = session_id.clone();
    let stop = tokio::spawn(async move { stop_client.interrupt(&stop_session).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(guard);
    stop.await.expect("stop task").expect("delayed /stop succeeds");

    wait_idle(&client, &session_id).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    let anchor = transcript
        .anchor_of_user("msg_cola_race")
        .expect("race turn anchor");
    let assistant = transcript.messages.last().expect("assistant message");
    assert_eq!(
        assistant.error.as_ref().map(|error| &error.kind),
        Some(&MessageErrorKind::Aborted),
        "the cancelled outcome survives the deadline path"
    );
    assert!(matches!(
        transcript.settle(Some(&anchor)),
        TurnSettle::Failed(error) if error.kind.is_aborted()
    ));
    assert_eq!(process.pending_count(), 0);
    assert_eq!(
        client.session_status(&session_id, None).await.expect("status"),
        Some(SessionStatus::Idle),
        "the session is not left stuck Busy"
    );

    prompt(&client, &session_id, "之后", "msg_cola_after_race").await;
    fake.wait_for_requests("session/prompt", 2).await;
    assert_eq!(
        client
            .session_status(&session_id, None)
            .await
            .expect("next status"),
        Some(SessionStatus::Busy),
        "a subsequent prompt is accepted after the race settles"
    );
    client.interrupt(&session_id).await.expect("stop later turn");
    wait_idle(&client, &session_id).await;
}

#[tokio::test]
async fn delayed_stop_past_prompt_deadline_abandons_when_cancel_is_ignored() {
    let fake = FakeAcpAgent::new();
    let args = vec!["--hang-prompt-times".to_string(), "1".to_string()];
    let client = Arc::new(
        AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
            request: Duration::from_millis(500),
            prompt: Duration::from_millis(80),
            cancel_grace: Duration::from_millis(250),
            auth: std::time::Duration::from_secs(5),
        }),
    );
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let process = super::process_of(&client).await;
    prompt(&client, &session_id, "问题", "msg_cola_race_ignored").await;
    fake.wait_for_requests("session/prompt", 1).await;

    let lock = client.session_lock(&session_id);
    let guard = lock.lock().await;
    let stop_client = Arc::clone(&client);
    let stop_session = session_id.clone();
    let stop = tokio::spawn(async move { stop_client.interrupt(&stop_session).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(guard);
    stop.await.expect("stop task").expect("delayed /stop succeeds");

    wait_until("abandoned after ignored cancel grace", || async {
        match client.session_status(&session_id, None).await {
            Err(error) if error.to_string().contains("abandoned") => Some(()),
            _ => None,
        }
    })
    .await;
    assert!(process.is_alive().await, "shared process stays alive");
    assert_eq!(process.pending_count(), 0);
    let stale = client
        .prompt(
            &session_id,
            "旧会话",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_stale_race"),
        )
        .await
        .expect_err("abandoned race session fails visibly");
    assert!(stale.to_string().contains("abandoned"), "{stale}");

    let fresh = create_session(&client, &directory).await;
    assert_eq!(fake.starts().len(), 1, "fresh session reuses the live process");
    prompt(&client, &fresh, "新会话", "msg_cola_fresh_race").await;
    wait_idle(&client, &fresh).await;
    let transcript = client.transcript(&fresh).await.expect("fresh transcript");
    let anchor = transcript
        .anchor_of_user("msg_cola_fresh_race")
        .expect("fresh anchor");
    assert_eq!(transcript.settle(Some(&anchor)), TurnSettle::Complete);
}

fn arg(value: &str) -> String {
    value.to_string()
}

fn request_count(fake: &FakeAcpAgent, method: &str) -> usize {
    fake.requests()
        .into_iter()
        .filter(|(seen, _)| seen == method)
        .count()
}

fn persistent_client(fake: &FakeAcpAgent, args: &[String], path: &Path) -> AcpClient {
    AcpClient::with_sessions_file(
        config_with_args(fake, args),
        Authorship::in_memory(),
        path.to_path_buf(),
        "acp",
    )
    .expect("persistent ACP client")
}

#[tokio::test]
async fn list_sessions_maps_advertised_rows_and_follows_pages() {
    let fake = FakeAcpAgent::new();
    let cwd_a = fake.dir().join("project-a").to_string_lossy().into_owned();
    let cwd_b = fake.dir().join("project-b").to_string_lossy().into_owned();
    let row_a = json!({
        "sessionId": "acp-listed-a",
        "cwd": cwd_a,
        "title": "ACP 会话 A",
        "updatedAt": "2025-10-29T14:22:15Z"
    })
    .to_string();
    let row_b = json!({
        "sessionId": "acp-listed-b",
        "cwd": cwd_b,
        "updatedAt": "2025-10-28T16:45:30Z"
    })
    .to_string();
    let args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--list-page-size"),
        arg("1"),
        arg("--listed-session"),
        row_a,
        arg("--listed-session"),
        row_b,
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let list = client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("session/list");
    assert_eq!(list.sessions.len(), 2);
    assert!(!list.truncated);
    assert_eq!(list.sessions[0].id, "acp-listed-a");
    assert_eq!(list.sessions[0].title, "ACP 会话 A");
    assert_eq!(list.sessions[0].directory, cwd_a);
    assert_eq!(list.sessions[1].id, "acp-listed-b");
    assert_eq!(list.sessions[1].title, "");
    assert_eq!(list.sessions[1].directory, cwd_b);
    assert_eq!(
        request_count(&fake, "session/list"),
        2,
        "cursor pagination follows both pages"
    );
}

fn listed_row(session_id: &str, cwd: &str, updated_at: &str) -> String {
    json!({
        "sessionId": session_id,
        "cwd": cwd,
        "updatedAt": updated_at
    })
    .to_string()
}

fn list_query(
    parent: crate::backend::types::ParentFilter,
    directory: Option<&str>,
    limit: Option<usize>,
) -> crate::backend::types::SessionListQuery {
    crate::backend::types::SessionListQuery {
        parent,
        directory: directory.map(str::to_string),
        limit,
    }
}

#[tokio::test]
async fn list_sessions_limit_stops_fetching_pages_and_reports_truncation() {
    use crate::backend::types::ParentFilter;
    let fake = FakeAcpAgent::new();
    let cwd = fake.dir().to_string_lossy().into_owned();
    let mut args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--list-page-size"),
        arg("2"),
    ];
    for index in 0..5 {
        args.push(arg("--listed-session"));
        args.push(listed_row(
            &format!("listed-{index}"),
            &cwd,
            &format!("2025-10-2{index}T00:00:00Z"),
        ));
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let list = client
        .list_sessions(list_query(ParentFilter::RootsOnly, None, Some(2)))
        .await
        .expect("limited session/list");
    assert_eq!(
        list.sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec!["listed-0", "listed-1"]
    );
    assert!(list.truncated, "more pages remain after the requested limit");
    assert_eq!(
        request_count(&fake, "session/list"),
        1,
        "the request stops after the first page satisfies the limit"
    );

    let single_page_fake = FakeAcpAgent::new();
    let single_cwd = single_page_fake.dir().to_string_lossy().into_owned();
    let mut single_args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--list-page-size"),
        arg("2"),
    ];
    for index in 0..3 {
        single_args.push(arg("--listed-session"));
        single_args.push(listed_row(
            &format!("single-{index}"),
            &single_cwd,
            &format!("2025-10-2{index}T00:00:00Z"),
        ));
    }
    let single_client = AcpClient::new(config_with_args(&single_page_fake, &single_args));
    let list = single_client
        .list_sessions(list_query(ParentFilter::RootsOnly, None, Some(1)))
        .await
        .expect("limit within page");
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].id, "single-0");
    assert!(list.truncated, "a remaining row in the same page is truncation");
    assert_eq!(request_count(&single_page_fake, "session/list"), 1);
}

#[tokio::test]
async fn list_sessions_directory_filter_stops_after_matching_limit() {
    use crate::backend::types::ParentFilter;
    let fake = FakeAcpAgent::new();
    let cwd_a = fake.dir().join("project-a").to_string_lossy().into_owned();
    let cwd_b = fake.dir().join("project-b").to_string_lossy().into_owned();
    let mut args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--list-page-size"),
        arg("2"),
    ];
    for (index, (id, cwd)) in [
        ("a-0", cwd_a.as_str()),
        ("a-1", cwd_a.as_str()),
        ("b-0", cwd_b.as_str()),
        ("b-1", cwd_b.as_str()),
        ("b-2", cwd_b.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        args.push(arg("--listed-session"));
        args.push(listed_row(id, cwd, &format!("2025-10-2{index}T00:00:00Z")));
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let list = client
        .list_sessions(list_query(ParentFilter::RootsOnly, Some(&cwd_b), Some(1)))
        .await
        .expect("filtered session/list");
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].id, "b-0");
    assert_eq!(list.sessions[0].directory, cwd_b);
    assert!(list.truncated, "another matching row remains in the page");
    assert_eq!(
        request_count(&fake, "session/list"),
        2,
        "the non-matching first page is followed, then the match stops pagination"
    );
}

#[tokio::test]
async fn list_sessions_directory_limit_ignores_nonmatching_tail_without_next_cursor() {
    use crate::backend::types::ParentFilter;
    let fake = FakeAcpAgent::new();
    let cwd_a = fake.dir().join("project-a").to_string_lossy().into_owned();
    let cwd_b = fake.dir().join("project-b").to_string_lossy().into_owned();
    let mut args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--list-page-size"),
        arg("2"),
    ];
    for (id, cwd, day) in [
        ("a-0", cwd_a.as_str(), "2025-10-21"),
        ("b-0", cwd_b.as_str(), "2025-10-20"),
    ] {
        args.push(arg("--listed-session"));
        args.push(listed_row(id, cwd, &format!("{day}T00:00:00Z")));
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let list = client
        .list_sessions(list_query(ParentFilter::RootsOnly, Some(&cwd_a), Some(1)))
        .await
        .expect("filtered session/list");
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].id, "a-0");
    assert!(
        !list.truncated,
        "a nonmatching tail with no next cursor is not truncation"
    );
    assert_eq!(request_count(&fake, "session/list"), 1);
}

#[tokio::test]
async fn list_sessions_without_capability_is_empty_without_session_list_wire() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let list = client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("unadvertised list is empty");
    assert!(list.sessions.is_empty());
    assert_eq!(request_count(&fake, "session/list"), 0);
}

#[tokio::test]
async fn update_session_title_calls_set_title_and_reflects_title() {
    let fake = FakeAcpAgent::new();
    let args = vec![arg("--session-capability"), arg("title")];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    client
        .update_session_title(&session_id, "新标题")
        .await
        .expect("rename");
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/set_title")
        .map(|(_, request)| request)
        .expect("set_title wire call");
    assert_eq!(request["params"]["sessionId"], json!(session_id));
    assert_eq!(request["params"]["title"], json!("新标题"));
    let info = client
        .session_info(&session_id, None)
        .await
        .expect("session info");
    assert_eq!(info.title.as_deref(), Some("新标题"));
}

#[tokio::test]
async fn session_info_update_notification_retitles_the_live_session() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "session_info_update",
            "title": "Hermes 自动标题",
            "updatedAt": "2027-01-01T08:46:07.498221+00:00"
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "hi", "msg_info_update").await;
    wait_idle(&client, &session_id).await;
    let info = client
        .session_info(&session_id, None)
        .await
        .expect("session info");
    assert_eq!(info.title.as_deref(), Some("Hermes 自动标题"));
}

#[tokio::test]
async fn session_info_update_ignores_an_older_title_timestamp() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "session_info_update",
            "title": "新标题",
            "updatedAt": "2026-06-02T08:00:00Z"
        })),
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "session_info_update",
            "title": "旧标题",
            "updatedAt": "2026-06-01T08:00:00Z"
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "hi", "msg_info_update_older").await;
    wait_idle(&client, &session_id).await;
    let info = client
        .session_info(&session_id, None)
        .await
        .expect("session info");
    assert_eq!(
        info.title.as_deref(),
        Some("新标题"),
        "an older session_info_update must not replace a newer title"
    );
}

#[tokio::test]
async fn unversioned_list_row_does_not_replace_a_newer_session_info_title() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let wire_id = "fixed-listed-title";
    let args = vec![
        arg("--fixed-session-id"),
        arg(wire_id),
        arg("--session-capability"),
        arg("list"),
        arg("--listed-session"),
        json!({
            "sessionId": wire_id,
            "cwd": project,
            "title": "旧列表标题"
        })
        .to_string(),
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "session_info_update",
            "title": "新标题",
            "updatedAt": "2026-06-02T08:00:00Z"
        })),
    ];
    let client = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&client, &project).await;
    prompt(&client, &session_id, "hi", "msg_info_list_title").await;
    wait_idle(&client, &session_id).await;
    assert_eq!(
        client
            .session_info(&session_id, None)
            .await
            .expect("session info")
            .title
            .as_deref(),
        Some("新标题")
    );
    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("session/list refresh");
    assert_eq!(
        client
            .session_info(&session_id, None)
            .await
            .expect("session info")
            .title
            .as_deref(),
        Some("新标题"),
        "an unversioned list row must not overwrite a timestamped title update"
    );
    let reopened = crate::acp::session::AcpSessionStore::open(session_file, "acp").expect("reopen");
    assert_eq!(
        reopened.session_info(&session_id).and_then(|info| info.title),
        Some("新标题".to_string()),
        "the newer title stays persisted across restart"
    );
}

#[tokio::test]
async fn session_info_update_persistence_failure_keeps_live_title_unchanged() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        arg("--prompt-update"),
        update(json!({
            "sessionUpdate": "session_info_update",
            "title": "持久标题",
            "updatedAt": "2026-06-02T08:00:00Z"
        })),
    ];
    let client = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&client, &project).await;
    client.sessions.set_persist_failure(true);
    prompt(&client, &session_id, "hi", "msg_info_persist_fail").await;
    wait_idle(&client, &session_id).await;
    let info = client
        .session_info(&session_id, None)
        .await
        .expect("session info");
    assert_eq!(
        info.title, None,
        "a failed sidecar write must roll back the live title"
    );
    let reopened = crate::acp::session::AcpSessionStore::open(session_file, "acp").expect("reopen");
    assert_eq!(
        reopened.session_info(&session_id).and_then(|info| info.title),
        None,
        "the persisted title stays unchanged after a failed write"
    );
    client.sessions.set_persist_failure(false);
}

#[tokio::test]
async fn update_session_title_without_capability_reports_unsupported_without_wire() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let error = client
        .update_session_title(&session_id, "新标题")
        .await
        .expect_err("title unsupported");
    assert!(error.to_string().contains("session/set_title"), "{error}");
    assert_eq!(request_count(&fake, "session/set_title"), 0);
}

#[tokio::test]
async fn delete_session_calls_delete_and_removes_the_mapped_session() {
    let fake = FakeAcpAgent::new();
    let args = vec![arg("--session-capability"), arg("delete")];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    client.delete_session(&session_id).await.expect("delete");
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/delete")
        .map(|(_, request)| request)
        .expect("session/delete wire call");
    assert_eq!(request["params"]["sessionId"], json!(session_id));
    assert!(client.transcript(&session_id).await.is_err());
}

#[tokio::test]
async fn delete_session_without_capability_errors_without_wire() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let error = client
        .delete_session(&session_id)
        .await
        .expect_err("delete unsupported");
    assert!(error.to_string().contains("session/delete"), "{error}");
    assert_eq!(request_count(&fake, "session/delete"), 0);
}

#[tokio::test]
async fn release_idle_session_closes_idle_when_close_is_advertised() {
    let fake = FakeAcpAgent::new();
    let args = vec![arg("--session-capability"), arg("close")];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert!(
        client
            .release_idle_session(&session_id)
            .await
            .expect("idle release")
    );
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/close")
        .map(|(_, request)| request)
        .expect("session/close wire call");
    assert_eq!(request["params"]["sessionId"], json!(session_id));
    assert_eq!(request_count(&fake, "session/delete"), 0);
}

#[tokio::test]
async fn adopted_list_session_closes_when_idle_before_any_prompt() {
    let fake = FakeAcpAgent::new();
    let directory = fake.dir().to_string_lossy().into_owned();
    let listed = json!({
        "sessionId": "acp-listed-close",
        "cwd": directory,
        "title": "列表关闭",
        "updatedAt": "2025-10-29T14:22:15Z"
    })
    .to_string();
    let args = vec![
        arg("--session-capability"),
        arg("list"),
        arg("--session-capability"),
        arg("close"),
        arg("--listed-session"),
        listed,
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let list = client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("list");
    let id = list.sessions[0].id.clone();
    assert!(
        client.release_idle_session(&id).await.expect("idle close"),
        "a listed live session adopted before another operation still closes"
    );
    assert_eq!(request_count(&fake, "session/close"), 1);
}

#[tokio::test]
async fn release_idle_session_skips_unadvertised_or_busy_and_release_session_is_noop() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let unadvertised = create_session(&client, &directory).await;
    assert!(
        !client
            .release_idle_session(&unadvertised)
            .await
            .expect("unadvertised close")
    );
    client
        .release_session(&unadvertised)
        .await
        .expect("release_session no-op");
    assert_eq!(request_count(&fake, "session/close"), 0);
    assert_eq!(request_count(&fake, "session/delete"), 0);

    let busy_fake = FakeAcpAgent::new();
    let busy_args = vec![
        arg("--session-capability"),
        arg("close"),
        arg("--session-capability"),
        arg("delete"),
        arg("--prompt-wait-for-cancel"),
    ];
    let busy_client = AcpClient::new(config_with_args(&busy_fake, &busy_args));
    let busy_dir = busy_fake.dir().to_string_lossy().into_owned();
    let busy = create_session(&busy_client, &busy_dir).await;
    prompt(&busy_client, &busy, "忙", "msg_cola_busy_close").await;
    busy_fake.wait_for_requests("session/prompt", 1).await;
    assert!(
        !busy_client
            .release_idle_session(&busy)
            .await
            .expect("busy session skipped")
    );
    assert_eq!(request_count(&busy_fake, "session/close"), 0);
    busy_client.interrupt(&busy).await.expect("stop busy");
    wait_idle(&busy_client, &busy).await;
}

#[tokio::test]
async fn agent_process_respawn_resumes_without_list_capability() {
    let fake = FakeAcpAgent::new();
    let directory = fake.dir().to_string_lossy().into_owned();
    let args = vec![
        arg("--fixed-session-id"),
        arg("w"),
        arg("--session-capability"),
        arg("resume"),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "第一问", "msg_cola_resume_1").await;
    wait_idle(&client, &session_id).await;
    assert_eq!(
        client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    prompt(&client, &session_id, "第二问", "msg_cola_resume_2").await;
    wait_idle(&client, &session_id).await;
    assert_eq!(request_count(&fake, "session/list"), 0);
    assert_eq!(request_count(&fake, "session/resume"), 1);
    assert_eq!(request_count(&fake, "session/load"), 0);
    assert_eq!(request_count(&fake, "session/prompt"), 2);
}

#[tokio::test]
async fn cola_restart_resumes_the_mapped_session_when_resume_is_advertised() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let args = vec![arg("--load-session"), arg("--session-capability"), arg("resume")];
    let directory = fake.dir().join("project");
    std::fs::create_dir_all(&directory).expect("project directory");
    let directory = directory.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &args, &session_file);
    prompt(&restarted, &session_id, "重启后继续", "msg_cola_restart_resume").await;
    wait_idle(&restarted, &session_id).await;
    assert_eq!(request_count(&fake, "session/resume"), 1);
    assert_eq!(request_count(&fake, "session/load"), 0);
    let transcript = restarted.transcript(&session_id).await.expect("transcript");
    assert!(
        transcript
            .messages
            .iter()
            .any(|message| message.text() == "重启后继续")
    );
}

#[tokio::test]
async fn cola_restart_loads_the_session_and_replays_history_when_resume_is_absent() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let args = vec![
        arg("--load-session"),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "旧问题" }
        })),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "旧回答" }
        })),
    ];
    let directory = fake.dir().join("project");
    std::fs::create_dir_all(&directory).expect("project directory");
    let directory = directory.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &args, &session_file);
    prompt(&restarted, &session_id, "继续", "msg_cola_restart_load").await;
    wait_idle(&restarted, &session_id).await;
    let load = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/load")
        .map(|(_, request)| request)
        .expect("session/load wire call");
    assert_eq!(load["params"]["sessionId"], json!(session_id));
    assert_eq!(request_count(&fake, "session/resume"), 0);
    let transcript = restarted.transcript(&session_id).await.expect("transcript");
    let texts: Vec<String> = transcript.messages.iter().map(|message| message.text()).collect();
    for expected in ["旧问题", "旧回答", "继续"] {
        assert!(texts.iter().any(|text| text == expected), "{texts:?}");
    }
}

#[tokio::test]
async fn load_replay_non_user_updates_end_external_user_runs() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let args = vec![
        arg("--load-session"),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "用户一" }
        })),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_replay",
            "title": "Replay tool",
            "name": "replay",
            "kind": "other",
            "status": "completed"
        })),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "用户二" }
        })),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "compaction_update",
            "compactionId": "cmp-replay",
            "status": "in_progress"
        })),
        arg("--load-replay"),
        update(json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": "用户三" }
        })),
    ];
    let directory = fake.dir().join("project");
    std::fs::create_dir_all(&directory).expect("project directory");
    let directory = directory.to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &args, &session_file);
    let transcript = restarted
        .transcript(&session_id)
        .await
        .expect("replayed transcript");
    let user_texts: Vec<String> = transcript
        .messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .map(|message| message.text())
        .collect();
    assert_eq!(
        user_texts,
        vec!["用户一", "用户二", "用户三"],
        "non-user replay updates separate user-message runs"
    );
}

#[tokio::test]
async fn cola_restart_without_resume_or_load_returns_typed_lost_session_new_remedy() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let directory = fake.dir().to_string_lossy().into_owned();
    let first = persistent_client(&fake, &[], &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &[], &session_file);
    let error = restarted
        .transcript(&session_id)
        .await
        .expect_err("lost session cannot read as success");
    assert!(
        matches!(
            &error,
            crate::error::BridgeError::SessionLost { session_id: id, .. } if id == &session_id
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("lost"), "{error}");
    assert!(error.to_string().contains("/new"), "{error}");
    let prompt_error = restarted
        .prompt(
            &session_id,
            "继续",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_lost_after_restart"),
        )
        .await
        .expect_err("lost session refuses prompt");
    assert!(
        matches!(
            &prompt_error,
            crate::error::BridgeError::SessionLost { session_id: id, .. } if id == &session_id
        ),
        "{prompt_error:?}"
    );
    assert!(prompt_error.to_string().contains("/new"));
    assert_eq!(request_count(&fake, "session/resume"), 0);
    assert_eq!(request_count(&fake, "session/load"), 0);
    assert_eq!(request_count(&fake, "session/prompt"), 0);
}

#[tokio::test]
async fn failed_resume_reports_lost_session_instead_of_false_success() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        arg("--session-capability"),
        arg("resume"),
        arg("--fail-method"),
        arg("session/resume"),
        arg("--fail-message"),
        arg("resume unavailable"),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    assert_eq!(
        client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    let error = client
        .prompt(
            &session_id,
            "继续",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_failed_resume"),
        )
        .await
        .expect_err("failed resume is lost");
    assert!(
        matches!(
            &error,
            crate::error::BridgeError::SessionLost { session_id: id, .. } if id == &session_id
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("resume unavailable"), "{error}");
    assert!(error.to_string().contains("/new"), "{error}");
    assert_eq!(request_count(&fake, "session/prompt"), 0);
}

#[tokio::test]
async fn delete_only_mapped_session_deletes_after_respawn() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let args = vec![arg("--session-capability"), arg("delete")];
    let directory = fake.dir().to_string_lossy().into_owned();
    let client = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&client, &directory).await;
    assert_eq!(
        client.restart_server().await.expect("restart"),
        RestartOutcome::Restarted
    );
    client
        .delete_session(&session_id)
        .await
        .expect("delete-only mapped session deletes after respawn");
    let request = fake
        .requests()
        .into_iter()
        .find(|(method, _)| method == "session/delete")
        .map(|(_, request)| request)
        .expect("session/delete wire call");
    assert_eq!(request["params"]["sessionId"], json!(session_id));
    assert_eq!(request_count(&fake, "session/resume"), 0);
    assert_eq!(request_count(&fake, "session/load"), 0);
}

#[test]
fn acp_capabilities_keep_diffs_mcp_and_background_absent() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let capabilities = client.capabilities();
    assert!(!capabilities.diffs, "ACP has no session/turn diff read");
    assert!(!capabilities.mcp, "ACP has no MCP status pull");
    assert!(!capabilities.background_runs, "ACP has no background-run read");
}

#[tokio::test]
async fn acp_capabilities_declare_plan_and_compaction_and_keep_other_surfaces_absent() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let capabilities = client.capabilities();
    assert_eq!(capabilities.plan, crate::backend::PlanMode::TurnPlan);
    assert!(capabilities.compaction);
    assert_eq!(capabilities.usage, crate::backend::UsageMode::Cumulative);
    assert_eq!(capabilities.questions, crate::backend::QuestionMode::Session);
    assert!(!capabilities.modes);
    assert!(!capabilities.background_runs);
    assert!(!capabilities.diffs);
    assert!(!capabilities.mcp);

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(client.capabilities(), capabilities);
}

#[tokio::test]
async fn advertised_fork_capability_is_never_called() {
    let fake = FakeAcpAgent::new();
    let args = vec![
        arg("--session-capability"),
        arg("fork"),
        arg("--session-capability"),
        arg("list"),
        arg("--session-capability"),
        arg("title"),
        arg("--session-capability"),
        arg("delete"),
        arg("--session-capability"),
        arg("close"),
        arg("--load-session"),
        arg("--session-capability"),
        arg("resume"),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    client
        .update_session_title(&session_id, "Fork stays unwired")
        .await
        .expect("title");
    client
        .list_sessions(crate::backend::types::SessionListQuery::default())
        .await
        .expect("list");
    assert!(client.release_idle_session(&session_id).await.expect("close"));
    client
        .delete_session(&session_id)
        .await
        .expect("delete after close");
    assert_eq!(request_count(&fake, "session/fork"), 0);
}

#[tokio::test]
async fn delete_only_persisted_session_deletes_after_cola_restart() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let args = vec![arg("--session-capability"), arg("delete")];
    let directory = fake.dir().to_string_lossy().into_owned();
    let first = persistent_client(&fake, &args, &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &args, &session_file);
    restarted
        .delete_session(&session_id)
        .await
        .expect("delete-only persisted session deletes after cola restart");
    assert_eq!(request_count(&fake, "session/delete"), 1);
    assert_eq!(request_count(&fake, "session/resume"), 0);
    assert_eq!(request_count(&fake, "session/load"), 0);
}

#[tokio::test]
async fn title_and_delete_without_capabilities_after_restart_report_unsupported_without_session_wire() {
    let fake = FakeAcpAgent::new();
    let session_file = fake.dir().join("acp_sessions.json");
    let directory = fake.dir().to_string_lossy().into_owned();
    let first = persistent_client(&fake, &[], &session_file);
    let session_id = create_session(&first, &directory).await;
    drop(first);

    let restarted = persistent_client(&fake, &[], &session_file);
    let title_error = restarted
        .update_session_title(&session_id, "标题")
        .await
        .expect_err("title unsupported after restart");
    assert!(
        title_error.to_string().contains("session/set_title"),
        "{title_error}"
    );
    let delete_error = restarted
        .delete_session(&session_id)
        .await
        .expect_err("delete unsupported after restart");
    assert!(
        delete_error.to_string().contains("session/delete"),
        "{delete_error}"
    );
    for method in [
        "session/set_title",
        "session/delete",
        "session/resume",
        "session/load",
        "session/list",
    ] {
        assert_eq!(request_count(&fake, method), 0, "{method} must not be sent");
    }
}
