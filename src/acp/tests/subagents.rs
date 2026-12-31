//! ACP subagent child sessions: `subagent_update` registration, child
//! transcript/activity attribution, state mapping, cancellation gating and
//! connection-loss semantics (#1600).

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{
    CreateSessionInput, Location, ParentFilter, PermissionDecision, SessionListQuery, SessionStatus,
};
use crate::backend::{AgentCapabilities, Backend, ChildAgentMode, ChildEvidence, RunStatus};
use crate::config::ThreadOrigin;

use super::agent::{FakeAcpAgent, config_with_args, update};
use super::wait_until;

async fn create_session(client: &AcpClient, directory: &str) -> String {
    client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: directory.to_string(),
            }),
            origin: ThreadOrigin::Unknown,
            origin_thread: None,
        })
        .await
        .expect("create_session")
        .id
}

async fn run_prompt(client: &AcpClient, session_id: &str) {
    client
        .prompt(
            session_id,
            "work",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_subagent"),
        )
        .await
        .expect("prompt");
    wait_until("session idle", || async {
        (client.session_status(session_id, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
}

#[test]
fn capabilities_declare_child_sessions_and_evidence_without_background_runs() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let capabilities: AgentCapabilities = client.capabilities();
    assert_eq!(capabilities.child_agents, ChildAgentMode::ChildSessions);
    assert!(capabilities.child_evidence);
    assert!(capabilities.can_retire_runs());
    assert!(capabilities.reports_live_runs());
    assert!(!capabilities.background_runs);
}

#[tokio::test]
async fn subagent_update_registers_child_and_routes_child_updates_to_child_transcript() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-worktree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project = project.to_string_lossy().into_owned();
    let child_dir = child_dir.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Test investigator",
            "description": "Investigates platform failures.",
            "cwd": child_dir,
            "additionalDirectories": [],
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })),
        "--child-session-id".to_string(),
        "child_1".to_string(),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_child",
            "title": "Run tests",
            "kind": "execute",
            "status": "in_progress"
        })),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "child output" }
        })),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "session_message",
            "messageId": "msg_from_parent",
            "senderSessionId": "{{parent}}",
            "recipientSessionId": "child_1",
            "content": [{ "type": "text", "text": "investigate it" }]
        })),
    ];
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let client = AcpClient::new(fake.config(&arg_refs));
    let parent_id = create_session(&client, &project).await;
    run_prompt(&client, &parent_id).await;

    let parent = client.transcript(&parent_id).await.expect("parent transcript");
    assert_eq!(
        parent.runs.len(),
        1,
        "one announced child is one run: {:?}",
        parent.runs
    );
    let run = &parent.runs[0];
    assert_eq!(run.run_id, "child_1");
    assert_eq!(run.task_run_id.as_deref(), Some("child_1"));
    assert_eq!(run.child_id.as_deref(), Some("child_1"));
    assert_eq!(run.label, "Test investigator");
    assert_eq!(run.status, RunStatus::Running);
    assert!(run.started_at.is_some());
    assert!(
        run.activity.is_some(),
        "a running child with a live tool has activity"
    );
    assert!(
        !parent
            .messages
            .iter()
            .any(|message| message.text().contains("child output")),
        "child text belongs to the child transcript, not the parent"
    );

    let child = client.transcript("child_1").await.expect("child transcript");
    assert!(
        child
            .messages
            .iter()
            .any(|message| message.text().contains("investigate it")),
        "parent-to-child session_message routes to the child: {:?}",
        child.messages
    );
    assert!(
        child
            .messages
            .iter()
            .any(|message| message.text().contains("child output")),
        "child agent message routes to child transcript: {:?}",
        child.messages
    );
    assert!(
        child.messages.iter().flat_map(|message| &message.parts).any(
            |part| matches!(part, crate::backend::Part::Tool(call) if call.identity.call_id == "call_child")
        ),
        "child tool call routes to child transcript"
    );

    let info = client
        .session_info("child_1", Some(&project))
        .await
        .expect("child info");
    assert_eq!(info.parent_id.as_deref(), Some(parent_id.as_str()));
    assert_eq!(info.directory, child_dir);

    assert_eq!(
        client.child_evidence("child_1").await.expect("child evidence"),
        ChildEvidence::Unfinished
    );
    let forbidden: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|(method, request)| {
            request["params"]["sessionId"] == json!("child_1")
                && matches!(
                    method.as_str(),
                    "session/prompt" | "session/load" | "session/resume"
                )
        })
        .collect();
    assert!(
        forbidden.is_empty(),
        "no prompt/load/resume for a child: {forbidden:?}"
    );
}

async fn state_run(args: &[String]) -> (AcpClient, String, String, FakeAcpAgent) {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let client = AcpClient::new(config_with_args(&fake, args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;
    (client, parent, project, fake)
}

fn state_args(state: Value) -> Vec<String> {
    vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Worker",
            "state": state
        })),
    ]
}

#[tokio::test]
async fn child_state_idle_with_stop_reasons_maps_to_terminal_run_statuses() {
    let cases = [
        (
            json!({ "state": "idle", "stopReason": "end_turn" }),
            RunStatus::Completed,
        ),
        (
            json!({ "state": "idle", "stopReason": "cancelled" }),
            RunStatus::Cancelled,
        ),
        (
            json!({ "state": "idle", "stopReason": "error" }),
            RunStatus::Failed,
        ),
    ];
    for (state, expected) in cases {
        let args = state_args(state);
        let (client, parent, _, _) = state_run(&args).await;
        let transcript = client.transcript(&parent).await.unwrap();
        assert_eq!(transcript.runs[0].status, expected);
        assert!(
            transcript.runs[0].activity.is_none(),
            "terminal run has no live activity"
        );
        assert!(
            matches!(
                client.child_evidence("child_1").await.unwrap(),
                ChildEvidence::Terminal { .. }
            ),
            "idle with a terminal stop reason is terminal evidence"
        );
    }
}

#[tokio::test]
async fn child_unknown_state_never_fabricates_idle_and_connection_loss_clears_running() {
    let args = state_args(json!({ "state": "unknown" }));
    let (client, parent, _, _) = state_run(&args).await;
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Unknown);
    assert!(transcript.runs[0].activity.is_none());
    assert_eq!(
        client.child_evidence("child_1").await.unwrap(),
        ChildEvidence::Unfinished
    );

    // A running child on a connection that dies must not remain confirmed.
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--session-capability".to_string(),
        "resume".to_string(),
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_live",
            "title": "Running child",
            "state": { "state": "running" }
        })),
        "--die-after-response-method".to_string(),
        "session/prompt".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;
    let transcript = client.transcript(&parent).await.unwrap();
    let run = &transcript.runs[0];
    assert_ne!(
        run.status,
        RunStatus::Running,
        "stale running is not confirmed after connection loss"
    );
    assert_eq!(run.status, RunStatus::Unknown);
    assert!(run.activity.is_none());
    assert_eq!(
        client.child_evidence("child_live").await.unwrap(),
        ChildEvidence::Unfinished
    );
}

#[tokio::test]
async fn child_cancel_is_sent_only_with_cancel_capability_and_restricted_methods_are_refused() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Cancellable",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;

    assert!(
        client
            .prompt("child_1", "no", &[], &[], None, None, None, None)
            .await
            .is_err()
    );
    assert!(client.update_session_title("child_1", "x").await.is_err());
    assert!(client.delete_session("child_1").await.is_err());
    assert!(!client.release_idle_session("child_1").await.unwrap());
    let close_count = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/close")
        .count();
    assert_eq!(close_count, 0, "children never receive session/close");

    client.interrupt("child_1").await.expect("child cancel");
    fake.wait_for_requests("session/cancel", 1).await;
    let cancels: Vec<Value> = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .map(|(_, request)| request)
        .collect();
    assert_eq!(
        cancels.len(),
        1,
        "child cancel sent when advertised: {cancels:?}; trace: {:?}",
        fake.events()
    );
    assert_eq!(cancels[0]["params"]["sessionId"], json!("child_1"));

    // Without a cancel object, no child session/cancel is ever sent.
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_2",
            "title": "Uncancellable",
            "state": { "state": "running" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;
    client.interrupt("child_2").await.expect("child cancel no-op");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(cancels, 0, "no session/cancel without capabilities.cancel");
}

fn client_request(method: &str, params: Value) -> String {
    json!({ "method": method, "params": params }).to_string()
}

fn child_session_params(extra: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("sessionId".to_string(), json!("{{sessionId}}"));
    if let Value::Object(more) = extra {
        object.extend(more);
    }
    Value::Object(object)
}

fn announcement(child_id: &str, child_dir: &str, extra_dirs: &[&str]) -> String {
    update(json!({
        "sessionUpdate": "subagent_update",
        "sessionId": child_id,
        "title": "Child worker",
        "cwd": child_dir,
        "additionalDirectories": extra_dirs,
        "state": { "state": "running" }
    }))
}

#[tokio::test]
async fn child_fs_requests_use_the_child_root_set_and_carry_the_child_session_id() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-tree");
    let extra_dir = fake.dir().join("extra-tree");
    let outside = fake.dir().join("outside-tree");
    for dir in [&project, &child_dir, &extra_dir, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let inside_file = child_dir.join("inside.txt");
    let extra_file = extra_dir.join("extra.txt");
    let outside_file = outside.join("secret.txt");
    std::fs::write(&inside_file, "inside child").unwrap();
    std::fs::write(&extra_file, "inside extra").unwrap();
    std::fs::write(&outside_file, "outside secret").unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let extra_s = extra_dir.to_string_lossy().into_owned();
    let args = vec![
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-trigger".to_string(),
        "session/list".to_string(),
        "--client-request-session".to_string(),
        "child_1".to_string(),
        "--client-request".to_string(),
        client_request(
            "fs/read_text_file",
            child_session_params(json!({ "path": inside_file.to_string_lossy() })),
        ),
        "--client-request".to_string(),
        client_request(
            "fs/read_text_file",
            child_session_params(json!({ "path": extra_file.to_string_lossy() })),
        ),
        "--client-request".to_string(),
        client_request(
            "fs/read_text_file",
            child_session_params(json!({ "path": outside_file.to_string_lossy() })),
        ),
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[&extra_s]),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("list sessions");

    let first = fake.wait_for_client_responses(1).await;
    assert_eq!(first[0]["result"]["content"], json!("inside child"), "{first:?}");
    let second = fake.wait_for_client_responses(2).await;
    assert_eq!(
        second[1]["result"]["content"],
        json!("inside extra"),
        "{second:?}"
    );

    let pending = wait_until("child fs confirmation", || async {
        let list = client.list_permissions(Some(&project_s)).await.unwrap();
        (!list.is_empty()).then_some(list)
    })
    .await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session_id.as_deref(), Some("child_1"));
    assert_eq!(pending[0].decision, PermissionDecision::Explicit);
    client
        .reply_permission("child_1", &pending[0].request_id, "once", None)
        .await
        .expect("allow once");
    let third = fake.wait_for_client_responses(3).await;
    assert_eq!(
        third[2]["result"]["content"],
        json!("outside secret"),
        "{third:?}"
    );
}

#[tokio::test]
async fn child_permission_request_carries_child_session_id_and_selects_the_agent_option() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let args = vec![
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-trigger".to_string(),
        "session/list".to_string(),
        "--client-request-session".to_string(),
        "child_1".to_string(),
        "--client-request".to_string(),
        client_request(
            "session/request_permission",
            child_session_params(json!({
                "toolCall": {
                    "toolCallId": "call_child_perm",
                    "title": "Run the child command",
                    "kind": "execute"
                },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
                ]
            })),
        ),
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[]),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("list sessions");
    let pending = wait_until("child permission", || async {
        let list = client.list_permissions(Some(&project_s)).await.unwrap();
        (!list.is_empty()).then_some(list)
    })
    .await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session_id.as_deref(), Some("child_1"));
    assert_eq!(pending[0].decision, PermissionDecision::Ordinary);
    client
        .reply_permission("child_1", &pending[0].request_id, "allow-once", None)
        .await
        .expect("reply permission");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": "selected", "optionId": "allow-once" }),
        "{responses:?}"
    );
}
