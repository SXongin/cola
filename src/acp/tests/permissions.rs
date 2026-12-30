//! ACP `session/request_permission` wire and Backend tests (#1594): ordered
//! agent options, neutral tool-call context, selected/cancelled outcomes,
//! process death and connection-scoped recovery.

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{
    CreateSessionInput, Location, PermissionDecision, PermissionOptionKind, SessionListQuery,
};
use crate::backend::{Backend, PendingRequestRecovery, ToolDetail, ToolKind, ToolLocation};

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

fn response_for<'a>(responses: &'a [Value], request_id: &str) -> &'a Value {
    responses
        .iter()
        .find(|response| response["id"] == json!(request_id))
        .unwrap_or_else(|| panic!("no client response for {request_id}: {responses:?}"))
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
            json!({ "outcome": "selected", "optionId": option_id }),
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
        json!({ "outcome": "cancelled" }),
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

    client.interrupt(&session).await.expect("cancel the session");

    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": "cancelled" }),
            "{response:?}"
        );
        assert!(response["result"].get("optionId").is_none(), "{response:?}");
    }
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    fake.wait_for_requests("session/cancel", 1).await;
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

    assert!(
        client.release_idle_session(&session).await.expect("idle close"),
        "the idle session with pending permissions still closes"
    );
    let responses = fake.wait_for_client_responses(2).await;
    for response in &responses {
        assert_eq!(
            response["result"],
            json!({ "outcome": "cancelled" }),
            "{response:?}"
        );
    }
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    fake.wait_for_requests("session/close", 1).await;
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
        json!({ "outcome": "selected", "optionId": "yes_once" }),
        "{responses:?}"
    );
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}
