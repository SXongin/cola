//! ACP subagent child sessions: `subagent_update` registration, child
//! transcript/activity attribution, state mapping, cancellation gating and
//! connection-loss semantics (#1600).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::acp::session::{AcpSessionStore, ListedAcpSession};
use crate::backend::types::{
    CreateSessionInput, Location, ParentFilter, PermissionDecision, SessionConfigOptionValue,
    SessionListQuery, SessionStatus,
};
use crate::backend::{
    AgentCapabilities, Backend, ChildAgentMode, ChildEvidence, Part, RunStatus, ServerLifecycle, TokenCost,
};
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
        "child-scoped parent-to-child session_message routes to the child: {:?}",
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
        (
            json!({ "state": "idle", "stopReason": "refusal" }),
            RunStatus::Failed,
        ),
        (
            json!({ "state": "idle", "error": { "message": "boom" } }),
            RunStatus::Failed,
        ),
        (json!({ "state": "idle" }), RunStatus::Completed),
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
    assert!(
        client.child_evidence("not_a_child").await.is_err(),
        "child_evidence errors for an unknown child"
    );
    let close_count = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/close")
        .count();
    assert_eq!(close_count, 0, "children never receive session/close");

    client.interrupt("child_1").await.expect("child cancel");
    fake.wait_for_requests("session/cancel", 1).await;
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(
        transcript.runs[0].status,
        RunStatus::Cancelled,
        "local cancel settles a child that sends no follow-up update"
    );
    assert!(matches!(
        client.child_evidence("child_1").await.unwrap(),
        ChildEvidence::Terminal { .. }
    ));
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
        json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } }),
        "{responses:?}"
    );
}

fn store_update(store: &AcpSessionStore, wire: &str, update: Value) {
    store.apply_update(1, &json!({ "sessionId": wire, "update": update }));
}

fn store_update_gen(store: &AcpSessionStore, generation: u64, wire: &str, update: Value) {
    store.apply_update(generation, &json!({ "sessionId": wire, "update": update }));
}

fn announce_child(store: &AcpSessionStore, generation: u64, child: &str, state: Value) {
    store_update_gen(
        store,
        generation,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": child,
            "title": "Worker",
            "state": state,
        }),
    );
}

fn announce_running_child(store: &AcpSessionStore, generation: u64, child: &str) {
    announce_child(store, generation, child, json!({ "state": "running" }));
}

#[test]
fn load_replay_applies_parent_config_and_mode_while_child_state_stays_historical() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    store.begin_load(&parent, 2);
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": "ask",
                "options": [
                    { "value": "ask", "name": "Ask" },
                    { "value": "plan", "name": "Plan" }
                ]
            }]
        }),
    );
    let options = store
        .config_options(&parent)
        .expect("parent config options after replay");
    assert_eq!(options.len(), 1);
    assert!(matches!(
        options[0].current_value,
        SessionConfigOptionValue::Select(ref value) if value == "ask"
    ));
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
    );
    let options = store
        .config_options(&parent)
        .expect("parent config options after mode update");
    assert!(
        matches!(
            options[0].current_value,
            SessionConfigOptionValue::Select(ref value) if value == "plan"
        ),
        "current_mode_update applies to the loading parent: {:?}",
        options[0].current_value
    );

    announce_child(&store, 2, "child_hist", json!({ "state": "running" }));
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_hist",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        }),
    );
    store_update_gen(
        &store,
        2,
        "child_hist",
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": "ask",
                "options": [
                    { "value": "ask", "name": "Ask" },
                    { "value": "plan", "name": "Plan" }
                ]
            }]
        }),
    );
    store_update_gen(
        &store,
        2,
        "child_hist",
        json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
    );
    let child_options = store
        .config_options("child_hist")
        .expect("child config options applied during replay");
    assert!(matches!(
        child_options[0].current_value,
        SessionConfigOptionValue::Select(ref value) if value == "plan"
    ));
    let transcript = store
        .transcript_with_terminal_live(&parent, Some(2), &|_| None)
        .expect("parent transcript");
    let run = &transcript.runs[0];
    assert_eq!(
        run.status,
        RunStatus::Unknown,
        "historical load replay never confirms a child running"
    );
    assert!(matches!(
        store.child_evidence("child_hist", Some(2)),
        Ok(ChildEvidence::Unfinished)
    ));
    assert!(
        !store.child_cancel_target("child_hist").expect("child").2,
        "historical replay never grants cancel"
    );
}

#[test]
fn load_replay_clears_retained_child_transcript_and_stale_usage() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store_update(
        &store,
        "child_1",
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "old hello" }
        }),
    );
    store_update(
        &store,
        "child_1",
        json!({
            "sessionUpdate": "usage_update",
            "used": 111,
            "size": 1_000,
            "cost": { "amount": 1.5, "currency": "USD" }
        }),
    );

    store.begin_load(&parent, 2);
    assert!(
        store
            .transcript_with_terminal("child_1", &|_| None)
            .expect("child transcript")
            .messages
            .is_empty(),
        "load replay resets the retained child transcript"
    );
    announce_running_child(&store, 2, "child_1");
    store_update_gen(
        &store,
        2,
        "child_1",
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "new hello" }
        }),
    );
    store_update_gen(
        &store,
        2,
        "child_1",
        json!({
            "sessionUpdate": "usage_update",
            "used": 222,
            "size": 1_000,
            "cost": { "amount": 2.0, "currency": "USD" }
        }),
    );
    store.finish_load(&parent, 2);

    let child = store
        .transcript_with_terminal("child_1", &|_| None)
        .expect("replayed child transcript");
    let texts: Vec<String> = child
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            Part::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["new hello".to_string()],
        "no duplicated retained child text"
    );
    let tokens = child
        .messages
        .iter()
        .rev()
        .find_map(|message| message.tokens.clone())
        .expect("replayed child usage");
    assert_eq!(tokens.total, 222);
    assert_eq!(
        tokens.cost,
        Some(TokenCost {
            amount: 2.0,
            currency: "USD".to_string(),
        })
    );
}

#[test]
fn failed_load_and_parent_delete_or_detach_remove_child_routes() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    assert!(store.neutral_for_wire(1, "child_1").is_some());
    store.begin_load(&parent, 2);
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": { "state": "running" }
        }),
    );
    assert!(store.neutral_for_wire(2, "child_1").is_some());
    store.fail_load(&parent, 2).expect("fail load");
    assert!(
        store.neutral_for_wire(2, "child_1").is_none(),
        "failed load removes the replayed child route"
    );
    assert!(!store.contains("child_1"));
    assert!(
        store.child_evidence("child_1", Some(2)).is_err(),
        "failed load leaves no readable child"
    );

    // Parent delete removes children and routes, and rollback restores both.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    let removed = store.prepare_remove(&parent).expect("prepare delete");
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    assert!(!store.contains("child_1"));
    store.restore_removed(removed).expect("restore delete rollback");
    assert!(store.neutral_for_wire(1, "child_1").is_some());
    let removed = store.prepare_remove(&parent).expect("prepare delete again");
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    assert!(!store.contains("child_1"));
    drop(removed);

    // Parent detach cleans child routes/sessions too.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.mark_detached(&parent, 1).expect("mark detached");
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    assert!(!store.contains("child_1"));

    // Generation cleanup removes the generation's child routes but keeps the
    // child record for connection-loss display.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.mark_generation_disconnected(1);
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    assert!(store.contains("child_1"));
    let transcript = store
        .transcript_with_terminal_live(&parent, None, &|_| None)
        .expect("parent transcript");
    assert_eq!(transcript.runs[0].status, RunStatus::Unknown);
    assert_eq!(
        store.child_evidence("child_1", None).unwrap(),
        ChildEvidence::Unfinished
    );
}

#[test]
fn malformed_child_state_and_idle_error_are_not_completed() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": {}
        }),
    );
    let transcript = store
        .transcript_with_terminal_live(&parent, Some(1), &|_| None)
        .unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Unknown);

    for stop_reason in [json!(7), json!(null), json!({ "bad": true })] {
        store_update_gen(
            &store,
            1,
            "parent-wire",
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "state": { "state": "idle", "stopReason": stop_reason }
            }),
        );
        let transcript = store
            .transcript_with_terminal_live(&parent, Some(1), &|_| None)
            .unwrap();
        assert_eq!(
            transcript.runs[0].status,
            RunStatus::Unknown,
            "malformed stopReason {stop_reason} must not fabricate completion"
        );
        assert_eq!(
            store.child_evidence("child_1", Some(1)).unwrap(),
            ChildEvidence::Unfinished,
            "malformed stopReason {stop_reason} is not terminal evidence"
        );
    }

    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": { "state": "idle", "error": { "message": "boom" } }
        }),
    );
    let transcript = store
        .transcript_with_terminal_live(&parent, Some(1), &|_| None)
        .unwrap();
    assert_eq!(
        transcript.runs[0].status,
        RunStatus::Failed,
        "idle with error is failed, not completed"
    );
    assert!(matches!(
        store.child_evidence("child_1", Some(1)).unwrap(),
        ChildEvidence::Terminal { .. }
    ));
}

#[test]
fn child_usage_cost_never_sums_into_parent_transcript() {
    let store = AcpSessionStore::new();
    let _parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    store_update(
        &store,
        "parent-wire",
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "parent" }
        }),
    );
    store_update(
        &store,
        "parent-wire",
        json!({
            "sessionUpdate": "usage_update",
            "used": 100,
            "size": 1_000,
            "cost": { "amount": 1.0, "currency": "USD" }
        }),
    );
    announce_running_child(&store, 1, "child_1");
    store_update(
        &store,
        "child_1",
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "child" }
        }),
    );
    store_update(
        &store,
        "child_1",
        json!({
            "sessionUpdate": "usage_update",
            "used": 300,
            "size": 2_000,
            "cost": { "amount": 2.5, "currency": "USD" }
        }),
    );
    let parent_transcript = store.transcript_with_terminal("parent-wire", &|_| None).unwrap();
    let parent_tokens = parent_transcript
        .messages
        .iter()
        .find_map(|message| message.tokens.clone())
        .expect("parent usage");
    assert_eq!(parent_tokens.total, 100);
    assert_eq!(
        parent_tokens.cost,
        Some(TokenCost {
            amount: 1.0,
            currency: "USD".to_string(),
        }),
        "child cost never sums into the ancestor"
    );
}

#[test]
fn upsert_listed_never_lists_or_persists_a_child_as_top_level() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("acp_sessions.json");
    let store = AcpSessionStore::open(path.clone(), "acp").expect("open store");
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    let listed = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/work".into(),
                title: Some("Worker".into()),
                updated_ms: Some(10),
            },
            1,
        )
        .expect("upsert child row");
    assert!(listed.is_none(), "a child wire id is never listed top-level");
    let info = store.session_info("child_1").expect("child session");
    assert_eq!(info.parent_id.as_deref(), Some(parent.as_str()));
    let persisted = std::fs::read_to_string(&path).expect("persisted metadata");
    assert!(
        persisted.contains("\"parent_id\":\"parent-wire\""),
        "child relation persists with its parent: {persisted}"
    );
    drop(store);

    let reopened = AcpSessionStore::open(path, "acp").expect("reopen store");
    assert!(reopened.is_child("child_1"), "child stays a child after restart");
    let listed = reopened
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/work".into(),
                title: Some("Worker".into()),
                updated_ms: Some(11),
            },
            2,
        )
        .expect("upsert child row after restart");
    assert!(listed.is_none());
}

fn listed_batch(rows: &[(&str, &str, Option<&str>, Option<i64>)]) -> Vec<ListedAcpSession> {
    rows.iter()
        .map(|(wire_id, cwd, title, updated_ms)| ListedAcpSession {
            wire_id: (*wire_id).to_string(),
            cwd: (*cwd).to_string(),
            title: title.map(str::to_string),
            updated_ms: *updated_ms,
        })
        .collect()
}

#[test]
fn list_row_without_title_keeps_the_title_timestamp_for_an_older_title_update() {
    let (_dir, path, store) = open_sidecar();
    let t1 = "2026-06-01T08:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    let t2 = "2026-06-03T08:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    let neutral = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "title-row".into(),
                cwd: "/work".into(),
                title: Some("A".into()),
                updated_ms: Some(t1),
            },
            0,
        )
        .expect("initial list row")
        .expect("listed session");
    store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "title-row".into(),
                cwd: "/work".into(),
                title: None,
                updated_ms: Some(t2),
            },
            0,
        )
        .expect("newer list row without title");
    assert_eq!(
        store.session_info(&neutral).and_then(|info| info.title),
        Some("A".to_string()),
        "a row without a title preserves the known title"
    );
    store.apply_update(
        0,
        &json!({
            "sessionId": "title-row",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "B",
                "updatedAt": "2026-06-02T08:00:00Z"
            }
        }),
    );
    assert_eq!(
        store.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "a newer title update is accepted even after a title-less list refresh"
    );
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen store");
    assert_eq!(
        reopened.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "the accepted title update is persisted"
    );
}

#[test]
fn titleless_new_list_row_accepts_an_earlier_title_update() {
    let (_dir, path, store) = open_sidecar();
    let t2 = "2026-06-03T08:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    let neutral = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "fresh-title-row".into(),
                cwd: "/work".into(),
                title: None,
                updated_ms: Some(t2),
            },
            0,
        )
        .expect("initial titleless list row")
        .expect("listed session");
    store.apply_update(
        0,
        &json!({
            "sessionId": "fresh-title-row",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "B",
                "updatedAt": "2026-06-02T08:00:00Z"
            }
        }),
    );
    assert_eq!(
        store.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "a titleless list row does not assert a title timestamp"
    );
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen store");
    assert_eq!(
        reopened.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "the title update is persisted"
    );
}

#[test]
fn unversioned_title_list_row_accepts_a_delayed_title_update() {
    let (_dir, path, store) = open_sidecar();
    let neutral = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "unversioned-title-row".into(),
                cwd: "/work".into(),
                title: Some("A".into()),
                updated_ms: None,
            },
            0,
        )
        .expect("initial unversioned list row")
        .expect("listed session");
    store.apply_update(
        0,
        &json!({
            "sessionId": "unversioned-title-row",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "B",
                "updatedAt": "2020-01-01T00:00:00Z"
            }
        }),
    );
    assert_eq!(
        store.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "an unversioned list title has no timestamp that can reject a delayed update"
    );
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen store");
    assert_eq!(
        reopened.session_info(&neutral).and_then(|info| info.title),
        Some("B".to_string()),
        "the delayed title update is persisted"
    );
}

#[test]
fn upsert_listed_batch_persists_all_rows_once_and_skips_unchanged_writes() {
    let (_dir, path, store) = open_sidecar();
    let rows = listed_batch(&[
        ("batch-a", "/a", Some("A"), Some(10)),
        ("batch-b", "/b", Some("B"), Some(20)),
    ]);
    let ids = store.upsert_listed_batch(rows, 1).expect("batch upsert");
    assert_eq!(
        ids,
        vec![Some("batch-a".to_string()), Some("batch-b".to_string())]
    );
    let persisted = std::fs::read_to_string(&path).expect("persisted metadata");
    assert!(
        persisted.contains("batch-a") && persisted.contains("batch-b"),
        "both rows are written in one batch: {persisted}"
    );
    drop(store);

    let reopened = AcpSessionStore::open(path.clone(), "acp").expect("reopen store");
    assert_eq!(
        reopened.session_info("batch-a").and_then(|info| info.title),
        Some("A".to_string())
    );
    assert_eq!(
        reopened.session_info("batch-b").map(|info| info.directory),
        Some("/b".to_string())
    );
    reopened.set_persist_failure(true);
    let unchanged = reopened
        .upsert_listed_batch(
            listed_batch(&[
                ("batch-a", "/a", Some("A"), Some(10)),
                ("batch-b", "/b", Some("B"), Some(20)),
            ]),
            1,
        )
        .expect("unchanged batch skips the sidecar write");
    assert_eq!(
        unchanged,
        vec![Some("batch-a".to_string()), Some("batch-b".to_string())]
    );
    let changed = reopened.upsert_listed_batch(
        listed_batch(&[
            ("batch-a", "/a", Some("changed"), Some(30)),
            ("batch-b", "/b", Some("B"), Some(20)),
        ]),
        1,
    );
    assert!(changed.is_err(), "a changed record still needs persistence");
    assert_eq!(
        reopened.session_info("batch-a").and_then(|info| info.title),
        Some("A".to_string()),
        "a failed persist leaves in-memory state unchanged"
    );
}

#[test]
fn upsert_listed_batch_persist_failure_rolls_back_every_row() {
    let (_dir, path, store) = open_sidecar();
    store.set_persist_failure(true);
    let error = store
        .upsert_listed_batch(
            listed_batch(&[
                ("batch-a", "/a", Some("A"), Some(10)),
                ("batch-b", "/b", Some("B"), Some(20)),
            ]),
            1,
        )
        .expect_err("persistence failure surfaces");
    assert!(
        error.to_string().contains("injected persistence failure"),
        "{error}"
    );
    assert!(!store.contains("batch-a") && !store.contains("batch-b"));
    assert!(store.neutral_for_wire(1, "batch-a").is_none());
    store.set_persist_failure(false);
    let ids = store
        .upsert_listed_batch(
            listed_batch(&[
                ("batch-a", "/a", Some("A"), Some(10)),
                ("batch-b", "/b", Some("B"), Some(20)),
            ]),
            1,
        )
        .expect("retry after persistence recovers");
    assert_eq!(
        ids,
        vec![Some("batch-a".to_string()), Some("batch-b".to_string())]
    );
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after retry");
    assert!(reopened.contains("batch-a") && reopened.contains("batch-b"));
}

#[tokio::test]
async fn listed_child_is_filtered_and_not_prompted_or_loaded_after_restart() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let child_row = json!({
        "sessionId": "child_1",
        "cwd": child_s,
        "title": "Worker"
    })
    .to_string();
    let args = vec![
        "--fixed-session-id".to_string(),
        "parent-wire".to_string(),
        "--session-capability".to_string(),
        "list".to_string(),
        "--listed-session".to_string(),
        child_row,
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[]),
    ];
    let session_file = fake.dir().join("acp_sessions.json");
    let client = AcpClient::with_sessions_file(
        config_with_args(&fake, &args),
        crate::codex::Authorship::in_memory(),
        session_file.clone(),
        "acp",
    )
    .expect("persistent client");
    let parent = create_session(&client, &project_s).await;
    assert_eq!(parent, "parent-wire");
    run_prompt(&client, &parent).await;
    let listed = client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("list sessions");
    assert!(
        listed.sessions.iter().all(|row| row.id != "child_1"),
        "listed child is filtered: {:?}",
        listed.sessions
    );
    drop(client);

    let restarted = AcpClient::with_sessions_file(
        config_with_args(&fake, &args),
        crate::codex::Authorship::in_memory(),
        session_file,
        "acp",
    )
    .expect("restarted client");
    let listed = restarted
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("restarted list sessions");
    assert!(
        listed.sessions.iter().all(|row| row.id != "child_1"),
        "child is never resurrected top-level after restart: {:?}",
        listed.sessions
    );
    assert!(restarted.sessions.is_child("child_1"));
    assert!(
        restarted
            .prompt("child_1", "no", &[], &[], None, None, None, None)
            .await
            .is_err()
    );
    assert!(restarted.transcript("child_1").await.is_ok());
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
    assert!(forbidden.is_empty(), "no wire call for child: {forbidden:?}");
}

fn open_sidecar() -> (tempfile::TempDir, std::path::PathBuf, AcpSessionStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("acp_sessions.json");
    let store = AcpSessionStore::open(path.clone(), "acp").expect("open sidecar");
    (dir, path, store)
}

#[test]
fn durable_cleanup_never_resurrects_orphan_children_and_releases_wire_id() {
    // (a) delete parent: reopen has no child and same wire id may be adopted
    // top-level legitimately.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    let removed = store.prepare_remove(&parent).expect("delete parent");
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    drop(removed);
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after delete");
    assert!(!reopened.contains("child_1"));
    assert!(reopened.neutral_for_wire(1, "child_1").is_none());
    let adopted = reopened
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/work".into(),
                title: Some("Now top-level".into()),
                updated_ms: Some(20),
            },
            2,
        )
        .expect("list reused wire id")
        .expect("removed child wire id can be adopted top-level");
    let info = reopened.session_info(&adopted).unwrap();
    assert_eq!(info.parent_id, None);

    // (b) failed load after replaying a child: reopen has no child.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.begin_load(&parent, 2);
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": { "state": "running" }
        }),
    );
    store.fail_load(&parent, 2).expect("fail load");
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after failed load");
    assert!(!reopened.contains("child_1"));
    assert!(reopened.neutral_for_wire(2, "child_1").is_none());

    // (c) detach: reopen has no child.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.mark_detached(&parent, 1).expect("mark detached");
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after detach");
    assert!(!reopened.contains("child_1"));

    // (d) parent loss: reopen has the lost parent but no orphan child.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store
        .mark_lost(&parent, "parent process gone")
        .expect("mark lost");
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after loss");
    assert!(reopened.contains(&parent));
    assert!(reopened.lost_detail(&parent).is_some());
    assert!(!reopened.contains("child_1"));
    assert!(reopened.child_evidence("child_1", None).is_err());
}

#[test]
fn durable_delete_rollback_restores_descendant_records_and_relations() {
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    let removed = store.prepare_remove(&parent).expect("prepare delete");
    assert!(!store.contains("child_1"));
    store.restore_removed(removed).expect("rollback delete");
    drop(store);

    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after rollback");
    assert!(reopened.contains(&parent));
    assert!(reopened.is_child("child_1"));
    let info = reopened.session_info("child_1").expect("restored child");
    assert_eq!(info.parent_id.as_deref(), Some(parent.as_str()));
    assert!(
        reopened
            .upsert_listed(
                ListedAcpSession {
                    wire_id: "child_1".into(),
                    cwd: "/work".into(),
                    title: None,
                    updated_ms: Some(30),
                },
                2,
            )
            .expect("list restored child")
            .is_none(),
        "restored child stays child-restricted and unlisted"
    );
}

#[tokio::test]
async fn idle_child_interrupt_sends_no_session_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_idle",
            "title": "Idle child",
            "capabilities": { "cancel": {} },
            "state": { "state": "idle", "stopReason": "end_turn" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;
    client.interrupt("child_idle").await.expect("idle interrupt");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(cancels, 0, "idle/terminal child is never sent session/cancel");
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Completed);
}

#[test]
fn injected_persist_failure_keeps_failed_load_and_detach_transactional() {
    // fail_load persist failure surfaces error and leaves memory/disk unchanged.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.begin_load(&parent, 2);
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": { "state": "running" }
        }),
    );
    store.set_persist_failure(true);
    let error = store
        .fail_load(&parent, 2)
        .expect_err("failed load surfaces persist failure");
    assert!(
        error.to_string().contains("injected persistence failure"),
        "{error}"
    );
    assert_eq!(
        store.generation(&parent),
        Some(0),
        "failed cleanup rolls the parent out of its transient live generation"
    );
    assert!(store.is_restored(&parent));
    assert!(
        store.neutral_for_wire(2, "parent-wire").is_none(),
        "failed cleanup removes the parent route so restore retries"
    );
    assert!(
        store.neutral_for_wire(2, "child_1").is_none(),
        "failed cleanup removes child routes"
    );
    assert!(store.contains("child_1"));
    drop(store);
    let reopened = AcpSessionStore::open(path.clone(), "acp").expect("reopen after failed cleanup");
    assert!(
        reopened
            .session_info("child_1")
            .is_some_and(|info| info.parent_id.as_deref() == Some(parent.as_str())),
        "reopen cannot surface an orphan; child remains under its parent"
    );
    drop(reopened);

    // detach persist failure surfaces error and leaves memory/disk unchanged,
    // but the locally closed session must no longer look live.
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.set_persist_failure(true);
    let error = store
        .mark_detached(&parent, 1)
        .expect_err("detach surfaces persist failure");
    assert!(
        error.to_string().contains("injected persistence failure"),
        "{error}"
    );
    assert_eq!(store.generation(&parent), Some(0));
    assert!(store.neutral_for_wire(1, "parent-wire").is_none());
    assert!(store.neutral_for_wire(1, "child_1").is_none());
    assert!(store.contains("child_1"));
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after detach failure");
    assert_eq!(
        reopened.session_info("child_1").and_then(|info| info.parent_id),
        Some(parent),
        "detach persist failure leaves the child under its parent"
    );
}

#[test]
fn injected_child_registration_persist_failure_rolls_back_and_filters_wire_id() {
    let (_dir, path, store) = open_sidecar();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    store.set_persist_failure(true);
    announce_running_child(&store, 1, "child_fail");
    assert!(
        !store.contains("child_fail"),
        "failed child persistence rolls back memory registration"
    );
    assert!(store.neutral_for_wire(1, "child_fail").is_none());
    assert!(
        store
            .upsert_listed(
                ListedAcpSession {
                    wire_id: "child_fail".into(),
                    cwd: "/work".into(),
                    title: None,
                    updated_ms: Some(40),
                },
                1,
            )
            .expect("list after failed child registration")
            .is_none(),
        "wire id of a rolled-back child stays fail-closed for listing"
    );
    store.set_persist_failure(false);
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen after failed child persist");
    assert!(!reopened.contains("child_fail"));
    assert!(
        reopened
            .session_info(&parent)
            .and_then(|info| info.parent_id)
            .is_none()
    );
}

#[test]
fn stale_generation_fail_load_does_not_delete_live_children() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    store.bind_resumed(&parent, 2);
    announce_running_child(&store, 2, "child_live");
    assert!(store.neutral_for_wire(2, "child_live").is_some());
    store
        .fail_load(&parent, 1)
        .expect("stale generation failure is harmless");
    assert!(store.contains("child_live"));
    assert!(store.neutral_for_wire(2, "child_live").is_some());
    assert_eq!(store.generation(&parent), Some(2));
}

#[test]
fn same_process_child_cleanup_releases_wire_id_for_top_level_reuse() {
    // delete parent
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    let removed = store.prepare_remove(&parent).expect("delete parent");
    drop(removed);
    let adopted = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/work".into(),
                title: Some("Top level after delete".into()),
                updated_ms: Some(10),
            },
            1,
        )
        .expect("list after delete")
        .expect("delete clears known-child restriction");
    assert_eq!(store.session_info(&adopted).unwrap().parent_id, None);

    // detach
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.mark_detached(&parent, 1).expect("detach");
    assert!(
        store
            .upsert_listed(
                ListedAcpSession {
                    wire_id: "child_1".into(),
                    cwd: "/work".into(),
                    title: None,
                    updated_ms: Some(11),
                },
                1,
            )
            .expect("list after detach")
            .is_some(),
        "detach clears known-child restriction"
    );

    // failed load cleanup
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.begin_load(&parent, 2);
    store.fail_load(&parent, 2).expect("failed load cleanup");
    assert!(
        store
            .upsert_listed(
                ListedAcpSession {
                    wire_id: "child_1".into(),
                    cwd: "/work".into(),
                    title: None,
                    updated_ms: Some(12),
                },
                2,
            )
            .expect("list after failed load")
            .is_some(),
        "failed load cleanup clears known-child restriction"
    );

    // parent loss
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_1");
    store.mark_lost(&parent, "lost").expect("mark lost");
    assert!(
        store
            .upsert_listed(
                ListedAcpSession {
                    wire_id: "child_1".into(),
                    cwd: "/work".into(),
                    title: None,
                    updated_ms: Some(13),
                },
                1,
            )
            .expect("list after loss")
            .is_some(),
        "loss cleanup clears known-child restriction"
    );
}

#[test]
fn stray_subagent_update_colliding_with_top_level_session_does_not_poison_listing() {
    let store = AcpSessionStore::new();
    let _parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    let victim = store
        .insert("victim-wire".into(), "/victim".into(), 1, 1)
        .expect("insert top-level victim");
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "victim-wire",
            "state": { "state": "running" }
        }),
    );
    let listed = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "victim-wire".into(),
                cwd: "/victim".into(),
                title: Some("Still top level".into()),
                updated_ms: Some(20),
            },
            1,
        )
        .expect("list top-level colliding wire id")
        .expect("stray child update does not poison an existing top-level session");
    assert_eq!(listed, victim);
    assert_eq!(store.session_info(&victim).unwrap().parent_id, None);
}

#[tokio::test]
async fn failed_load_persist_failure_is_not_live_and_retries_load_before_prompt() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let args = vec![
        "--load-session".to_string(),
        "--fail-method".to_string(),
        "session/load".to_string(),
        "--fail-method-times".to_string(),
        "1".to_string(),
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[]),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/prompt")
            .count(),
        1
    );
    assert_eq!(
        client.restart_server().await.expect("restart"),
        crate::backend::RestartOutcome::Restarted
    );
    client.sessions.set_persist_failure(true);
    let error = client
        .transcript(&parent)
        .await
        .expect_err("failed load with persist failure surfaces error");
    let message = error.to_string();
    assert!(message.contains("session/load failed"), "{message}");
    assert!(
        message.contains("injected persistence failure"),
        "cleanup failure is surfaced: {message}"
    );
    assert_eq!(
        client.sessions.generation(&parent),
        Some(0),
        "parent is rolled out of the transient loading generation"
    );
    assert!(client.sessions.is_restored(&parent));
    assert!(client.sessions.neutral_for_wire(2, "parent-wire").is_none());
    assert_eq!(
        fake.requests()
            .into_iter()
            .filter(|(method, _)| method == "session/prompt")
            .count(),
        1,
        "no session/prompt is sent for a never-loaded session"
    );

    client.sessions.set_persist_failure(false);
    client
        .prompt(
            &parent,
            "after recovery",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_after_recovery"),
        )
        .await
        .expect("prompt retries session/load first");
    wait_until("recovered child running", || async {
        client
            .transcript(&parent)
            .await
            .ok()
            .and_then(|transcript| transcript.runs.into_iter().next())
            .is_some_and(|run| run.status == RunStatus::Running)
            .then_some(())
    })
    .await;
    let methods: Vec<String> = fake.requests().into_iter().map(|(method, _)| method).collect();
    let loads: Vec<usize> = methods
        .iter()
        .enumerate()
        .filter_map(|(index, method)| (method == "session/load").then_some(index))
        .collect();
    let prompts: Vec<usize> = methods
        .iter()
        .enumerate()
        .filter_map(|(index, method)| (method == "session/prompt").then_some(index))
        .collect();
    assert_eq!(loads.len(), 2, "failed load is retried: {methods:?}");
    assert_eq!(prompts.len(), 2, "prompt only after restore: {methods:?}");
    assert!(
        loads[1] < prompts[1],
        "the retried session/load precedes the post-recovery prompt: {methods:?}"
    );
}

#[tokio::test]
async fn child_cancel_race_revalidates_and_skips_cancel_after_child_becomes_idle() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Racing child",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;

    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *client.child_cancel_gate.lock().expect("cancel gate") = Some((reached_tx, release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .expect("cancel gate reached")
        .expect("cancel gate sender");
    let generation = client.sessions.generation(&parent).expect("parent generation");
    let parent_wire = client.sessions.wire_id(&parent).expect("parent wire id");
    client.sessions.apply_update(
        generation,
        &json!({
            "sessionId": parent_wire,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "state": { "state": "idle", "stopReason": "end_turn" }
            }
        }),
    );
    release_tx.send(()).expect("release cancel gate");
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds after child became terminal");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(
        cancels, 0,
        "a child that became idle before the final check is never sent session/cancel"
    );
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(
        transcript.runs[0].status,
        RunStatus::Completed,
        "the child keeps its own terminal outcome"
    );
}

#[tokio::test]
async fn requires_action_child_is_live_for_activity_and_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        update(json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Needs action",
            "capabilities": { "cancel": {} },
            "state": { "state": "requires_action" }
        })),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project).await;
    run_prompt(&client, &parent).await;
    let transcript = client.transcript(&parent).await.unwrap();
    let run = &transcript.runs[0];
    assert_eq!(run.status, RunStatus::Running);
    let activity = run.activity.as_ref().expect("requires_action is live activity");
    assert_eq!(activity.phase, Some(crate::backend::Phase::Waiting));
    assert!(activity.call.is_none());
    client
        .interrupt("child_1")
        .await
        .expect("requires_action child cancel");
    fake.wait_for_requests("session/cancel", 1).await;
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Cancelled);
}

#[tokio::test]
async fn child_cancel_skips_after_transport_admission_wait_when_child_finishes() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let release = fake.dir().join("release-stall");
    let args = vec![
        "--stall-after-method".to_string(),
        "session/prompt".to_string(),
        "--stall-after-method-until".to_string(),
        release.to_string_lossy().into_owned(),
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[]),
    ];
    let args_with_cancel = {
        let mut args = args;
        // Replace the default announcement with a cancellable running child.
        args.pop();
        args.push(
            json!({
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "title": "Admission race child",
                "capabilities": { "cancel": {} },
                "state": { "state": "running" }
            })
            .to_string(),
        );
        args
    };
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args_with_cancel)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    let process = super::process_of(&client).await;

    // Fill the outgoing queue while the stalled agent stops reading stdin.
    let pad = "x".repeat(16 * 1024);
    let mut fill_count = 0usize;
    while process
        .notify_after_permissions(
            "notifications/fill",
            json!({ "pad": pad }),
            &parent,
            Duration::from_millis(20),
        )
        .await
        .is_ok()
    {
        fill_count += 1;
        assert!(fill_count < 500, "the stalled outgoing queue never filled");
    }

    // The pre-send gate proves the initial running snapshot was taken before
    // the transition; release it and wait for the cancel to block on queue
    // admission with the queue still full.
    let (gate_reached_tx, gate_reached_rx) = tokio::sync::oneshot::channel();
    let (gate_release_tx, gate_release_rx) = tokio::sync::oneshot::channel();
    *client.child_cancel_gate.lock().expect("cancel gate") = Some((gate_reached_tx, gate_release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), gate_reached_rx)
        .await
        .expect("gate reached")
        .expect("gate sender");
    gate_release_tx.send(()).expect("release gate");
    wait_until("cancel blocks on outgoing admission", || async {
        (process.permission_ordered_waiters() >= 1).then_some(())
    })
    .await;

    // Child finishes while the transport is still waiting for a queue slot.
    let generation = client.sessions.generation(&parent).expect("parent generation");
    let parent_wire = client.sessions.wire_id(&parent).expect("parent wire");
    client.sessions.apply_update(
        generation,
        &json!({
            "sessionId": parent_wire,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "state": { "state": "idle", "stopReason": "end_turn" }
            }
        }),
    );

    // Release the stalled agent so the writer drains and the cancel reaches
    // the final frame-admission predicate.
    std::fs::write(&release, b"go").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds when admission predicate skips cancel");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(
        cancels, 0,
        "a cancel frame is never admitted after the child became terminal"
    );
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Completed);
}

#[tokio::test]
async fn child_cancel_skips_when_child_finishes_during_permission_cancel_wait() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let release = fake.dir().join("release-list-stall");
    let args = vec![
        "--session-capability".to_string(),
        "list".to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Pending permission child",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
        "--client-request-trigger".to_string(),
        "session/list".to_string(),
        "--client-request-session".to_string(),
        "child_1".to_string(),
        "--client-request".to_string(),
        client_request(
            "session/request_permission",
            child_session_params(json!({
                "toolCall": {
                    "toolCallId": "call_child_pending",
                    "title": "Run child command",
                    "kind": "execute",
                    "status": "pending",
                    "rawInput": { "command": "cargo test" }
                },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
                ]
            })),
        ),
        "--stall-after-method".to_string(),
        "session/list".to_string(),
        "--stall-after-method-until".to_string(),
        release.to_string_lossy().into_owned(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("list sessions triggers child permission");
    wait_until("pending child permission", || async {
        let pending = client.list_permissions(None).await.expect("list permissions");
        (pending.len() == 1).then_some(())
    })
    .await;
    let process = super::process_of(&client).await;
    let pad = "x".repeat(16 * 1024);
    let mut fill_count = 0usize;
    while process
        .notify_after_permissions(
            "notifications/fill",
            json!({ "pad": pad }),
            &parent,
            Duration::from_millis(20),
        )
        .await
        .is_ok()
    {
        fill_count += 1;
        assert!(fill_count < 500, "the stalled outgoing queue never filled");
    }
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    wait_until("child permission cancellation in flight", || async {
        let pending = client.list_permissions(None).await.expect("list permissions");
        pending.is_empty().then_some(())
    })
    .await;
    let generation = client.sessions.generation(&parent).expect("generation");
    let parent_wire = client.sessions.wire_id(&parent).expect("parent wire");
    client.sessions.apply_update(
        generation,
        &json!({
            "sessionId": parent_wire,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "state": { "state": "idle", "stopReason": "end_turn" }
            }
        }),
    );
    std::fs::write(&release, b"go").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds when child finished during permission cancel");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(
        cancels, 0,
        "no session/cancel is sent after child became terminal"
    );
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Completed);
}

#[tokio::test]
async fn child_cancel_transport_admission_skips_after_child_finishes() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Admission gate child",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    let process = super::process_of(&client).await;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *process.admission_gate.lock().expect("admission gate") = Some((reached_tx, release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .expect("admission gate reached")
        .expect("admission gate sender");
    let generation = client.sessions.generation(&parent).expect("generation");
    let parent_wire = client.sessions.wire_id(&parent).expect("parent wire");
    client.sessions.apply_update(
        generation,
        &json!({
            "sessionId": parent_wire,
            "update": {
                "sessionUpdate": "subagent_update",
                "sessionId": "child_1",
                "state": { "state": "idle", "stopReason": "end_turn" }
            }
        }),
    );
    release_tx.send(()).expect("release admission gate");
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds after child finished before admission");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(cancels, 0, "admission check sees the committed idle state");
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_connection_at_cancel_admission_does_not_mark_cancelled() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        announcement("child_1", &child_s, &[]),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    let process = super::process_of(&client).await;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *client.child_cancel_admission_gate.lock().expect("admission gate") = Some((reached_tx, release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .expect("admission gate reached")
        .expect("admission gate sender");

    // The child matched under the store lock and the cancel is paused before
    // ReservedFrame::send; dropping the connection now must make admission
    // fail rather than report a delivered cancel.
    process.shutdown().await;
    release_tx.send(()).expect("release admission gate");
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("a closed connection at admission is not claimed as sent");
    let evidence = client
        .sessions
        .child_evidence("child_1", None)
        .unwrap_or(ChildEvidence::Unfinished);
    assert_eq!(
        evidence,
        ChildEvidence::Unfinished,
        "closed before send never records a local cancelled outcome"
    );
    let cancels = fake
        .requests()
        .into_iter()
        .filter(|(method, _)| method == "session/cancel")
        .count();
    assert_eq!(cancels, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_cancel_admission_holds_store_lock_until_frame_is_sent() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let args = vec![
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Admission lock child",
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    let generation = client.sessions.generation(&parent).expect("generation");
    let parent_wire = client.sessions.wire_id(&parent).expect("parent wire");
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *client.child_cancel_admission_gate.lock().expect("admission gate") = Some((reached_tx, release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .expect("admission gate reached")
        .expect("admission gate sender");

    // The admission closure holds the session-store lock. A concurrent child
    // idle update cannot apply until the cancel frame has been sent.
    let sessions = Arc::clone(&client.sessions);
    let (update_started_tx, update_started_rx) = tokio::sync::oneshot::channel();
    let (update_done_tx, mut update_done_rx) = tokio::sync::oneshot::channel();
    let update = tokio::task::spawn_blocking(move || {
        let _ = update_started_tx.send(());
        sessions.apply_update(
            generation,
            &json!({
                "sessionId": parent_wire,
                "update": {
                    "sessionUpdate": "subagent_update",
                    "sessionId": "child_1",
                    "state": { "state": "idle", "stopReason": "end_turn" }
                }
            }),
        );
        let _ = update_done_tx.send(());
    });
    update_started_rx.await.expect("update started");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        update_done_rx.try_recv().is_err(),
        "apply_update must block on the session-store lock until admission finishes"
    );
    release_tx.send(()).expect("release admission gate");
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds while a child update is queued");
    update.await.expect("update thread");
    update_done_rx.await.expect("update done");
    wait_until("cancel observed by the agent", || async {
        (fake
            .requests()
            .into_iter()
            .filter(|(method, _)| method == "session/cancel")
            .count()
            == 1)
            .then_some(())
    })
    .await;
    let transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(transcript.runs[0].status, RunStatus::Completed);
}

#[tokio::test]
async fn child_cancel_admission_rechecks_permission_response_before_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let release_request = fake.dir().join("release-client-request");
    let release_agent = fake.dir().join("release-agent-stall");
    let args = vec![
        "--session-capability".to_string(),
        "list".to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Permission ordering child",
            "cwd": child_s,
            "additionalDirectories": [],
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
        "--client-request-trigger".to_string(),
        "never".to_string(),
        "--client-request-session".to_string(),
        "child_1".to_string(),
        "--client-request-force-on".to_string(),
        "session/list".to_string(),
        "--client-request-until".to_string(),
        release_request.to_string_lossy().into_owned(),
        "--client-request".to_string(),
        client_request(
            "session/request_permission",
            child_session_params(json!({
                "toolCall": {
                    "toolCallId": "call_child_admission",
                    "title": "Run child command",
                    "kind": "execute",
                    "status": "pending",
                    "rawInput": { "command": "cargo test" }
                },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
                ]
            })),
        ),
        "--stall-after-method".to_string(),
        "session/list".to_string(),
        "--stall-after-method-until".to_string(),
        release_agent.to_string_lossy().into_owned(),
    ];
    let client = Arc::new(AcpClient::new(config_with_args(&fake, &args)));
    let parent = create_session(&client, &project_s).await;
    run_prompt(&client, &parent).await;
    let process = super::process_of(&client).await;
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *process.admission_gate.lock().expect("admission gate") = Some((reached_tx, release_rx));
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move { task_client.interrupt("child_1").await });
    tokio::time::timeout(Duration::from_secs(5), reached_rx)
        .await
        .expect("admission gate reached")
        .expect("admission gate sender");

    let list_client = Arc::clone(&client);
    let list_task = tokio::spawn(async move {
        list_client
            .list_sessions(SessionListQuery {
                parent: ParentFilter::Any,
                directory: None,
                limit: None,
            })
            .await
    });
    wait_until("agent received session/list", || async {
        fake.requests()
            .iter()
            .any(|(method, _)| method == "session/list")
            .then_some(())
    })
    .await;

    // While the cancel holds a reserved outgoing permit and the agent waits
    // before sending its child permission request, fill the transport queue.
    let pad = "x".repeat(16 * 1024);
    let mut fill_count = 0usize;
    while process
        .notify_after_permissions(
            "notifications/fill",
            json!({ "pad": pad }),
            &parent,
            Duration::from_millis(20),
        )
        .await
        .is_ok()
    {
        fill_count += 1;
        assert!(fill_count < 500, "the stalled outgoing queue never filled");
    }
    assert!(fill_count > 0, "the outgoing queue accepted fill frames");

    std::fs::write(&release_request, b"go").unwrap();
    wait_until("child permission response blocked on the queue", || async {
        (process.inbound_permission_count("child_1") > 0).then_some(())
    })
    .await;

    // Releasing admission must recheck the permission count, drop the reserved
    // permit so the cancelled permission response can queue first, and then
    // wait to reserve a new outgoing slot.
    release_tx.send(()).expect("release admission gate");
    wait_until("permission response queued before cancel retry", || async {
        (process.inbound_permission_count("child_1") == 0 && process.permission_ordered_waiters() >= 1)
            .then_some(())
    })
    .await;

    std::fs::write(&release_agent, b"go").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt completes")
        .expect("interrupt task");
    outcome.expect("interrupt succeeds after permission response is ordered first");
    tokio::time::timeout(Duration::from_secs(5), list_task)
        .await
        .expect("list task completes")
        .expect("list task")
        .expect("list sessions");
    wait_until("cancel reaches the agent", || async {
        fake.requests()
            .iter()
            .any(|(method, _)| method == "session/cancel")
            .then_some(())
    })
    .await;

    let events = fake.events();
    let response_pos = events
        .iter()
        .position(|(event, payload)| {
            event == "client_response" && payload.contains("\"outcome\":{\"outcome\":\"cancelled\"}")
        })
        .expect("cancelled permission response reached the agent");
    let cancel_pos = events
        .iter()
        .position(|(event, payload)| event == "request" && payload.contains("\"method\":\"session/cancel\""))
        .expect("child cancel reached the agent");
    assert!(
        response_pos < cancel_pos,
        "the cancelled permission response must be queued before session/cancel: {events:?}"
    );
}

#[tokio::test]
async fn listed_child_before_announcement_is_promoted_under_parent() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let listed_child = json!({
        "sessionId": "child_1",
        "cwd": child_s,
        "title": "Listed child"
    })
    .to_string();
    let args = vec![
        "--fixed-session-id".to_string(),
        "parent-wire".to_string(),
        "--session-capability".to_string(),
        "list".to_string(),
        "--listed-session".to_string(),
        listed_child,
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Announced child",
            "cwd": child_s,
            "additionalDirectories": [],
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
        "--child-session-id".to_string(),
        "child_1".to_string(),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "child only output" }
        })),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "session_message",
            "messageId": "msg_listed_child",
            "content": [{ "type": "text", "text": "hel" }]
        })),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "msg_listed_child",
            "content": { "type": "text", "text": "lo" }
        })),
        "--child-update".to_string(),
        update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_listed_child",
            "title": "Run child command",
            "kind": "execute",
            "status": "in_progress"
        })),
    ];
    let session_file = fake.dir().join("acp_sessions.json");
    let client = AcpClient::with_sessions_file(
        config_with_args(&fake, &args),
        crate::codex::Authorship::in_memory(),
        session_file.clone(),
        "acp",
    )
    .expect("persistent client");
    let parent = create_session(&client, &project_s).await;
    assert_eq!(parent, "parent-wire");

    // session/list arrives before the parent's subagent_update announcement,
    // so the listed row is initially adopted as a top-level Session.
    let before = client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("initial list");
    assert!(
        before.sessions.iter().any(|row| row.id == "child_1"),
        "the pre-announcement list row is top-level: {:?}",
        before.sessions
    );
    assert!(!client.sessions.is_child("child_1"));

    run_prompt(&client, &parent).await;

    assert!(client.sessions.is_child("child_1"));
    let info = client
        .session_info("child_1", Some(&project_s))
        .await
        .expect("promoted child info");
    assert_eq!(info.parent_id.as_deref(), Some(parent.as_str()));
    assert_eq!(info.directory, child_s);

    let parent_transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(parent_transcript.runs.len(), 1);
    assert_eq!(parent_transcript.runs[0].run_id, "child_1");
    assert_eq!(parent_transcript.runs[0].child_id.as_deref(), Some("child_1"));
    assert_eq!(parent_transcript.runs[0].status, RunStatus::Running);
    assert!(
        !parent_transcript
            .messages
            .iter()
            .any(|message| message.text().contains("child only output")),
        "promoted child output stays out of the parent transcript"
    );

    let child_transcript = client.transcript("child_1").await.unwrap();
    assert!(
        child_transcript
            .messages
            .iter()
            .any(|message| message.text().contains("child only output")),
        "child updates attribute to the promoted child: {:?}",
        child_transcript.messages
    );
    assert!(
        child_transcript
            .messages
            .iter()
            .any(|message| message.text() == "hello"),
        "session_message_chunk concatenates in the promoted child transcript: {:?}",
        child_transcript.messages
    );
    assert!(
        child_transcript
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| matches!(
                part,
                crate::backend::Part::Tool(call) if call.identity.call_id == "call_listed_child"
            )),
        "child tool updates route to the promoted child"
    );

    let after = client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("post-announcement list");
    assert!(
        after.sessions.iter().all(|row| row.id != "child_1"),
        "promoted child is filtered from top-level listing: {:?}",
        after.sessions
    );
    assert!(
        client
            .prompt("child_1", "no", &[], &[], None, None, None, None)
            .await
            .is_err(),
        "promoted child stays restricted"
    );
    let persisted = std::fs::read_to_string(&session_file).expect("persisted metadata");
    assert!(
        persisted.contains("\"parent_id\":\"parent-wire\""),
        "promotion persists the parent relation: {persisted}"
    );
    drop(client);

    let restarted = AcpClient::with_sessions_file(
        config_with_args(&fake, &args),
        crate::codex::Authorship::in_memory(),
        session_file,
        "acp",
    )
    .expect("restarted client");
    assert!(restarted.sessions.is_child("child_1"));
    assert_eq!(
        restarted
            .session_info("child_1", Some(&project_s))
            .await
            .expect("restarted child info")
            .parent_id
            .as_deref(),
        Some(parent.as_str())
    );
    let restarted_list = restarted
        .list_sessions(SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: None,
        })
        .await
        .expect("restarted list");
    assert!(
        restarted_list.sessions.iter().all(|row| row.id != "child_1"),
        "promoted child never resurfaces top-level after restart: {:?}",
        restarted_list.sessions
    );
    assert!(
        restarted
            .prompt("child_1", "no", &[], &[], None, None, None, None)
            .await
            .is_err(),
        "restarted promoted child remains restricted"
    );
}

#[test]
fn injected_listed_child_promotion_failure_restores_top_level_session() {
    let (_dir, path, store) = open_sidecar();
    let _parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    let listed = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/listed-child".into(),
                title: Some("Listed before announcement".into()),
                updated_ms: Some(10),
            },
            1,
        )
        .expect("list child before announcement")
        .expect("listed top-level session");
    assert_eq!(listed, "child_1");
    assert!(store.route_matches(&listed, 1));
    store.set_persist_failure(true);
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "state": { "state": "running" }
        }),
    );
    assert!(!store.is_child("child_1"));
    let info = store.session_info("child_1").expect("restored top-level info");
    assert_eq!(info.parent_id, None);
    assert_eq!(info.title.as_deref(), Some("Listed before announcement"));
    assert_eq!(info.directory, "/listed-child");
    assert!(
        store.route_matches("child_1", 1),
        "failed promotion restores the pre-existing listed route"
    );
    store.set_persist_failure(false);
    let relisted = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "child_1".into(),
                cwd: "/listed-child".into(),
                title: Some("Relisted after rollback".into()),
                updated_ms: Some(20),
            },
            1,
        )
        .expect("relist rolled-back promotion")
        .expect("rolled-back promotion remains listable in the same process");
    assert_eq!(relisted, "child_1");
    let info = store.session_info("child_1").expect("relisted info");
    assert_eq!(info.parent_id, None);
    assert_eq!(info.title.as_deref(), Some("Relisted after rollback"));
    assert!(store.route_matches("child_1", 1));
    drop(store);
    let reopened = AcpSessionStore::open(path, "acp").expect("reopen sidecar");
    let info = reopened.session_info("child_1").expect("reopened info");
    assert_eq!(info.parent_id, None);
    assert_eq!(info.title.as_deref(), Some("Relisted after rollback"));
}

#[test]
fn promotion_rejects_stale_lost_and_live_top_level_collision() {
    let (_dir, path, store) = open_sidecar();
    let old = store
        .insert("X".into(), "/old".into(), 1, 1)
        .expect("insert old X");
    assert_eq!(old, "X");
    store
        .mark_lost(&old, "stale lost record")
        .expect("mark old X lost");
    drop(store);

    let store = AcpSessionStore::open(path, "acp").expect("reopen with stale lost record");
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 2, 2)
        .expect("insert parent");
    let live = store
        .insert("X".into(), "/live".into(), 2, 2)
        .expect("insert live X collision");
    assert_eq!(live, "X#2");
    let listed = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "X".into(),
                cwd: "/live".into(),
                title: Some("Live X".into()),
                updated_ms: Some(20),
            },
            2,
        )
        .expect("list live X")
        .expect("live X is listable");
    assert_eq!(listed, live);
    assert!(store.route_matches(&live, 2));
    assert_eq!(
        store.neutral_for_wire(2, "X").map(|(id, _)| id),
        Some(live.clone())
    );

    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "X",
            "title": "Must not promote",
            "state": { "state": "running" }
        }),
    );

    assert!(!store.is_child("X"));
    assert!(!store.is_child(&live));
    assert_eq!(store.session_info("X").unwrap().parent_id, None);
    let live_info = store.session_info(&live).unwrap();
    assert_eq!(live_info.parent_id, None);
    assert_eq!(live_info.title.as_deref(), Some("Live X"));
    assert_eq!(live_info.directory, "/live");
    assert_eq!(
        store.neutral_for_wire(2, "X").map(|(id, _)| id),
        Some(live.clone()),
        "live route is never overwritten"
    );
    assert!(store.route_matches(&live, 2));
    let transcript = store
        .transcript_with_terminal_live(&parent, Some(2), &|_| None)
        .unwrap();
    assert!(
        transcript.runs.is_empty(),
        "stale lost or live collision is not promoted into the parent: {:?}",
        transcript.runs
    );
    let relisted = store
        .upsert_listed(
            ListedAcpSession {
                wire_id: "X".into(),
                cwd: "/live".into(),
                title: Some("Still live".into()),
                updated_ms: Some(30),
            },
            2,
        )
        .expect("relist live X after rejected announcement")
        .expect("rejected announcement does not poison live listing");
    assert_eq!(relisted, live);
    assert_eq!(
        store.session_info(&live).unwrap().title.as_deref(),
        Some("Still live")
    );
}

#[test]
fn promotion_rejects_multiple_non_child_sessions_sharing_wire_id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("acp_sessions.json");
    let persisted = json!({
        "version": 1,
        "sessions": {
            "acp": {
                "X": {
                    "wire_id": "X",
                    "cwd": "/one",
                    "title": "First candidate",
                    "created_ms": 1,
                    "updated_ms": 1,
                    "lost": null,
                    "default_mode": null,
                    "parent_id": null
                },
                "X#2": {
                    "wire_id": "X",
                    "cwd": "/two",
                    "title": "Second candidate",
                    "created_ms": 2,
                    "updated_ms": 2,
                    "lost": null,
                    "default_mode": null,
                    "parent_id": null
                }
            }
        }
    });
    std::fs::write(&path, persisted.to_string()).expect("write duplicate session sidecar");
    let store = AcpSessionStore::open(path, "acp").expect("open duplicate candidates");
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 2, 2)
        .expect("insert parent");
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "X",
            "state": { "state": "running" }
        }),
    );
    assert!(!store.is_child("X"));
    assert!(!store.is_child("X#2"));
    assert_eq!(store.session_info("X").unwrap().parent_id, None);
    assert_eq!(store.session_info("X#2").unwrap().parent_id, None);
    assert!(
        store.neutral_for_wire(2, "X").is_none(),
        "ambiguous candidates get no child route"
    );
    let transcript = store
        .transcript_with_terminal_live(&parent, Some(2), &|_| None)
        .unwrap();
    assert!(
        transcript.runs.is_empty(),
        "no ambiguous candidate is promoted: {:?}",
        transcript.runs
    );
}

#[tokio::test]
async fn parent_emitted_messages_route_to_child_recipient_without_parent_leak() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&child_dir).unwrap();
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let args = vec![
        "--fixed-session-id".to_string(),
        "parent-wire".to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_1",
            "title": "Recipient child",
            "cwd": child_s,
            "capabilities": { "cancel": {} },
            "state": { "state": "running" }
        })
        .to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "session_message",
            "messageId": "msg_parent_to_child",
            "senderSessionId": "parent-wire",
            "recipientSessionId": "child_1",
            "content": [{ "type": "text", "text": "from parent" }]
        })
        .to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "msg_parent_to_child",
            "senderSessionId": "parent-wire",
            "recipientSessionId": "child_1",
            "content": { "type": "text", "text": " plus chunk" }
        })
        .to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "msg_parent_to_child",
            "content": { "type": "text", "text": " tail" }
        })
        .to_string(),
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "session_message",
            "messageId": "msg_wrong_recipient",
            "senderSessionId": "parent-wire",
            "recipientSessionId": "unknown-session",
            "content": [{ "type": "text", "text": "wrong recipient must not leak" }]
        })
        .to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let parent = create_session(&client, &project_s).await;
    assert_eq!(parent, "parent-wire");
    run_prompt(&client, &parent).await;

    let parent_transcript = client.transcript(&parent).await.unwrap();
    assert_eq!(parent_transcript.runs.len(), 1);
    let run = &parent_transcript.runs[0];
    assert_eq!(run.run_id, "child_1");
    assert_eq!(run.child_id.as_deref(), Some("child_1"));
    assert_eq!(run.status, RunStatus::Running);
    assert!(
        run.activity.is_some(),
        "routed parent-to-child traffic keeps the child run active: {run:?}"
    );
    for leaked in [
        "from parent",
        "plus chunk",
        "tail",
        "wrong recipient must not leak",
    ] {
        assert!(
            !parent_transcript
                .messages
                .iter()
                .any(|message| message.text().contains(leaked)),
            "parent-emitted message {leaked:?} must not append to the parent: {:?}",
            parent_transcript.messages
        );
    }

    let child_transcript = client.transcript("child_1").await.unwrap();
    assert!(
        child_transcript
            .messages
            .iter()
            .any(|message| message.text() == "from parent plus chunk tail"),
        "parent-emitted message and recipient-routed/inherited chunks belong to the child: {:?}",
        child_transcript.messages
    );
    assert!(
        !child_transcript
            .messages
            .iter()
            .any(|message| message.text().contains("wrong recipient must not leak")),
        "an unknown recipient leaks into no transcript: {:?}",
        child_transcript.messages
    );
}

#[cfg(unix)]
#[tokio::test]
async fn child_terminal_requests_use_child_root_set_and_confirm_outside_cwd() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let child_dir = fake.dir().join("child-tree");
    let extra_dir = fake.dir().join("extra-tree");
    let outside = fake.dir().join("outside-tree");
    for dir in [&project, &child_dir, &extra_dir, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let project_s = project.to_string_lossy().into_owned();
    let child_s = child_dir.to_string_lossy().into_owned();
    let extra_s = extra_dir.to_string_lossy().into_owned();
    let terminal_create = |cwd: &str| {
        client_request(
            "terminal/create",
            child_session_params(json!({
                "command": "printf",
                "args": ["%s", "child-terminal"],
                "cwd": cwd
            })),
        )
    };
    let args = vec![
        "--session-capability".to_string(),
        "list".to_string(),
        "--client-request-trigger".to_string(),
        "session/list".to_string(),
        "--client-request-session".to_string(),
        "child_1".to_string(),
        "--client-request".to_string(),
        terminal_create(&child_s),
        "--client-request".to_string(),
        terminal_create(&extra_s),
        "--client-request".to_string(),
        terminal_create(&outside.to_string_lossy()),
        "--client-request".to_string(),
        terminal_create(&outside.to_string_lossy()),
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

    let allowed = fake.wait_for_client_responses(2).await;
    for (index, response) in allowed.iter().enumerate() {
        assert!(
            response["result"]["terminalId"].as_str().is_some(),
            "child-root and additional-directory terminal {index} runs without confirmation: {response:?}"
        );
    }

    let pending = wait_until("out-of-root child terminal confirmation", || async {
        let list = client.list_permissions(Some(&project_s)).await.unwrap();
        (!list.is_empty()).then_some(list)
    })
    .await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session_id.as_deref(), Some("child_1"));
    assert_eq!(pending[0].decision, PermissionDecision::Explicit);
    let first_id = pending[0].request_id.clone();
    client
        .reply_permission("child_1", &first_id, "reject", None)
        .await
        .expect("reject outside child cwd");
    let rejected = fake.wait_for_client_responses(3).await;
    assert!(
        rejected[2].get("error").is_some(),
        "rejected out-of-root child terminal fails: {rejected:?}"
    );

    let pending = wait_until("second out-of-root child terminal confirmation", || async {
        let list = client.list_permissions(Some(&project_s)).await.unwrap();
        list.into_iter()
            .find(|request| request.request_id != first_id)
            .map(|request| vec![request])
    })
    .await;
    assert_eq!(pending[0].session_id.as_deref(), Some("child_1"));
    client
        .reply_permission("child_1", &pending[0].request_id, "once", None)
        .await
        .expect("approve outside child cwd");
    let approved = fake.wait_for_client_responses(4).await;
    assert!(
        approved[3]["result"]["terminalId"].as_str().is_some(),
        "approved outside child cwd creates a terminal: {approved:?}"
    );
}

#[test]
fn recipientless_chunk_ambiguous_direct_child_holders_is_ignored() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    for (wire, text) in [("child_a", "alpha"), ("child_b", "beta")] {
        announce_running_child(&store, 1, wire);
        store_update_gen(
            &store,
            1,
            wire,
            json!({
                "sessionUpdate": "session_message",
                "messageId": "shared_message_id",
                "content": [{ "type": "text", "text": text }]
            }),
        );
    }
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "shared_message_id",
            "content": { "type": "text", "text": "AMBIGUOUS_CHUNK" }
        }),
    );
    let parent_transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(
        parent_transcript.messages.is_empty(),
        "ambiguous child chunk must not leak into the parent: {:?}",
        parent_transcript.messages
    );
    for (wire, expected) in [("child_a", "alpha"), ("child_b", "beta")] {
        let child = store
            .transcript_with_terminal(wire, &|_| None)
            .expect("child transcript");
        assert_eq!(child.messages.len(), 1, "neither child accepts the chunk");
        assert_eq!(child.messages[0].text(), expected);
    }
}

#[test]
fn recipientless_chunk_ineligible_holder_is_ignored() {
    // Lost/old-generation child holder.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_lost");
    store_update_gen(
        &store,
        1,
        "child_lost",
        json!({
            "sessionUpdate": "session_message",
            "messageId": "held_lost",
            "content": [{ "type": "text", "text": "held" }]
        }),
    );
    store
        .mark_lost("child_lost", "lost child")
        .expect("mark child lost");
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "held_lost",
            "content": { "type": "text", "text": "LEAK_LOST" }
        }),
    );
    let parent_transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(parent_transcript.messages.is_empty());
    let lost = store
        .transcript_with_terminal("child_lost", &|_| None)
        .expect("lost child transcript");
    assert!(
        lost.messages
            .iter()
            .all(|message| !message.text().contains("LEAK_LOST"))
    );

    // Old-generation child holder while the parent is live at a newer generation.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_old");
    store_update_gen(
        &store,
        1,
        "child_old",
        json!({
            "sessionUpdate": "session_message",
            "messageId": "held_old",
            "content": [{ "type": "text", "text": "held" }]
        }),
    );
    store.bind_resumed(&parent, 2);
    store_update_gen(
        &store,
        2,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "held_old",
            "content": { "type": "text", "text": "LEAK_OLD" }
        }),
    );
    let parent_transcript = store
        .transcript_with_terminal_live(&parent, Some(2), &|_| None)
        .expect("parent transcript");
    assert!(parent_transcript.messages.is_empty());
    let old = store
        .transcript_with_terminal("child_old", &|_| None)
        .expect("old child transcript");
    assert!(
        old.messages
            .iter()
            .all(|message| !message.text().contains("LEAK_OLD"))
    );

    // Abandoned child holder.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    announce_running_child(&store, 1, "child_abandoned");
    store_update_gen(
        &store,
        1,
        "child_abandoned",
        json!({
            "sessionUpdate": "session_message",
            "messageId": "held_abandoned",
            "content": [{ "type": "text", "text": "held" }]
        }),
    );
    let (turn, _cancel) = store
        .begin_prompt("child_abandoned", 1, "turn_abandoned", "work")
        .expect("begin abandoned turn");
    store.timeout_prompt(
        "child_abandoned",
        1,
        turn,
        crate::backend::MessageError::unclassified("timed out"),
    );
    assert!(store.abandon_active_turn("child_abandoned", 1, turn));
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "held_abandoned",
            "content": { "type": "text", "text": "LEAK_ABANDONED" }
        }),
    );
    let parent_transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(parent_transcript.messages.is_empty());
    let abandoned = store
        .transcript_with_terminal("child_abandoned", &|_| None)
        .expect("abandoned child transcript");
    assert!(
        abandoned
            .messages
            .iter()
            .all(|message| !message.text().contains("LEAK_ABANDONED"))
    );

    // Child holder under a different parent.
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    let _other_parent = store
        .insert("other-parent".into(), "/other".into(), 1, 1)
        .expect("insert other parent");
    store_update_gen(
        &store,
        1,
        "other-parent",
        json!({
            "sessionUpdate": "subagent_update",
            "sessionId": "child_other_parent",
            "title": "Other child",
            "state": { "state": "running" }
        }),
    );
    store_update_gen(
        &store,
        1,
        "child_other_parent",
        json!({
            "sessionUpdate": "session_message",
            "messageId": "held_other_parent",
            "content": [{ "type": "text", "text": "held" }]
        }),
    );
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "held_other_parent",
            "content": { "type": "text", "text": "LEAK_OTHER_PARENT" }
        }),
    );
    let parent_transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(parent_transcript.messages.is_empty());
    let other = store
        .transcript_with_terminal("child_other_parent", &|_| None)
        .expect("other-parent child transcript");
    assert!(
        other
            .messages
            .iter()
            .all(|message| !message.text().contains("LEAK_OTHER_PARENT"))
    );
}

#[test]
fn recipientless_chunk_without_holder_routes_outer_and_null_recipient_is_ignored() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".into(), "/work".into(), 1, 1)
        .expect("insert parent");
    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "brand_new_outer_message",
            "content": { "type": "text", "text": "outer chunk" }
        }),
    );
    let transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(
        transcript.messages.iter().any(
            |message| message.id.as_str() == "brand_new_outer_message" && message.text() == "outer chunk"
        ),
        "a zero-holder recipient-less chunk still starts an outer message"
    );

    store_update_gen(
        &store,
        1,
        "parent-wire",
        json!({
            "sessionUpdate": "session_message_chunk",
            "messageId": "malformed_recipient_message",
            "recipientSessionId": null,
            "content": { "type": "text", "text": "MALFORMED_RECIPIENT_LEAK" }
        }),
    );
    let transcript = store
        .transcript_with_terminal(&parent, &|_| None)
        .expect("parent transcript");
    assert!(
        transcript
            .messages
            .iter()
            .all(|message| !message.text().contains("MALFORMED_RECIPIENT_LEAK")),
        "a present null recipient is malformed and ignored fail-closed: {:?}",
        transcript.messages
    );
    assert!(
        transcript
            .messages
            .iter()
            .all(|message| message.id.as_str() != "malformed_recipient_message"),
        "malformed recipient chunk creates no message"
    );
}
