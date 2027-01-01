//! ACP `session/request_permission` wire and Backend tests (#1594): ordered
//! agent options, neutral tool-call context, selected/cancelled outcomes,
//! process death and connection-scoped recovery.

use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::{AcpClient, AcpTimeouts};
use crate::backend::types::{
    CreateSessionInput, Location, PermissionDecision, PermissionOptionKind, SessionListQuery, SessionStatus,
};
use crate::backend::{Backend, PendingRequestRecovery, ServerLifecycle, ToolDetail, ToolKind, ToolLocation};

use super::agent::{FakeAcpAgent, config_with_args};
use super::wait_until;

fn custom_options() -> Value {
    json!([
        { "optionId": "yes_once", "name": "Yes, once", "kind": "allow_once" },
        { "optionId": "yes_always", "name": "Yes, and auto-accept all actions", "kind": "allow_always" },
        { "optionId": "no_once", "name": "No, tell the agent what to do", "kind": "reject_once" },
        { "optionId": "no_always", "name": "Never allow", "kind": "reject_always" }
    ])
}

fn permission_params(options: Value) -> Value {
    json!({
        "sessionId": "{{sessionId}}",
        "toolCall": {
            "toolCallId": "call_edit_config",
            "title": "Update config",
            "kind": "edit",
            "status": "pending",
            "content": [{
                "type": "diff",
                "path": "/work/config.json",
                "oldText": "debug = false",
                "newText": "debug = true",
            }],
            "locations": [{ "path": "/work/config.json", "line": 3 }],
        },
        "options": options,
    })
}

fn script_args(requests: &[(&str, Value)]) -> Vec<String> {
    let mut args = Vec::new();
    for (method, params) in requests {
        args.push("--client-request".to_string());
        args.push(json!({ "method": method, "params": params }).to_string());
    }
    args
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
            origin_thread: None,
        })
        .await
        .expect("create session")
        .id
}

async fn trigger(client: &AcpClient, session_id: &str, message_id: &str) {
    client
        .prompt(
            session_id,
            "trigger permission",
            &[],
            &[],
            None,
            None,
            None,
            Some(message_id),
        )
        .await
        .expect("trigger prompt");
}

async fn wait_pending(client: &AcpClient, count: usize) -> Vec<crate::backend::types::PermissionRequest> {
    wait_until("pending ACP permissions", || async {
        let permissions = client.list_permissions(None).await.expect("list permissions");
        (permissions.len() == count).then_some(permissions)
    })
    .await
}

async fn wait_pending_other_than(
    client: &AcpClient,
    previous: &str,
) -> crate::backend::types::PermissionRequest {
    wait_until("next pending ACP permission", || async {
        let permissions = client.list_permissions(None).await.expect("list permissions");
        permissions
            .into_iter()
            .find(|request| request.request_id != previous)
    })
    .await
}

fn immediate_delivery() -> super::super::transport::ResponseDelivery {
    let (delivery, ack) = super::super::transport::ResponseDelivery::channel();
    let _ = ack.send(Ok(()));
    delivery
}

fn response_for<'a>(responses: &'a [Value], request_id: &str) -> &'a Value {
    responses
        .iter()
        .find(|response| response["id"] == json!(request_id))
        .unwrap_or_else(|| panic!("no client response for {request_id}: {responses:?}"))
}

fn cancelled_response_indices(fake: &FakeAcpAgent) -> Vec<usize> {
    fake.events()
        .into_iter()
        .enumerate()
        .filter_map(|(index, (event, payload))| {
            if event != "client_response" {
                return None;
            }
            let response: Value = serde_json::from_str(&payload).ok()?;
            (response["result"]["outcome"]["outcome"] == json!("cancelled")).then_some(index)
        })
        .collect()
}

fn request_event_index(fake: &FakeAcpAgent, method: &str) -> usize {
    fake.events()
        .into_iter()
        .enumerate()
        .filter_map(|(index, (event, payload))| {
            if event != "request" {
                return None;
            }
            let request: Value = serde_json::from_str(&payload).ok()?;
            (request["method"] == json!(method)).then_some(index)
        })
        .max()
        .unwrap_or_else(|| panic!("no `{method}` request in trace: {:?}", fake.events()))
}

fn assert_cancelled_responses_before_request(fake: &FakeAcpAgent, count: usize, method: &str) {
    let cancelled = cancelled_response_indices(fake);
    assert_eq!(
        cancelled.len(),
        count,
        "expected {count} cancelled permission response(s): {:?}",
        fake.events()
    );
    let request_at = request_event_index(fake, method);
    for response_at in cancelled {
        assert!(
            response_at < request_at,
            "cancelled response at {response_at} must precede `{method}` at {request_at}: {:?}",
            fake.events()
        );
    }
}

async fn arm_permission_gate(
    client: &AcpClient,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    {
        let slot = client.attached.lock().await;
        let host = &slot.as_ref().expect("attached ACP agent").host;
        *host.permission_gate.lock().expect("permission gate") = Some((reached_tx, release_rx));
    }
    (reached_rx, release_tx)
}

#[tokio::test]
async fn agent_permission_request_maps_options_context_and_replies_selected_for_each_option() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let args = script_args(&[
        ("session/request_permission", params.clone()),
        ("session/request_permission", params.clone()),
        ("session/request_permission", params.clone()),
        ("session/request_permission", params),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_options").await;

    let mut pending = wait_pending(&client, 1).await;
    let first = pending.remove(0);
    assert_eq!(first.session_id.as_deref(), Some(session.as_str()));
    assert_eq!(first.permission, None);
    assert!(
        first
            .patterns
            .iter()
            .any(|pattern| pattern.contains("/work/config.json")),
        "the neutral context targets feed the card budget: {:?}",
        first.patterns
    );
    assert_eq!(first.decision, PermissionDecision::Ordinary);
    let kinds: Vec<_> = first.options.iter().map(|option| option.kind).collect();
    assert_eq!(
        kinds,
        vec![
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ]
    );
    let ids: Vec<_> = first
        .options
        .iter()
        .map(|option| option.option_id.as_str())
        .collect();
    assert_eq!(ids, vec!["yes_once", "yes_always", "no_once", "no_always"]);
    assert_eq!(first.options[1].name, "Yes, and auto-accept all actions");
    let context = first.tool.as_ref().expect("neutral toolCall context");
    assert_eq!(context.kind, ToolKind::Edit);
    assert_eq!(context.title.as_deref(), Some("Update config"));
    assert_eq!(
        context.locations,
        vec![ToolLocation {
            path: "/work/config.json".into(),
            line: Some(3),
        }]
    );
    let ToolDetail::FileEdits(edits) = &context.detail else {
        panic!("edit toolCall must decode to FileEdits: {:?}", context.detail);
    };
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].path, "/work/config.json");
    assert!(
        edits[0]
            .diff
            .as_deref()
            .is_some_and(|diff| diff.contains("+debug = true")),
        "{:?}",
        edits[0].diff
    );

    let request_id = first.request_id.clone();
    let wrong_session = client
        .reply_permission("another-session", &request_id, "yes_once", None)
        .await
        .expect_err("a permission request belongs to its session");
    assert!(wrong_session.is_not_found(), "{wrong_session}");
    let alias = client
        .reply_permission(&session, &request_id, "not_offered", None)
        .await
        .expect_err("an unoffered option id must not answer");
    assert!(alias.to_string().contains("unknown permission reply"), "{alias}");
    assert_eq!(wait_pending(&client, 1).await.len(), 1);

    let chosen = ["yes_once", "yes_always", "no_once", "no_always"];
    let mut previous = request_id.clone();
    for (index, option_id) in chosen.into_iter().enumerate() {
        client
            .reply_permission(&session, &previous, option_id, None)
            .await
            .expect("reply with an offered option");
        let responses = fake.wait_for_client_responses(index + 1).await;
        let response = &responses[index];
        assert!(
            response.get("error").is_none(),
            "a selected option is a result, never an error: {response:?}"
        );
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            "{response:?}"
        );
        if index + 1 < chosen.len() {
            let next = wait_pending_other_than(&client, &previous).await;
            previous = next.request_id.clone();
        }
    }
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn cancel_permission_replies_cancelled_for_an_allow_only_request() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(json!([
        { "optionId": "yes_once", "name": "Yes, once", "kind": "allow_once" },
        { "optionId": "yes_always", "name": "Always allow", "kind": "allow_always" }
    ]));
    let args = script_args(&[("session/request_permission", params)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_cancel_one").await;
    let pending = wait_pending(&client, 1).await;
    let request_id = pending[0].request_id.clone();

    client
        .cancel_permission(&session, &request_id, None)
        .await
        .expect("cancel without a reject option uses the neutral cancel seam");
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "cancelled" } }),
        "{responses:?}"
    );
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn session_cancel_cancels_every_pending_agent_permission() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let args = script_args(&[
        ("session/request_permission", params.clone()),
        ("session/request_permission", params),
    ]);
    let mut args = args;
    args.push("--client-requests-parallel".to_string());
    args.push("--prompt-wait-for-cancel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_cancel").await;
    let pending = wait_pending(&client, 2).await;
    assert!(
        pending
            .iter()
            .all(|request| request.session_id.as_deref() == Some(session.as_str()))
    );
    let (reached, release) = arm_permission_gate(&client).await;
    let interrupt = client.interrupt(&session);
    tokio::pin!(interrupt);
    tokio::select! {
        result = &mut interrupt => {
            panic!("interrupt completed while the permission handler was still gated: {result:?}")
        }
        reached = reached => reached.expect("permission handler reached the gate"),
    }
    release.send(()).expect("release the permission handler gate");
    interrupt.await.expect("cancel the session");

    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "cancelled" } }),
            "{response:?}"
        );
        assert!(response["result"].get("optionId").is_none(), "{response:?}");
    }
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    fake.wait_for_requests("session/cancel", 1).await;
    assert_cancelled_responses_before_request(&fake, 2, "session/cancel");
}

/// A permission frame that arrives while the session cancellation window is
/// already open (after the first drain sent its answer and while the handler is
/// gated) is answered cancelled immediately, and its response is delivered
/// before `session/cancel`.
#[tokio::test]
async fn permission_arriving_during_session_cancel_window_is_cancelled_before_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let first = permission_params(custom_options());
    let mut second = permission_params(custom_options());
    second["toolCall"]["toolCallId"] = json!("call_second_cancel");
    let mut args = script_args(&[
        ("session/request_permission", first),
        ("session/request_permission", second),
    ]);
    args.push("--client-request-force-on".to_string());
    args.push("session/list".to_string());
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--prompt-wait-for-cancel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_cancel_window").await;
    let _ = wait_pending(&client, 1).await;

    let (reached, release) = arm_permission_gate(&client).await;
    let interrupt = client.interrupt(&session);
    tokio::pin!(interrupt);
    tokio::select! {
        result = &mut interrupt => {
            panic!("interrupt completed while the permission handler was still gated: {result:?}")
        }
        reached = reached => reached.expect("permission handler reached the gate"),
    }

    client
        .list_sessions(SessionListQuery::default())
        .await
        .expect("session/list triggers the second permission while the window is open");
    wait_until("second permission cancelled during window", || async {
        (fake
            .client_responses()
            .iter()
            .filter(|response| response["result"]["outcome"]["outcome"] == json!("cancelled"))
            .count()
            == 1)
            .then_some(())
    })
    .await;
    release.send(()).expect("release the permission handler gate");
    interrupt.await.expect("cancel the session");

    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "cancelled" } }),
            "both permissions answer cancelled: {response:?}"
        );
    }
    fake.wait_for_requests("session/cancel", 1).await;
    assert_cancelled_responses_before_request(&fake, 2, "session/cancel");
}

#[tokio::test]
async fn session_close_cancels_every_pending_agent_permission() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let mut args = script_args(&[
        ("session/request_permission", params.clone()),
        ("session/request_permission", params),
    ]);
    args.push("--client-requests-parallel".to_string());
    args.push("--client-request-trigger".to_string());
    args.push("session/set_title".to_string());
    args.push("--session-capability".to_string());
    args.push("title".to_string());
    args.push("--session-capability".to_string());
    args.push("close".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    client
        .update_session_title(&session, "Named session")
        .await
        .expect("title request");
    let pending = wait_pending(&client, 2).await;
    assert_eq!(pending.len(), 2);
    let (reached, release) = arm_permission_gate(&client).await;
    let close = client.release_idle_session(&session);
    tokio::pin!(close);
    tokio::select! {
        result = &mut close => {
            panic!("close completed while the permission handler was still gated: {result:?}")
        }
        reached = reached => reached.expect("permission handler reached the gate"),
    }
    release.send(()).expect("release the permission handler gate");
    assert!(
        close.await.expect("idle close"),
        "the idle session with pending permissions still closes"
    );
    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "cancelled" } }),
            "{response:?}"
        );
    }
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    fake.wait_for_requests("session/close", 1).await;
    assert_cancelled_responses_before_request(&fake, 2, "session/close");
}

#[tokio::test]
async fn process_death_makes_pending_permissions_unanswerable_and_respawn_resets_them() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let mut args = script_args(&[("session/request_permission", params)]);
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--load-session".to_string());
    args.push("--die-on-method".to_string());
    args.push("session/list".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_death").await;
    let pending = wait_pending(&client, 1).await;
    let request_id = pending[0].request_id.clone();

    assert_eq!(
        client.pending_request_recovery(),
        PendingRequestRecovery::Reattach
    );
    assert!(
        client
            .recover_pending_requests(&session, None)
            .await
            .expect("live recovery"),
        "a live generation settles immediately"
    );
    assert_eq!(
        wait_pending(&client, 1).await[0].request_id,
        request_id,
        "recovery on the live generation keeps its pending request"
    );

    let _ = client
        .list_sessions(SessionListQuery::default())
        .await
        .expect_err("the scripted agent dies on session/list");
    wait_until("pending permissions cleared after death", || async {
        client
            .list_permissions(None)
            .await
            .expect("list permissions")
            .is_empty()
            .then_some(())
    })
    .await;
    let error = client
        .reply_permission(&session, &request_id, "yes_once", None)
        .await
        .expect_err("a dead process cannot answer a pending permission");
    assert!(
        !error.is_not_found(),
        "process death is a clear failure, not an already-resolved success: {error}"
    );
    assert!(
        error.to_string().contains("exited") || error.to_string().contains("answerable"),
        "{error}"
    );

    let fresh = create_session(&client, &project.to_string_lossy()).await;
    assert_ne!(fresh, session);
    assert_eq!(fake.starts().len(), 2, "the next operation respawns one process");
    assert!(
        client
            .recover_pending_requests(&session, None)
            .await
            .expect("recover old session after respawn")
    );
    assert!(
        client.list_permissions(None).await.expect("list").is_empty(),
        "a respawn starts with no pending permissions"
    );
    let stale = client
        .reply_permission(&session, &request_id, "yes_once", None)
        .await
        .expect_err("an old-generation request cannot be answered on the new process");
    assert!(
        !stale.is_not_found(),
        "the stale request fails clearly rather than claiming success: {stale}"
    );
    assert!(stale.to_string().contains("older connection"), "{stale}");
}

/// Agent death between the liveness check and the reply's answer send must fail
/// clearly instead of reporting a card-action success. The host seam pauses
/// after removing the pending entry and before sending the answer oneshot, so
/// the death lands in that exact window deterministically.
#[tokio::test]
async fn process_death_between_liveness_check_and_reply_send_fails_clearly() {
    use std::sync::Arc;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let mut args = script_args(&[("session/request_permission", params)]);
    args.push("--session-capability".to_string());
    args.push("list".to_string());
    args.push("--die-on-method".to_string());
    args.push("session/list".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_reply_death").await;
    let pending = wait_pending(&client, 1).await;
    let request_id = pending[0].request_id.clone();

    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    {
        let slot = client.attached.lock().await;
        let host = Arc::clone(&slot.as_ref().expect("attached ACP agent").host);
        *host.permission_gate.lock().expect("permission gate") = Some((reached_tx, release_rx));
    }

    let reply = client.reply_permission(&session, &request_id, "yes_once", None);
    tokio::pin!(reply);
    tokio::select! {
        result = &mut reply => panic!("permission reply resolved before the gate: {result:?}"),
        reached = reached_rx => reached.expect("reply reached the post-liveness gate"),
    }

    let _ = client
        .list_sessions(SessionListQuery::default())
        .await
        .expect_err("the scripted agent dies on session/list");
    release_tx.send(()).expect("release the permission reply gate");

    let error = reply
        .await
        .expect_err("a reply the dead agent never received must not report success");
    assert!(
        !error.is_not_found(),
        "connection loss is a clear failure, not a benign already-resolved 404: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("not delivered")
            && (message.contains("exited")
                || message.contains("closed")
                || message.contains("connection")
                || message.contains("stdout")
                || message.contains("dropped")),
        "{message}"
    );
}

#[tokio::test]
async fn root_set_confirmation_and_agent_permission_remain_distinct() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside.txt");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let mut args = script_args(&[
        (
            "fs/write_text_file",
            json!({
                "sessionId": "{{sessionId}}",
                "path": outside.to_string_lossy(),
                "content": "rejected",
            }),
        ),
        ("session/request_permission", params),
    ]);
    args.push("--client-requests-parallel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_distinct").await;

    let pending = wait_pending(&client, 2).await;
    let host_request = pending
        .iter()
        .find(|request| request.permission.as_deref() == Some("write"))
        .expect("the root-set confirmation");
    let agent_request = pending
        .iter()
        .find(|request| request.permission.is_none())
        .expect("the agent permission request");
    assert_eq!(host_request.decision, PermissionDecision::Explicit);
    assert!(
        host_request.tool.is_none(),
        "host confirmation has no toolCall context"
    );
    assert!(
        host_request
            .patterns
            .iter()
            .any(|pattern| pattern.contains("outside.txt")),
        "{:?}",
        host_request.patterns
    );
    assert_eq!(agent_request.decision, PermissionDecision::Ordinary);
    assert!(
        agent_request.tool.is_some(),
        "agent request carries neutral tool context"
    );
    assert!(
        agent_request
            .patterns
            .iter()
            .any(|pattern| pattern == "Update config" || pattern.contains("/work/config.json")),
        "agent request targets come from its neutral context: {:?}",
        agent_request.patterns
    );

    let requests = fake.agent_requests();
    let host_wire_id = requests
        .iter()
        .find(|(method, _)| method == "fs/write_text_file")
        .map(|(_, value)| value["id"].as_str().expect("wire id").to_string())
        .expect("fs request wire id");
    let agent_wire_id = requests
        .iter()
        .find(|(method, _)| method == "session/request_permission")
        .map(|(_, value)| value["id"].as_str().expect("wire id").to_string())
        .expect("permission request wire id");

    client
        .reply_permission(&session, &host_request.request_id, "reject", None)
        .await
        .expect("reject the host confirmation");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        response_for(&responses, &host_wire_id).get("error").is_some(),
        "a rejected host callback returns a JSON-RPC error: {responses:?}"
    );
    assert!(!outside.exists(), "the rejected write must not land");

    client
        .reply_permission(&session, &agent_request.request_id, "yes_once", None)
        .await
        .expect("select an agent option");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(
        response_for(&responses, &agent_wire_id)["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "yes_once" } }),
        "{responses:?}"
    );
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

/// A permission request whose toolCall has no usable context and no recorded
/// tool call is refused with invalid params instead of offering approval for an
/// empty “执行操作” card.
#[tokio::test]
async fn permission_tool_call_without_usable_context_is_rejected() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut params = permission_params(custom_options());
    params["toolCall"] = json!({ "toolCallId": "call_empty_context" });
    let args = script_args(&[("session/request_permission", params)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_empty_context").await;

    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["error"]["code"],
        json!(-32602),
        "an empty toolCall context is invalid params: {responses:?}"
    );
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("usable context")),
        "{responses:?}"
    );
    assert!(
        client.list_permissions(None).await.expect("list").is_empty(),
        "the refused request leaves no pending permission"
    );
}

#[tokio::test]
async fn partial_permission_tool_call_merges_with_the_recorded_session_context() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let permission_request = json!({
        "method": "session/request_permission",
        "params": {
            "sessionId": "{{sessionId}}",
            "toolCall": { "toolCallId": "call_streamed" },
            "options": custom_options(),
        }
    })
    .to_string();
    let args = vec![
        "--prompt-update".to_string(),
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_streamed",
            "title": "Edit streamed file",
            "kind": "edit",
            "status": "in_progress",
            "content": [{
                "type": "diff",
                "path": "/work/streamed.json",
                "oldText": "old = true",
                "newText": "new = true",
            }],
            "locations": [{ "path": "/work/streamed.json", "line": 2 }],
        })
        .to_string(),
        "--client-request".to_string(),
        permission_request,
        "--client-request-trigger".to_string(),
        "session/set_title".to_string(),
        "--session-capability".to_string(),
        "title".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_stream_tool").await;
    wait_until("streamed tool call turn idle", || async {
        (client.session_status(&session, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
    client
        .update_session_title(&session, "trigger partial permission")
        .await
        .expect("set_title triggers the partial permission");
    let pending = wait_pending(&client, 1).await;
    let context = pending[0].tool.as_ref().expect("neutral context");
    assert_eq!(context.kind, ToolKind::Edit);
    assert_eq!(context.title.as_deref(), Some("Edit streamed file"));
    assert_eq!(
        context.locations,
        vec![ToolLocation {
            path: "/work/streamed.json".into(),
            line: Some(2),
        }]
    );
    let ToolDetail::FileEdits(edits) = &context.detail else {
        panic!(
            "partial update must keep the recorded FileEdits: {:?}",
            context.detail
        );
    };
    assert_eq!(edits[0].path, "/work/streamed.json");
    assert!(
        edits[0]
            .diff
            .as_deref()
            .is_some_and(|diff| diff.contains("+new = true")),
        "{:?}",
        edits[0].diff
    );
}

#[tokio::test]
async fn prompt_timeout_cancels_pending_permission_and_sends_session_cancel() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let mut args = script_args(&[("session/request_permission", params)]);
    args.push("--prompt-wait-for-cancel".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args)).with_timeouts(AcpTimeouts {
        request: Duration::from_millis(500),
        prompt: Duration::from_millis(300),
        cancel_grace: Duration::from_millis(500),
        auth: std::time::Duration::from_secs(5),
    });
    let session = create_session(&client, &project.to_string_lossy()).await;
    let (reached, release) = arm_permission_gate(&client).await;
    trigger(&client, &session, "msg_perm_timeout").await;
    let _ = wait_pending(&client, 1).await;
    tokio::time::timeout(Duration::from_secs(5), reached)
        .await
        .expect("timed out waiting for the permission handler gate")
        .expect("permission handler reached the gate");
    release.send(()).expect("release the permission handler gate");

    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "cancelled" } }),
        "a prompt timeout cancels its pending permission: {responses:?}"
    );
    fake.wait_for_requests("session/cancel", 1).await;
    assert_cancelled_responses_before_request(&fake, 1, "session/cancel");
}

#[tokio::test]
async fn malformed_permission_options_degrade_to_usable_options() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(json!([
        { "optionId": "yes_once", "name": "Yes", "kind": "allow_once" },
        { "optionId": "yes_once", "name": "Duplicate", "kind": "allow_always" },
        { "optionId": "   ", "name": "Blank id", "kind": "allow_once" },
        { "optionId": "future", "name": "", "kind": "future_kind" },
        { "optionId": "missing_kind", "name": "No kind" },
        { "name": "No id", "kind": "allow_once" }
    ]));
    let args = script_args(&[("session/request_permission", params)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_degrade").await;
    let pending = wait_pending(&client, 1).await;
    let options = &pending[0].options;
    let ids: Vec<_> = options.iter().map(|option| option.option_id.as_str()).collect();
    assert_eq!(ids, vec!["yes_once", "future", "missing_kind"]);
    assert_eq!(options[0].name, "Yes");
    assert_eq!(options[1].name, "future", "blank names fall back to the id");
    assert_eq!(options[0].kind, PermissionOptionKind::AllowOnce);
    assert_eq!(options[1].kind, PermissionOptionKind::RejectOnce);
    assert_eq!(options[2].kind, PermissionOptionKind::RejectOnce);
    client
        .cancel_permission(&session, &pending[0].request_id, None)
        .await
        .expect("clean up the pending request");
    fake.wait_for_client_responses(1).await;
}

#[tokio::test]
async fn empty_permission_options_are_rejected_as_invalid_params() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(json!([]));
    let args = script_args(&[("session/request_permission", params)]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_perm_empty").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["error"]["code"],
        json!(-32602),
        "an unusable option list is invalid params: {responses:?}"
    );
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn permission_ids_are_unique_across_connections_and_stale_ids_are_not_not_found() {
    let fake1 = FakeAcpAgent::new();
    let project1 = fake1.dir().join("project");
    std::fs::create_dir_all(&project1).expect("project dir");
    let params = permission_params(custom_options());
    let args = script_args(&[("session/request_permission", params.clone())]);
    let client1 = AcpClient::new(config_with_args(&fake1, &args));
    let session1 = create_session(&client1, &project1.to_string_lossy()).await;
    trigger(&client1, &session1, "msg_perm_conn1").await;
    let first_id = wait_pending(&client1, 1).await[0].request_id.clone();
    client1.detach(Duration::from_secs(2)).await;

    let fake2 = FakeAcpAgent::new();
    let project2 = fake2.dir().join("project");
    std::fs::create_dir_all(&project2).expect("project dir");
    let client2 = AcpClient::new(config_with_args(&fake2, &args));
    let session2 = create_session(&client2, &project2.to_string_lossy()).await;
    trigger(&client2, &session2, "msg_perm_conn2").await;
    let pending = wait_pending(&client2, 1).await;
    let second_id = pending[0].request_id.clone();
    assert_ne!(first_id, second_id, "a new connection must mint a fresh id");
    assert!(
        !first_id.contains('@') && !second_id.contains('@'),
        "ids stay unre-keyed"
    );

    let stale = client2
        .reply_permission(&session2, &first_id, "yes_once", None)
        .await
        .expect_err("a previous connection's request id is unanswerable");
    assert!(
        !stale.is_not_found(),
        "another connection's id is not a benign current-generation 404: {stale}"
    );
    assert!(stale.to_string().contains("older connection"), "{stale}");
    assert_eq!(wait_pending(&client2, 1).await.len(), 1);

    client2
        .reply_permission(&session2, &second_id, "yes_once", None)
        .await
        .expect("answer the current request");
    let responses = fake2.wait_for_client_responses(1).await;
    assert_eq!(
        responses[0]["result"],
        json!({ "outcome": { "outcome": "selected", "optionId": "yes_once" } }),
        "{responses:?}"
    );
    let resolved_again = client2
        .reply_permission(&session2, &second_id, "yes_once", None)
        .await
        .expect_err("the answered current-generation request is gone");
    assert!(
        resolved_again.is_not_found(),
        "a current-generation request that left the pending map is benign NotFound: {resolved_again}"
    );
    let cancel_again = client2
        .cancel_permission(&session2, &second_id, None)
        .await
        .expect_err("the answered request cannot be cancelled");
    assert!(cancel_again.is_not_found(), "{cancel_again}");
}

/// A cancelled permission whose transport delivery is already lost fails fast
/// with a clear error instead of hanging `cancel_session_permissions`.
#[tokio::test]
async fn cancel_session_permissions_fails_fast_when_transport_delivery_is_lost() {
    use std::sync::Arc;

    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;
    use super::super::transport::ResponseDelivery;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "toolCall": { "toolCallId": "call_lost_delivery", "title": "Lost delivery", "kind": "execute" },
        "options": [
            { "optionId": "yes_once", "name": "Yes", "kind": "allow_once" }
        ]
    });
    let arrival = (handler.arrival)("session/request_permission", &params);
    let (delivery, ack) = ResponseDelivery::channel();
    let response = (handler.handle)(
        json!("acp-client-lost"),
        "session/request_permission".to_string(),
        params,
        arrival,
        delivery,
    );
    let responder = tokio::spawn(async move {
        let result = response.await;
        let _ = ack.send(Err("agent stdout closed".to_string()));
        result
    });
    assert_eq!(host.list_permissions(None).len(), 1);

    let error = tokio::time::timeout(
        Duration::from_secs(1),
        host.cancel_session_permissions(&session_id),
    )
    .await
    .expect("cancel must not hang after connection loss")
    .expect_err("lost delivery must fail the cancellation");
    let message = error.to_string();
    assert!(
        message.contains("not delivered") && message.contains("stdout closed"),
        "{message}"
    );
    let result = responder
        .await
        .expect("permission handler task")
        .expect("cancelled result");
    assert_eq!(result, json!({ "outcome": { "outcome": "cancelled" } }));
}

/// The same cancellation window covers `session/close`: a permission arriving
/// while the first drain is waiting on its gated handler is answered cancelled
/// and delivered before the `session/close` frame.
#[tokio::test]
async fn permission_arriving_during_session_close_window_is_cancelled_before_close() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let first = permission_params(custom_options());
    let mut second = permission_params(custom_options());
    second["toolCall"]["toolCallId"] = json!("call_second_close");
    let mut args = script_args(&[
        ("session/request_permission", first),
        ("session/request_permission", second),
    ]);
    args.push("--client-request-trigger".to_string());
    args.push("session/set_title".to_string());
    args.push("--client-request-force-on".to_string());
    args.push("session/list".to_string());
    for capability in ["title", "close", "list"] {
        args.push("--session-capability".to_string());
        args.push(capability.to_string());
    }
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    client
        .update_session_title(&session, "Named session")
        .await
        .expect("title request triggers the first permission");
    let _ = wait_pending(&client, 1).await;

    let (reached, release) = arm_permission_gate(&client).await;
    let close = client.release_idle_session(&session);
    tokio::pin!(close);
    tokio::select! {
        result = &mut close => {
            panic!("close completed while the permission handler was still gated: {result:?}")
        }
        reached = reached => reached.expect("permission handler reached the gate"),
    }

    client
        .list_sessions(SessionListQuery::default())
        .await
        .expect("session/list triggers the second permission while the window is open");
    wait_until("second permission cancelled during close window", || async {
        (fake
            .client_responses()
            .iter()
            .filter(|response| response["result"]["outcome"]["outcome"] == json!("cancelled"))
            .count()
            == 1)
            .then_some(())
    })
    .await;
    release.send(()).expect("release the permission handler gate");
    assert!(
        close.await.expect("idle close"),
        "the idle session with pending permissions still closes"
    );

    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": { "outcome": "cancelled" } }),
            "both permissions answer cancelled: {response:?}"
        );
    }
    fake.wait_for_requests("session/close", 1).await;
    assert_cancelled_responses_before_request(&fake, 2, "session/close");
}

/// A late cancelled-response delivery failure after `session/close` already
/// succeeded must not abort close cleanup: the Session is still detached and
/// `release_idle_session` reports success.
#[tokio::test]
async fn late_cancelled_delivery_failure_after_successful_close_keeps_session_detached() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let params = permission_params(custom_options());
    let args = vec![
        "--client-request".to_string(),
        json!({ "method": "session/request_permission", "params": params }).to_string(),
        "--client-request-force-on".to_string(),
        "session/close".to_string(),
        "--die-after-response-method".to_string(),
        "session/close".to_string(),
        "--session-capability".to_string(),
        "close".to_string(),
    ];
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;

    let (reached, release) = arm_permission_gate(&client).await;
    let close = client.release_idle_session(&session);
    tokio::pin!(close);
    tokio::select! {
        result = &mut close => {
            panic!("close completed while the late permission response was still gated: {result:?}")
        }
        reached = reached => reached.expect("late permission handler reached the gate"),
    }
    let process = super::process_of(&client).await;
    wait_until("agent process exited after close response", || async {
        (!process.is_alive().await).then_some(())
    })
    .await;
    release.send(()).expect("release the late permission gate");

    assert!(
        close
            .await
            .expect("a late cancelled delivery failure must not fail a successful close"),
        "the idle session still closes"
    );
    assert_eq!(
        client.sessions.generation(&session),
        Some(0),
        "successful close detaches the session from the dead generation"
    );
}

/// A `session/request_permission` frame is stamped at transport arrival. If
/// `/stop`, timeout or close cancels the Session before the spawned handler is
/// polled/registers, the handler still answers cancelled and leaves nothing
/// pending; a later request arriving after the cancellation is not poisoned.
#[tokio::test]
async fn cancel_before_permission_handler_registration_answers_cancelled() {
    use std::sync::Arc;

    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "toolCall": {
            "toolCallId": "call_race",
            "title": "Race",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "command": "true" }
        },
        "options": [
            { "optionId": "yes_once", "name": "Yes", "kind": "allow_once" },
            { "optionId": "no", "name": "No", "kind": "reject_once" }
        ]
    });

    // Drive the real transport seam: arrival stamps synchronously when the
    // frame is received, before the spawned handler has registered anything.
    let arrival = (handler.arrival)("session/request_permission", &params);
    host.cancel_session_permissions(&session_id)
        .await
        .expect("cancel session permissions");

    let result = (handler.handle)(
        json!("acp-client-1"),
        "session/request_permission".to_string(),
        params.clone(),
        arrival,
        immediate_delivery(),
    )
    .await
    .expect("late handler answers cancelled");
    assert_eq!(result, json!({ "outcome": { "outcome": "cancelled" } }));
    assert!(
        host.list_permissions(None).is_empty(),
        "a cancelled late handler leaves no pending request"
    );

    // A later request has a newer arrival epoch and behaves normally.
    let later_arrival = (handler.arrival)("session/request_permission", &params);
    let later = (handler.handle)(
        json!("acp-client-2"),
        "session/request_permission".to_string(),
        params,
        later_arrival,
        immediate_delivery(),
    );
    tokio::pin!(later);
    tokio::select! {
        result = &mut later => panic!("later request resolved before an answer: {result:?}"),
        _ = wait_until("later permission pending", || async {
            (!host.list_permissions(None).is_empty()).then_some(())
        }) => {}
    }
    let mut pending = host.list_permissions(None);
    let request = pending.remove(0);
    host.reply_permission(&session_id, &request.request_id, "yes_once")
        .await
        .expect("answer the later request");
    let result = later.await.expect("later handler result");
    assert_eq!(
        result,
        json!({ "outcome": { "outcome": "selected", "optionId": "yes_once" } })
    );
}

/// Idle `/stop` opens and closes a cancellation window without sending
/// `session/cancel`. A permission that captured the clock while that window was
/// open is still rejected when its handler registers after the stop, while a
/// fresh permission after the window closes registers normally.
#[tokio::test]
async fn idle_stop_window_close_rejects_delayed_arrival_and_admits_fresh_one() {
    use std::sync::Arc;

    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire",
        "toolCall": {
            "toolCallId": "call_idle_stop",
            "title": "Idle stop context",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "command": "true" }
        },
        "options": [
            { "optionId": "yes_once", "name": "Yes", "kind": "allow_once" },
            { "optionId": "no", "name": "No", "kind": "reject_once" }
        ]
    });

    // The idle /stop window: begin, drain nothing, finish without session/cancel.
    let window = host.begin_cancellation_window_guard(&session_id);
    let arrival = (handler.arrival)("session/request_permission", &params);
    host.cancel_session_permissions(&session_id)
        .await
        .expect("idle stop drains no pending permissions");
    host.finish_cancellation_window(&session_id)
        .await
        .expect("idle stop closes its window");
    drop(window);
    let result = (handler.handle)(
        json!("idle-stop-delayed"),
        "session/request_permission".to_string(),
        params.clone(),
        arrival,
        immediate_delivery(),
    )
    .await
    .expect("a delayed in-window arrival answers cancelled");
    assert_eq!(result, json!({ "outcome": { "outcome": "cancelled" } }));
    assert!(
        host.list_permissions(None).is_empty(),
        "the delayed arrival is never admitted pending"
    );

    let fresh_arrival = (handler.arrival)("session/request_permission", &params);
    let fresh = (handler.handle)(
        json!("idle-stop-fresh"),
        "session/request_permission".to_string(),
        params,
        fresh_arrival,
        immediate_delivery(),
    );
    tokio::pin!(fresh);
    tokio::select! {
        result = &mut fresh => panic!("fresh request resolved before an answer: {result:?}"),
        _ = wait_until("fresh permission pending", || async {
            (!host.list_permissions(None).is_empty()).then_some(())
        }) => {}
    }
    let mut pending = host.list_permissions(None);
    let request = pending.remove(0);
    host.reply_permission(&session_id, &request.request_id, "yes_once")
        .await
        .expect("answer the fresh request");
    let result = fresh.await.expect("fresh handler result");
    assert_eq!(
        result,
        json!({ "outcome": { "outcome": "selected", "optionId": "yes_once" } })
    );
}

/// A late permission whose Session route was already detached/abandoned still
/// answers cancelled from its arrival stamp instead of failing Session lookup.
#[tokio::test]
async fn cancelled_late_permission_after_route_loss_answers_cancelled() {
    use std::sync::Arc;

    use super::super::host::{AcpHost, request_handler};
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(AcpSessionStore::new());
    let session_id = store
        .insert(
            "wire-lost".into(),
            dir.path().to_string_lossy().into_owned(),
            20,
            1_000,
        )
        .expect("insert session");
    let host = Arc::new(AcpHost::with_nonce(Arc::clone(&store), 20, "test-nonce"));
    let handler = request_handler(Arc::clone(&host));
    let params = json!({
        "sessionId": "wire-lost",
        "toolCall": { "toolCallId": "call_lost", "title": "Lost", "kind": "execute" },
        "options": [
            { "optionId": "yes_once", "name": "Yes", "kind": "allow_once" }
        ]
    });
    let arrival = (handler.arrival)("session/request_permission", &params);
    host.cancel_session_permissions(&session_id)
        .await
        .expect("cancel session permissions");
    store.mark_detached(&session_id, 20).expect("mark detached");

    let result = (handler.handle)(
        json!("acp-client-late"),
        "session/request_permission".to_string(),
        params,
        arrival,
        immediate_delivery(),
    )
    .await
    .expect("a cancelled request after route loss still answers cancelled");
    assert_eq!(result, json!({ "outcome": { "outcome": "cancelled" } }));
    assert!(host.list_permissions(None).is_empty());
}
