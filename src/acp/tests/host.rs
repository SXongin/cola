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
use super::wait_until;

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
async fn fs_write_missing_parent_fails_closed_without_creating_directories() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let missing_parent = project.join("nested");
    let target = missing_parent.join("deep").join("created.txt");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": target.to_string_lossy(),
            "content": "should not write",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_missing_parent").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a missing parent must fail closed: {responses:?}"
    );
    assert!(
        !missing_parent.exists(),
        "no missing parent directory may be created"
    );
}

#[cfg(unix)]
#[test]
fn safe_write_missing_parent_creates_no_directory_even_with_symlink() {
    use std::os::unix::fs::symlink;

    use super::super::safe_fs::write_file_verified;

    let dir = tempfile::tempdir().expect("temp dir");
    let anchor = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = anchor.parent().expect("parent").join("outside");
    std::fs::create_dir_all(&anchor).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");

    let target = anchor.join("nested").join("deep").join("created.txt");
    write_file_verified(&anchor, &target, "no").expect_err("missing parent must fail");
    assert!(!anchor.join("nested").exists(), "no directory side effect");

    symlink(&outside, anchor.join("nested")).expect("swap nested to symlink");
    write_file_verified(&anchor, &target, "no").expect_err("symlinked missing parent must fail closed");
    assert!(
        !outside.join("deep").exists(),
        "no directory may be created outside through the swapped parent"
    );
}

#[tokio::test]
async fn fs_read_with_line_limit_does_not_decode_skipped_tail() {
    use std::io::Write;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let file = project.join("stream.txt");
    let mut handle = std::fs::File::create(&file).expect("create stream file");
    handle.write_all(b"first\n").expect("first line");
    handle
        .write_all(&vec![0xff; 256 * 1024])
        .expect("invalid skipped tail");
    drop(handle);
    let args = script_args(&[(
        "fs/read_text_file",
        session_params(json!({
            "path": file.to_string_lossy(),
            "line": 1,
            "limit": 1,
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_stream_read").await;
    let responses = fake.wait_for_client_responses(1).await;
    assert_eq!(responses[0]["result"]["content"], json!("first"), "{responses:?}");
}

#[test]
fn safe_read_line_range_matches_file_slice_semantics() {
    use super::super::safe_fs::read_file_verified;

    let dir = tempfile::tempdir().expect("temp dir");
    let anchor = std::fs::canonicalize(dir.path()).expect("canonical temp");
    let file = anchor.join("semantics.txt");
    std::fs::write(&file, "a\nb\nc\n").expect("semantics file");
    let read = |line, limit| read_file_verified(&anchor, &file, line, limit).expect("read range");
    assert_eq!(read(None, None), "a\nb\nc\n");
    assert_eq!(read(Some(1), Some(1)), "a");
    assert_eq!(read(Some(2), Some(2)), "b\nc");
    assert_eq!(read(Some(2), None), "b\nc\n");
    assert_eq!(read(Some(4), Some(1)), "");
    assert_eq!(read(Some(1), Some(0)), "");

    let no_trailing = anchor.join("no-trailing.txt");
    std::fs::write(&no_trailing, "x\ny").expect("no trailing file");
    assert_eq!(
        read_file_verified(&anchor, &no_trailing, Some(2), Some(1)).expect("second line"),
        "y"
    );
    assert_eq!(
        read_file_verified(&anchor, &no_trailing, None, None).expect("whole file"),
        "x\ny"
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
    let nested_git_config = project.join("packages").join("lib").join(".git").join("config");
    let editor = project.join(".vscode").join("settings.json");
    let mcp = project.join(".mcp.json");
    std::fs::create_dir_all(nested_git_config.parent().expect("nested git dir")).expect("nested git dir");
    let args = script_args(&[
        (
            "fs/write_text_file",
            session_params(json!({ "path": hook.to_string_lossy(), "content": "#!/bin/sh\n" })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({
                "path": nested_git_config.to_string_lossy(),
                "content": "[core]\n\thooksPath = /tmp/hooks\n",
            })),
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
        (nested_git_config.as_path(), "reject"),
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

#[cfg(unix)]
#[tokio::test]
async fn terminal_control_enforces_session_ownership() {
    use std::sync::Arc;

    use super::super::host::AcpHost;
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let store = Arc::new(AcpSessionStore::new());
    let cwd = project.to_string_lossy().into_owned();
    store
        .insert("session-a".to_string(), cwd.clone(), 20, 1)
        .expect("session a");
    store
        .insert("session-b".to_string(), cwd.clone(), 20, 2)
        .expect("session b");
    let host = Arc::new(AcpHost::new(store, 20));

    let created = host
        .handle_request(
            "terminal/create",
            json!({
                "sessionId": "session-a",
                "command": "sh",
                "args": ["-c", "printf secret; exec sleep 30"],
                "cwd": cwd,
            }),
        )
        .await
        .expect("create terminal for session a");
    let terminal_id = created["terminalId"].as_str().expect("terminal id").to_string();

    let output_params = |session: &str| {
        json!({
            "sessionId": session,
            "terminalId": terminal_id,
        })
    };
    for method in [
        "terminal/output",
        "terminal/wait_for_exit",
        "terminal/kill",
        "terminal/release",
    ] {
        let error = host
            .handle_request(method, output_params("session-b"))
            .await
            .expect_err("session b must not control session a's terminal");
        assert!(
            error.message.contains("unknown terminal id"),
            "{method}: {error:?}"
        );
    }

    let pending_host = Arc::clone(&host);
    let output = wait_until("session a terminal output", || {
        let host = Arc::clone(&pending_host);
        let params = output_params("session-a");
        async move {
            let value = host.handle_request("terminal/output", params).await.ok()?;
            let text = value["output"].as_str()?;
            text.contains("secret").then_some(value)
        }
    })
    .await;
    assert!(output["output"].as_str().unwrap_or_default().contains("secret"));

    host.handle_request("terminal/kill", output_params("session-a"))
        .await
        .expect("session a can kill its terminal");
    let exited = host
        .handle_request("terminal/wait_for_exit", output_params("session-a"))
        .await
        .expect("session a wait_for_exit");
    assert!(
        exited.get("exitCode").and_then(Value::as_u64).is_some()
            || exited.get("signal").and_then(Value::as_str).is_some(),
        "{exited}"
    );
    let after_kill = host
        .handle_request("terminal/output", output_params("session-a"))
        .await
        .expect("session a output after kill");
    assert!(
        after_kill["output"]
            .as_str()
            .unwrap_or_default()
            .contains("secret")
    );
    host.handle_request("terminal/release", output_params("session-a"))
        .await
        .expect("session a can release its terminal");
    assert!(
        host.handle_request("terminal/output", output_params("session-a"))
            .await
            .is_err(),
        "released terminal id is invalid"
    );
}

#[tokio::test]
async fn git_worktree_pointer_file_write_confirms_inside_root() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let git_file = project.join(".git");
    let original = "gitdir: /tmp/original-git-dir\n";
    std::fs::write(&git_file, original).expect("worktree .git pointer");
    let args = script_args(&[
        (
            "fs/write_text_file",
            session_params(json!({
                "path": git_file.to_string_lossy(),
                "content": "changed-1",
            })),
        ),
        (
            "fs/write_text_file",
            session_params(json!({
                "path": git_file.to_string_lossy(),
                "content": "changed-2",
            })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_git_file").await;

    let pending = wait_pending(&client, None, 1).await;
    assert_eq!(pending[0].permission.as_deref(), Some("write"));
    assert_eq!(pending[0].decision, PermissionDecision::Explicit);
    let reason = pending[0]
        .metadata
        .as_ref()
        .and_then(|metadata| metadata["reason"].as_str())
        .unwrap_or_default();
    assert!(reason.contains("execution-controlling"), "{reason}");
    client
        .reply_permission(&session, &pending[0].request_id, "reject", None)
        .await
        .expect("reject .git write");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(responses[0].get("error").is_some(), "{responses:?}");
    assert_eq!(
        std::fs::read_to_string(&git_file).expect(".git unchanged"),
        original
    );

    let pending = wait_until("second .git confirmation", || async {
        let permissions = client.list_permissions(None).await.expect("list");
        (!permissions.is_empty()).then_some(permissions)
    })
    .await;
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve .git write");
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(responses[1]["result"], json!({}));
    assert_eq!(
        std::fs::read_to_string(&git_file).expect(".git written"),
        "changed-2"
    );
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
async fn terminal_create_spawns_without_shell_and_returns_output() {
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
    trigger(&client, &session, "msg_trigger_terminal").await;
    let responses = fake.wait_for_client_responses(3).await;

    assert!(responses[0]["result"]["terminalId"].as_str().is_some());
    assert_eq!(responses[1]["result"]["exitCode"], json!(0), "{responses:?}");
    let output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert!(output.contains("a; touch "), "{output:?}");
    assert!(
        !marker.exists(),
        "terminal command must spawn without a shell: {output:?}"
    );
    assert!(!responses[2]["result"]["truncated"].as_bool().unwrap_or(true));
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_create_applies_object_shaped_env() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '%s' \"$FOO\""],
                "cwd": project.to_string_lossy(),
                "env": { "FOO": "bar" },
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
    trigger(&client, &session, "msg_trigger_env_object").await;
    let responses = fake.wait_for_client_responses(3).await;
    let output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert_eq!(output, "bar");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_create_applies_array_shaped_env() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '%s' \"$FOO\""],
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
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_env_array").await;
    let responses = fake.wait_for_client_responses(3).await;
    let output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert_eq!(output, "bar");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_create_defaults_cwd_to_session_root() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let canonical = std::fs::canonicalize(&project).expect("canonical project");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '%s' \"$PWD\""],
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
    trigger(&client, &session, "msg_trigger_cwd").await;
    let responses = fake.wait_for_client_responses(3).await;
    let output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert_eq!(output, canonical.display().to_string());
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_output_neutralizes_control_sequences_and_keeps_newlines() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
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
    trigger(&client, &session, "msg_trigger_control").await;
    let responses = fake.wait_for_client_responses(4).await;
    let output = responses[2]["result"]["output"].as_str().unwrap_or_default();
    assert_eq!(
        output, "red\nline2",
        "control sequences must be neutralized and newlines kept"
    );
    assert!(!output.contains('\u{1b}'));
    assert_eq!(responses[3]["result"], json!({}));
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
    assert_eq!(responses[2]["result"]["output"], json!("abc"), "{responses:?}");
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

#[cfg(unix)]
#[tokio::test]
async fn terminal_wait_for_exit_returns_for_already_exited_child() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let mut args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "exit 7"],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    args.push("--client-request-delay-ms".to_string());
    args.push("120".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_fast_exit").await;
    let responses = fake.wait_for_client_responses(2).await;
    assert_eq!(responses[1]["result"]["exitCode"], json!(7), "{responses:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_control_works_after_session_cwd_is_removed() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let removable = project.join("removable");
    std::fs::create_dir_all(&removable).expect("removable project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", format!("rm -rf '{}'; exec sleep 30", removable.display())],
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
            "terminal/release",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let mut args = args;
    args.push("--client-request-delay-ms".to_string());
    args.push("80".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &removable.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_removed_cwd").await;
    let responses = fake.wait_for_client_responses(5).await;
    assert!(
        !removable.exists(),
        "the terminal command removed the session cwd"
    );
    for (index, response) in responses.iter().enumerate() {
        assert!(
            response.get("error").is_none(),
            "terminal control response {index} failed after cwd removal: {response}"
        );
    }
    assert_eq!(responses[2]["result"], json!({}));
    assert_eq!(responses[4]["result"], json!({}));
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_release_kills_descendants_after_leader_exits() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let pid_file = fake.dir().join("background.pid");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", format!("sleep 30 & echo $! > '{}'; exit 0", pid_file.display())],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/wait_for_exit",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
        (
            "terminal/release",
            session_params(json!({ "terminalId": "{{last.terminalId}}" })),
        ),
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_group_cleanup").await;
    let responses = fake.wait_for_client_responses(3).await;
    assert_eq!(responses[1]["result"]["exitCode"], json!(0), "{responses:?}");
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("background pid file")
        .trim()
        .parse()
        .expect("background pid");
    assert_eq!(responses[2]["result"], json!({}));
    super::wait_pid_gone(pid).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn terminal_exited_leader_holds_pgid_until_release() {
    use std::sync::Arc;

    use super::super::host::AcpHost;
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let cwd = project.to_string_lossy().into_owned();
    let store = Arc::new(AcpSessionStore::new());
    store
        .insert("session-a".to_string(), cwd.clone(), 20, 1)
        .expect("session");
    let host = Arc::new(AcpHost::new(store, 20));
    let created = host
        .handle_request(
            "terminal/create",
            json!({
                "sessionId": "session-a",
                "command": "sh",
                "args": ["-c", "echo $$; exit 0"],
                "cwd": cwd,
            }),
        )
        .await
        .expect("create terminal");
    let terminal_id = created["terminalId"].as_str().expect("terminal id").to_string();
    let params = || {
        json!({
            "sessionId": "session-a",
            "terminalId": terminal_id,
        })
    };
    let exited = host
        .handle_request("terminal/wait_for_exit", params())
        .await
        .expect("terminal wait_for_exit");
    assert_eq!(exited["exitCode"], json!(0), "{exited}");
    let output = host
        .handle_request("terminal/output", params())
        .await
        .expect("terminal output");
    let pid: i32 = output["output"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .parse()
        .expect("leader pid");
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("leader stays waitable");
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next());
    assert_eq!(
        state,
        Some("Z"),
        "exited leader must stay unreaped until release: {stat}"
    );
    host.handle_request("terminal/release", params())
        .await
        .expect("terminal release");
    super::wait_pid_gone(pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_agent_process_death_reaps_running_child() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let pid_file = fake.dir().join("agent-death.pid");
    let mut args = script_args(&[(
        "terminal/create",
        session_params(json!({
            "command": "sh",
            "args": ["-c", format!("echo $$ > '{}'; exec sleep 30", pid_file.display())],
            "cwd": project.to_string_lossy(),
        })),
    )]);
    args.push("--die-after-client-responses".to_string());
    args.push("1".to_string());
    args.push("--die-after-client-responses-delay-ms".to_string());
    args.push("150".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_agent_death").await;
    fake.wait_for_client_responses(1).await;
    wait_until("terminal child pid file", || async {
        std::fs::read_to_string(&pid_file)
            .ok()
            .map(|text| text.trim().to_string())
    })
    .await;
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("pid file")
        .trim()
        .parse()
        .expect("child pid");
    super::wait_pid_gone(pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn confirmed_path_changed_by_symlink_swap_fails_closed() {
    use std::os::unix::fs::symlink;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let first = outside.join("first.txt");
    let second = outside.join("second.txt");
    std::fs::write(&first, "first").expect("first");
    std::fs::write(&second, "second").expect("second");
    let link = project.join("swap-link");
    symlink(&first, &link).expect("first symlink");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": link.to_string_lossy(),
            "content": "changed",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_swap").await;
    let pending = wait_pending(&client, None, 1).await;
    std::fs::remove_file(&link).expect("remove first symlink");
    symlink(&second, &link).expect("second symlink");
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve confirmation");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a path changed after confirmation must fail closed: {responses:?}"
    );
    assert_eq!(std::fs::read_to_string(&first).expect("first unchanged"), "first");
    assert_eq!(
        std::fs::read_to_string(&second).expect("second unchanged"),
        "second"
    );
}

#[tokio::test]
async fn reply_permission_requires_an_offered_option_and_the_owning_session() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let path = outside.join("file.txt");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": path.to_string_lossy(),
            "content": "content",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_reply").await;
    let pending = wait_pending(&client, None, 1).await;
    let request_id = pending[0].request_id.clone();

    let empty_session = client
        .reply_permission("", &request_id, "once", None)
        .await
        .expect_err("an empty session id must not answer a session-owned confirmation");
    assert!(empty_session.is_not_found(), "{empty_session}");
    let alias = client
        .reply_permission(&session, &request_id, "always", None)
        .await
        .expect_err("unoffered option alias must not answer");
    assert!(alias.to_string().contains("unknown permission reply"), "{alias}");
    assert_eq!(client.list_permissions(None).await.expect("list").len(), 1);

    client
        .reply_permission(&session, &request_id, "reject", None)
        .await
        .expect("offered reject option answers");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(responses[0].get("error").is_some(), "{responses:?}");
    assert!(client.list_permissions(None).await.expect("list").is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_output_neutralizes_escape_payload_across_newlines() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '\\033]0;title\\nsecret\\007ok'"],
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
    ]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_osc_newline").await;
    let responses = fake.wait_for_client_responses(3).await;
    assert_eq!(
        responses[2]["result"]["output"],
        json!("ok"),
        "an escape payload spanning a newline must not leak: {responses:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_split_multibyte_output_stays_valid_utf8() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", "printf '\\344\\270'; sleep 0.2; printf '\\226'"],
                "cwd": project.to_string_lossy(),
                "outputByteLimit": 1,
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
                "args": ["-c", "printf '\\344\\270'; sleep 0.2; printf '\\226abc'"],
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
    trigger(&client, &session, "msg_trigger_split_utf8").await;
    let responses = fake.wait_for_client_responses(6).await;
    assert_eq!(responses[2]["result"]["output"], json!(""), "{responses:?}");
    assert_eq!(responses[2]["result"]["truncated"], json!(true));
    assert!(
        !responses[2].to_string().contains('\u{fffd}'),
        "a split multibyte character must not emit U+FFFD: {responses:?}"
    );
    assert_eq!(responses[5]["result"]["output"], json!("abc"), "{responses:?}");
    assert_eq!(responses[5]["result"]["truncated"], json!(true));
    assert!(!responses[5].to_string().contains('\u{fffd}'), "{responses:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_shutdown_is_cancellation_safe_with_multiple_entries() {
    use super::super::terminal::{HostTerminals, TerminalCreate};

    let dir = tempfile::tempdir().expect("temp dir");
    let cwd = std::fs::canonicalize(dir.path()).expect("canonical temp dir");
    let terminals = HostTerminals::new(77);
    let mut pid_files = Vec::new();
    for index in 0..4 {
        let pid_file = dir.path().join(format!("child-{index}.pid"));
        terminals
            .spawn(TerminalCreate {
                owner: "test-session".to_string(),
                anchor: cwd.clone(),
                command: "sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    format!("echo $$ > '{}'; exec sleep 30", pid_file.display()),
                ],
                env: Vec::new(),
                cwd: cwd.clone(),
                output_byte_limit: None,
            })
            .expect("spawn terminal");
        pid_files.push(pid_file);
    }
    let mut pids = Vec::new();
    for pid_file in &pid_files {
        let pid = wait_until("child pid file", || async {
            let text = std::fs::read_to_string(pid_file).ok()?;
            text.trim().parse::<i32>().ok()
        })
        .await;
        pids.push(pid);
    }
    {
        let shutdown = terminals.shutdown_all();
        tokio::pin!(shutdown);
        let _ = tokio::time::timeout(Duration::from_millis(2), &mut shutdown).await;
    }
    terminals.shutdown_all().await;
    for pid in pids {
        super::wait_pid_gone(pid).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_cwd_changed_after_confirmation_fails_closed() {
    use std::os::unix::fs::symlink;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let first = fake.dir().join("first");
    let second = fake.dir().join("second");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&first).expect("first dir");
    std::fs::create_dir_all(&second).expect("second dir");
    let link = project.join("cwd-link");
    symlink(&first, &link).expect("first symlink");
    let args = script_args(&[(
        "terminal/create",
        session_params(json!({
            "command": "sh",
            "args": ["-c", "pwd"],
            "cwd": link.to_string_lossy(),
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_cwd_swap").await;
    let pending = wait_pending(&client, None, 1).await;
    std::fs::remove_file(&link).expect("remove first symlink");
    symlink(&second, &link).expect("second symlink");
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve cwd confirmation");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a cwd changed after confirmation must fail closed: {responses:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn list_permissions_matches_a_symlinked_session_directory_spelling() {
    use std::os::unix::fs::symlink;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let link = fake.dir().join("project-link");
    symlink(&project, &link).expect("project symlink");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": outside.join("file.txt").to_string_lossy(),
            "content": "content",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_symlink_dir").await;
    wait_pending(&client, None, 1).await;
    let linked = client
        .list_permissions(Some(&link.to_string_lossy()))
        .await
        .expect("list through symlink spelling");
    assert_eq!(linked.len(), 1, "symlink spelling must match the session cwd");
}

#[cfg(unix)]
#[tokio::test]
async fn detach_overlapping_agent_death_reaps_all_terminals() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let pid_a = fake.dir().join("overlap-a.pid");
    let pid_b = fake.dir().join("overlap-b.pid");
    let mut args = script_args(&[
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", format!("echo $$ > '{}'; exec sleep 30", pid_a.display())],
                "cwd": project.to_string_lossy(),
            })),
        ),
        (
            "terminal/create",
            session_params(json!({
                "command": "sh",
                "args": ["-c", format!("echo $$ > '{}'; exec sleep 30", pid_b.display())],
                "cwd": project.to_string_lossy(),
            })),
        ),
    ]);
    args.push("--die-after-client-responses".to_string());
    args.push("2".to_string());
    args.push("--die-after-client-responses-delay-ms".to_string());
    args.push("150".to_string());
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_overlap").await;
    fake.wait_for_client_responses(2).await;
    let agent_pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    super::wait_pid_gone(agent_pid).await;
    client.detach(Duration::from_secs(2)).await;
    for pid_file in [pid_a, pid_b] {
        let text = wait_until("terminal child pid file", || async {
            std::fs::read_to_string(&pid_file).ok()
        })
        .await;
        let pid: i32 = text.trim().parse().expect("child pid");
        super::wait_pid_gone(pid).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn execution_controlling_write_parent_swapped_to_symlink_fails_closed() {
    use std::os::unix::fs::symlink;

    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    let claude = project.join(".claude");
    std::fs::create_dir_all(&claude).expect("claude dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let settings = claude.join("settings.json");
    let outside_settings = outside.join("settings.json");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": settings.to_string_lossy(),
            "content": "outside write",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_controlling_swap").await;
    let pending = wait_pending(&client, None, 1).await;
    std::fs::remove_dir(&claude).expect("remove claude dir");
    symlink(&outside, &claude).expect("swap claude to symlink");
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve confirmation");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a swapped execution-controlling parent must fail closed: {responses:?}"
    );
    assert!(
        !outside_settings.exists(),
        "the approved write must not escape through the swapped symlink"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn execution_controlling_write_parent_renamed_outside_root_fails_closed() {
    let fake = FakeAcpAgent::new();
    let project = fake.dir().join("project");
    let outside = fake.dir().join("outside");
    let claude = project.join(".claude");
    std::fs::create_dir_all(&claude).expect("claude dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let settings = claude.join("settings.json");
    let original = "original-inside";
    std::fs::write(&settings, original).expect("inside settings");
    let args = script_args(&[(
        "fs/write_text_file",
        session_params(json!({
            "path": settings.to_string_lossy(),
            "content": "escaped write",
        })),
    )]);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let session = create_session(&client, &project.to_string_lossy()).await;
    trigger(&client, &session, "msg_trigger_rename_parent").await;
    let pending = wait_pending(&client, None, 1).await;
    let moved = outside.join("moved-claude");
    std::fs::rename(&claude, &moved).expect("rename parent outside root");
    client
        .reply_permission(&session, &pending[0].request_id, "once", None)
        .await
        .expect("approve confirmation");
    let responses = fake.wait_for_client_responses(1).await;
    assert!(
        responses[0].get("error").is_some(),
        "a parent moved outside the root must fail closed: {responses:?}"
    );
    assert_eq!(
        std::fs::read_to_string(moved.join("settings.json")).expect("moved file unchanged"),
        original
    );
}

#[cfg(unix)]
#[test]
fn safe_open_rejects_parent_swaps_for_read_and_write() {
    use std::os::unix::fs::symlink;

    use super::super::safe_fs::{read_file_verified, write_file_verified};

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(project.join("sub")).expect("project sub");
    std::fs::create_dir_all(project.join(".claude")).expect("claude dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(project.join("sub").join("secret.txt"), "inside").expect("inside file");
    std::fs::write(outside.join("secret.txt"), "outside-secret").expect("outside file");

    let read_target = project.join("sub").join("secret.txt");
    std::fs::remove_file(&read_target).expect("remove inside file");
    std::fs::remove_dir(project.join("sub")).expect("remove sub");
    symlink(&outside, project.join("sub")).expect("swap sub to symlink");
    let error = read_file_verified(&project, &read_target, None, None)
        .expect_err("read must refuse a swapped parent");
    assert!(
        error.contains("cannot open directory") || error.contains("could not open"),
        "{error}"
    );

    let write_target = project.join(".claude").join("settings.json");
    std::fs::remove_dir(project.join(".claude")).expect("remove claude");
    symlink(&outside, project.join(".claude")).expect("swap claude to symlink");
    write_file_verified(&project, &write_target, "escape").expect_err("write must refuse a swapped parent");
    assert!(
        !outside.join("settings.json").exists(),
        "no write may escape through a swapped parent"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn safe_open_rejects_hard_links_to_outside_file() {
    use super::super::safe_fs::{read_file_verified, write_file_verified};

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let victim = outside.join("victim.txt");
    std::fs::write(&victim, "keep").expect("victim");
    let link = project.join("linked.txt");
    std::fs::hard_link(&victim, &link).expect("hard link");
    let read_error = read_file_verified(&project, &link, None, None).expect_err("hard link read must fail");
    assert!(read_error.contains("hard link"), "{read_error}");
    let write_error = write_file_verified(&project, &link, "changed").expect_err("hard link write must fail");
    assert!(write_error.contains("hard link"), "{write_error}");
    assert_eq!(
        std::fs::read_to_string(&victim).expect("victim unchanged"),
        "keep"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn safe_open_rejects_file_moved_outside_after_open() {
    use super::super::safe_fs::verify_open_file;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = project.parent().expect("parent").join("outside-moved");
    let parent = project.join("sub");
    std::fs::create_dir_all(&parent).expect("project sub");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let target = parent.join("secret.txt");
    std::fs::write(&target, "inside").expect("inside file");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .expect("open target");
    std::fs::rename(&parent, outside.join("sub")).expect("move parent outside root");
    let error = verify_open_file(&project, &target, &file, true)
        .expect_err("a file moved outside the root after open must fail closed");
    assert!(
        error.contains("no longer inside the root set") || error.contains("changed after open"),
        "{error}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verified_terminal_dir_uses_opened_inode_after_path_swap() {
    use std::os::unix::fs::symlink;

    use super::super::safe_fs::VerifiedDir;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let work = project.join("work");
    let moved = project.join("moved");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(&work).expect("work dir");
    std::fs::create_dir_all(&outside).expect("outside dir");

    let verified = VerifiedDir::open(&project, &work).expect("open verified cwd");
    std::fs::rename(&work, &moved).expect("move work");
    symlink(&outside, &work).expect("swap work to symlink");

    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", "pwd"]);
    verified.configure_command(&mut command).expect("configure cwd");
    let output = command.output().await.expect("run pwd");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        moved.to_string_lossy(),
        "the child must start in the opened directory, not the swapped path"
    );
    assert!(
        VerifiedDir::open(&project, &work).is_err(),
        "a symlinked cwd path must fail closed"
    );
}

#[cfg(windows)]
#[test]
fn windows_safe_open_rejects_hard_links_to_outside_file() {
    use super::super::safe_fs::{read_file_verified, write_file_verified};

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let victim = outside.join("victim.txt");
    std::fs::write(&victim, "keep").expect("victim");
    let link = project.join("linked.txt");
    std::fs::hard_link(&victim, &link).expect("hard link");
    let read_error = read_file_verified(&project, &link, None, None).expect_err("hard link read must fail");
    assert!(read_error.contains("hard link"), "{read_error}");
    let write_error = write_file_verified(&project, &link, "changed").expect_err("hard link write must fail");
    assert!(write_error.contains("hard link"), "{write_error}");
    assert_eq!(
        std::fs::read_to_string(&victim).expect("victim unchanged"),
        "keep"
    );
}

#[cfg(windows)]
#[test]
fn windows_safe_open_rejects_parent_and_leaf_reparse_points() {
    use std::os::windows::fs::{symlink_dir, symlink_file};

    use super::super::safe_fs::{read_file_verified, write_file_verified};

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(project.join("sub")).expect("project sub");
    std::fs::create_dir_all(project.join(".claude")).expect("claude dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(project.join("sub").join("secret.txt"), "inside").expect("inside file");
    std::fs::write(outside.join("secret.txt"), "outside-secret").expect("outside file");
    std::fs::write(outside.join("victim.txt"), "keep").expect("outside victim");

    let read_target = project.join("sub").join("secret.txt");
    std::fs::remove_file(&read_target).expect("remove inside file");
    std::fs::remove_dir(project.join("sub")).expect("remove sub");
    if symlink_dir(&outside, project.join("sub")).is_err() {
        return;
    }
    read_file_verified(&project, &read_target, None, None).expect_err("read must reject a reparse parent");

    let write_target = project.join(".claude").join("settings.json");
    std::fs::remove_dir(project.join(".claude")).expect("remove claude");
    symlink_dir(&outside, project.join(".claude")).expect("swap claude to reparse");
    write_file_verified(&project, &write_target, "escape").expect_err("write must reject a reparse parent");
    assert!(!outside.join("settings.json").exists());

    let leaf = project.join("leaf.txt");
    symlink_file(outside.join("victim.txt"), &leaf).expect("leaf reparse");
    write_file_verified(&project, &leaf, "escape").expect_err("write must reject a reparse leaf");
    assert_eq!(
        std::fs::read_to_string(outside.join("victim.txt")).expect("victim unchanged"),
        "keep"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn windows_verified_terminal_dir_pins_directory_handles() {
    use std::os::windows::fs::symlink_dir;

    use super::super::safe_fs::VerifiedDir;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = std::fs::canonicalize(dir.path())
        .expect("canonical temp")
        .join("project");
    let work = project.join("work");
    let moved = project.join("moved");
    let outside = project.parent().expect("parent").join("outside");
    std::fs::create_dir_all(&work).expect("work dir");
    std::fs::create_dir_all(&outside).expect("outside dir");

    let verified = VerifiedDir::open(&project, &work).expect("open verified cwd");
    assert!(
        std::fs::rename(&work, &moved).is_err(),
        "held no-delete directory handles must block a rename"
    );
    let mut command = tokio::process::Command::new("cmd");
    command.args(["/C", "cd"]);
    verified.configure_command(&mut command).expect("configure cwd");
    let output = command.output().await.expect("run cmd cd");
    assert!(output.status.success(), "{output:?}");
    let printed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let canonical_printed = std::fs::canonicalize(printed).expect("canonical printed cwd");
    assert_eq!(canonical_printed, work);

    let link = project.join("work-link");
    if symlink_dir(&outside, &link).is_ok() {
        assert!(
            VerifiedDir::open(&project, &link).is_err(),
            "a reparse-point cwd spelling must fail closed"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminals_refuse_spawn_after_shutdown() {
    use super::super::terminal::{HostTerminals, TerminalCreate};

    let dir = tempfile::tempdir().expect("temp dir");
    let cwd = std::fs::canonicalize(dir.path()).expect("canonical temp");
    let marker = dir.path().join("spawned-after-shutdown");
    let terminals = HostTerminals::new(55);
    terminals.shutdown_all().await;
    let error = terminals
        .spawn(TerminalCreate {
            owner: "test-session".to_string(),
            anchor: cwd.clone(),
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("echo spawned > '{}'; exec sleep 30", marker.display()),
            ],
            env: Vec::new(),
            cwd,
            output_byte_limit: None,
        })
        .expect_err("spawn after shutdown must be refused");
    assert!(error.contains("shutting down"), "{error}");
    assert!(!marker.exists(), "no child may be spawned after the sweep");
}

#[cfg(unix)]
#[tokio::test]
async fn host_shutdown_rejects_after_sweep_terminal_create_and_fails_confirmations() {
    use std::sync::Arc;

    use super::super::host::AcpHost;
    use super::super::session::AcpSessionStore;

    let dir = tempfile::tempdir().expect("temp dir");
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    let store = Arc::new(AcpSessionStore::new());
    store
        .insert(
            "wire-session".to_string(),
            project.to_string_lossy().into_owned(),
            9,
            1,
        )
        .expect("session record");
    let host = Arc::new(AcpHost::new(store, 9));

    let write_target = outside.join("write.txt");
    let pending_host = Arc::clone(&host);
    let pending_write = tokio::spawn(async move {
        pending_host
            .handle_request(
                "fs/write_text_file",
                json!({
                    "sessionId": "wire-session",
                    "path": write_target.to_string_lossy(),
                    "content": "blocked",
                }),
            )
            .await
    });
    wait_until("pending host confirmation", || async {
        (host.list_permissions(None).len() == 1).then_some(())
    })
    .await;
    host.shutdown().await;
    let pending_result = pending_write.await.expect("pending write task");
    assert!(
        pending_result.is_err(),
        "shutdown must fail a pending confirmation"
    );
    assert!(host.list_permissions(None).is_empty());
    assert!(!outside.join("write.txt").exists());

    let marker = dir.path().join("terminal-after-sweep");
    let error = host
        .handle_request(
            "terminal/create",
            json!({
                "sessionId": "wire-session",
                "command": "sh",
                "args": ["-c", format!("echo spawned > '{}'; sleep 30", marker.display())],
                "cwd": project.to_string_lossy(),
            }),
        )
        .await
        .expect_err("terminal/create after shutdown must fail");
    assert!(error.message.contains("shutting down"), "{error:?}");
    assert!(!marker.exists(), "no child may be spawned after shutdown");
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_spawn_racing_shutdown_leaves_no_child() {
    use std::sync::Arc;

    use super::super::terminal::{HostTerminals, TerminalCreate};

    let dir = tempfile::tempdir().expect("temp dir");
    let cwd = std::fs::canonicalize(dir.path()).expect("canonical temp");
    let terminals = Arc::new(HostTerminals::new(66));
    let mut tasks = Vec::new();
    for index in 0..6 {
        let terminals = Arc::clone(&terminals);
        let cwd = cwd.clone();
        let pid_file = dir.path().join(format!("race-{index}.pid"));
        tasks.push(tokio::spawn(async move {
            tokio::task::yield_now().await;
            terminals.spawn(TerminalCreate {
                owner: "test-session".to_string(),
                anchor: cwd.clone(),
                command: "sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    format!("echo $$ > '{}'; exec sleep 30", pid_file.display()),
                ],
                env: Vec::new(),
                cwd,
                output_byte_limit: None,
            })
        }));
    }
    terminals.shutdown_all().await;
    for task in tasks {
        let _ = task.await.expect("spawn task");
    }
    for index in 0..6 {
        let pid_file = dir.path().join(format!("race-{index}.pid"));
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            super::wait_pid_gone(pid).await;
        }
    }
    let marker = dir.path().join("after-race");
    let error = terminals
        .spawn(TerminalCreate {
            owner: "test-session".to_string(),
            anchor: cwd.clone(),
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!("echo spawned > '{}'; exec sleep 30", marker.display()),
            ],
            env: Vec::new(),
            cwd,
            output_byte_limit: None,
        })
        .expect_err("spawn after a completed shutdown must fail");
    assert!(error.contains("shutting down"), "{error}");
    assert!(!marker.exists());
}

#[test]
fn terminal_output_limit_is_capped_for_extreme_requests() {
    use super::super::terminal::{MAX_OUTPUT_LIMIT_BYTES, effective_output_limit};

    assert_eq!(effective_output_limit(None), 1024 * 1024);
    assert_eq!(
        effective_output_limit(Some(u64::MAX)),
        MAX_OUTPUT_LIMIT_BYTES,
        "an extreme outputByteLimit must not allow unbounded retention"
    );
    assert_eq!(effective_output_limit(Some(4)), 4);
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
    let roots = RootSet::new(&project.to_string_lossy()).expect("root set");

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
        "packages/lib/.git/config",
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
    let git_pointer = roots.resolve(".git").expect("git pointer resolves");
    assert!(
        roots.is_execution_controlling(&git_pointer.path),
        "a .git worktree pointer file must require confirmation"
    );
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
