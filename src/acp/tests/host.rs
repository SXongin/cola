//! ACP host fs/terminal callback tests against the real fake agent over stdio
//! (#1592): Root Set resolution, confirmation decisions, terminal lifecycle.

use std::time::Duration;

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{
    CreateSessionInput, Location, PermissionDecision, PermissionOptionKind, PermissionRequest,
};
use crate::backend::{Backend, ServerLifecycle};

use super::agent::{FakeAcpAgent, config_with_args};

fn script_args(requests: &[(&str, Value)]) -> Vec<String> {
    let mut args = Vec::new();
    for (method, params) in requests {
        args.push("--client-request".to_string());
        args.push(json!({ "method": method, "params": params }).to_string());
    }
    args
}

fn session_params(extra: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("sessionId".to_string(), json!("{{sessionId}}"));
    if let Value::Object(more) = extra {
        object.extend(more);
    }
    Value::Object(object)
}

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
        .expect("create session")
        .id
}

async fn trigger(client: &AcpClient, session_id: &str, message_id: &str) {
    client
        .prompt(
            session_id,
            "trigger host callbacks",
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

async fn wait_pending(client: &AcpClient, directory: Option<&str>, count: usize) -> Vec<PermissionRequest> {
    wait_until("pending host confirmations", || async {
        let permissions = client
            .list_permissions(directory)
            .await
            .expect("list permissions");
        (permissions.len() == count).then_some(permissions)
    })
    .await
}

#[tokio::test]
async fn fs_callbacks_read_with_line_limit_and_create_missing_file_inside_root() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let hello = project.join("hello.txt");
    std::fs::write(&hello, "one\ntwo\nthree\nfour\n").expect("seed file");
    let created = project.join("created.txt");
    let args = script_args(&[
        (
            "fs/read_text_file",
            session_params(json!({
                "path": hello.to_string_lossy(),
                "line": 2,
                "limit": 2,
            })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({
                "path": created.to_string_lossy(),
                "content": "created by host",
            })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;

    trigger(&client, &session, "msg_trigger_fs").await;
    let responses = fake.wait_for_client_responses(2).await;

    assert_eq!(responses[0]["result"]["content"], json!("two\nthree"));
    assert_eq!(responses[1]["result"], json!({}));
    assert_eq!(
        std::fs::read_to_string(&created).expect("created file"),
        "created by host"
    );
    assert!(
        client
            .list_permissions(None)
            .await
            .expect("permissions")
            .is_empty()
    );
}

#[tokio::test]
async fn out_of_root_fs_write_confirms_and_rejection_returns_jsonrpc_error() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let rejected_path = outside.join("rejected.txt");
    let allowed_path = outside.join("allowed.txt");
    let args = script_args(&[
        (
            "fs/write_text_file",
            session_params(json!({
                "path": rejected_path.to_string_lossy(),
                "content": "no",
            })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({
                "path": allowed_path.to_string_lossy(),
                "content": "yes",
            })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;

    trigger(&client, &session, "msg_trigger_confirm").await;
    let pending = wait_pending(&client, None, 1).await;
    let first = &pending[0];
    assert_eq!(first.decision, PermissionDecision::Explicit);
    assert_eq!(first.session_id.as_deref(), Some(session.as_str()));
    assert_eq!(first.permission.as_deref(), Some("write"));
    assert_eq!(
        first.options.iter().map(|option| option.kind).collect::<Vec<_>>(),
        vec![PermissionOptionKind::AllowOnce, PermissionOptionKind::RejectOnce]
    );
    assert!(first.patterns[0].contains("rejected.txt"), "{first:?}");
    assert!(!rejected_path.exists(), "rejected write must not execute");

    let reject_id = first.request_id.clone();
    client
        .reply_permission(&session, &reject_id, "reject", None)
        .await
        .expect("reply reject");
    let responses = fake.wait_for_client_responses(1).await;
    let rejection = &responses[0];
    assert_eq!(rejection["id"], json!("acp-client-1"));
    let message = rejection["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("rejected"), "{rejection}");
    assert!(!rejected_path.exists(), "rejected write must not execute");

    let pending = wait_until("second host confirmation", || async {
        let permissions = client.list_permissions(None).await.expect("list");
        permissions
            .into_iter()
            .find(|request| request.request_id != reject_id)
            .map(|request| vec![request])
    })
    .await;
    let second = &pending[0];
    assert!(second.patterns[0].contains("allowed.txt"), "{second:?}");
    client
        .reply_permission(&session, &second.request_id, "once", None)
        .await
        .expect("reply allow");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(responses[1]["result"], json!({}));
    assert_eq!(
        std::fs::read_to_string(&allowed_path).expect("allowed file"),
        "yes"
    );
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    assert!(
        !fake
            .requests()
            .iter()
            .any(|(method, _)| method == "session/request_permission"),
        "host confirmation must not fabricate an agent request_permission call"
    );
}

#[tokio::test]
async fn out_of_root_fs_read_confirmation_rejection_does_not_return_content() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let secret = outside.join("secret.txt");
    std::fs::write(&secret, "outside secret").expect("secret file");
    let args = script_args(&[(
        "fs/read_text_file",
        session_params(json!({ "path": secret.to_string_lossy() })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;

    trigger(&client, &session, "msg_trigger_read").await;
    let pending = wait_pending(&client, None, 1).await;
    assert_eq!(pending[0].permission.as_deref(), Some("read"));
    client
        .reply_permission(&session, &pending[0].request_id, "reject", None)
        .await
        .expect("reply reject");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(responses[0].get("error").is_some(), "{responses:?}");
    assert!(
        !responses[0].to_string().contains("outside secret"),
        "rejected read must not leak content: {responses:?}"
    );
}

#[tokio::test]
async fn ordinary_in_root_write_executes_directly_without_confirmation() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let notes = project.join("notes.txt");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": notes.to_string_lossy(),
            "content": "ordinary",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_ordinary").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["result"], json!({}));
    assert_eq!(std::fs::read_to_string(&notes).expect("notes"), "ordinary");
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

#[tokio::test]
async fn execution_controlling_writes_confirm_even_inside_root() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let hook = project.join(".git").join("hooks").join("pre-commit");
    let editor = project.join(".vscode").join("settings.json");
    let mcp = project.join(".mcp.json");
    let args = script_args(&[
        (
            "fs/write_text_file",
            session_params(json!({ "path": hook.to_string_lossy(), "content": "#!/bin/sh\n" })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({ "path": editor.to_string_lossy(), "content": "{}" })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({ "path": mcp.to_string_lossy(), "content": "{}" })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_controlling").await;

    for (index, (path, reply)) in [
        (hook.as_path(), "reject"),
        (editor.as_path(), "reject"),
        (mcp.as_path(), "once"),
    ]
    .into_iter()
    .enumerate()
    {
        let pending = wait_pending(&client, None, 1).await;
        assert_eq!(pending[0].permission.as_deref(), Some("write"));
        assert_eq!(pending[0].decision, PermissionDecision::Explicit);
        let reason = pending[0]
            .metadata
            .as_ref()
            .and_then(|metadata| metadata["reason"].as_str())
            .unwrap_or_default();
        assert!(
            reason.contains("execution-controlling"),
            "reason must name the rule: {reason}"
        );
        assert!(
            pending[0].patterns[0].contains(path.file_name().unwrap().to_string_lossy().as_ref()),
            "{:?}",
            pending[0].patterns
        );
        client
            .reply_permission(&session, &pending[0].request_id, reply, None)
            .await
            .expect("reply confirmation");
        let responses = fake.wait_for_client_responses(index + 1).await;
        let response = &responses[index];
        if reply == "reject" {
            assert!(response.get("error").is_some(), "{response}");
            assert!(!path.exists(), "rejected `{}` must stay absent", path.display());
        } else {
            assert_eq!(response["result"], json!({}));
            assert!(path.exists(), "approved `{}` must exist", path.display());
        }
    }
}

#[tokio::test]
async fn agent_permission_request_stays_unwired_and_independent_of_host_confirmations() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[(
        "session/request_permission",
        session_params(json!({
            "toolCall": { "toolCallId": "call_1", "title": "do something" },
            "options": [],
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_agent_perm").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["error"]["code"], json!(-32601), "{responses:?}");
    assert!(client.list_permissions(None).await.expect("list").is_empty());
    assert_eq!(
        fake.agent_requests()
            .into_iter()
            .filter(|(method, _)| method == "session/request_permission")
            .count(),
        1,
        "the agent-initiated path stays distinct"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_create_output_wait_and_control_sequence_neutralization() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let marker = fake.dir().join("marker-should-not-exist");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "printf",
                "args": ["%s", format!("a; touch {}", marker.display())],
                "cwd": project.to_string_lossy(),
                "env": [{ "name": "FOO", "value": "bar" }],
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '\\033[31mred\\033[0m\\nline2'"],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/release",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_terminal").await;
    let responses = fake.wait_for_client_responses(7).await;

    let first_id = responses[0]["result"]["terminalId"]
        .as_str()
        .expect("terminal id")
        .to_string();
    assert!(!first_id.is_empty());
    assert_eq!(responses[1]["result"]["exitCode"], json!(0), "{responses:?}");
    let first_output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert!(first_output.contains("a; touch "), "{first_output:?}");
    assert!(
        !marker.exists(),
        "terminal command must spawn without a shell: {first_output:?}"
    );
    assert!(!responses[2]["result"]["truncated"].as_bool().unwrap_or(true));

    let second_output = responses[5]["result"]["output"].as_str().unwrap_or_default();
    assert_eq!(
        second_output, "red\nline2",
        "control sequences must be neutralized and newlines kept"
    );
    assert!(!second_output.contains('\u{1b}'));

    assert_eq!(responses[6]["result"], json!({}));
    let error = &responses[6];
    assert!(error.get("error").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_output_byte_limit_truncates_at_character_boundary_and_sets_truncated() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '世界abc'"],
                "cwd": project.to_string_lossy(),
                "outputByteLimit": 4,
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_limit").await;
    let responses = fake.wait_for_client_responses(3).await;
    assert_eq!(responses[2]["result"]["output"], json!("世"), "{responses:?}");
    assert_eq!(responses[2]["result"]["truncated"], json!(true));
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_kill_keeps_output_readable_and_release_invalidates_id() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf started; sleep 30"],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/kill",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/release",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let mut args = args;
    args.push("--client-request-delay-ms".to_string());
    args.push("80".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_kill").await;
    let responses = fake.wait_for_client_responses(7).await;

    let before_kill = responses[1]["result"]["output"].as_str().unwrap_or_default();
    assert!(before_kill.contains("started"), "{responses:?}");
    assert!(responses[2].get("error").is_none(), "{responses:?}");
    let wait = &responses[3]["result"];
    assert!(
        wait.get("signal").and_then(Value::as_str).is_some()
            || wait.get("exitCode").and_then(Value::as_u64).is_some(),
        "kill must settle wait_for_exit: {wait}"
    );
    let after_kill = responses[4]["result"]["output"].as_str().unwrap_or_default();
    assert!(
        after_kill.contains("started"),
        "final output stays readable: {responses:?}"
    );
    assert_eq!(responses[5]["result"], json!({}));
    assert!(
        responses[6].get("error").is_some(),
        "released id must be invalid: {responses:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_out_of_root_cwd_confirmation_rejects_and_approves() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "pwd"],
                "cwd": outside.to_string_lossy(),
            })),
        ),
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "pwd"],
                "cwd": outside.to_string_lossy(),
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_terminal_cwd").await;

    let pending = wait_pending(&client, None, 1).await;
    assert_eq!(pending[0].permission.as_deref(), Some("command"));
    assert_eq!(pending[0].decision, PermissionDecision::Explicit);
    let first_id = pending[0].request_id.clone();
    client
        .reply_permission(&session, &first_id, "reject", None)
        .await
        .expect("reject terminal cwd");
    fake.wait_for_client_responses(1).await;

    let pending = wait_until("second terminal cwd confirmation", || async {
        let permissions = client.list_permissions(None).await.expect("list");
        permissions
            .into_iter()
            .find(|request| request.request_id != first_id)
            .map(|request| vec![request])
    })
    .await;
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve terminal cwd");
    let responses = fake.wait_for_client_responses(4).await;
    assert!(responses[0].get("error").is_some(), "{responses:?}");
    assert!(
        responses[1]["result"]["terminalId"].as_str().is_some(),
        "{responses:?}"
    );
    assert_eq!(responses[2]["result"]["exitCode"], json!(0));
    let output = responses[3]["result"]["output"].as_str().unwrap_or_default();
    assert!(
        output.contains("outside"),
        "approved terminal must run in the outside cwd: {output:?}"
    );
}

#[test]
fn root_set_rules_pin_component_symlink_and_execution_controlling_paths() {
    use super::super::paths::RootSet;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("project");
    let sibling = dir.path().join("project-other");
    std::fs::create_dir_all(project.join("sub")).expect("project");
    std::fs::create_dir_all(&sibling).expect("sibling");
    std::fs::write(project.join("inside.txt"), "in").expect("inside file");
    std::fs::write(sibling.join("outside.txt"), "out").expect("sibling file");
    let roots = RootSet::new(&project.to_string_lossy(), &[]).expect("root set");

    let inside = roots.resolve("inside.txt").expect("inside resolve");
    assert!(inside.in_root, "{inside:?}");
    let sibling_file = roots
        .resolve(&sibling.join("outside.txt").to_string_lossy())
        .expect("sibling");
    assert!(
        !sibling_file.in_root,
        "component boundary must not prefix-match: {sibling_file:?}"
    );
    let dotdot = roots.resolve("sub/../inside.txt").expect("existing .. resolves");
    assert!(dotdot.in_root);
    assert!(dotdot.path.ends_with("inside.txt"));
    assert!(
        roots.resolve("missing/../escape.txt").is_err(),
        "`..` in a not-yet-existing tail must fail closed"
    );

    let ordinary = roots.resolve("notes.txt").expect("ordinary");
    assert!(!roots.is_execution_controlling(&ordinary.path));
    for relative in [
        ".git/hooks/pre-commit",
        ".githooks/pre-push",
        ".vscode/settings.json",
        ".claude/settings.json",
        ".mcp.json",
        ".cursor/mcp.json",
        ".github/workflows/ci.yml",
    ] {
        let path = roots.resolve(relative);
        // Missing-leaf resolution still fails on nested `..` only, not on missing files.
        let resolved = path.expect("controlling path resolves");
        assert!(
            roots.is_execution_controlling(&resolved.path),
            "`{relative}` must require confirmation"
        );
    }
    assert!(!roots.is_execution_controlling(&project.join("src").join("main.rs")));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = project.join("escape-link");
        symlink(sibling.join("outside.txt"), &link).expect("file symlink");
        let escaped = roots.resolve(&link.to_string_lossy()).expect("symlink resolve");
        assert!(
            !escaped.in_root,
            "symlink escaping the root must be out of root: {escaped:?}"
        );
        assert!(escaped.path.ends_with("outside.txt"));

        let dir_link = project.join("escape-dir");
        symlink(&sibling, &dir_link).expect("dir symlink");
        let through_dir = roots
            .resolve(&dir_link.join("outside.txt").to_string_lossy())
            .expect("dir symlink resolve");
        assert!(!through_dir.in_root, "{through_dir:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_release_reaps_a_running_child_and_rejects_later_use() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "echo $$; exec sleep 30"],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/release",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    args.push("--client-request-delay-ms".to_string());
    args.push("80".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_release").await;
    let responses = fake.wait_for_client_responses(4).await;
    let output = responses[1]["result"]["output"].as_str().unwrap_or_default();
    let pid: i32 = output.trim().parse().expect("child pid in output");
    assert_eq!(responses[2]["result"], json!({}));
    super::wait_pid_gone(pid).await;
    assert!(responses[3].get("error").is_some(), "{responses:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_shutdown_on_detach_reaps_running_child() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "echo $$; exec sleep 30"],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/output",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    args.push("--client-request-delay-ms".to_string());
    args.push("80".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_detach").await;
    let responses = fake.wait_for_client_responses(2).await;
    let output = responses[1]["result"]["output"].as_str().unwrap_or_default();
    let pid: i32 = output.trim().parse().expect("child pid in output");
    client.detach(Duration::from_secs(2)).await;
    super::wait_pid_gone(pid).await;
}
